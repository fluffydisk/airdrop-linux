use std::io::{self, BufRead, Read as _, Write as _};

use airdrop_workspace::relay_client::{self, EnrollmentOptions, Options, RelayClient};
use tokio::signal::unix::{SignalKind, signal};

const MAX_SETTINGS: u64 = 16 * 1024;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let mode = match (args.next(), args.len()) {
        (None, 0) => Mode::Environment,
        (Some(flag), 0) if flag == "--stdio" => Mode::Stdio,
        (Some(flag), 0) if flag == "--enroll" => Mode::Enroll,
        (Some(flag), 0) if flag == "--help" => {
            println!("Usage: airdrop-relay-client [--stdio | --enroll]");
            return Ok(());
        }
        _ => return Err("Usage: airdrop-relay-client [--stdio | --enroll]".into()),
    };
    if matches!(mode, Mode::Enroll) {
        let options = read_settings::<EnrollmentOptions>()?;
        let result = tokio::select! {
            biased;
            _ = shutdown(true)? => return Ok(()),
            result = relay_client::enroll(options) => result,
        };
        let reply = match result {
            Ok(token) => serde_json::json!({ "accessKey": token }),
            Err(error) => serde_json::json!({ "error": error.to_string() }),
        };
        return write_message(&reply).map_err(Into::into);
    }
    let stdio = matches!(mode, Mode::Stdio);
    let options = if stdio {
        read_settings()?
    } else {
        env_settings()?
    };
    let client = RelayClient::new(options)?;
    client
        .run(
            |state| {
                let _ = write_message(&state);
            },
            shutdown(stdio)?,
        )
        .await;
    Ok(())
}

enum Mode {
    Environment,
    Stdio,
    Enroll,
}

fn shutdown(stdio: bool) -> io::Result<impl std::future::Future<Output = ()>> {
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
    Ok(async move {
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
    })
}

fn write_message(message: &impl serde::Serialize) -> io::Result<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, message)?;
    writeln!(output)?;
    output.flush()
}

fn read_settings<T: serde::de::DeserializeOwned>() -> io::Result<T> {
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
