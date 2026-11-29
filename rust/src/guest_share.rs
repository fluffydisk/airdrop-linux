use std::fs::{File, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use futures_util::{StreamExt as _, stream};
use hyper::body::Incoming;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Serialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq as _;
use tokio::io::AsyncReadExt as _;
use tokio::time::Instant;
use tokio_util::io::{ReaderStream, StreamReader, SyncIoBridge};
use tokio_util::sync::CancellationToken;

use crate::{Workspace, validate_name};

const LIFETIME: Duration = Duration::from_secs(600);
const FILE_LIMIT: u64 = 100 * 1024 * 1024;
const SESSION_LIMIT: u64 = 1024 * 1024 * 1024;
const EXPIRED: &str = "This guest session expired. Scan a new QR code.";
const LIMIT_REACHED: &str = "Guest upload limit reached";

#[derive(Default)]
pub(crate) struct GuestShare {
    current: Mutex<Option<Arc<GuestSession>>>,
}

struct GuestSession {
    token: String,
    expires: u64,
    deadline: Instant,
    cancelled: CancellationToken,
    inbox: Workspace,
    allow_uploads: bool,
    files: Vec<GuestFile>,
    usage: Mutex<UploadUsage>,
}

struct GuestFile {
    info: FileInfo,
    file: File,
}

#[derive(Serialize)]
struct FileInfo {
    id: String,
    name: String,
    size: u64,
}

#[derive(Default)]
struct UploadUsage {
    active: u8,
    count: u8,
    bytes: u64,
}

struct UploadPermit(Arc<GuestSession>);

impl Drop for UploadPermit {
    fn drop(&mut self) {
        self.0.usage.lock().expect("guest upload usage").active -= 1;
    }
}

impl GuestShare {
    pub(crate) async fn start(
        self: &Arc<Self>,
        root: Option<PathBuf>,
        sources: Vec<PathBuf>,
        allow_uploads: bool,
    ) -> Result<Value, &'static str> {
        let root = root.ok_or("Guest sharing is unavailable")?;
        if sources.len() > 100 {
            return Err("Choose up to 100 files");
        }
        let session = Arc::new(
            tokio::task::spawn_blocking(move || GuestSession::new(&root, sources, allow_uploads))
                .await
                .map_err(|_| "Guest sharing is unavailable")??,
        );
        let mut current = self.current.lock().expect("guest share");
        if let Some(previous) = current.replace(session.clone()) {
            previous.stop();
        }
        drop(current);
        let share = Arc::downgrade(self);
        let invitation = Arc::downgrade(&session);
        let deadline = session.deadline;
        let cancelled = session.cancelled.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = cancelled.cancelled() => return,
                _ = tokio::time::sleep_until(deadline) => {}
            }
            if let (Some(share), Some(invitation)) = (share.upgrade(), invitation.upgrade()) {
                let mut current = share.current.lock().expect("guest share");
                if current
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, &invitation))
                {
                    invitation.stop();
                    *current = None;
                }
            }
        });
        let mut info = session.info();
        info["token"] = json!(session.token);
        Ok(info)
    }

    pub(crate) fn stop(&self) {
        if let Some(session) = self.current.lock().expect("guest share").take() {
            session.stop();
        }
    }

    pub(crate) async fn handle(
        &self,
        request: Request<Incoming>,
        origin: &str,
        secure: bool,
    ) -> Response {
        let mut response = self.route(request, origin, secure).await;
        response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'"
        ));
        response
    }

    async fn route(&self, request: Request<Incoming>, origin: &str, secure: bool) -> Response {
        let path = request.uri().path();
        if request.method() == Method::GET && request.uri().query().is_none() {
            let asset = match path {
                "/guest/" => Some((
                    "text/html; charset=utf-8",
                    include_str!("../../ui/guest.html"),
                )),
                "/guest/app.js" => Some(("text/javascript", include_str!("../../ui/guest.js"))),
                "/guest/style.css" => Some(("text/css", include_str!("../../ui/guest.css"))),
                _ => None,
            };
            if let Some((content_type, asset)) = asset {
                return ([(header::CONTENT_TYPE, content_type)], asset).into_response();
            }
        }
        let headers = request.headers();
        let session = self.current.lock().expect("guest share").clone();
        let Some(session) =
            session.filter(|session| session.active() && session.authorized(headers))
        else {
            return problem(StatusCode::FORBIDDEN, EXPIRED);
        };
        if !crate::share_gateway::matches_origin(
            headers,
            origin,
            !matches!(*request.method(), Method::GET | Method::HEAD),
        ) {
            return problem(StatusCode::FORBIDDEN, "Invalid origin");
        }

        match (request.method(), path) {
            (&Method::POST, "/guest/session") => {
                let mut cookie = format!(
                    "airdrop_guest={}; HttpOnly; SameSite=Strict; Path=/guest/; Max-Age=600",
                    session.token
                );
                if secure {
                    cookie.push_str("; Secure");
                }
                ([(header::SET_COOKIE, cookie)], Json(session.info())).into_response()
            }
            (&Method::GET, path)
                if request.uri().query().is_none() && path.starts_with("/guest/download/") =>
            {
                session.download(&path["/guest/download/".len()..]).await
            }
            (&Method::PUT, "/guest/upload") => session.upload(request).await,
            _ => problem(StatusCode::NOT_FOUND, "Guest operation unavailable"),
        }
    }
}

impl GuestSession {
    fn new(root: &Path, sources: Vec<PathBuf>, allow_uploads: bool) -> Result<Self, &'static str> {
        let files = sources
            .into_iter()
            .map(|source| {
                let name = source
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or("Choose regular, shareable files")?;
                let parent = source
                    .parent()
                    .filter(|path| !path.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let file = Workspace::open(parent)
                    .and_then(|root| root.open_file(name))
                    .map_err(|_| "Choose regular, shareable files")?;
                let size = file
                    .metadata()
                    .map_err(|_| "Choose regular, shareable files")?
                    .len();
                let id = uuid::Uuid::new_v4().simple().to_string();
                Ok(GuestFile {
                    info: FileInfo {
                        id,
                        name: name.to_owned(),
                        size,
                    },
                    file,
                })
            })
            .collect::<Result<Vec<_>, &'static str>>()?;
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(|_| "Guest sharing is unavailable")?;
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random);
        std::fs::create_dir_all(root).map_err(|_| "Guest upload folder is unavailable")?;
        let root = Workspace::open(root).map_err(|_| "Guest upload folder is unavailable")?;
        let folder = tempfile::Builder::new()
            .prefix("Guest uploads-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(root.descriptor_path())
            .map_err(|_| "Guest upload folder is unavailable")?;
        let inbox =
            Workspace::open(folder.path()).map_err(|_| "Guest upload folder is unavailable")?;
        let _ = folder.keep();
        let expires = (SystemTime::now() + LIFETIME)
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "Guest sharing is unavailable")?
            .as_millis() as u64;
        Ok(Self {
            token,
            expires,
            deadline: Instant::now() + LIFETIME,
            cancelled: CancellationToken::new(),
            inbox,
            allow_uploads,
            files,
            usage: Mutex::default(),
        })
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        let token = bearer.or_else(|| {
            headers
                .get(header::COOKIE)?
                .to_str()
                .ok()?
                .split(';')
                .find_map(|part| part.trim().strip_prefix("airdrop_guest="))
        });
        token.is_some_and(|token| bool::from(token.as_bytes().ct_eq(self.token.as_bytes())))
    }

    fn active(&self) -> bool {
        !self.cancelled.is_cancelled() && Instant::now() < self.deadline
    }

    fn stop(&self) {
        let _usage = self.usage.lock().expect("guest upload usage");
        self.cancelled.cancel();
    }

    fn info(&self) -> Value {
        json!({ "expires": self.expires, "allowUploads": self.allow_uploads,
            "files": self.files.iter().map(|file| &file.info).collect::<Vec<_>>() })
    }

    async fn download(&self, id: &str) -> Response {
        let Some(file) = self.files.iter().find(|file| file.info.id == id) else {
            return problem(StatusCode::NOT_FOUND, "File unavailable");
        };
        // Open a new file description from the pinned descriptor so concurrent
        // downloads have independent read offsets and never re-resolve the name.
        let path = format!("/proc/self/fd/{}", file.file.as_raw_fd());
        let Ok(input) = tokio::fs::File::open(path).await else {
            return problem(StatusCode::NOT_FOUND, "File unavailable");
        };
        let stream = ReaderStream::new(input.take(file.info.size))
            .take_until(self.cancelled.clone().cancelled_owned());
        (
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                (header::CONTENT_LENGTH, file.info.size.to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!(
                        "attachment; filename*=UTF-8''{}",
                        utf8_percent_encode(&file.info.name, NON_ALPHANUMERIC)
                    ),
                ),
            ],
            Body::from_stream(stream),
        )
            .into_response()
    }

    fn permit(self: &Arc<Self>) -> Result<UploadPermit, Response> {
        let mut usage = self.usage.lock().expect("guest upload usage");
        if !self.active() {
            return Err(problem(StatusCode::FORBIDDEN, EXPIRED));
        }
        if usage.active >= 2 || usage.count >= 100 || usage.bytes >= SESSION_LIMIT {
            return Err(problem(StatusCode::TOO_MANY_REQUESTS, LIMIT_REACHED));
        }
        usage.active += 1;
        usage.count += 1;
        Ok(UploadPermit(self.clone()))
    }

    fn commit_guard(&self) -> io::Result<MutexGuard<'_, UploadUsage>> {
        let usage = self.usage.lock().expect("guest upload usage");
        if !self.active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(usage)
    }

    async fn upload(self: Arc<Self>, request: Request<Incoming>) -> Response {
        if !self.allow_uploads {
            return problem(
                StatusCode::FORBIDDEN,
                "This invitation only allows downloading the selected files.",
            );
        }
        let mut query = url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes());
        let name = query
            .next()
            .filter(|(key, name)| key == "name" && validate_name(name).is_ok());
        let Some((_, name)) = name.filter(|_| query.all(|(key, _)| key == "name")) else {
            return problem(StatusCode::BAD_REQUEST, "Invalid file name");
        };
        let name = name.into_owned();
        if request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .is_some_and(|size| size > FILE_LIMIT)
        {
            return problem(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Each file must be at most 100 MiB",
            );
        }
        let permit = match self.permit() {
            Ok(permit) => permit,
            Err(response) => return response,
        };
        let body = Body::new(request.into_body()).into_data_stream();
        let stream = stream::unfold(Some((body, self.clone(), 0)), |state| async {
            let (mut body, session, size) = state?;
            let chunk = tokio::select! {
                biased;
                _ = session.cancelled.cancelled() => return Some((Err(io::Error::from(io::ErrorKind::ConnectionAborted)), None)),
                chunk = tokio::time::timeout(Duration::from_secs(30), body.next()) => chunk,
            };
            let chunk = match chunk {
                Ok(Some(Ok(chunk))) => chunk,
                Ok(None) => return None,
                _ => return Some((Err(io::ErrorKind::UnexpectedEof.into()), None)),
            };
            let size = size + chunk.len() as u64;
            let mut usage = session.usage.lock().expect("guest upload usage");
            usage.bytes += chunk.len() as u64;
            if size > FILE_LIMIT || usage.bytes > SESSION_LIMIT {
                return Some((Err(io::ErrorKind::FileTooLarge.into()), None));
            }
            drop(usage);
            Some((Ok(chunk), Some((body, session, size))))
        });
        let reader = SyncIoBridge::new(StreamReader::new(Box::pin(stream)));
        match tokio::task::spawn_blocking(move || {
            let _permit = permit;
            self.inbox
                .publish_when(&name, reader, || self.commit_guard())
        })
        .await
        {
            Ok(Ok(file)) => (StatusCode::CREATED, Json(file)).into_response(),
            Ok(Err(error)) if error.kind() == io::ErrorKind::FileTooLarge => problem(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Upload failed. Maximum file size is 100 MiB.",
            ),
            Ok(Err(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                ) =>
            {
                problem(StatusCode::FORBIDDEN, EXPIRED)
            }
            _ => problem(
                StatusCode::BAD_REQUEST,
                "Upload failed. Maximum file size is 100 MiB.",
            ),
        }
    }
}

fn problem(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_quota_counts_reservations_and_expiry() {
        let root = tempfile::tempdir().unwrap();
        let mut session = GuestSession::new(root.path(), vec![], true).unwrap();
        session.deadline = Instant::now();
        let session = Arc::new(session);
        assert_eq!(
            session.permit().err().unwrap().status(),
            StatusCode::FORBIDDEN
        );

        let session = Arc::new(GuestSession::new(root.path(), vec![], true).unwrap());
        let first = session.permit().ok().unwrap();
        let second = session.permit().ok().unwrap();
        assert_eq!(
            session.permit().err().unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        drop(first);
        drop(second);

        session.usage.lock().unwrap().count = 100;
        assert_eq!(
            session.permit().err().unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );

        let mut usage = session.usage.lock().unwrap();
        usage.count = 0;
        usage.bytes = SESSION_LIMIT;
        drop(usage);
        assert_eq!(
            session.permit().err().unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}
