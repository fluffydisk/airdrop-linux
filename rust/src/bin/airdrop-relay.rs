use std::fs::File;
use std::io::{self, BufReader};
use std::sync::Arc;

use airdrop_workspace::relay::{self, Config};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio_rustls::{TlsAcceptor, rustls};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let setting = |name| std::env::var(name).map_err(|_| format!("{name} is required"));
    let mut config = Config::new(
        setting("AIRDROP_RELAY_DOMAIN")?,
        setting("AIRDROP_RELAY_ACCESS_KEY")?,
        std::env::var("AIRDROP_RELAY_ENROLLMENT").as_deref() == Ok("1"),
    )?;
    if let Ok(limit) = std::env::var("AIRDROP_RELAY_ENROLLMENT_LIMIT") {
        config.set_enrollment_limit(limit.parse()?);
    }

    let cert = File::open(setting("AIRDROP_RELAY_CERT")?)?;
    let key = File::open(setting("AIRDROP_RELAY_KEY")?)?;
    let certs = rustls_pemfile::certs(&mut BufReader::new(cert)).collect::<io::Result<Vec<_>>>()?;
    let key =
        rustls_pemfile::private_key(&mut BufReader::new(key))?.ok_or("Missing TLS private key")?;
    let tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    let address = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".into());
    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "443".into())
        .parse()?;
    let listener = TcpListener::bind((address.as_str(), port)).await?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    println!("Airdrop relay listening on {}", listener.local_addr()?);
    relay::serve(
        listener,
        TlsAcceptor::from(Arc::new(tls)),
        config,
        async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
        },
    )
    .await?;
    Ok(())
}
