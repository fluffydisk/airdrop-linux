use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderName, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use hmac::{Hmac, Mac};
use http_body_util::BodyExt as _;
use hyper::body::{Body as _, Incoming};
use hyper::service::service_fn;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{Instant, interval_at, timeout};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_util::sync::CancellationToken;

const MAX_SESSIONS: usize = 100;
const MAX_REQUESTS: usize = 64;
const HANDSHAKE_TIME: Duration = Duration::from_secs(15);
const HEARTBEAT: Duration = Duration::from_secs(15);

pub struct Config {
    domain: String,
    access_key: String,
    enrollment: bool,
    enrollment_limit: usize,
}

impl Config {
    pub fn new(domain: String, access_key: String, enrollment: bool) -> io::Result<Self> {
        let dns_label = |label: &str| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        };
        if domain.len() > 253 || !domain.contains('.') || !domain.split('.').all(dns_label) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A relay domain is required",
            ));
        }
        if access_key.encode_utf16().count() < 32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Use a relay access key of at least 32 characters",
            ));
        }
        Ok(Self {
            domain,
            access_key,
            enrollment,
            enrollment_limit: 30,
        })
    }

    pub fn set_enrollment_limit(&mut self, limit: usize) {
        self.enrollment_limit = limit;
    }

    fn device_token(&self, secret: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.access_key.as_bytes())
            .expect("HMAC accepts any key length");
        mac.update(b"airdrop-device-v1:");
        mac.update(secret.as_bytes());
        format!("device.{}", hex(mac.finalize().into_bytes()))
    }

    fn authorized_id(&self, headers: &HeaderMap) -> Option<String> {
        let secret = device_secret(headers)?;
        let bearer = headers
            .get(header::AUTHORIZATION)?
            .as_bytes()
            .strip_prefix(b"Bearer ")?;
        let authorized = bool::from(bearer.ct_eq(self.access_key.as_bytes()))
            || (self.enrollment && bool::from(bearer.ct_eq(self.device_token(secret).as_bytes())));
        authorized.then(|| hex(&Sha256::digest(secret)[..16]))
    }
}

struct Relay {
    config: Config,
    port: u16,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    enrollment: Mutex<Enrollment>,
}

#[derive(Default)]
struct Enrollment {
    minute: u64,
    count: usize,
    by_ip: HashMap<IpAddr, usize>,
}

struct Session {
    id: String,
    events: mpsc::Sender<Bytes>,
    // The entry remains until the HTTP exchange ends, including after a CONNECT claims it.
    jobs: Mutex<HashMap<String, Option<oneshot::Sender<OnUpgrade>>>>,
    closed: CancellationToken,
}

struct ControlStream {
    relay: Arc<Relay>,
    session: Arc<Session>,
}

impl Drop for ControlStream {
    fn drop(&mut self) {
        self.relay.close_session(&self.session);
    }
}

struct Job {
    session: Arc<Session>,
    id: String,
    closed: CancellationToken,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.session
            .jobs
            .lock()
            .expect("job table")
            .remove(&self.id);
        self.closed.cancel();
    }
}

pub async fn serve(
    listener: TcpListener,
    tls: TlsAcceptor,
    config: Config,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let relay = Arc::new(Relay {
        config,
        port: listener.local_addr()?.port(),
        sessions: Mutex::default(),
        enrollment: Mutex::default(),
    });
    let mut connections = JoinSet::new();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept() => {
                let (socket, address) = accepted?;
                let tls = tls.clone();
                let relay = Arc::clone(&relay);
                connections.spawn(async move {
                    let Ok(Ok(socket)) = timeout(HANDSHAKE_TIME, tls.accept(socket)).await else { return };
                    let service = service_fn(move |request| {
                        let relay = Arc::clone(&relay);
                        async move { Ok::<_, Infallible>(relay.handle(request, address.ip()).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(HANDSHAKE_TIME)
                        .serve_connection(TokioIo::new(socket), service)
                        .with_upgrades()
                        .await;
                });
            }
        }
    }
    for session in relay.sessions.lock().expect("session table").values() {
        session.closed.cancel();
    }
    connections.shutdown().await;
    Ok(())
}

impl Relay {
    async fn handle(self: Arc<Self>, mut request: Request<Incoming>, ip: IpAddr) -> Response {
        if request.method() == Method::CONNECT {
            return self.connect(&mut request);
        }
        if request.headers().contains_key(header::UPGRADE) {
            return plain(StatusCode::NOT_IMPLEMENTED, "HTTP upgrade is unavailable");
        }
        let host = request
            .headers()
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<axum::http::uri::Authority>().ok())
            .map(|authority| authority.host().to_ascii_lowercase())
            .unwrap_or_default();
        let path = request
            .uri()
            .path_and_query()
            .map(|path| path.as_str())
            .unwrap_or_default();
        if host == self.config.domain {
            return match (request.method(), path) {
                (&Method::POST, "/v1/enroll") => self.enroll(&request, ip),
                (&Method::POST, "/v1/control") => self.control(request.headers()),
                (_, "/health") => plain(StatusCode::OK, "Airdrop relay ready"),
                _ => plain(StatusCode::NOT_FOUND, "Not found"),
            };
        }
        let id = host
            .split_once('.')
            .and_then(|(id, domain)| (domain == self.config.domain).then_some(id));
        let session = id.and_then(|id| {
            self.sessions
                .lock()
                .expect("session table")
                .get(id)
                .cloned()
        });
        match session {
            Some(session) => self.forward(session, request).await,
            None => plain(
                StatusCode::SERVICE_UNAVAILABLE,
                "This Airdrop workspace is offline. Open Airdrop on your computer.",
            ),
        }
    }

    fn enroll(&self, request: &Request<Incoming>, ip: IpAddr) -> Response {
        if !self.config.enrollment {
            return plain(StatusCode::NOT_FOUND, "Enrollment is unavailable");
        }
        let Some(secret) = device_secret(request.headers()) else {
            return plain(StatusCode::BAD_REQUEST, "Invalid device identity");
        };
        if request.headers().contains_key(header::ORIGIN)
            || request.headers().contains_key(header::TRANSFER_ENCODING)
            || request.body().size_hint().exact() != Some(0)
        {
            return plain(StatusCode::BAD_REQUEST, "Invalid enrollment request");
        }

        let minute = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            / 60;
        let mut enrollment = self.enrollment.lock().expect("enrollment rate table");
        if enrollment.minute != minute {
            *enrollment = Enrollment {
                minute,
                ..Enrollment::default()
            };
        }
        let count = enrollment.by_ip.get(&ip).copied().unwrap_or_default();
        if count >= self.config.enrollment_limit || enrollment.count >= 1000 {
            let mut response = plain(StatusCode::TOO_MANY_REQUESTS, "Please try again later");
            response.headers_mut().insert(
                header::RETRY_AFTER,
                axum::http::HeaderValue::from_static("60"),
            );
            return response;
        }
        enrollment.by_ip.insert(ip, count + 1);
        enrollment.count += 1;
        drop(enrollment);
        (
            [(header::CACHE_CONTROL, "no-store")],
            axum::Json(json!({
                "accessKey": self.config.device_token(secret)
            })),
        )
            .into_response()
    }

    fn control(self: &Arc<Self>, headers: &HeaderMap) -> Response {
        let Some(id) = self.config.authorized_id(headers) else {
            return plain(StatusCode::UNAUTHORIZED, "Unauthorized");
        };
        let (events, receiver) = mpsc::channel(256);
        let mut sessions = self.sessions.lock().expect("session table");
        if sessions.contains_key(&id) {
            return plain(StatusCode::CONFLICT, "This device is already connected");
        }
        if sessions.len() >= MAX_SESSIONS {
            return plain(StatusCode::SERVICE_UNAVAILABLE, "Relay capacity reached");
        }
        let authority = format!("{id}.{}", self.config.domain);
        let origin = if self.port == 443 {
            format!("https://{authority}")
        } else {
            format!("https://{authority}:{}", self.port)
        };
        events
            .try_send(event(json!({ "type": "ready", "origin": origin })))
            .expect("new event queue");
        let session = Arc::new(Session {
            id: id.clone(),
            events,
            jobs: Mutex::default(),
            closed: CancellationToken::new(),
        });
        sessions.insert(id, Arc::clone(&session));
        drop(sessions);

        let guard = ControlStream {
            relay: Arc::clone(self),
            session,
        };
        let heartbeat = interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
        let stream = stream::unfold(
            (guard, receiver, heartbeat),
            |(guard, mut receiver, mut heartbeat)| async move {
                let bytes = tokio::select! {
                    biased;
                    _ = guard.session.closed.cancelled() => None,
                    bytes = receiver.recv() => bytes,
                    _ = heartbeat.tick() => Some(Bytes::from_static(b"{\"type\":\"ping\"}\n")),
                };
                bytes.map(|bytes| (Ok::<_, Infallible>(bytes), (guard, receiver, heartbeat)))
            },
        );
        (
            [
                (header::CONTENT_TYPE, "application/x-ndjson"),
                (header::CACHE_CONTROL, "no-store"),
                (HeaderName::from_static("x-accel-buffering"), "no"),
            ],
            Body::from_stream(stream),
        )
            .into_response()
    }

    fn close_session(&self, session: &Arc<Session>) {
        let mut sessions = self.sessions.lock().expect("session table");
        if sessions
            .get(&session.id)
            .is_some_and(|stored| Arc::ptr_eq(stored, session))
        {
            sessions.remove(&session.id);
        }
        session.closed.cancel();
    }

    fn connect(&self, request: &mut Request<Incoming>) -> Response {
        let rejected = || plain(StatusCode::FORBIDDEN, "Unknown tunnel");
        let Some(id) = self.config.authorized_id(request.headers()) else {
            return rejected();
        };
        let Some(job_id) = request
            .uri()
            .path_and_query()
            .and_then(|path| path.as_str().strip_prefix("/v1/tunnel/"))
            .filter(|id| {
                id.len() == 48
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            })
        else {
            return rejected();
        };
        let session = self
            .sessions
            .lock()
            .expect("session table")
            .get(&id)
            .cloned();
        let Some(session) = session else {
            return rejected();
        };
        let sender = session
            .jobs
            .lock()
            .expect("job table")
            .get_mut(job_id)
            .and_then(Option::take);
        let Some(sender) = sender else {
            return rejected();
        };
        if sender.send(hyper::upgrade::on(request)).is_err() {
            return rejected();
        }
        StatusCode::OK.into_response()
    }

    async fn forward(&self, session: Arc<Session>, request: Request<Incoming>) -> Response {
        let disconnected = || {
            plain(
                StatusCode::SERVICE_UNAVAILABLE,
                "The workspace disconnected",
            )
        };
        let mut random = [0u8; 24];
        if getrandom::fill(&mut random).is_err() {
            return plain(
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not start the relay request",
            );
        }
        let id = hex(random);
        let (sender, receiver) = oneshot::channel();
        {
            let mut jobs = session.jobs.lock().expect("job table");
            if session.closed.is_cancelled() {
                return disconnected();
            }
            if jobs.len() >= MAX_REQUESTS {
                return plain(StatusCode::TOO_MANY_REQUESTS, "Too many active requests");
            }
            let std::collections::hash_map::Entry::Vacant(slot) = jobs.entry(id.clone()) else {
                return plain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Could not start the relay request",
                );
            };
            slot.insert(Some(sender));
        }
        let guard = Job {
            session: Arc::clone(&session),
            id,
            closed: CancellationToken::new(),
        };
        if session
            .events
            .try_send(event(json!({ "type": "request", "id": guard.id })))
            .is_err()
        {
            self.close_session(&session);
            return disconnected();
        }
        let tunnel = tokio::select! {
            biased;
            _ = session.closed.cancelled() => return disconnected(),
            result = timeout(HANDSHAKE_TIME, async {
                let upgrade = receiver.await.ok()?;
                upgrade.await.ok()
            }) => result.ok().flatten(),
        };
        let Some(tunnel) = tunnel else {
            return disconnected();
        };
        let Ok(parts) = tunnel.downcast::<TokioIo<TlsStream<TcpStream>>>() else {
            return disconnected();
        };
        if !parts.read_buf.is_empty() {
            return disconnected();
        }
        let Ok((mut upstream, connection)) = hyper::client::conn::http1::handshake(parts.io).await
        else {
            return disconnected();
        };
        let session_closed = session.closed.clone();
        let job_closed = guard.closed.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = session_closed.cancelled() => {}
                _ = job_closed.cancelled() => {}
                _ = connection => {}
            }
        });
        let (mut parts, body) = request.into_parts();
        parts.uri = parts
            .uri
            .path_and_query()
            .cloned()
            .map(Uri::from)
            .unwrap_or_else(|| Uri::from_static("/"));
        proxy_headers(&mut parts.headers);
        let request = Request::from_parts(parts, body);
        let Ok(mut response) = upstream.send_request(request).await else {
            return disconnected();
        };
        proxy_headers(response.headers_mut());
        response.map(move |body| {
            Body::new(body.map_frame(move |frame| {
                let _ = &guard;
                frame
            }))
        })
    }
}

fn event(value: Value) -> Bytes {
    let mut bytes = serde_json::to_vec(&value).expect("serializable event");
    bytes.push(b'\n');
    Bytes::from(bytes)
}

fn plain(status: StatusCode, message: &'static str) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "text/plain"),
        ],
        message,
    )
        .into_response()
}

fn proxy_headers(headers: &mut HeaderMap) {
    crate::gateway::strip_hop_by_hop(headers);
    let private: Vec<_> = headers
        .keys()
        .filter(|name| {
            matches!(name.as_str(), "x-airdrop-device" | "forwarded")
                || name.as_str().starts_with("x-forwarded-")
        })
        .cloned()
        .collect();
    for name in private {
        headers.remove(name);
    }
}

fn device_secret(headers: &HeaderMap) -> Option<&str> {
    let secret = headers.get("x-airdrop-device")?.to_str().ok()?;
    (secret.len() == 43
        && secret
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then_some(secret)
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut hex, "{byte:02x}").expect("formatting a string cannot fail");
    }
    hex
}
