use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use airdrop_workspace::Workspace;

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let command = args.next();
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
