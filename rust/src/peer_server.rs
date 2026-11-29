use std::convert::Infallible;
use std::io::{self, BufRead, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderMap};
use hyper::{Method, Request, Response, StatusCode, client, server, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::{
    self, DigitallySignedStruct, DistinguishedName, SignatureScheme,
    client::danger::HandshakeSignatureValid,
    crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, UnixTime},
    server::{
        ParsedCertificate,
        danger::{ClientCertVerified, ClientCertVerifier},
    },
};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::{Workspace, peer_profile, peer_receive};

const HANDSHAKE_TIME: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
struct Config {
    host: String,
    port: u16,
    cert: String,
    key: String,
    bridge: PathBuf,
    profile: PathBuf,
    name: String,
}

struct Nearby {
    bridge: PathBuf,
    profile: Workspace,
    name: String,
    id: String,
    requests: Semaphore,
}

impl Nearby {
    async fn respond(
        self: &Arc<Self>,
        request: Request<Incoming>,
        peer: Option<&str>,
    ) -> Response<Full<Bytes>> {
        let Some(peer) = peer.filter(|_| !request.headers().contains_key(header::ORIGIN)) else {
            return error_response(
                StatusCode::FORBIDDEN,
                "Native device authentication required",
            );
        };
        let Ok(_permit) = self.requests.try_acquire() else {
            return error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "Device is busy. Retry shortly.",
            );
        };
        if request.method() == Method::GET
            && let Some(path) = request.uri().path_and_query().map(|path| path.as_str())
            && (path == "/hello" || transfer_id(path).is_some())
        {
            let app = Arc::clone(self);
            let path = path.to_owned();
            let peer = peer.to_owned();
            let cancellation = CancellationToken::new();
            let _cancel_on_close = cancellation.clone().drop_guard();
            return tokio::task::spawn_blocking(move || app.query(&path, &peer, &cancellation))
                .await
                .unwrap_or_else(|_| {
                    error_response(StatusCode::INTERNAL_SERVER_ERROR, "Nearby query failed")
                });
        }
        forward(request, &self.bridge, peer)
            .await
            .unwrap_or_else(|_| {
                error_response(StatusCode::BAD_GATEWAY, "Nearby service unavailable")
            })
    }

    fn query(
        &self,
        path: &str,
        peer: &str,
        cancellation: &CancellationToken,
    ) -> Response<Full<Bytes>> {
        let settings = match peer_profile::read_settings(&self.profile) {
            Ok(settings) => settings.unwrap_or(Value::Null),
            Err(_) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read Nearby settings",
                );
            }
        };
        if path == "/hello" {
            let name = settings["name"].as_str().unwrap_or(&self.name);
            return json_response(
                StatusCode::OK,
                json!({ "id": self.id, "name": name, "protocol": 1 }),
            );
        }
        if !settings["trusted"][peer].is_object() {
            return error_response(StatusCode::FORBIDDEN, "Pair this device first");
        }
        let Some(id) = transfer_id(path) else {
            return error_response(StatusCode::NOT_FOUND, "Unknown device operation");
        };
        let directory = self.profile.descriptor_path().join("incoming");
        match peer_receive::query_status(&directory, id, peer, Some(cancellation)) {
            Ok(status) => json_response(StatusCode::OK, status),
            Err(error) => error_response(
                StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                &error.message,
            ),
        }
    }
}

fn transfer_id(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/transfers/")?;
    (id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
    .then_some(id)
}

#[derive(Debug)]
struct PeerCertificates(WebPkiSupportedAlgorithms);

impl ClientCertVerifier for PeerCertificates {
    fn client_auth_mandatory(&self) -> bool {
        false
    }
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        // Pairing identifies self-signed devices by fingerprint. TLS still
        // verifies that the client holds the certificate's private key.
        ParsedCertificate::try_from(certificate)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, signature, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, signature, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut metadata = Vec::new();
    io::stdin()
        .lock()
        .take(64 * 1024)
        .read_until(b'\n', &mut metadata)?;
    if metadata.last() != Some(&b'\n') {
        return Err("Invalid Nearby listener configuration".into());
    }
    let config: Config = serde_json::from_slice(&metadata)?;
    let provider = rustls::crypto::ring::default_provider();
    let verifier = Arc::new(PeerCertificates(provider.signature_verification_algorithms));
    let certs =
        rustls_pemfile::certs(&mut Cursor::new(config.cert)).collect::<io::Result<Vec<_>>>()?;
    let certificate = certs.first().ok_or("Missing Nearby device certificate")?;
    let app = Arc::new(Nearby {
        bridge: config.bridge,
        profile: Workspace::open(&config.profile)?,
        name: config.name,
        id: format!("{:x}", Sha256::digest(certificate.as_ref())),
        requests: Semaphore::new(8),
    });
    let key = rustls_pemfile::private_key(&mut Cursor::new(config.key))?
        .ok_or("Missing Nearby private key")?;
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)?;
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let listener = match bind(&config.host, config.port).await {
        Ok(listener) => listener,
        Err(error)
            if config.host == "::"
                && (error.kind() == io::ErrorKind::AddrNotAvailable
                    || error.raw_os_error()
                        == Some(rustix::io::Errno::AFNOSUPPORT.raw_os_error())) =>
        {
            bind("0.0.0.0", config.port).await?
        }
        Err(error) => return Err(error.into()),
    };
    writeln!(io::stdout().lock(), "{}", listener.local_addr()?.port())?;
    io::stdout().lock().flush()?;
    let (stop, mut shutdown) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = io::stdin().read(&mut [0; 1]);
        let _ = stop.send(());
    });
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept(), if connections.len() < 64 => {
                let (socket, _) = accepted?;
                let acceptor = acceptor.clone();
                let app = Arc::clone(&app);
                connections.spawn(async move {
                    let Ok(Ok(socket)) = tokio::time::timeout(HANDSHAKE_TIME, acceptor.accept(socket)).await else { return };
                    let peer = socket.get_ref().1.peer_certificates().and_then(|certs| certs.first())
                        .map(|cert| format!("{:x}", Sha256::digest(cert.as_ref())));
                    let service = service_fn(move |request| {
                        let app = Arc::clone(&app);
                        let peer = peer.clone();
                        async move { Ok::<_, Infallible>(app.respond(request, peer.as_deref()).await) }
                    });
                    let _ = server::conn::http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(HANDSHAKE_TIME)
                        .keep_alive(false)
                        .serve_connection(TokioIo::new(socket), service)
                        .await;
                });
            }
        }
    }
    connections.shutdown().await;
    Ok(())
}

async fn bind(host: &str, port: u16) -> io::Result<TcpListener> {
    match TcpListener::bind((host, port)).await {
        Err(error) if port != 0 && error.kind() == io::ErrorKind::AddrInUse => {
            TcpListener::bind((host, 0)).await
        }
        result => result,
    }
}

async fn forward(
    request: Request<Incoming>,
    bridge: &Path,
    peer: &str,
) -> Result<Response<Full<Bytes>>, Box<dyn std::error::Error + Send + Sync>> {
    let (parts, body) = request.into_parts();
    let mut request = Request::builder()
        .method(parts.method)
        .uri(
            parts
                .uri
                .path_and_query()
                .ok_or("Missing Nearby request path")?
                .as_str(),
        )
        .header(header::HOST, "localhost")
        .header(header::CONNECTION, "close")
        .header("x-airdrop-nearby-peer", peer);
    for key in ["content-type", "x-chunk-sha256"] {
        if let Some(value) = parts.headers.get(key) {
            request = request.header(key, value);
        }
    }
    let socket = UnixStream::connect(bridge).await?;
    let (mut sender, connection) = client::conn::http1::handshake(TokioIo::new(socket)).await?;
    let _connection = AbortOnDropHandle::new(tokio::spawn(connection));
    let response = sender.send_request(request.body(body)?).await?;
    let (parts, body) = response.into_parts();
    let bytes = Limited::new(body, 2 * 1024 * 1024)
        .collect()
        .await?
        .to_bytes();
    let mut response = Response::new(Full::new(bytes));
    *response.status_mut() = parts.status;
    *response.headers_mut() = reply_headers();
    Ok(response)
}

fn reply_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    headers
}

fn error_response(status: StatusCode, message: &str) -> Response<Full<Bytes>> {
    json_response(status, json!({ "error": message }))
}

fn json_response(status: StatusCode, value: Value) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(value.to_string())));
    *response.status_mut() = status;
    *response.headers_mut() = reply_headers();
    response
}
