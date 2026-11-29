use std::convert::Infallible;
use std::io;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use http_body_util::{BodyExt as _, Limited, StreamBody};
use hyper::body::{Body as _, Incoming};
use hyper::service::service_fn;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq as _;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::guest_share::GuestShare;

const HEALTH_BYTES: usize = 8192;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Options {
    pub address: Ipv4Addr,
    pub backend: String,
    pub guest_root: Option<PathBuf>,
    pub secure: bool,
    pub proxy_host: Option<String>,
    pub state: SessionUpdate,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUpdate {
    pub epoch: u64,
    pub origin: Option<String>,
    pub token: String,
    pub cookie: String,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Command {
    Update {
        id: u64,
        state: SessionUpdate,
    },
    StartGuest {
        id: u64,
        sources: Vec<PathBuf>,
        #[serde(rename = "allowUploads")]
        allow_uploads: bool,
    },
    StopGuest {
        id: u64,
    },
}

struct Session {
    epoch: u64,
    origin: Option<String>,
    host: Option<HeaderValue>,
    token: String,
    cookie: String,
    cancelled: CancellationToken,
}

struct Gateway {
    session: Mutex<Arc<Session>>,
    backend: axum::http::uri::Authority,
    guest: Arc<GuestShare>,
    secure: bool,
    proxy_host: Option<HeaderValue>,
    client: Client<HttpConnector, Incoming>,
    events: mpsc::Sender<Value>,
}

pub async fn serve(options: Options, mut commands: mpsc::Receiver<Command>) -> io::Result<()> {
    let backend = loopback(&options.backend)?;
    let proxy_host = options
        .proxy_host
        .map(|host| HeaderValue::from_str(&host))
        .transpose()
        .map_err(|_| invalid("Invalid proxy host"))?;
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(Duration::from_secs(3)));
    let listener = TcpListener::bind((options.address, 0)).await?;
    let port = listener.local_addr()?.port();
    let (events, mut outgoing) = mpsc::channel(32);
    let gateway = Arc::new(Gateway {
        session: Mutex::new(Arc::new(Session::new(
            options.state,
            options.secure,
            CancellationToken::new(),
        )?)),
        backend,
        guest: Arc::new(GuestShare::default()),
        secure: options.secure,
        proxy_host,
        client: Client::builder(TokioExecutor::new()).build(connector),
        events,
    });
    let mut connections = JoinSet::new();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    write_event(json!({ "type": "listening", "port": port }))?;
    loop {
        tokio::select! {
            _ = term.recv() => break,
            _ = interrupt.recv() => break,
            command = commands.recv() => {
                let Some(command) = command else { break };
                let event = match command {
                    Command::Update { id, state } => {
                        gateway.update(state)?;
                        json!({ "type": "updated", "id": id })
                    }
                    Command::StartGuest { id, sources, allow_uploads } => {
                        let result = if gateway.current().origin.is_some() {
                            gateway.guest.start(options.guest_root.clone(), sources, allow_uploads).await
                        } else {
                            Err("Guest sharing is unavailable")
                        };
                        match result {
                            Ok(session) => json!({ "type": "updated", "id": id, "result": session }),
                            Err(error) => json!({ "type": "updated", "id": id, "error": error }),
                        }
                    }
                    Command::StopGuest { id } => {
                        gateway.guest.stop();
                        json!({ "type": "updated", "id": id })
                    }
                };
                write_event(event)?;
            }
            Some(event) = outgoing.recv() => write_event(event)?,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept() => {
                let (socket, _) = accepted?;
                let gateway = Arc::clone(&gateway);
                let epoch = gateway.current().cancelled.clone();
                connections.spawn(async move {
                    let service = service_fn(move |request| {
                        let gateway = Arc::clone(&gateway);
                        async move { Ok::<_, Infallible>(gateway.handle(request).await) }
                    });
                    tokio::select! {
                        biased;
                        _ = epoch.cancelled() => {}
                        _ = hyper::server::conn::http1::Builder::new()
                            .timer(TokioTimer::new())
                            .header_read_timeout(Duration::from_secs(15))
                            .serve_connection(TokioIo::new(socket), service) => {}
                    }
                });
            }
        }
    }
    gateway.guest.stop();
    gateway.current().cancelled.cancel();
    connections.shutdown().await;
    Ok(())
}

impl Session {
    fn new(update: SessionUpdate, secure: bool, cancelled: CancellationToken) -> io::Result<Self> {
        if !crate::relay_protocol::valid_device_key(&update.token)
            || !update.cookie.strip_prefix("airdrop_").is_some_and(|name| {
                name.len() == 16
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            })
        {
            return Err(invalid("Invalid sharing capabilities"));
        }
        let host = update
            .origin
            .as_deref()
            .map(|origin| {
                let url = Url::parse(origin).map_err(|_| invalid("Invalid sharing origin"))?;
                let scheme = if secure { "https" } else { "http" };
                if url.scheme() != scheme || url.origin().ascii_serialization() != origin {
                    return Err(invalid("Invalid sharing origin"));
                }
                HeaderValue::from_str(&url[url::Position::BeforeHost..url::Position::AfterPort])
                    .map_err(|_| invalid("Invalid sharing authority"))
            })
            .transpose()?;
        Ok(Self {
            epoch: update.epoch,
            origin: update.origin,
            host,
            token: update.token,
            cookie: update.cookie,
            cancelled,
        })
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        let bearer = text_header(headers, header::AUTHORIZATION)
            .and_then(|value| value.strip_prefix("Bearer "));
        match bearer.filter(|value| !value.is_empty()) {
            Some(value) => bool::from(value.as_bytes().ct_eq(self.token.as_bytes())),
            None => self.cookie_authorized(headers),
        }
    }

    fn cookie_authorized(&self, headers: &HeaderMap) -> bool {
        text_header(headers, header::COOKIE)
            .and_then(|cookies| {
                cookies.split(';').map(str::trim).find_map(|pair| {
                    let (name, token) = pair.split_once('=')?;
                    (name == self.cookie).then_some(token)
                })
            })
            .is_some_and(|token| bool::from(token.as_bytes().ct_eq(self.token.as_bytes())))
    }
}

impl Gateway {
    fn current(&self) -> Arc<Session> {
        Arc::clone(&self.session.lock().expect("sharing session lock"))
    }

    fn update(&self, update: SessionUpdate) -> io::Result<()> {
        let mut current = self.session.lock().expect("sharing session lock");
        if update.epoch < current.epoch {
            return Err(invalid("Stale sharing session"));
        }
        let rotated = update.epoch != current.epoch;
        let cancelled = if rotated {
            CancellationToken::new()
        } else {
            current.cancelled.clone()
        };
        let next = Session::new(update, self.secure, cancelled)?;
        if rotated {
            self.guest.stop();
            current.cancelled.cancel();
        }
        *current = Arc::new(next);
        Ok(())
    }

    async fn handle(self: Arc<Self>, request: Request<Incoming>) -> Response {
        let mut response = self.route(request).await;
        for (name, value) in [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ] {
            response
                .headers_mut()
                .insert(name, HeaderValue::from_static(value));
        }
        response
    }

    async fn route(self: Arc<Self>, request: Request<Incoming>) -> Response {
        let session = self.current();
        let Some(origin) = session.origin.as_deref() else {
            return (StatusCode::MISDIRECTED_REQUEST, "Unknown sharing address").into_response();
        };
        let host = request.headers().get(header::HOST);
        if host.is_none() || (host != session.host.as_ref() && host != self.proxy_host.as_ref()) {
            return (StatusCode::MISDIRECTED_REQUEST, "Unknown sharing address").into_response();
        }
        let path = request.uri().path();
        if path.starts_with("/guest/") {
            return self.guest.handle(request, origin, self.secure).await;
        }
        match (request.method(), path) {
            (&Method::GET, "/pair/") => {
                return ([
                    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                    (header::CONTENT_SECURITY_POLICY, "default-src 'none';script-src 'self';connect-src 'self';base-uri 'none';frame-ancestors 'none'")
                ], include_str!("../../lib/pairing/index.html")).into_response();
            }
            (&Method::GET, "/pair/pair.js") => {
                return (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../../lib/pairing/pair.js"),
                )
                    .into_response();
            }
            (&Method::POST, "/pair/") => {
                if !matches_origin(request.headers(), origin, true) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                return self.pair(request, session).await;
            }
            _ => {}
        }
        if !session.authorized(request.headers()) {
            return (
                StatusCode::UNAUTHORIZED,
                "Scan a fresh QR code from the desktop to connect.",
            )
                .into_response();
        }
        if matches!(*request.method(), Method::CONNECT | Method::TRACE)
            || !matches_origin(request.headers(), origin, false)
        {
            return StatusCode::FORBIDDEN.into_response();
        }
        self.forward(request, session).await
    }

    async fn pair(&self, request: Request<Incoming>, session: Arc<Session>) -> Response {
        let body = Limited::new(request.into_body(), 512).collect().await;
        let Ok(body) = body else {
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        };
        #[derive(Deserialize)]
        struct Pairing {
            token: String,
        }
        let valid = serde_json::from_slice::<Pairing>(&body.to_bytes())
            .is_ok_and(|body| bool::from(body.token.as_bytes().ct_eq(session.token.as_bytes())));
        if !valid || !Arc::ptr_eq(&self.current(), &session) {
            return StatusCode::FORBIDDEN.into_response();
        }
        let mut cookie = format!(
            "{}={}; HttpOnly; SameSite=Strict; Path=/",
            session.cookie, session.token
        );
        if self.secure {
            cookie.push_str("; Secure");
        }
        let _ = self
            .events
            .try_send(json!({ "type": "paired", "epoch": session.epoch }));
        (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response()
    }

    async fn forward(
        self: Arc<Self>,
        mut request: Request<Incoming>,
        session: Arc<Session>,
    ) -> Response {
        let verify = request.method() == Method::GET
            && request.uri().path() == "/push/health"
            && session.cookie_authorized(request.headers());
        let path = request
            .uri()
            .path_and_query()
            .cloned()
            .unwrap_or_else(|| axum::http::uri::PathAndQuery::from_static("/"));
        let uri = Uri::builder()
            .scheme("http")
            .authority(self.backend.clone())
            .path_and_query(path)
            .build()
            .expect("fixed loopback authority and parsed path");
        *request.uri_mut() = uri;
        let headers = request.headers_mut();
        crate::gateway::strip_hop_by_hop(headers);
        let forwarded: Vec<_> = headers
            .keys()
            .filter(|name| {
                name.as_str() == "forwarded" || name.as_str().starts_with("x-forwarded-")
            })
            .cloned()
            .collect();
        for name in forwarded {
            headers.remove(name);
        }
        headers.remove(header::AUTHORIZATION);
        headers.remove(header::COOKIE);
        headers.insert(
            header::HOST,
            session.host.clone().expect("active sharing host"),
        );
        let Ok(mut response) = self.client.request(request).await else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "Local workspace is not ready",
            )
                .into_response();
        };
        crate::gateway::strip_hop_by_hop(response.headers_mut());
        response.headers_mut().remove(header::SET_COOKIE);
        if verify && response.status() == StatusCode::OK {
            return response.map(|body| self.monitor_health(body, session));
        }
        response.map(Body::new)
    }

    fn monitor_health(self: Arc<Self>, body: Incoming, session: Arc<Session>) -> Body {
        let stream = stream::unfold(
            (body, Some(Vec::new()), self, session),
            |(mut body, mut observed, gateway, session)| async move {
                let frame = body.frame().await;
                match &frame {
                    Some(Ok(frame)) => {
                        if let (Some(buffer), Some(data)) = (&mut observed, frame.data_ref()) {
                            if buffer.len() + data.len() <= HEALTH_BYTES {
                                buffer.extend_from_slice(data);
                            } else {
                                observed = None;
                            }
                        }
                    }
                    Some(Err(_)) => observed = None,
                    None => {}
                }
                if (frame.is_none() || body.is_end_stream())
                    && observed.take().is_some_and(|bytes| {
                        serde_json::from_slice::<Value>(&bytes)
                            .is_ok_and(|health| health["push"] == true && health["share"] == true)
                    })
                    && Arc::ptr_eq(&gateway.current(), &session)
                {
                    let _ = gateway
                        .events
                        .try_send(json!({ "type": "verified", "epoch": session.epoch }));
                }
                frame.map(|frame| (frame, (body, observed, gateway, session)))
            },
        );
        Body::new(StreamBody::new(stream))
    }
}

fn text_header(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    headers.get(name)?.to_str().ok()
}

pub(crate) fn matches_origin(headers: &HeaderMap, origin: &str, required: bool) -> bool {
    let mut values = headers.get_all(header::ORIGIN).iter();
    match values.next() {
        None => !required,
        Some(value) => value == origin && values.next().is_none(),
    }
}

fn loopback(input: &str) -> io::Result<axum::http::uri::Authority> {
    let message = "Backend must stay on loopback";
    let url = Url::parse(input).map_err(|_| invalid(message))?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(invalid(message));
    }
    let port = url
        .port_or_known_default()
        .filter(|port| *port != 0)
        .ok_or_else(|| invalid(message))?;
    format!("127.0.0.1:{port}")
        .parse()
        .map_err(|_| invalid(message))
}

fn write_event(event: Value) -> io::Result<()> {
    use std::io::Write as _;
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &event)?;
    writeln!(stdout)?;
    stdout.flush()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
