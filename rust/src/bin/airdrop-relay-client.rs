use std::io::{self, BufRead, Read as _, Write as _};

use airdrop_workspace::relay_client::{Options, RelayClient};
use tokio::signal::unix::{SignalKind, signal};

const MAX_SETTINGS: u64 = 16 * 1024;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let stdio = match (args.next(), args.len()) {
        (None, 0) => false,
        (Some(flag), 0) if flag == "--stdio" => true,
        (Some(flag), 0) if flag == "--help" => {
            println!("Usage: airdrop-relay-client [--stdio]");
            return Ok(());
        }
        _ => return Err("Usage: airdrop-relay-client [--stdio]".into()),
    };
    let options = if stdio {
        read_settings()?
    } else {
        env_settings()?
    };
    let client = RelayClient::new(options)?;
    let parent = if stdio {
        let (closed, stopped) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("parent-lifetime".into())
            .spawn(move || {
                let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
                let _ = closed.send(());
            })?;
        Some(stopped)
    } else {
        None
    };
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let shutdown = async move {
        tokio::select! {
            _ = terminate.recv() => {},
            _ = interrupt.recv() => {},
            _ = async {
                match parent {
                    Some(closed) => { let _ = closed.await; }
                    None => std::future::pending().await,
                }
            } => {},
        }
    };
    client
        .run(
            |state| {
                let mut output = io::stdout().lock();
                if serde_json::to_writer(&mut output, &state).is_ok() {
                    let _ = writeln!(output);
                    let _ = output.flush();
                }
            },
            shutdown,
        )
        .await;
    Ok(())
}

fn read_settings() -> io::Result<Options> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_SETTINGS + 1)
        .read_until(b'\n', &mut bytes)?;
    if bytes.len() as u64 > MAX_SETTINGS || !bytes.ends_with(b"\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid relay client settings",
        ));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid relay client settings"))
}

fn env_settings() -> Result<Options, Box<dyn std::error::Error>> {
    let setting = |name| std::env::var(name).map_err(|_| format!("{name} is required"));
    Ok(Options {
        url: setting("AIRDROP_RELAY_URL")?,
        access_key: setting("AIRDROP_RELAY_ACCESS_KEY")?,
        device_key: setting("AIRDROP_RELAY_DEVICE_KEY")?,
        target: setting("AIRDROP_RELAY_TARGET")?,
        ca_file: std::env::var_os("AIRDROP_RELAY_CA_FILE")
            .filter(|value| !value.is_empty())
            .map(Into::into),
        connect_ip: std::env::var("AIRDROP_RELAY_CONNECT_IP")
            .ok()
            .filter(|value| !value.is_empty())
            .map(|value| value.parse())
            .transpose()?,
    })
}
