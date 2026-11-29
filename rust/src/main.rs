use std::env;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use airdrop_workspace::{
    StoredFile, Workspace, archive, maintenance, shared_path, sort_entries, trash,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendRequest {
    #[serde(flatten)]
    paths: WorkspacePaths,
    destination: String,
    sources: Vec<PathBuf>,
    zip: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspacePaths {
    root: PathBuf,
    maintenance_root: PathBuf,
}

impl WorkspacePaths {
    fn check(&self) -> io::Result<()> {
        if self.root.is_absolute() && self.maintenance_root.is_absolute() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected absolute workspace paths",
            ))
        }
    }

    fn lease(&self) -> io::Result<maintenance::Lease> {
        match maintenance::acquire(&self.maintenance_root) {
            Ok(lease) => Ok(lease),
            Err(maintenance::AcquireError::Updating) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Airdrop is updating. Try again shortly.",
            )),
            Err(maintenance::AcquireError::Io(error)) => Err(error),
        }
    }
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
    request.paths.check()?;
    if request.sources.iter().any(|source| !source.is_absolute()) {
        return Err("Expected absolute source file paths".into());
    }
    let _lease = request.paths.lease()?;
    let root = Workspace::open(&request.paths.root)?;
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

#[derive(Deserialize)]
struct WorkspaceRequest {
    #[serde(flatten)]
    paths: WorkspacePaths,
    #[serde(flatten)]
    action: WorkspaceAction,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum WorkspaceAction {
    List {
        directory: String,
    },
    Mkdir {
        directory: String,
        name: String,
    },
    Move {
        directory: String,
        paths: Vec<String>,
    },
    Copy {
        directory: String,
        paths: Vec<String>,
        name: String,
    },
    TrashList,
    Trash {
        paths: Vec<String>,
    },
    Restore {
        id: String,
    },
    DeleteTrash {
        ids: Vec<String>,
    },
    ClipboardLoad,
    ClipboardShare {
        text: String,
    },
}

fn workspace_action(request: WorkspaceRequest) -> Result<Value, Box<dyn std::error::Error>> {
    use WorkspaceAction::*;
    request.paths.check()?;
    let _lease = match request.action {
        List { .. } | TrashList | ClipboardLoad => None,
        _ => Some(request.paths.lease()?),
    };
    if let ClipboardLoad = request.action {
        return Ok(read_clipboard(&request.paths.root)?);
    }
    if let ClipboardShare { .. } = request.action {
        std::fs::create_dir_all(&request.paths.root)?;
    }
    let root = Workspace::open(&request.paths.root)?;
    Ok(match request.action {
        List { directory } => {
            let mut entries = if directory.is_empty() {
                root.list("")?
            } else {
                root.subdirectory(&directory)?.list(&directory)?
            };
            sort_entries(&mut entries);
            json!(entries)
        }
        Mkdir { directory, name } => {
            let name = if directory.is_empty() {
                root.create_directory(&name)?
            } else {
                root.subdirectory(&directory)?.create_directory(&name)?
            };
            json!({ "path": shared_path(&directory, &name), "name": name })
        }
        Move { directory, paths } => json!(root.move_files(&directory, &paths)?),
        Copy {
            directory,
            paths,
            name,
        } => json!(root.copy_files(&directory, &paths, &name)?),
        TrashList => json!(trash::list(&root)?),
        Trash { paths } => json!(trash::move_to_trash(&root, &paths)?),
        Restore { id } => json!(trash::restore(&root, &id)?),
        DeleteTrash { ids } => {
            trash::delete(&root, &ids)?;
            json!({ "ok": true })
        }
        ClipboardShare { text } => {
            root.replace_clipboard(text.as_bytes())?;
            Value::Null
        }
        ClipboardLoad => unreachable!("clipboard reads handle a missing workspace"),
    })
}

fn read_clipboard(root: &Path) -> io::Result<Value> {
    match Workspace::open(root).and_then(|workspace| workspace.read_clipboard()) {
        Ok(bytes) => Ok(json!(String::from_utf8_lossy(&bytes))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(error),
    }
}

const REQUEST_LIMIT: u64 = 32 * 1024 * 1024;

fn read_request<T: DeserializeOwned>() -> Result<T, Box<dyn std::error::Error>> {
    // The desktop accepts up to 1000 paths and sends them over stdin, avoiding
    // the process argument limit and preserving characters such as newlines.
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(REQUEST_LIMIT + 1)
        .read_to_end(&mut input)?;
    if input.len() as u64 > REQUEST_LIMIT {
        return Err("Workspace request is too large".into());
    }
    Ok(serde_json::from_slice(&input)?)
}

fn download_stdio() -> Result<(), Box<dyn std::error::Error>> {
    #[derive(Deserialize)]
    struct DownloadRequest {
        root: PathBuf,
        paths: Vec<String>,
    }
    let mut input = io::stdin().lock();
    let mut request = Vec::new();
    (&mut input)
        .take(REQUEST_LIMIT + 1)
        .read_until(b'\n', &mut request)?;
    if request.len() as u64 > REQUEST_LIMIT || !request.ends_with(b"\n") {
        return Err("Invalid desktop download request".into());
    }
    let DownloadRequest { root, paths } = serde_json::from_slice(&request)?;
    if !root.is_absolute() {
        return Err("Expected an absolute workspace path".into());
    }
    let workspace = Workspace::open(&root)?;
    let mut entries = archive::collect(&workspace, &paths)?;
    let single = matches!(entries.as_slice(), [entry] if entry.file.is_some());
    let name = if single {
        entries[0]
            .name
            .rsplit('/')
            .next()
            .expect("file name")
            .to_owned()
    } else {
        archive::download_name()
    };

    // Keep the validated sources open while the desktop asks where to save.
    // Metadata and diagnostics use stderr so stdout contains only the file bytes.
    {
        let mut metadata = io::stderr().lock();
        serde_json::to_writer(&mut metadata, &json!({"name": name}))?;
        writeln!(metadata)?;
        metadata.flush()?;
    }
    let mut confirmation = Vec::new();
    input.take(6).read_to_end(&mut confirmation)?;
    if confirmation.is_empty() {
        return Ok(());
    }
    if confirmation != b"save\n" {
        return Err("Invalid desktop download confirmation".into());
    }

    let mut output = io::stdout().lock();
    if single {
        let mut file = entries
            .pop()
            .and_then(|entry| entry.file)
            .expect("one regular file");
        io::copy(&mut file, &mut output)?;
    } else {
        archive::write(entries, &mut output)?;
    }
    output.flush()?;
    Ok(())
}

fn write_response(result: impl Serialize) -> Result<(), Box<dyn std::error::Error>> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &result)?;
    writeln!(stdout)?;
    stdout.flush()?;
    Ok(())
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    if command.as_deref() == Some(std::ffi::OsStr::new("peer-discovery-stdio")) && args.len() == 0 {
        return airdrop_workspace::peer_discovery::run();
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("peer-addresses-stdio")) && args.len() == 0 {
        let addresses = airdrop_workspace::peer_addresses::candidates(read_request()?);
        return write_response(json!({ "data": addresses }));
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("peer-listen-stdio")) && args.len() == 0 {
        return airdrop_workspace::peer_server::run();
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("peer-request-stdio")) && args.len() == 0 {
        return write_response(airdrop_workspace::peer_client::execute(io::stdin().lock())?);
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("peer-profile-stdio")) && args.len() == 0 {
        let profile = airdrop_workspace::peer_profile::execute(read_request()?)?;
        return write_response(json!({ "data": profile }));
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("peer-send-manifest-stdio"))
        && args.len() == 0
    {
        let sources: Vec<PathBuf> = read_request()?;
        let files = airdrop_workspace::transfer::prepare_peer_sources(&sources)?;
        return write_response(json!({"data": files}));
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("peer-receive-stdio")) && args.len() == 0 {
        return write_response(airdrop_workspace::peer_receive::execute(read_request()?));
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("peer-send-chunks-stdio")) && args.len() == 0
    {
        return Ok(airdrop_workspace::transfer::read_peer_chunks(
            io::stdin().lock(),
            io::stdout().lock(),
        )?);
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("peer-receive-chunk-stdio"))
        && args.len() == 0
    {
        return write_response(airdrop_workspace::peer_receive::receive_chunk(
            io::stdin().lock(),
        )?);
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("update-transaction-stdio"))
        && args.len() == 1
    {
        let root = PathBuf::from(args.next().expect("workspace root"));
        let result = airdrop_workspace::update_transaction::execute(&root, read_request()?)?;
        return write_response(result);
    }
    let verify_update =
        command.as_deref() == Some(std::ffi::OsStr::new("verify-update-stdio")) && args.len() == 3;
    let prepare_update =
        command.as_deref() == Some(std::ffi::OsStr::new("prepare-update-stdio")) && args.len() == 4;
    if verify_update || prepare_update {
        let stage = PathBuf::from(args.next().expect("update stage"));
        let size = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .ok_or("Invalid update package size")?
            .parse()?;
        let hash = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .ok_or("Invalid update package checksum")?;
        let mut output = io::stdout().lock();
        let progress = |written| {
            writeln!(output, "{written}")?;
            output.flush()
        };
        let input = io::stdin().lock();
        if prepare_update {
            let version = args
                .next()
                .and_then(|arg| arg.into_string().ok())
                .ok_or("Invalid release version")?;
            airdrop_workspace::update_package::prepare(
                &stage, size, &hash, &version, input, progress,
            )?;
        } else {
            airdrop_workspace::update_package::stage_verified(
                &stage, size, &hash, input, progress,
            )?;
        }
        return Ok(());
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("initialize")) && args.len() == 1 {
        let root = PathBuf::from(args.next().expect("workspace root"));
        let home = env::home_dir().ok_or("Could not determine the home directory")?;
        return Ok(airdrop_workspace::initialization::initialize(&root, &home)?);
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("prepare-managed"))
        && matches!(args.len(), 2 | 3)
    {
        use airdrop_workspace::registration;
        let root = PathBuf::from(args.next().expect("workspace root"));
        let source = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .ok_or("Unknown managed installation source")?;
        let source = registration::Source::managed(&source)?;
        let config = args.next().map(PathBuf::from);
        let home = env::home_dir().ok_or("Could not determine the home directory")?;
        return Ok(registration::prepare(
            &root,
            &home,
            source,
            config.as_deref(),
        )?);
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("send-stdio")) && args.len() == 0 {
        return write_response(send(read_request()?)?);
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("workspace-stdio")) && args.len() == 0 {
        return write_response(workspace_action(read_request()?)?);
    }
    if command.as_deref() == Some(std::ffi::OsStr::new("download-stdio")) && args.len() == 0 {
        return download_stdio();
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
