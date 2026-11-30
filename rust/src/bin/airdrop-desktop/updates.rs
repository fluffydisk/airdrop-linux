use std::io;
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::watch;

pub const FLATPAK_ID: &str = "io.github.fluffydisk.airdrop-linux";
const UPDATE_HELPER: &str = "/app/bin/airdrop-update-portal";

#[derive(Clone, Copy, Serialize)]
#[serde(tag = "status", content = "percent", rename_all = "kebab-case")]
pub enum Update {
    Ready,
    Checking,
    Installing(u8),
    Current,
    Installed,
    Failed,
}

impl Update {
    pub fn running(self) -> bool {
        matches!(self, Self::Checking | Self::Installing(_))
    }
}

pub fn is_flatpak() -> bool {
    std::env::var("FLATPAK_ID").as_deref() == Ok(FLATPAK_ID)
}

pub async fn install(sender: watch::Sender<Update>) {
    let terminal = tokio::time::timeout(Duration::from_secs(20 * 60), update(&sender)).await;
    sender.send_replace(match terminal {
        Ok(Ok(outcome)) => outcome,
        _ => Update::Failed,
    });
}

async fn update(sender: &watch::Sender<Update>) -> io::Result<Update> {
    let mut child = tokio::process::Command::new(UPDATE_HELPER)
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let Some(stdout) = child.stdout.take() else {
        return Err(io::Error::other("The Flatpak update helper has no output"));
    };
    let mut lines = BufReader::new(stdout).lines();
    let mut outcome = Update::Failed;
    while let Some(line) = lines.next_line().await? {
        match line.as_str() {
            "empty" => outcome = Update::Current,
            "done" => outcome = Update::Installed,
            line => {
                if let Some(percent) = line
                    .strip_prefix("progress ")
                    .and_then(|value| value.parse::<u8>().ok())
                {
                    sender.send_replace(Update::Installing(percent.min(100)));
                }
            }
        }
    }
    Ok(if child.wait().await?.success() {
        outcome
    } else {
        Update::Failed
    })
}
