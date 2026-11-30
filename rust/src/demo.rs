use std::fmt::Write as _;
use std::io::{self, Seek};
use std::net::SocketAddr;
use std::path::Path as FilePath;
use std::sync::Arc;

use crate::{StoredFile, Workspace, clipboard::MAX_TEXT_BYTES, sort_entries, validate_name};
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Path, RawQuery, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use subtle::ConstantTimeEq;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

const UPLOAD_LIMIT: usize = 100 * 1024 * 1024;
const MULTIPART_OVERHEAD: usize = 16 * 1024;
pub const UPLOAD_FORM_LIMIT: usize = UPLOAD_LIMIT + MULTIPART_OVERHEAD;
const STYLE: &str = include_str!("bin/airdrop-demo.css");

struct Demo {
    workspace: Arc<Workspace>,
    authority: String,
    origin: String,
    base: String,
    proxy_token: Option<String>,
}

type App = Arc<Demo>;
type Failure = (StatusCode, &'static str);

pub struct Server {
    listener: tokio::net::TcpListener,
    router: Router,
    pub origin: String,
    pub path: String,
}

impl Server {
    pub async fn bind(
        directory: &FilePath,
        address: SocketAddr,
        proxy_token: Option<String>,
    ) -> io::Result<Self> {
        if address.ip().is_unspecified()
            || address.ip().is_multicast()
            || (proxy_token.is_some() && !address.ip().is_loopback())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid workspace listen address",
            ));
        }
        std::fs::create_dir_all(directory)?;
        let workspace = Workspace::open(directory)?;
        let listener = tokio::net::TcpListener::bind(address).await?;
        let address = listener.local_addr()?;
        let authority = if address.port() == 80 {
            match address {
                SocketAddr::V4(address) => address.ip().to_string(),
                SocketAddr::V6(address) => format!("[{}]", address.ip()),
            }
        } else {
            address.to_string()
        };
        let app = Arc::new(Demo {
            workspace: Arc::new(workspace),
            origin: format!("http://{authority}"),
            authority,
            base: format!("/{}", uuid::Uuid::new_v4().simple()),
            proxy_token,
        });
        let router = Router::new()
            .route(&format!("{}/", app.base), get(home))
            .route(&format!("{}/files/{{name}}", app.base), get(download))
            .route(
                &format!("{}/upload", app.base),
                post(upload).layer(DefaultBodyLimit::max(UPLOAD_FORM_LIMIT)),
            )
            .route("/health", get(health))
            .route(
                &format!("{}/clipboard", app.base),
                post(save_clipboard)
                    .layer(DefaultBodyLimit::max(MAX_TEXT_BYTES + MULTIPART_OVERHEAD)),
            )
            .with_state(app.clone())
            .layer(middleware::from_fn_with_state(app.clone(), guard_request));
        Ok(Self {
            listener,
            router,
            origin: app.origin.clone(),
            path: format!("{}/", app.base),
        })
    }

    pub async fn serve(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        axum::serve(self.listener, self.router)
            .with_graceful_shutdown(shutdown)
            .await
    }
}

async fn guard_request(State(app): State<App>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .unwrap_or("");
    let remote_origin = if host != app.authority
        && app
            .proxy_token
            .as_deref()
            .is_some_and(|token| matches_secret(headers, "x-airdrop-tailnet-proxy", token))
    {
        tailnet_origin(host)
    } else {
        None
    };
    let origin = if host == app.authority {
        Some(app.origin.as_str())
    } else {
        remote_origin.as_deref()
    };
    if origin.is_none()
        || (request.method() == Method::POST
            && headers
                .get(header::ORIGIN)
                .is_some_and(|supplied| supplied.to_str().ok() != origin))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        // Browsers send Origin: null for ordinary POST forms under no-referrer.
        header::HeaderValue::from_static("same-origin"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY, header::HeaderValue::from_static(
        "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
    ));
    response
}

async fn health(State(app): State<App>, headers: axum::http::HeaderMap) -> Response {
    if app.proxy_token.as_deref().is_some_and(|token| {
        let bearer = format!("Bearer {token}");
        matches_secret(&headers, "authorization", &bearer)
    }) {
        return axum::Json(serde_json::json!({ "ready": true })).into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

fn matches_secret(headers: &axum::http::HeaderMap, key: &str, token: &str) -> bool {
    headers
        .get(key)
        .is_some_and(|value| bool::from(value.as_bytes().ct_eq(token.as_bytes())))
}

pub fn tailnet_origin(host: &str) -> Option<String> {
    let named = host.len() <= 253
        && host.ends_with(".ts.net")
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        });
    if named {
        return Some(format!("https://{host}"));
    }
    let address = host.parse::<std::net::Ipv4Addr>().ok().is_some_and(|ip| {
        let [first, second, ..] = ip.octets();
        first == 100 && (64..128).contains(&second)
    }) || host
        .strip_prefix('[')
        .and_then(|ip| ip.strip_suffix(']'))
        .and_then(|ip| ip.parse::<std::net::Ipv6Addr>().ok())
        .is_some_and(|ip| ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0]);
    address.then(|| format!("http://{host}"))
}

async fn home(State(app): State<App>, RawQuery(query): RawQuery) -> Result<Html<String>, Failure> {
    let workspace = app.clone();
    let (mut entries, clipboard) = blocking(move || {
        let clipboard = match workspace.workspace.read_clipboard() {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        Ok((workspace.workspace.list("")?, clipboard))
    })
    .await?;
    entries.retain(|entry| entry.kind == "file");
    sort_entries(&mut entries);

    let base = &app.base;
    let notice = match query.as_deref() {
        Some("saved=file") => "<p class='notice' role='status'>File uploaded.</p>",
        Some("saved=clipboard") => "<p class='notice' role='status'>Clipboard saved.</p>",
        _ => "",
    };
    let mut files = String::new();
    if entries.is_empty() {
        files.push_str("<p class='empty'>No files shared yet.</p>");
    } else {
        files.push_str("<ul>");
        for entry in entries {
            let name = escape(&entry.name);
            let encoded = utf8_percent_encode(&entry.name, NON_ALPHANUMERIC);
            write!(files, "<li><span>{name}<small>{} bytes</small></span><a href='{base}/files/{encoded}' aria-label='Download {name}'>Download</a></li>", entry.size).unwrap();
        }
        files.push_str("</ul>");
    }
    let clipboard = escape(&clipboard);
    Ok(Html(format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Airdrop Linux</title><style>{STYLE}</style></head>
<body><main>
<header><p>Airdrop Linux</p><h1>Shared workspace</h1></header>
{notice}
<section aria-labelledby="files-title"><h2 id="files-title">Files</h2>
<form class="upload" method="post" action="{base}/upload" enctype="multipart/form-data">
<label for="file">Choose a file <small>Up to 100 MiB</small></label>
<input id="file" name="file" type="file" required><button type="submit">Upload</button>
</form>{files}</section>
<section aria-labelledby="clipboard-title"><h2 id="clipboard-title">Shared clipboard</h2>
<form method="post" action="{base}/clipboard" enctype="multipart/form-data">
<label for="text">Text</label><textarea id="text" name="text" rows="4">
{clipboard}</textarea><button type="submit">Save clipboard</button>
</form></section></main></body></html>"#
    )))
}

async fn upload(State(app): State<App>, form: Multipart) -> Result<Redirect, Failure> {
    receive_upload(app.workspace.clone(), form).await?;
    Ok(Redirect::to(&format!("{}/?saved=file", app.base)))
}

pub async fn receive_upload(
    workspace: Arc<Workspace>,
    mut form: Multipart,
) -> Result<StoredFile, Failure> {
    let mut field = form
        .next_field()
        .await
        .map_err(multipart_error)?
        .ok_or(BAD_FORM)?;
    if field.name() != Some("file") {
        return Err(BAD_FORM);
    }
    let name = field.file_name().ok_or(BAD_FORM)?.to_owned();
    validate_name(&name).map_err(file_error)?;
    let mut temporary = tokio::fs::File::from_std(tempfile::tempfile().map_err(file_error)?);
    let mut length = 0;
    while let Some(bytes) = field.chunk().await.map_err(multipart_error)? {
        length += bytes.len();
        if length > UPLOAD_LIMIT {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "Choose a file of at most 100 MiB.",
            ));
        }
        temporary.write_all(&bytes).await.map_err(file_error)?;
    }
    drop(field);
    if form.next_field().await.map_err(multipart_error)?.is_some() {
        return Err(BAD_FORM);
    }
    let mut temporary = temporary.into_std().await;
    blocking(move || {
        temporary.rewind()?;
        workspace.publish(&name, temporary)
    })
    .await
}

async fn save_clipboard(State(app): State<App>, mut form: Multipart) -> Result<Redirect, Failure> {
    let field = form
        .next_field()
        .await
        .map_err(multipart_error)?
        .ok_or(BAD_FORM)?;
    if field.name() != Some("text") || field.file_name().is_some() {
        return Err(BAD_FORM);
    }
    let text = field.bytes().await.map_err(multipart_error)?;
    if form.next_field().await.map_err(multipart_error)?.is_some() {
        return Err(BAD_FORM);
    }
    let destination = app.clone();
    blocking(move || destination.workspace.replace_clipboard(&text)).await?;
    Ok(Redirect::to(&format!("{}/?saved=clipboard", app.base)))
}

async fn download(State(app): State<App>, Path(name): Path<String>) -> Result<Response, Failure> {
    let file = blocking({
        let name = name.clone();
        move || app.workspace.open_file(&name)
    })
    .await?;
    let length = file.metadata().map_err(file_error)?.len();
    let name = utf8_percent_encode(&name, NON_ALPHANUMERIC);
    let mut response = Response::new(Body::from_stream(ReaderStream::new(
        tokio::fs::File::from_std(file),
    )));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::CONTENT_LENGTH, length.into());
    headers.insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename*=UTF-8''{name}")
            .parse()
            .unwrap(),
    );
    Ok(response)
}

const BAD_FORM: Failure = (StatusCode::BAD_REQUEST, "Invalid form.");
const DISK_FAILURE: Failure = (
    StatusCode::INTERNAL_SERVER_ERROR,
    "Could not access the shared workspace.",
);

fn multipart_error(error: axum::extract::multipart::MultipartError) -> Failure {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            "The form exceeds the allowed size.",
        )
    } else {
        BAD_FORM
    }
}

fn file_error(error: io::Error) -> Failure {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::IsADirectory => {
            (StatusCode::NOT_FOUND, "File not found.")
        }
        io::ErrorKind::InvalidInput => (
            StatusCode::BAD_REQUEST,
            "Invalid file name or clipboard text.",
        ),
        io::ErrorKind::FileTooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "The content exceeds the allowed size.",
        ),
        _ => DISK_FAILURE,
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| DISK_FAILURE)?
        .map_err(file_error)
}

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            character => escaped.push(character),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn tailnet_workspace_requires_authenticated_proxy_and_accepts_its_browser_origin() {
        let directory = tempfile::tempdir().unwrap();
        let server = Server::bind(
            directory.path(),
            "127.0.0.1:0".parse().unwrap(),
            Some("proxy-secret".into()),
        )
        .await
        .unwrap();
        let address = server.listener.local_addr().unwrap();
        let path = server.path.clone();
        let task = tokio::spawn(server.serve(std::future::pending()));
        let request = |request: String| async move {
            let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
            connection.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            connection.read_to_string(&mut response).await.unwrap();
            response
        };
        let host = "sample.example.ts.net";
        let get = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        assert!(
            request(format!("{get}\r\n"))
                .await
                .starts_with("HTTP/1.1 403")
        );
        let response = request(format!(
            "{get}X-Airdrop-Tailnet-Proxy: proxy-secret\r\n\r\n"
        ))
        .await;
        assert!(response.starts_with("HTTP/1.1 200") && response.contains("Shared workspace"));
        let direct = get.replace(host, "100.101.102.103");
        assert!(
            request(format!(
                "{direct}X-Airdrop-Tailnet-Proxy: proxy-secret\r\n\r\n"
            ))
            .await
            .starts_with("HTTP/1.1 200")
        );
        assert_eq!(
            tailnet_origin("[fd7a:115c:a1e0::1]").as_deref(),
            Some("http://[fd7a:115c:a1e0::1]")
        );
        let response = request(format!(
            "GET /health HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nX-Airdrop-Tailnet-Proxy: proxy-secret\r\nAuthorization: Bearer proxy-secret\r\n\r\n"
        )).await;
        assert!(response.ends_with(r#"{"ready":true}"#));
        let body = "--test\r\nContent-Disposition: form-data; name=\"text\"\r\n\r\nMerhaba\r\n--test--\r\n";
        let post = |origin| {
            format!(
                "POST {path}clipboard HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\nConnection: close\r\nX-Airdrop-Tailnet-Proxy: proxy-secret\r\nContent-Type: multipart/form-data; boundary=test\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        assert!(
            request(post("https://other.example.ts.net"))
                .await
                .starts_with("HTTP/1.1 403")
        );
        assert!(
            request(post("https://sample.example.ts.net"))
                .await
                .starts_with("HTTP/1.1 303")
        );
        assert_eq!(
            Workspace::open(directory.path())
                .unwrap()
                .read_clipboard()
                .unwrap(),
            b"Merhaba"
        );
        task.abort();
    }
}
