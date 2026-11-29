use std::path::{Path, PathBuf};
use std::process::ExitCode;

use airdrop_workspace::{Workspace, config::Settings, maintenance};

#[path = "airdrop/clipboard_cli.rs"]
mod clipboard_cli;

use clipboard_cli::Direction;

fn run() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1).peekable();
    let clipboard = match args.peek().and_then(|value| value.to_str()) {
        Some("copy-clipboard") => Some(Direction::Copy),
        Some("paste-clipboard") => Some(Direction::Paste),
        _ => None,
    };
    if clipboard.is_some() {
        let command = args.next().expect("clipboard command");
        if let Some(argument) = args.next() {
            let help = argument == "--help" && args.peek().is_none();
            if help {
                println!("Usage: airdrop {}", command.to_string_lossy());
                return Ok(ExitCode::SUCCESS);
            }
            eprintln!("Usage: airdrop {}", command.to_string_lossy());
            return Ok(ExitCode::from(2));
        }
    }
    let zip = args.next_if(|value| value == "--zip").is_some();
    args.next_if(|value| value == "--");
    if clipboard.is_none() && args.peek().is_none_or(|value| value == "--help") {
        println!("Usage: airdrop [--zip] [--] <file...> | copy-clipboard | paste-clipboard");
        return Ok(if args.peek().is_some() {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(2)
        });
    }

    let settings = Settings::load()?;
    let root = settings.root()?;
    let directory = settings
        .path("WATCH_DIR")
        .unwrap_or_else(|| root.join("files"));
    if clipboard == Some(Direction::Copy) {
        clipboard_cli::copy(&directory)?;
        return Ok(ExitCode::SUCCESS);
    }
    let maintenance_root = settings.maintenance_root(root, &directory);
    let _lease = match maintenance::acquire(&maintenance_root) {
        Ok(lease) => lease,
        Err(maintenance::AcquireError::Updating) => {
            return Err("Airdrop is updating. Try again shortly.".into());
        }
        Err(maintenance::AcquireError::Io(error)) => return Err(error.into()),
    };
    std::fs::create_dir_all(&directory)?;
    let workspace = Workspace::open(&directory)?;
    if clipboard == Some(Direction::Paste) {
        clipboard_cli::paste(&workspace)?;
        return Ok(ExitCode::SUCCESS);
    }
    if zip {
        let paths = args.map(PathBuf::from).collect::<Vec<_>>();
        let stored = workspace.send_zip(&paths)?;
        println!("Shared: {}", stored.name);
        return Ok(ExitCode::SUCCESS);
    }
    let mut status = ExitCode::SUCCESS;
    for arg in args {
        let source = Path::new(&arg);
        match workspace.send_file(source) {
            Ok(stored) => println!("Shared: {}", stored.name),
            Err(error) => {
                let name = source.file_name().unwrap_or(&arg).to_string_lossy();
                eprintln!("{name}: {error}");
                status = ExitCode::FAILURE;
            }
        }
    }
    Ok(status)
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => status,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
