use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use http_body_util::{BodyExt as _, Limited};
use hyper::body::Incoming;
use hyper::client::conn::http1::{self, SendRequest};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_native_tls::TlsConnector;
use url::Url;

use crate::relay_protocol::{device_id, valid_device_key, valid_request_id};

const ENROLLMENT_WAIT: Duration = Duration::from_secs(10);
const ENROLLMENT_BYTES: usize = 2048;
const CONNECT_WAIT: Duration = Duration::from_secs(15);
const CONTROL_IDLE: Duration = Duration::from_secs(45);
const TUNNEL_IDLE: Duration = Duration::from_secs(300);
const RETRY: Duration = Duration::from_secs(1);
const MAX_LINE: usize = 64 * 1024;
const MAX_TUNNELS: usize = 64;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Options {
    pub url: String,
    pub access_key: String,
    pub device_key: String,
    pub target: String,
    pub ca_file: Option<PathBuf>,
    pub connect_ip: Option<IpAddr>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollmentOptions {
    pub url: String,
    pub device_key: String,
    pub ca_file: Option<PathBuf>,
    pub connect_ip: Option<IpAddr>,
}

#[derive(Serialize)]
pub struct State {
    pub status: &'static str,
    pub message: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

pub struct RelayClient {
    transport: Transport,
    expected_origin: String,
    authorization: HeaderValue,
    target_port: u16,
}

struct Transport {
    host: String,
    authority: HeaderValue,
    port: u16,
    device_key: HeaderValue,
    tls: TlsConnector,
    connect_ip: Option<IpAddr>,
}

enum SessionEnd {
    Disconnected,
    Denied,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ControlEvent {
    Ready {
        origin: String,
    },
    Request {
        id: String,
    },
    #[serde(other)]
    Other,
}

impl RelayClient {
    pub fn new(options: Options) -> io::Result<Self> {
        let transport = Transport::new(
            &options.url,
            &options.device_key,
            options.ca_file,
            options.connect_ip,
        )?;
        let target_port = loopback_port(&options.target)?;
        if options.access_key.is_empty() {
            return Err(invalid("Relay access key is required"));
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", options.access_key))
            .map_err(|_| invalid("Invalid relay access key"))?;
        authorization.set_sensitive(true);
        let device_id = device_id(&options.device_key);
        let authority = transport.authority.to_str().expect("ASCII relay authority");
        let expected_origin = format!("https://{device_id}.{authority}");
        Ok(Self {
            transport,
            expected_origin,
            authorization,
            target_port,
        })
    }

    pub async fn run(self, mut report: impl FnMut(State), shutdown: impl Future<Output = ()>) {
        let client = Arc::new(self);
        tokio::pin!(shutdown);
        loop {
            report(State {
                status: "connecting",
                message: "Connecting to your Airdrop relay…",
                origin: None,
            });
            let end = tokio::select! {
                biased;
                _ = &mut shutdown => return,
                end = client.session(&mut report) => end,
            };
            match end {
                SessionEnd::Denied => {
                    report(State {
                        status: "error",
                        message: "Relay access was denied. Check the relay access key in Settings.",
                        origin: None,
                    });
                    return;
                }
                SessionEnd::Disconnected => {
                    report(State {
                        status: "reconnecting",
                        message: "Relay connection interrupted. Retrying automatically…",
                        origin: None,
                    });
                    tokio::select! {
                        _ = &mut shutdown => return,
                        _ = sleep(RETRY) => {},
                    }
                }
            }
        }
    }

    async fn session(self: &Arc<Self>, report: &mut impl FnMut(State)) -> SessionEnd {
        let mut driver = JoinSet::new();
        let Ok(Ok(response)) = timeout(
            CONNECT_WAIT,
            self.transport.request(
                Method::POST,
                "/v1/control",
                Some(&self.authorization),
                &mut driver,
            ),
        )
        .await
        else {
            return SessionEnd::Disconnected;
        };
        match response.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return SessionEnd::Denied,
            _ => return SessionEnd::Disconnected,
        }
        let mut body = response.into_body();
        let mut buffer = Vec::new();
        let mut ready = false;
        let mut tunnels = JoinSet::new();
        // The driver and active tunnels are cancelled when this session ends.
        loop {
            let Ok(Some(Ok(frame))) = timeout(CONTROL_IDLE, body.frame()).await else {
                return SessionEnd::Disconnected;
            };
            let Ok(bytes) = frame.into_data() else {
                continue;
            };
            for part in bytes.split_inclusive(|byte| *byte == b'\n') {
                if buffer.len() + part.len() > MAX_LINE {
                    return SessionEnd::Disconnected;
                }
                buffer.extend_from_slice(part);
                if !part.ends_with(b"\n") {
                    continue;
                }
                let event = serde_json::from_slice(&buffer);
                buffer.clear();
                match event {
                    Ok(ControlEvent::Ready { origin })
                        if !ready && origin == self.expected_origin =>
                    {
                        ready = true;
                        report(State {
                            status: "checking",
                            message: "Checking the sharing endpoint…",
                            origin: Some(origin),
                        });
                    }
                    Ok(ControlEvent::Ready { .. }) | Err(_) => return SessionEnd::Disconnected,
                    Ok(ControlEvent::Request { id }) if ready && valid_request_id(&id) => {
                        while tunnels.try_join_next().is_some() {}
                        if tunnels.len() < MAX_TUNNELS {
                            // A relay request can only open the configured local gateway.
                            let client = Arc::clone(self);
                            tunnels.spawn(async move {
                                let _ = client.tunnel(&id).await;
                            });
                        }
                    }
                    Ok(_) => {}
                }
            }
        }
    }

    async fn tunnel(&self, id: &str) -> io::Result<()> {
        let mut driver = JoinSet::new();
        let (mut local, mut peer) = timeout(CONNECT_WAIT, async {
            let socket = TcpStream::connect((Ipv4Addr::LOCALHOST, self.target_port)).await?;
            let path = format!("/v1/tunnel/{id}");
            let response = self
                .transport
                .request(
                    Method::CONNECT,
                    &path,
                    Some(&self.authorization),
                    &mut driver,
                )
                .await?;
            if response.status() != StatusCode::OK {
                return Err(io::Error::other("Relay rejected the tunnel"));
            }
            let peer = hyper::upgrade::on(response)
                .await
                .map_err(io::Error::other)?;
            Ok::<_, io::Error>((socket, TokioIo::new(peer)))
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Relay tunnel setup timed out"))??;
        let active = Mutex::new(Instant::now());
        let (reader, writer) = local.split();
        let (peer_reader, peer_writer) = tokio::io::split(&mut peer);
        tokio::select! {
            result = async {
                tokio::try_join!(pump(reader, peer_writer, &active), pump(peer_reader, writer, &active))?;
                Ok(())
            } => result,
            _ = wait_until_idle(&active) => Err(io::ErrorKind::TimedOut.into()),
        }
    }
}

pub async fn enroll(options: EnrollmentOptions) -> io::Result<String> {
    let transport = Transport::new(
        &options.url,
        &options.device_key,
        options.ca_file,
        options.connect_ip,
    )?;
    timeout(ENROLLMENT_WAIT, async {
        let mut driver = JoinSet::new();
        let response = transport.request(Method::POST, "/v1/enroll", None, &mut driver).await?;
        if response.status() != StatusCode::OK {
            return Err(io::Error::other(
                "Connection service is temporarily unavailable. Try again, or connect over the same Wi-Fi.",
            ));
        }
        let body = Limited::new(response.into_body(), ENROLLMENT_BYTES)
            .collect().await.map_err(|_| invalid("Invalid connection service response"))?
            .to_bytes();
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Enrollment {
            access_key: String,
        }
        let token = serde_json::from_slice::<Enrollment>(&body).ok().map(|result| result.access_key);
        token.filter(|token| {
            token.strip_prefix("device.").is_some_and(|encoded| {
                encoded.len() == 64
                    && encoded.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            })
        }).ok_or_else(|| invalid(
            "The connection service could not register this computer. Please try again."
        ))
    })
    .await
    .map_err(|_| io::Error::new(
        io::ErrorKind::TimedOut,
        "Connection service did not respond. Check your internet connection and try again.",
    ))?
}

impl Transport {
    fn new(
        url: &str,
        device_secret: &str,
        ca_file: Option<PathBuf>,
        connect_ip: Option<IpAddr>,
    ) -> io::Result<Self> {
        let Origin {
            host,
            port,
            authority,
        } = origin(url)?;
        if !valid_device_key(device_secret) {
            return Err(invalid("Invalid device identity"));
        }
        let mut device_key =
            HeaderValue::from_str(device_secret).map_err(|_| invalid("Invalid device identity"))?;
        device_key.set_sensitive(true);
        let mut tls = native_tls::TlsConnector::builder();
        tls.min_protocol_version(Some(native_tls::Protocol::Tlsv12));
        if let Some(path) = ca_file {
            use std::io::BufReader;
            let file = std::fs::File::open(path)?;
            let mut reader = BufReader::new(file);
            let mut certificates = rustls_pemfile::certs(&mut reader).peekable();
            if certificates.peek().is_none() {
                return Err(invalid("The relay CA file contains no certificates"));
            }
            for certificate in certificates {
                tls.add_root_certificate(
                    native_tls::Certificate::from_der(certificate?.as_ref())
                        .map_err(io::Error::other)?,
                );
            }
        }
        Ok(Self {
            host,
            authority: HeaderValue::from_str(&authority)
                .map_err(|_| invalid("Invalid relay origin"))?,
            port,
            device_key,
            tls: TlsConnector::from(tls.build().map_err(io::Error::other)?),
            connect_ip,
        })
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        authorization: Option<&HeaderValue>,
        driver: &mut JoinSet<()>,
    ) -> io::Result<axum::http::Response<Incoming>> {
        let stream = match self.connect_ip {
            Some(ip) => TcpStream::connect((ip, self.port)).await?,
            None => TcpStream::connect((self.host.as_str(), self.port)).await?,
        };
        let tls = self
            .tls
            .connect(&self.host, stream)
            .await
            .map_err(io::Error::other)?;
        let (mut sender, connection): (SendRequest<Body>, _) = http1::handshake(TokioIo::new(tls))
            .await
            .map_err(io::Error::other)?;
        driver.spawn(async move {
            let _ = connection.with_upgrades().await;
        });
        let post = method == Method::POST;
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, self.authority.clone())
            .header("x-airdrop-device", self.device_key.clone());
        if let Some(authorization) = authorization {
            request = request.header(header::AUTHORIZATION, authorization.clone());
        }
        if post {
            request = request.header(header::CONTENT_LENGTH, "0");
        }
        let request = request.body(Body::empty()).map_err(io::Error::other)?;
        sender.send_request(request).await.map_err(io::Error::other)
    }
}

async fn pump(
    mut source: impl AsyncRead + Unpin,
    mut target: impl AsyncWrite + Unpin,
    last_activity: &Mutex<Instant>,
) -> io::Result<()> {
    let mut bytes = [0u8; 32 * 1024];
    loop {
        let read = source.read(&mut bytes).await?;
        if read == 0 {
            return target.shutdown().await;
        }
        *last_activity.lock().expect("activity clock") = Instant::now();
        target.write_all(&bytes[..read]).await?;
    }
}

async fn wait_until_idle(last_activity: &Mutex<Instant>) {
    loop {
        let idle_at = *last_activity.lock().expect("activity clock") + TUNNEL_IDLE;
        if idle_at <= Instant::now() {
            return;
        }
        sleep_until(idle_at).await;
    }
}

struct Origin {
    host: String,
    authority: String,
    port: u16,
}

fn origin(input: &str) -> io::Result<Origin> {
    let message = "Use an HTTPS relay origin without a path, credentials, query or fragment.";
    let url = Url::parse(input).map_err(|_| invalid(message))?;
    if url.scheme() != "https" || !bare_origin(&url) {
        return Err(invalid(message));
    }
    let host = url.host_str().ok_or_else(|| invalid(message))?.to_owned();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| invalid(message))?;
    if port == 0
        || url
            .host()
            .is_none_or(|host| !matches!(host, url::Host::Domain(_)))
    {
        return Err(invalid(message));
    }
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.clone(),
    };
    Ok(Origin {
        host,
        authority,
        port,
    })
}

fn loopback_port(input: &str) -> io::Result<u16> {
    let message = "Tunnel target must stay on loopback";
    let url = Url::parse(input).map_err(|_| invalid(message))?;
    if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") || !bare_origin(&url) {
        return Err(invalid(message));
    }
    url.port_or_known_default()
        .filter(|port| *port != 0)
        .ok_or_else(|| invalid(message))
}

fn bare_origin(url: &Url) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
