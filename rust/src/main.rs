use std::env;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use airdrop_workspace::{StoredFile, Workspace, maintenance};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendRequest {
    root: PathBuf,
    maintenance_root: PathBuf,
    destination: String,
    sources: Vec<PathBuf>,
    zip: bool,
}

#[derive(Serialize)]
#[serde(untagged)]
enum SendOutcome {
    Sent {
        ok: bool,
        #[serde(flatten)]
        file: StoredFile,
        #[serde(skip_serializing_if = "Option::is_none")]
        unchanged: Option<bool>,
    },
    Failed {
        ok: bool,
        name: String,
        error: String,
    },
}

fn send(request: SendRequest) -> Result<Vec<SendOutcome>, Box<dyn std::error::Error>> {
    if request.sources.is_empty() || request.sources.len() > 1000 {
        return Err("Select 1–1000 files".into());
    }
    if !request.root.is_absolute()
        || !request.maintenance_root.is_absolute()
        || request.sources.iter().any(|source| !source.is_absolute())
    {
        return Err("Expected absolute file and workspace paths".into());
    }
    let _lease = match maintenance::acquire(&request.maintenance_root) {
        Ok(lease) => lease,
        Err(maintenance::AcquireError::Updating) => {
            return Err("Airdrop is updating. Try again shortly.".into());
        }
        Err(maintenance::AcquireError::Io(error)) => return Err(error.into()),
    };
    let root = Workspace::open(&request.root)?;
    let workspace = if request.destination.is_empty() {
        root
    } else {
        root.subdirectory(&request.destination)?
    };
    if request.zip {
        return Ok(vec![SendOutcome::Sent {
            ok: true,
            file: workspace.send_zip(&request.sources)?,
            unchanged: None,
        }]);
    }
    Ok(request
        .sources
        .iter()
        .map(|source| match workspace.send_file_with_status(source) {
            Ok((file, unchanged)) => SendOutcome::Sent {
                ok: true,
                file,
                unchanged: unchanged.then_some(true),
            },
            Err(error) => SendOutcome::Failed {
                ok: false,
                name: source
                    .file_name()
                    .unwrap_or(source.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
                error: error.to_string(),
            },
        })
        .collect())
}

fn send_stdio() -> Result<(), Box<dyn std::error::Error>> {
    // The desktop accepts up to 1000 paths and sends them over stdin, avoiding
    // the process argument limit and preserving characters such as newlines.
    const LIMIT: u64 = 32 * 1024 * 1024;
    let mut input = Vec::new();
    io::stdin().lock().take(LIMIT + 1).read_to_end(&mut input)?;
    if input.len() as u64 > LIMIT {
        return Err("File selection is too large".into());
    }
    let result = send(serde_json::from_slice(&input)?)?;
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &result)?;
    writeln!(stdout)?;
    stdout.flush()?;
    Ok(())
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    if command.as_deref() == Some(std::ffi::OsStr::new("send-stdio")) && args.len() == 0 {
        return send_stdio();
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("--help")) && args.len() == 0 {
        println!("Usage: airdrop-workspace <put|get> DIRECTORY NAME");
        return Ok(());
    }
    let command = command.and_then(|arg| arg.into_string().ok());
    let directory = args.next().map(PathBuf::from);
    let name = args.next().and_then(|arg| arg.into_string().ok());
    let (Some(command @ ("put" | "get")), Some(directory), Some(name), 0) =
        (command.as_deref(), directory, name, args.len())
    else {
        return Err("Usage: airdrop-workspace <put|get> DIRECTORY NAME".into());
    };
    let workspace = Workspace::open(&directory)?;
    let mut stdout = io::stdout().lock();
    match command {
        "put" => {
            let stored = workspace.publish(&name, io::stdin().lock())?;
            serde_json::to_writer(&mut stdout, &stored)?;
            writeln!(stdout)?;
        }
        _ => {
            io::copy(&mut workspace.open_file(&name)?, &mut stdout)?;
        }
    }
    stdout.flush()?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
