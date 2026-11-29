use std::fs::{File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::{self as sys, FlockOperation, Mode, OFlags};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::{Workspace, initialization};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Apt,
    Aur,
    Rpm,
    Flatpak,
    Snap,
    Script,
}

impl Source {
    pub fn managed(name: &str) -> io::Result<Self> {
        match name {
            "apt" => Ok(Self::Apt),
            "aur" => Ok(Self::Aur),
            "rpm" => Ok(Self::Rpm),
            "flatpak" => Ok(Self::Flatpak),
            "snap" => Ok(Self::Snap),
            _ => Err(invalid("Unknown managed installation source")),
        }
    }

    fn needs_runtime_config(self) -> bool {
        matches!(self, Self::Apt | Self::Aur | Self::Rpm)
    }
}

#[derive(Deserialize, Serialize)]
struct OwnedFile {
    path: PathBuf,
    sha256: String,
}

#[derive(Deserialize, Serialize)]
struct Installation {
    schema: u32,
    root: PathBuf,
    source: Source,
    #[serde(default)]
    files: Vec<OwnedFile>,
}

#[derive(Deserialize, Serialize)]
struct Runtime {
    root: PathBuf,
    source: Source,
}

pub fn prepare(
    root: &Path,
    home: &Path,
    source: Source,
    runtime_path: Option<&Path>,
) -> io::Result<()> {
    if source == Source::Script || source.needs_runtime_config() != runtime_path.is_some() {
        return Err(invalid("Invalid managed runtime configuration"));
    }

    let workspace = initialization::data_root(root, home)?;
    let state = initialization::directory(&workspace, "state")?;
    let _state_lock = lock(&state, ".installation.lock")?;
    let installation_name = "installation.json";
    let (mut installation, previous_data) =
        if let Some((previous, bytes)) = read::<Installation>(&state, installation_name)? {
            if previous.schema != 1 || previous.root != root || previous.source != source {
                return Err(invalid(
                    "Installation source changed. Run airdrop setup --migrate explicitly.",
                ));
            }
            // Keep ownership records for files from previous installations.
            (previous, Some(bytes))
        } else {
            (
                Installation {
                    schema: 1,
                    root: root.to_owned(),
                    source,
                    files: Vec::new(),
                },
                None,
            )
        };

    let runtime = runtime_path
        .map(|file| prepare_runtime(file, root, source))
        .transpose()?;
    if let (Some(file), Some(runtime)) = (runtime_path, &runtime) {
        let owned = OwnedFile {
            path: file.to_owned(),
            sha256: format!("{:x}", Sha256::digest(&runtime.bytes)),
        };
        match installation
            .files
            .iter_mut()
            .find(|entry| entry.path == file)
        {
            Some(entry) => *entry = owned,
            None => installation.files.push(owned),
        }
    }

    let data = serde_json::to_vec_pretty(&installation)?;
    let marker = stage(&state, &data, previous_data.as_deref())?;
    initialization::initialize_data(&workspace)?;
    // Persist the runtime location first. A retry can recover a missing marker
    // with the same source and data root after an interrupted process.
    if let Some(runtime) = runtime {
        publish(runtime.staged, &runtime.directory, "runtime.json")?;
    }
    publish(marker, &state, installation_name)
}

struct PendingRuntime {
    directory: Workspace,
    _lock: File,
    bytes: Vec<u8>,
    staged: Option<tempfile::NamedTempFile>,
}

fn prepare_runtime(file: &Path, root: &Path, source: Source) -> io::Result<PendingRuntime> {
    if file.file_name().and_then(|name| name.to_str()) != Some("runtime.json") {
        return Err(invalid("Invalid managed runtime path"));
    }
    let directory = initialization::absolute_directory(
        file.parent()
            .ok_or_else(|| invalid("Invalid managed runtime path"))?,
    )?;
    let lock = lock(&directory, ".runtime.lock")?;
    let previous = read::<Runtime>(&directory, "runtime.json")?;
    if let Some((previous, _)) = &previous {
        if previous.root != root {
            return Err(invalid(
                "Another data root is configured. Preserve it before switching installations.",
            ));
        }
        if previous.source != source {
            return Err(invalid("Runtime installation source mismatch"));
        }
    }
    let bytes = serde_json::to_vec_pretty(&Runtime {
        root: root.to_owned(),
        source,
    })?;
    let staged = stage(
        &directory,
        &bytes,
        previous.as_ref().map(|(_, old)| old.as_slice()),
    )?;
    Ok(PendingRuntime {
        directory,
        _lock: lock,
        bytes,
        staged,
    })
}

fn lock(directory: &Workspace, name: &str) -> io::Result<File> {
    let lock: File = sys::openat(
        &directory.directory,
        name,
        OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?
    .into();
    if !lock.metadata()?.is_file() {
        return Err(invalid("Invalid installation lock"));
    }
    sys::flock(&lock, FlockOperation::LockExclusive)?;
    Ok(lock)
}

fn read<T: DeserializeOwned>(
    directory: &Workspace,
    name: &str,
) -> io::Result<Option<(T, Vec<u8>)>> {
    let file = match directory.open_regular_file(name) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    const LIMIT: usize = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    file.take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(invalid("Installation configuration is too large"));
    }
    let data = serde_json::from_slice(&bytes)?;
    Ok(Some((data, bytes)))
}

fn stage(
    directory: &Workspace,
    bytes: &[u8],
    previous: Option<&[u8]>,
) -> io::Result<Option<tempfile::NamedTempFile>> {
    if previous == Some(bytes) {
        return Ok(None);
    }
    let mut file = tempfile::Builder::new()
        .prefix(".airdrop-registration-")
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(directory.descriptor_path())?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    Ok(Some(file))
}

fn publish(
    staged: Option<tempfile::NamedTempFile>,
    directory: &Workspace,
    name: &str,
) -> io::Result<()> {
    if let Some(file) = staged {
        file.persist(directory.descriptor_path().join(name))
            .map_err(|error| error.error)?;
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
