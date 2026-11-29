use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::{self as sys, AtFlags, FlockOperation, Mode, OFlags, RenameFlags};
use rustix::process::{Pid, test_kill_process};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{Workspace, initialization};

const MARKER: &str = "update-lock.json";
const JOURNAL: &str = "transaction.json";

#[derive(Deserialize)]
pub struct Request {
    pid: i32,
    #[serde(flatten)]
    action: Action,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
enum Action {
    Begin { stage: PathBuf, version: String },
    Swap,
    Complete,
    ClaimRecovery,
    Restore,
    RollBack { error: Option<String> },
}

#[derive(Deserialize, Serialize)]
struct Marker {
    pid: i32,
}

#[derive(Deserialize, Serialize)]
struct Journal {
    id: String,
    root: PathBuf,
    stage: PathBuf,
    backup: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Phase {
    Prepared,
    Stopped,
    OldMoved,
    Activated,
    Complete,
    RolledBack,
}

impl Phase {
    fn finished(self) -> bool {
        matches!(self, Self::Complete | Self::RolledBack)
    }
}

pub fn execute(root: &Path, request: Request) -> io::Result<bool> {
    if !root.is_absolute() || fs::canonicalize(root)? != root {
        return Err(invalid("Updates require a real application root"));
    }
    if request.pid <= 0 {
        return Err(invalid("Invalid updater process ID"));
    }
    let workspace = Workspace::open(root)?;
    let state = initialization::directory(&workspace, "state")?;
    let updates = initialization::directory(&state, "updates")?;
    // Serialize the access to the journal and ownership transfers between hosts
    // of the worker. The marker keeps its owner while the worker is not running.
    let _guard = lock(&updates)?;
    let marker = read::<Marker>(&state, MARKER)?;
    let previous = read::<Journal>(&updates, JOURNAL)?;
    if let Some(journal) = &previous {
        journal.check(root)?;
    }

    let pid = request.pid;
    let mut journal = match request.action {
        Action::Begin { stage, version } => {
            if previous.is_some_and(|journal| !journal.phase.finished()) {
                return Err(invalid(
                    "Recover the previous update before installing another.",
                ));
            }
            if marker.is_some() {
                return Err(invalid(
                    "An update is already running. Wait for it to finish.",
                ));
            }
            let id = Uuid::new_v4().to_string();
            let journal = Journal {
                root: root.to_owned(),
                stage,
                backup: root.join("backups").join(format!("app-{id}")),
                id,
                version: Some(version),
                phase: Phase::Prepared,
                error: None,
            };
            journal.check(root)?;
            workspace.subdirectory("app")?;
            open_directory(&workspace, journal.stage_name())?
                .ok_or_else(|| invalid("Prepared update directory is missing"))?
                .subdirectory("app")?;
            write(&state, MARKER, &Marker { pid }, true)?;
            if let Err(error) = write(&updates, JOURNAL, &journal, false) {
                let _ = clear(&state, MARKER);
                return Err(error);
            }
            return Ok(true);
        }
        Action::ClaimRecovery => {
            if let Some(marker) = &marker
                && marker.pid != pid
            {
                let owner = (marker.pid > 0)
                    .then(|| Pid::from_raw(marker.pid))
                    .flatten()
                    .ok_or_else(|| invalid("Invalid updater process ID"))?;
                match test_kill_process(owner) {
                    Err(rustix::io::Errno::SRCH) => {}
                    Ok(()) | Err(rustix::io::Errno::PERM) => {
                        return Err(invalid(
                            "An update is already running. Wait for it to finish.",
                        ));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            if previous.is_none_or(|journal| journal.phase.finished()) {
                clear(&state, MARKER)?;
                return Ok(false);
            }
            write(&state, MARKER, &Marker { pid }, false)?;
            return Ok(true);
        }
        _ => {
            if !marker.is_some_and(|marker| marker.pid == pid) {
                return Err(invalid("Update transaction owner changed"));
            }
            previous
                .filter(|journal| !journal.phase.finished())
                .ok_or_else(|| invalid("No active update transaction"))?
        }
    };

    match request.action {
        Action::Swap => swap(&workspace, &updates, &mut journal)?,
        Action::Restore => restore(&workspace, &journal)?,
        Action::Complete => {
            if journal.phase != Phase::Activated {
                return Err(invalid("Application update has not been activated"));
            }
            workspace.subdirectory("app")?;
            journal.save(&updates, Phase::Complete)?;
            clear(&state, MARKER)?;
        }
        Action::RollBack { error } => {
            workspace.subdirectory("app")?;
            if error.is_some() {
                journal.error = error;
            }
            journal.save(&updates, Phase::RolledBack)?;
            clear(&state, MARKER)?;
        }
        _ => unreachable!("handled when opening the transaction"),
    }
    Ok(true)
}

impl Journal {
    fn check(&self, root: &Path) -> io::Result<()> {
        let valid_id = self.id.len() == 36
            && self
                .id
                .bytes()
                .all(|byte| matches!(byte, b'-' | b'0'..=b'9' | b'a'..=b'f'));
        let valid_stage = self
            .stage
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(".app-update-"))
            .is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            });
        if self.root != root
            || self.stage.parent() != Some(root)
            || !valid_stage
            || !valid_id
            || self.backup != root.join("backups").join(self.backup_name())
        {
            return Err(invalid("Invalid update recovery journal"));
        }
        Ok(())
    }

    fn stage_name(&self) -> &str {
        self.stage
            .file_name()
            .and_then(|name| name.to_str())
            .expect("validated stage name")
    }

    fn backup_name(&self) -> String {
        format!("app-{}", self.id)
    }

    fn save(&mut self, updates: &Workspace, phase: Phase) -> io::Result<()> {
        self.phase = phase;
        write(updates, JOURNAL, self, false)
    }
}

fn swap(root: &Workspace, updates: &Workspace, journal: &mut Journal) -> io::Result<()> {
    if journal.phase != Phase::Prepared {
        return Err(invalid("Application update has already started"));
    }
    let stage = Workspace::open(&root.descriptor_path().join(journal.stage_name()))?;
    stage.subdirectory("app")?;
    root.subdirectory("app")?;
    let backups = initialization::directory(root, "backups")?;
    journal.save(updates, Phase::Stopped)?;
    rename(root, "app", &backups, &journal.backup_name())?;
    journal.save(updates, Phase::OldMoved)?;
    rename(&stage, "app", root, "app")?;
    journal.save(updates, Phase::Activated)
}

fn restore(root: &Workspace, journal: &Journal) -> io::Result<()> {
    if let Some(backups) = open_directory(root, "backups")? {
        let backup = journal.backup_name();
        if open_directory(&backups, &backup)?.is_some() {
            if open_directory(root, "app")?.is_some() {
                let stage = initialization::directory(root, journal.stage_name())?;
                rename(
                    root,
                    "app",
                    &stage,
                    &format!("failed-app-{}", Uuid::new_v4()),
                )?;
            }
            rename(&backups, &backup, root, "app")?;
        }
    }
    root.subdirectory("app")?;
    Ok(())
}

fn open_directory(root: &Workspace, name: &str) -> io::Result<Option<Workspace>> {
    match Workspace::open(&root.descriptor_path().join(name)) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn rename(source: &Workspace, name: &str, target: &Workspace, destination: &str) -> io::Result<()> {
    sys::renameat_with(
        &source.directory,
        name,
        &target.directory,
        destination,
        RenameFlags::NOREPLACE,
    )?;
    source.directory.sync_all()?;
    target.directory.sync_all()
}

fn lock(directory: &Workspace) -> io::Result<File> {
    let file: File = sys::openat(
        &directory.directory,
        ".transaction.lock",
        OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?
    .into();
    if !file.metadata()?.is_file() {
        return Err(invalid("Invalid update transaction lock"));
    }
    sys::flock(&file, FlockOperation::LockExclusive)?;
    Ok(file)
}

fn read<T: DeserializeOwned>(directory: &Workspace, name: &str) -> io::Result<Option<T>> {
    let file = match directory.open_regular_file(name) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    const LIMIT: u64 = 1024 * 1024;
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(invalid("Update transaction metadata is too large"));
    }
    Ok(Some(serde_json::from_slice(&bytes)?))
}

fn write(directory: &Workspace, name: &str, value: &impl Serialize, new: bool) -> io::Result<()> {
    let path = directory.descriptor_path();
    let mut staged = tempfile::Builder::new()
        .prefix(".airdrop-transaction-")
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(&path)?;
    staged.write_all(&serde_json::to_vec(value)?)?;
    staged.as_file().sync_all()?;
    let destination = path.join(name);
    if new {
        staged
            .persist_noclobber(destination)
            .map_err(|error| error.error)?;
    } else {
        staged.persist(destination).map_err(|error| error.error)?;
    }
    directory.directory.sync_all()
}

fn clear(directory: &Workspace, name: &str) -> io::Result<()> {
    match sys::unlinkat(&directory.directory, name, AtFlags::empty()) {
        Ok(()) => directory.directory.sync_all(),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
