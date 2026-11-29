use std::io::{self, BufRead, Read as _};

use airdrop_workspace::share_gateway::{self, Command, Options};

#[tokio::main]
async fn main() -> io::Result<()> {
    let options: Options = read_message(&mut io::stdin().lock())?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "Missing gateway configuration")
    })?;
    let (sender, commands) = tokio::sync::mpsc::channel(8);
    std::thread::Builder::new()
        .name("share-control".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            while let Ok(Some(command)) = read_message::<Command>(&mut input) {
                if sender.blocking_send(command).is_err() {
                    break;
                }
            }
        })?;
    share_gateway::serve(options, commands).await
}

fn read_message<T: serde::de::DeserializeOwned>(input: &mut impl BufRead) -> io::Result<Option<T>> {
    // Up to 100 selected file paths, including JSON escaping.
    const LIMIT: u64 = 4 * 1024 * 1024;
    let mut bytes = Vec::new();
    input.take(LIMIT + 1).read_until(b'\n', &mut bytes)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid gateway control message",
        )
    };
    if bytes.len() as u64 > LIMIT || !bytes.ends_with(b"\n") {
        return Err(invalid());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| invalid())
}
