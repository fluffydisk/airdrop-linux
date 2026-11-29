use std::convert::Infallible;
use std::io::{self, BufRead, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderMap};
use hyper::{Request, Response, StatusCode, client, server, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, UnixStream};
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
use tokio_util::task::AbortOnDropHandle;

const HANDSHAKE_TIME: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
struct Config {
    host: String,
    port: u16,
    cert: String,
    key: String,
    bridge: PathBuf,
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
    let mut shutdown = tokio::task::spawn_blocking(|| io::stdin().read(&mut [0; 1]));
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept(), if connections.len() < 64 => {
                let (socket, _) = accepted?;
                let acceptor = acceptor.clone();
                let bridge = config.bridge.clone();
                connections.spawn(async move {
                    let Ok(Ok(socket)) = tokio::time::timeout(HANDSHAKE_TIME, acceptor.accept(socket)).await else { return };
                    let peer = socket.get_ref().1.peer_certificates().and_then(|certs| certs.first())
                        .map(|cert| format!("{:x}", Sha256::digest(cert.as_ref())));
                    let service = service_fn(|request| async {
                        let response = match &peer {
                            Some(peer) if !request.headers().contains_key(header::ORIGIN) =>
                                forward(request, &bridge, peer).await.unwrap_or_else(|_| error_response(StatusCode::BAD_GATEWAY, "Nearby service unavailable")),
                            _ => error_response(StatusCode::FORBIDDEN, "Native device authentication required"),
                        };
                        Ok::<_, Infallible>(response)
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
    let mut response = Response::new(Full::new(Bytes::from(
        json!({ "error": message }).to_string(),
    )));
    *response.status_mut() = status;
    *response.headers_mut() = reply_headers();
    response
}
