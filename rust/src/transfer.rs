use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::archive::{self, ArchiveEntry, MAX_TRANSFER_BYTES, transfer_size_error};
use crate::{StoredFile, Workspace, numbered_name, same_file, validate_name};

pub(crate) const MAX_PEER_TRANSFER_BYTES: u64 = 64 * 1024 * 1024 * 1024;
pub(crate) const PEER_CHUNK_BYTES: u64 = 1024 * 1024;

#[derive(Serialize)]
pub struct PeerSource {
    file: PeerFile,
    identity: SourceIdentity,
}

#[derive(Serialize)]
struct PeerFile {
    name: String,
    size: u64,
    hash: String,
}

#[derive(Deserialize, PartialEq, Eq, Serialize)]
struct SourceIdentity {
    device: String,
    inode: String,
    size: String,
    modified: String,
    changed: String,
}

#[derive(Deserialize)]
struct PeerReadRequest {
    path: PathBuf,
    identity: SourceIdentity,
}

pub fn read_peer_chunks(mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut command = String::new();
    input.by_ref().take(32 * 1024).read_line(&mut command)?;
    if !command.ends_with('\n') {
        return Err(io::Error::other("Invalid peer source metadata"));
    }
    let request: PeerReadRequest = serde_json::from_str(&command)?;
    let file = open_source(&request.path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::InvalidInput => {
            io::Error::other("Source file changed")
        }
        _ if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            io::Error::other("Source file changed")
        }
        _ => error,
    })?;
    let verify = || -> io::Result<u64> {
        let metadata = file.metadata()?;
        if SourceIdentity::from(&metadata) != request.identity {
            return Err(io::Error::other("Source file changed"));
        }
        Ok(metadata.len())
    };
    let size = verify()?;
    let mut buffer = vec![0; PEER_CHUNK_BYTES as usize];
    loop {
        command.clear();
        input.by_ref().take(32).read_line(&mut command)?;
        let Some(command) = command.strip_suffix('\n') else {
            return Err(io::Error::other("Peer source reader was closed"));
        };
        verify()?;
        if command == "finish" {
            return Ok(());
        }
        let offset = command
            .parse::<u64>()
            .ok()
            .and_then(|part| part.checked_mul(PEER_CHUNK_BYTES))
            .filter(|offset| *offset < size)
            .ok_or_else(|| io::Error::other("Invalid source part"))?;
        let length = (size - offset).min(PEER_CHUNK_BYTES) as usize;
        let chunk = &mut buffer[..length];
        file.read_exact_at(chunk, offset).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                io::Error::other("Source file changed")
            } else {
                error
            }
        })?;
        verify()?;
        write!(output, "{:x}", Sha256::digest(&*chunk))?;
        output.write_all(chunk)?;
        output.flush()?;
    }
}

impl SourceIdentity {
    fn from(stat: &std::fs::Metadata) -> Self {
        let nanoseconds = |seconds: i64, nanos: i64| {
            (i128::from(seconds) * 1_000_000_000 + i128::from(nanos)).to_string()
        };
        // A JSON number cannot represent every inode or nanosecond timestamp.
        Self {
            device: stat.dev().to_string(),
            inode: stat.ino().to_string(),
            size: stat.len().to_string(),
            modified: nanoseconds(stat.mtime(), stat.mtime_nsec()),
            changed: nanoseconds(stat.ctime(), stat.ctime_nsec()),
        }
    }
}

pub fn prepare_peer_sources(sources: &[PathBuf]) -> io::Result<Vec<PeerSource>> {
    if sources.is_empty() || sources.len() > 1000 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose 1–1000 files",
        ));
    }
    let mut files = Vec::with_capacity(sources.len());
    let mut remaining = MAX_PEER_TRANSFER_BYTES;
    let mut buffer = [0; 128 * 1024];
    for source in sources {
        let name = file_name(source)?.to_owned();
        let mut input = open_source(source).map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidInput
                || error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
            {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Choose regular files; folders can be shared in Files.",
                )
            } else {
                error
            }
        })?;
        let stat = input.metadata()?;
        let size = stat.len();
        remaining = remaining.checked_sub(size).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::FileTooLarge,
                "A transfer must be at most 64 GiB",
            )
        })?;
        let identity = SourceIdentity::from(&stat);
        let mut hasher = Sha256::new();
        let mut bytes = 0;
        let mut bounded = (&mut input).take(size + 1);
        loop {
            let count = bounded.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            bytes += count as u64;
            hasher.update(&buffer[..count]);
        }
        if bytes != size || SourceIdentity::from(&input.metadata()?) != identity {
            return Err(io::Error::other("Source file changed"));
        }
        let file = PeerFile {
            name,
            size,
            hash: format!("{:x}", hasher.finalize()),
        };
        files.push(PeerSource { file, identity });
    }
    Ok(files)
}

impl Workspace {
    pub fn send_file(&self, source: &Path) -> io::Result<StoredFile> {
        self.send_file_with_status(source).map(|(stored, _)| stored)
    }

    pub fn send_file_with_status(&self, source: &Path) -> io::Result<(StoredFile, bool)> {
        let name = file_name(source)?;
        let file = open_source(source)?;
        let original = rustix::fs::fstat(&file)?;
        match rustix::fs::statat(&self.directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(current) if same_file(&original, &current) => Ok((
                StoredFile {
                    name: name.into(),
                    size: file.metadata()?.len(),
                },
                true,
            )),
            Ok(_) | Err(rustix::io::Errno::NOENT) => {
                self.publish(name, file).map(|stored| (stored, false))
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn send_zip(&self, sources: &[impl AsRef<Path>]) -> io::Result<StoredFile> {
        if sources.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Select at least one file",
            ));
        }
        let mut seen = HashSet::new();
        let mut entries = Vec::with_capacity(sources.len());
        let mut total = 0u64;
        for source in sources {
            let source = source.as_ref();
            let file = open_source(source)?;
            let name = file_name(source)?;
            total = total
                .checked_add(file.metadata()?.len())
                .ok_or_else(transfer_size_error)?;
            if total > MAX_TRANSFER_BYTES {
                return Err(transfer_size_error());
            }

            let mut candidate = name.to_owned();
            for count in 1.. {
                if seen.insert(candidate.clone()) {
                    break;
                }
                candidate = numbered_name(name, count);
            }
            entries.push(ArchiveEntry {
                name: candidate,
                file: Some(file),
            });
        }
        self.publish_with(
            &archive::timestamped_name(),
            |staged| archive::write_transfer(entries, staged),
            || Ok(()),
        )
    }
}

fn file_name(source: &Path) -> io::Result<&str> {
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid file name"))?;
    validate_name(name)?;
    Ok(name)
}

fn open_source(source: &Path) -> io::Result<File> {
    let file: File = rustix::fs::open(
        source,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into();
    if FileType::from_raw_mode(rustix::fs::fstat(&file)?.st_mode) != FileType::RegularFile {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Only regular files can be sent",
        ));
    }
    Ok(file)
}
