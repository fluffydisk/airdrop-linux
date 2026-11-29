use std::io::{self, Write as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use airdrop_workspace::{Workspace, clipboard::read_clipboard_bytes};

#[derive(Clone, Copy, PartialEq)]
pub enum Direction {
    Copy,
    Paste,
}

pub fn copy(directory: &Path) -> io::Result<()> {
    let bytes = Workspace::open(directory)
        .and_then(|workspace| workspace.read_clipboard())
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                return io::Error::new(
                    io::ErrorKind::NotFound,
                    "Error: the shared clipboard is empty or has not been created yet.",
                );
            }
            error
        })?;
    if std::str::from_utf8(&bytes).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Clipboard text must be UTF-8.",
        ));
    }
    let (mut child, program) = spawn_clipboard(Direction::Copy)?;
    let result = child
        .stdin
        .take()
        .expect("piped clipboard stdin")
        .write_all(&bytes);
    wait_for_success(&mut child, program)?;
    result?;
    println!("Shared clipboard copied to the local clipboard.");
    Ok(())
}

pub fn paste(workspace: &Workspace) -> io::Result<()> {
    let (mut child, program) = spawn_clipboard(Direction::Paste)?;
    let stdout = child.stdout.take().expect("piped clipboard stdout");
    let bytes = match read_clipboard_bytes(stdout) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    wait_for_success(&mut child, program)?;
    workspace.replace_clipboard(&bytes)?;
    println!("Local clipboard sent to Airdrop.");
    Ok(())
}

fn wait_for_success(child: &mut Child, program: &str) -> io::Result<()> {
    let status = child.wait()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "Error: {program} failed ({status})."
        )));
    }
    Ok(())
}

fn spawn_clipboard(direction: Direction) -> io::Result<(Child, &'static str)> {
    let session = std::env::var("XDG_SESSION_TYPE").ok();
    let has_display = |name| std::env::var_os(name).is_some_and(|setting| !setting.is_empty());
    let spawn = |program: &'static str, args: &[&str]| {
        let mut command = Command::new(program);
        command.args(args).stderr(Stdio::inherit());
        match direction {
            Direction::Copy => command.stdin(Stdio::piped()).stdout(Stdio::null()),
            Direction::Paste => command.stdin(Stdio::null()).stdout(Stdio::piped()),
        };
        command.spawn().map(|child| (child, program))
    };
    if session.as_deref() == Some("wayland") || has_display("WAYLAND_DISPLAY") {
        let (program, args): (&str, &[&str]) = match direction {
            Direction::Copy => ("wl-copy", &[]),
            Direction::Paste => ("wl-paste", &["--no-newline"]),
        };
        return spawn(program, args).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                return io::Error::new(error.kind(), format!("Error: {program} is not installed."));
            }
            error
        });
    }
    if session.as_deref() == Some("x11") || has_display("DISPLAY") {
        let (xclip, xsel) = match direction {
            Direction::Copy => ("-i", "--input"),
            Direction::Paste => ("-o", "--output"),
        };
        match spawn("xclip", &["-selection", "clipboard", xclip]) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            result => return result,
        }
        return spawn("xsel", &["--clipboard", xsel]).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                return io::Error::new(
                    error.kind(),
                    "Error: no X11 clipboard utility is installed.",
                );
            }
            error
        });
    }
    Err(io::Error::other(
        "Error: no Wayland or X11 session was detected.",
    ))
}
