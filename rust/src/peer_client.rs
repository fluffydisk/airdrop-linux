use std::collections::BTreeMap;
use std::io::{self, BufRead, Read};
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST};
use hyper_util::rt::TokioIo;
use native_tls::{Identity, Protocol};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;

use crate::transfer::PEER_CHUNK_BYTES;

#[derive(Deserialize)]
struct Request {
    address: String,
    port: u16,
    peer: String,
    path: String,
    post: bool,
    binary: bool,
    timeout: u64,
    headers: BTreeMap<String, String>,
    identity: ClientIdentity,
}

#[derive(Deserialize)]
struct ClientIdentity {
    key: String,
    cert: String,
}

#[tokio::main(flavor = "current_thread")]
pub async fn execute(mut input: impl BufRead) -> io::Result<Value> {
    let mut metadata = Vec::new();
    input
        .by_ref()
        .take(64 * 1024)
        .read_until(b'\n', &mut metadata)?;
    if metadata.last() != Some(&b'\n') {
        return Err(io::Error::other("Invalid Nearby request metadata"));
    }
    let request: Request = serde_json::from_slice(&metadata)?;
    let mut payload = Vec::new();
    input.take(PEER_CHUNK_BYTES + 1).read_to_end(&mut payload)?;
    if payload.len() as u64 > PEER_CHUNK_BYTES {
        return Ok(json!({"error": {"status": 413, "message": "Request too large"}}));
    }

    match tokio::time::timeout(
        Duration::from_millis(request.timeout),
        exchange(request, payload),
    )
    .await
    {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => Err(io::Error::other(error.to_string())),
        Err(_) => Err(io::Error::other(
            "Device did not respond in time. Check it is open, then retry.",
        )),
    }
}

async fn exchange(
    request: Request,
    payload: Vec<u8>,
) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    let socket = TcpStream::connect((request.address.as_str(), request.port)).await?;
    let key = openssl::pkey::PKey::private_key_from_pem(request.identity.key.as_bytes())?;
    let identity = Identity::from_pkcs8(
        request.identity.cert.as_bytes(),
        &key.private_key_to_pem_pkcs8()?,
    )?;
    let connector = native_tls::TlsConnector::builder()
        .identity(identity)
        .min_protocol_version(Some(Protocol::Tlsv12))
        .use_sni(false)
        .disable_built_in_roots(true)
        .danger_accept_invalid_certs(true)
        .danger_accept_invalid_hostnames(true)
        .build()?;
    let tls = tokio_native_tls::TlsConnector::from(connector)
        .connect(&request.address, socket)
        .await?;
    let fingerprint = tls
        .get_ref()
        .peer_certificate()?
        .map(|cert| {
            cert.to_der()
                .map(|der| format!("{:x}", Sha256::digest(der)))
        })
        .transpose()?;
    // Nearby uses a paired certificate fingerprint. Verify it before sending HTTP.
    if fingerprint.as_deref() != Some(&request.peer) {
        return Err("Device identity changed. Forget and pair again.".into());
    }
    let address = request
        .address
        .split('%')
        .next()
        .unwrap_or(&request.address);
    let authority = if address.contains(':') {
        format!("[{address}]:{}", request.port)
    } else {
        format!("{address}:{}", request.port)
    };
    let mut http = hyper::Request::builder()
        .method(if request.post { "POST" } else { "GET" })
        .uri(request.path)
        .header(HOST, authority)
        .header(CONNECTION, "close");
    if request.post {
        http = http.header(CONTENT_LENGTH, payload.len()).header(
            CONTENT_TYPE,
            if request.binary {
                "application/octet-stream"
            } else {
                "application/json"
            },
        );
    }
    for (name, value) in request.headers {
        http = http.header(name, value);
    }
    let (mut sender, connection) = http1::handshake(TokioIo::new(tls)).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let response = sender
        .send_request(http.body(Full::new(Bytes::from(payload)))?)
        .await?;
    let status = response.status().as_u16();
    let bytes = Limited::new(response.into_body(), 2 * 1024 * 1024)
        .collect()
        .await?
        .to_bytes();
    let data: Value = serde_json::from_slice(&bytes)?;
    if status >= 400 {
        let message = data["error"]
            .as_str()
            .filter(|message| !message.is_empty())
            .unwrap_or("Device request failed");
        return Ok(json!({"error": {"status": status, "message": message}}));
    }
    Ok(json!({"data": data}))
}
