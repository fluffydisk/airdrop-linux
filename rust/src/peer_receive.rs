use std::collections::BTreeMap;
use std::fs::{File, Permissions};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{self as sys, AtFlags, FlockOperation, Mode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::{
    Workspace, numbered_name,
    transfer::{MAX_PEER_TRANSFER_BYTES, PEER_CHUNK_BYTES as CHUNK},
    validate_name,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum Request {
    Offer {
        directory: PathBuf,
        id: String,
        peer: String,
        files: Vec<OfferedFile>,
        inbox: PathBuf,
        approved: bool,
    },
    Status {
        directory: PathBuf,
        id: String,
        peer: String,
    },
    Cancel {
        directory: PathBuf,
        id: String,
        peer: String,
    },
    History {
        directory: PathBuf,
    },
    Finish {
        directory: PathBuf,
        id: String,
        peer: String,
        index: usize,
        stage: PathBuf,
        inbox: PathBuf,
    },
}

#[derive(Deserialize)]
pub struct OfferedFile {
    name: String,
    size: u64,
    hash: String,
}

#[derive(Deserialize)]
struct ChunkRequest {
    directory: PathBuf,
    id: String,
    peer: String,
    index: usize,
    part: u64,
    expected: String,
}

#[derive(Deserialize, Serialize)]
struct Transfer {
    id: String,
    peer: String,
    status: String,
    files: Vec<IncomingFile>,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

#[derive(Deserialize, Serialize)]
struct IncomingFile {
    name: String,
    size: u64,
    hash: String,
    chunks: BTreeMap<u64, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stored: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reserved: Option<String>,
    #[serde(
        rename = "reservationIdentity",
        skip_serializing_if = "Option::is_none"
    )]
    reservation_identity: Option<FileIdentity>,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
struct FileIdentity {
    device: String,
    inode: String,
}

impl FileIdentity {
    fn read(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self {
            device: metadata.dev().to_string(),
            inode: metadata.ino().to_string(),
        })
    }
}

#[derive(Serialize)]
pub(crate) struct PeerError {
    pub(crate) status: u16,
    pub(crate) message: String,
}

type Result<T> = std::result::Result<T, PeerError>;

impl From<io::Error> for PeerError {
    fn from(error: io::Error) -> Self {
        if error.raw_os_error() == Some(rustix::io::Errno::NOSPC.raw_os_error()) {
            return problem(
                507,
                "Receiving device is out of disk space. Free space and retry.",
            );
        }
        Self {
            status: 400,
            message: error.to_string(),
        }
    }
}

fn problem(status: u16, message: &str) -> PeerError {
    PeerError {
        status,
        message: message.to_owned(),
    }
}

pub fn execute(request: Request) -> Value {
    let result = match request {
        Request::Offer {
            directory,
            id,
            peer,
            files,
            inbox,
            approved,
        } => offer(&directory, id, peer, files, &inbox, approved),
        Request::Status {
            directory,
            id,
            peer,
        } => query_status(&directory, &id, &peer, None),
        Request::Cancel {
            directory,
            id,
            peer,
        } => load(&directory, &id, &peer)
            .and_then(|(directory, transfer)| cancel(&directory, transfer)),
        Request::History { directory } => history(&directory),
        Request::Finish {
            directory,
            id,
            peer,
            index,
            stage,
            inbox,
        } => load(&directory, &id, &peer)
            .and_then(|(directory, transfer)| finish(&directory, transfer, index, &inbox, &stage)),
    };
    response(result)
}

pub fn receive_chunk(mut input: impl BufRead) -> io::Result<Value> {
    const METADATA_LIMIT: u64 = 16 * 1024;
    let mut metadata = Vec::new();
    input
        .by_ref()
        .take(METADATA_LIMIT)
        .read_until(b'\n', &mut metadata)?;
    if metadata.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid receive chunk metadata",
        ));
    }
    let request: ChunkRequest = serde_json::from_slice(&metadata)?;
    Ok(response(store_chunk(request, input)))
}

fn response(result: Result<Value>) -> Value {
    match result {
        Ok(data) => json!({ "data": data }),
        Err(error) => json!({ "error": error }),
    }
}

fn load(directory: &Path, id: &str, peer: &str) -> Result<(Workspace, Transfer)> {
    if !directory.is_absolute() || !valid_id(id) {
        return Err(problem(400, "Invalid transfer"));
    }
    let root = Workspace::open(directory).map_err(unavailable)?;
    load_from(&root, id, peer)
}

fn load_from(root: &Workspace, id: &str, peer: &str) -> Result<(Workspace, Transfer)> {
    let transfer = root.subdirectory(id).map_err(unavailable)?;
    let data = read_journal(&transfer, id)?;
    if data.peer != peer {
        return Err(problem(403, "Transfer belongs to another device"));
    }
    if data.status == "cancelled" {
        return Err(problem(410, "Transfer cancelled"));
    }
    Ok((transfer, data))
}

fn offer(
    directory: &Path,
    id: String,
    peer: String,
    files: Vec<OfferedFile>,
    inbox: &Path,
    approved: bool,
) -> Result<Value> {
    if !directory.is_absolute() || !valid_id(&id) {
        return Err(problem(400, "Invalid transfer"));
    }
    if files.is_empty() || files.len() > 1000 {
        return Err(problem(400, "Choose 1–1000 files"));
    }
    let mut total = 0u64;
    for file in &files {
        if validate_name(&file.name).is_err() || !valid_hex(&file.hash, 64) {
            return Err(problem(400, "Invalid file metadata"));
        }
        total = total.saturating_add(file.size);
    }
    if total > MAX_PEER_TRANSFER_BYTES {
        return Err(problem(413, "A transfer must be at most 64 GiB"));
    }
    let root = Workspace::open(directory).map_err(unavailable)?;
    if approved {
        sys::flock(&root.directory, FlockOperation::LockExclusive).map_err(io::Error::from)?;
    }
    match load_from(&root, &id, &peer) {
        Ok((directory, existing)) => {
            let unchanged = existing.files.len() == files.len()
                && existing.files.iter().zip(&files).all(|(old, new)| {
                    old.name == new.name && old.size == new.size && old.hash == new.hash
                });
            if !unchanged {
                return Err(problem(409, "Transfer contents changed"));
            }
            return status(&directory, existing, None);
        }
        Err(error) if error.status == 404 => {}
        Err(error) => return Err(error),
    }
    let count = std::fs::read_dir(root.descriptor_path())?
        .take(100)
        .try_fold(0, |count, entry| entry.map(|_| count + 1))?;
    if count >= 100 {
        return Err(problem(
            429,
            "Transfer history is full. Clear old transfers in Settings.",
        ));
    }
    if !approved {
        return Ok(Value::Null);
    }
    check_space(&root, &Workspace::open(inbox)?, total)?;
    match sys::mkdirat(&root.directory, &id, Mode::RWXU) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(io::Error::from(error).into()),
    }
    let directory = root.subdirectory(&id)?;
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis() as u64;
    let transfer = Transfer {
        id,
        peer,
        status: "receiving".to_owned(),
        files: files
            .into_iter()
            .map(|file| IncomingFile {
                name: file.name,
                size: file.size,
                hash: file.hash,
                chunks: BTreeMap::new(),
                stored: None,
                reserved: None,
                reservation_identity: None,
                fields: Map::new(),
            })
            .collect(),
        fields: Map::from_iter([("created".to_owned(), json!(created))]),
    };
    save(&directory, &transfer)?;
    root.directory.sync_all()?;
    status(&directory, transfer, None)
}

fn check_space(journal: &Workspace, inbox: &Workspace, size: u64) -> Result<()> {
    let free = |workspace: &Workspace| -> io::Result<u64> {
        let stats = sys::fstatvfs(&workspace.directory)?;
        Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
    };
    let same_disk = sys::fstat(&journal.directory)
        .map_err(io::Error::from)?
        .st_dev
        == sys::fstat(&inbox.directory)
            .map_err(io::Error::from)?
            .st_dev;
    // Chunks and the assembled file coexist until verification completes.
    let enough = if same_disk {
        size * 2 <= free(journal)?
    } else {
        size <= free(journal)? && size <= free(inbox)?
    };
    if !enough {
        return Err(problem(
            507,
            "Not enough disk space on the receiving device",
        ));
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    valid_hex(id, 32)
}

fn valid_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn unavailable(error: io::Error) -> PeerError {
    if error.kind() == io::ErrorKind::NotFound {
        problem(404, "Transfer unavailable. Send again.")
    } else {
        error.into()
    }
}

fn read_journal(transfer: &Workspace, id: &str) -> Result<Transfer> {
    const JOURNAL_LIMIT: u64 = 16 * 1024 * 1024;
    let mut contents = Vec::new();
    transfer
        .open_file("state.json")
        .map_err(unavailable)?
        .take(JOURNAL_LIMIT + 1)
        .read_to_end(&mut contents)?;
    if contents.len() as u64 > JOURNAL_LIMIT {
        return Err(problem(400, "Transfer journal is too large"));
    }
    let data: Transfer = serde_json::from_slice(&contents).map_err(io::Error::from)?;
    if data.id != id {
        return Err(problem(400, "Invalid transfer"));
    }
    Ok(data)
}

fn cancel(directory: &Workspace, mut transfer: Transfer) -> Result<Value> {
    transfer.status = "cancelled".to_owned();
    save(directory, &transfer)?;
    for entry in std::fs::read_dir(directory.descriptor_path())? {
        let name = entry?.file_name();
        if name == "state.json" {
            continue;
        }
        match sys::unlinkat(&directory.directory, name, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
    }
    directory.directory.sync_all()?;
    Ok(json!({ "status": transfer.status }))
}

fn history(path: &Path) -> Result<Value> {
    let root = Workspace::open(path)?;
    let mut transfers = Vec::new();
    for entry in std::fs::read_dir(root.descriptor_path())? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|id| valid_id(id)) else {
            continue;
        };
        if !entry.file_type()?.is_dir() {
            continue;
        }
        match root
            .subdirectory(id)
            .map_err(unavailable)
            .and_then(|dir| read_journal(&dir, id))
        {
            Ok(transfer) => transfers.push(history_entry(transfer)),
            Err(error) if error.status == 404 => {}
            Err(error) => return Err(error),
        }
    }
    transfers.sort_by_key(|entry| std::cmp::Reverse(entry["created"].as_u64()));
    Ok(Value::Array(transfers))
}

fn history_entry(transfer: Transfer) -> Value {
    let mut total = 0u64;
    let mut bytes = 0u64;
    let mut files = Vec::with_capacity(transfer.files.len());
    for file in transfer.files {
        total = total.saturating_add(file.size);
        let mut entry = json!({ "name": file.name, "size": file.size });
        if let Some(stored) = file.stored {
            bytes = bytes.saturating_add(file.size);
            entry["stored"] = json!(stored);
        } else {
            for part in file.chunks.keys() {
                bytes = bytes.saturating_add(chunk_length(file.size, *part).unwrap_or_default());
            }
        }
        files.push(entry);
    }
    let mut entry = json!({
        "id": transfer.id, "peer": transfer.peer, "status": transfer.status, "total": total,
        "bytes": bytes, "files": files
    });
    if let Some(created) = transfer.fields.get("created") {
        entry["created"] = created.clone();
    }
    entry
}

fn chunk_length(size: u64, part: u64) -> Option<u64> {
    size.checked_sub(part.checked_mul(CHUNK)?)
        .filter(|remaining| *remaining != 0)
        .map(|remaining| remaining.min(CHUNK))
}

fn read_chunk(
    directory: &Workspace,
    index: usize,
    part: u64,
    length: u64,
    bytes: &mut Vec<u8>,
) -> io::Result<()> {
    bytes.clear();
    directory
        .open_file(&format!("{index}-{part}"))?
        .take(length + 1)
        .read_to_end(bytes)?;
    Ok(())
}

fn matches_chunk(bytes: &[u8], length: u64, expected: &str) -> bool {
    bytes.len() as u64 == length && format!("{:x}", Sha256::digest(bytes)) == expected
}

fn store_chunk(request: ChunkRequest, input: impl Read) -> Result<Value> {
    let (directory, mut transfer) = load(&request.directory, &request.id, &request.peer)?;
    let file = transfer
        .files
        .get_mut(request.index)
        .filter(|file| file.stored.is_none())
        .ok_or_else(|| problem(400, "Invalid chunk"))?;
    let length =
        chunk_length(file.size, request.part).ok_or_else(|| problem(400, "Invalid chunk"))?;
    let mut bytes = Vec::with_capacity((length + 1) as usize);
    input.take(length + 1).read_to_end(&mut bytes)?;
    if !matches_chunk(&bytes, length, &request.expected) {
        return Err(problem(422, "Chunk integrity check failed"));
    }

    let path = directory.descriptor_path();
    let mut chunk = tempfile::Builder::new()
        .prefix(".receive-chunk-")
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(&path)?;
    chunk.write_all(&bytes)?;
    chunk.as_file().sync_all()?;
    chunk
        .persist(path.join(format!("{}-{}", request.index, request.part)))
        .map_err(|error| error.error)?;
    file.chunks.insert(request.part, request.expected);
    save(&directory, &transfer)?;
    Ok(json!({ "bytes": length }))
}

pub(crate) fn query_status(
    directory: &Path,
    id: &str,
    peer: &str,
    cancellation: Option<&CancellationToken>,
) -> Result<Value> {
    let (directory, transfer) = load(directory, id, peer)?;
    status(&directory, transfer, cancellation)
}

fn status(
    directory: &Workspace,
    transfer: Transfer,
    cancellation: Option<&CancellationToken>,
) -> Result<Value> {
    let mut files = Vec::with_capacity(transfer.files.len());
    let mut buffer = Vec::new();
    for (index, file) in transfer.files.into_iter().enumerate() {
        let mut verified = Vec::new();
        if file.stored.is_none() {
            for (part, expected) in file.chunks {
                if cancellation.is_some_and(CancellationToken::is_cancelled) {
                    return Err(problem(503, "Status query interrupted"));
                }
                let Some(length) = chunk_length(file.size, part) else {
                    continue;
                };
                match read_chunk(directory, index, part, length, &mut buffer) {
                    Ok(()) if matches_chunk(&buffer, length, &expected) => verified.push(part),
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        files.push(json!({ "name": file.name, "size": file.size, "stored": file.stored, "chunks": verified }));
    }
    Ok(json!({ "id": transfer.id, "status": transfer.status, "files": files }))
}

fn finish(
    directory: &Workspace,
    mut transfer: Transfer,
    index: usize,
    inbox: &Path,
    stage: &Path,
) -> Result<Value> {
    let Some(file) = transfer.files.get(index) else {
        return Err(problem(400, "Invalid file"));
    };
    if let Some(name) = &file.stored {
        return Ok(json!({ "name": name, "size": file.size, "hash": file.hash }));
    }
    validate_name(&file.name)?;
    let name = file.name.clone();
    let size = file.size;
    let hash = file.hash.clone();
    let reserved = file.reserved.clone();
    let existing_identity = file.reservation_identity.clone();

    let stage_name = stage
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|name| name.starts_with(".airdrop-receive-"));
    let Some(stage_name) =
        stage_name.filter(|_| inbox.is_absolute() && stage.parent() == Some(inbox))
    else {
        return Err(problem(400, "Invalid receive directory"));
    };
    let inbox = Workspace::open(inbox)?;
    let stage = Workspace::open(&inbox.descriptor_path().join(stage_name))?;
    let assembled = assemble(directory, index, file, &stage)?;
    let identity = FileIdentity::read(&assembled)?;

    let published = if let Some(reserved) = reserved {
        if reserved.is_empty()
            || reserved == "ui"
            || reserved.starts_with('.')
            || reserved.len() > 255
            || reserved
                .bytes()
                .any(|byte| matches!(byte, b'/' | b'\\' | 0..=31 | 127))
        {
            return Err(problem(400, "Invalid reserved file name"));
        }
        if published_matches(&inbox, &reserved, size, &hash, existing_identity.as_ref())?
            || (!entry_exists(&inbox, &reserved)?
                && publish(
                    directory,
                    &mut transfer,
                    index,
                    &stage,
                    &inbox,
                    &reserved,
                    &identity,
                )?)
        {
            reserved
        } else {
            publish_numbered(
                directory,
                &mut transfer,
                index,
                &stage,
                &inbox,
                &name,
                &identity,
            )?
        }
    } else {
        publish_numbered(
            directory,
            &mut transfer,
            index,
            &stage,
            &inbox,
            &name,
            &identity,
        )?
    };
    inbox.directory.sync_all()?;
    let file = &mut transfer.files[index];
    file.reserved = None;
    file.reservation_identity = None;
    file.stored = Some(published.clone());
    transfer.status = if transfer.files.iter().all(|file| file.stored.is_some()) {
        "complete"
    } else {
        "receiving"
    }
    .to_owned();
    save(directory, &transfer)?;
    for part in transfer.files[index].chunks.keys() {
        match sys::unlinkat(
            &directory.directory,
            format!("{index}-{part}"),
            AtFlags::empty(),
        ) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
    }
    Ok(json!({ "name": published, "size": size, "hash": hash }))
}

fn publish_numbered(
    directory: &Workspace,
    transfer: &mut Transfer,
    index: usize,
    stage: &Workspace,
    inbox: &Workspace,
    name: &str,
    identity: &FileIdentity,
) -> Result<String> {
    for count in 0..=u32::MAX {
        let candidate = numbered_name(name, count);
        if entry_exists(inbox, &candidate)? {
            continue;
        }
        if publish(
            directory, transfer, index, stage, inbox, &candidate, identity,
        )? {
            return Ok(candidate);
        }
    }
    Err(problem(409, "No available file name"))
}

fn publish(
    directory: &Workspace,
    transfer: &mut Transfer,
    index: usize,
    stage: &Workspace,
    inbox: &Workspace,
    name: &str,
    identity: &FileIdentity,
) -> Result<bool> {
    // Record the exact inode before linking so an interrupted transfer can
    // recognize its own file without claiming a pre-existing identical copy.
    let file = &mut transfer.files[index];
    file.reserved = Some(name.to_owned());
    file.reservation_identity = Some(identity.clone());
    save(directory, transfer)?;
    match sys::linkat(
        &stage.directory,
        "assembled",
        &inbox.directory,
        name,
        AtFlags::empty(),
    ) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::EXIST) => Ok(false),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

fn entry_exists(inbox: &Workspace, name: &str) -> io::Result<bool> {
    match sys::statat(&inbox.directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn published_matches(
    inbox: &Workspace,
    name: &str,
    size: u64,
    hash: &str,
    identity: Option<&FileIdentity>,
) -> io::Result<bool> {
    let file = match inbox.open_regular_file(name) {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::IsADirectory | io::ErrorKind::InvalidInput
            ) || error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() != size
        || (identity.is_some() && identity != Some(&FileIdentity::read(&file)?))
    {
        return Ok(false);
    }
    let mut digest = Sha256::new();
    let read = io::copy(&mut file.take(size + 1), &mut digest)?;
    Ok(read == size && format!("{:x}", digest.finalize()) == hash)
}

fn save(directory: &Workspace, transfer: &Transfer) -> io::Result<()> {
    let path = directory.descriptor_path();
    let mut temporary = tempfile::Builder::new()
        .prefix(".receive-state-")
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(&path)?;
    serde_json::to_writer(&mut temporary, transfer)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(path.join("state.json"))
        .map_err(|error| error.error)?;
    directory.directory.sync_all()
}

fn assemble(
    directory: &Workspace,
    index: usize,
    file: &IncomingFile,
    stage: &Workspace,
) -> Result<File> {
    if file.size > MAX_PEER_TRANSFER_BYTES {
        return Err(problem(413, "A transfer must be at most 64 GiB"));
    }
    let stage_path = stage.descriptor_path();
    let mut output = tempfile::Builder::new()
        .prefix(".assembled-")
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(&stage_path)?;
    let mut buffer = Vec::new();
    let mut hash = Sha256::new();
    for part in 0..file.size.div_ceil(CHUNK) {
        let length = chunk_length(file.size, part).expect("existing file chunk");
        read_chunk(directory, index, part, length, &mut buffer).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                problem(409, "Missing chunk. Retry to resume.")
            } else {
                error.into()
            }
        })?;
        if !file
            .chunks
            .get(&part)
            .is_some_and(|expected| matches_chunk(&buffer, length, expected))
        {
            return Err(problem(
                422,
                "Stored chunk failed verification. Retry to repair.",
            ));
        }
        hash.update(&buffer);
        output.write_all(&buffer)?;
    }
    if format!("{:x}", hash.finalize()) != file.hash {
        return Err(problem(422, "File integrity check failed"));
    }
    output.as_file().sync_all()?;
    Ok(output
        .persist_noclobber(stage_path.join("assembled"))
        .map_err(|error| error.error)?)
}
