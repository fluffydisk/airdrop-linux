use std::collections::BTreeMap;
use std::fs::Permissions;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::Workspace;

const CHUNK: u64 = 1024 * 1024;
const MAX_TRANSFER_SIZE: u64 = 64 * 1024 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum Request {
    Status {
        directory: PathBuf,
        id: String,
        peer: String,
    },
    Assemble {
        directory: PathBuf,
        id: String,
        peer: String,
        index: usize,
        stage: PathBuf,
    },
}

#[derive(Deserialize)]
struct Transfer {
    id: String,
    peer: String,
    status: String,
    files: Vec<IncomingFile>,
}

#[derive(Deserialize)]
struct IncomingFile {
    name: String,
    size: u64,
    hash: String,
    chunks: BTreeMap<u64, String>,
    stored: Option<String>,
}

#[derive(Serialize)]
struct PeerError {
    status: u16,
    message: String,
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
        Request::Status {
            directory,
            id,
            peer,
        } => load(&directory, &id, &peer)
            .and_then(|(directory, transfer)| status(&directory, transfer)),
        Request::Assemble {
            directory,
            id,
            peer,
            index,
            stage,
        } => load(&directory, &id, &peer).and_then(|(directory, transfer)| {
            let file = transfer
                .files
                .get(index)
                .ok_or_else(|| problem(400, "Invalid file"))?;
            assemble(&directory, index, file, &stage).map(|()| Value::Null)
        }),
    };
    match result {
        Ok(data) => json!({ "data": data }),
        Err(error) => json!({ "error": error }),
    }
}

fn load(directory: &Path, id: &str, peer: &str) -> Result<(Workspace, Transfer)> {
    if !directory.is_absolute()
        || id.len() != 32
        || !id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(problem(400, "Invalid transfer"));
    }
    let unavailable = |error: io::Error| {
        if error.kind() == io::ErrorKind::NotFound {
            problem(404, "Transfer unavailable. Send again.")
        } else {
            error.into()
        }
    };
    let transfer = Workspace::open(directory)
        .and_then(|root| root.subdirectory(id))
        .map_err(unavailable)?;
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
    if data.peer != peer {
        return Err(problem(403, "Transfer belongs to another device"));
    }
    if data.status == "cancelled" {
        return Err(problem(410, "Transfer cancelled"));
    }
    Ok((transfer, data))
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

fn status(directory: &Workspace, transfer: Transfer) -> Result<Value> {
    let mut files = Vec::with_capacity(transfer.files.len());
    let mut buffer = Vec::new();
    for (index, file) in transfer.files.into_iter().enumerate() {
        let mut verified = Vec::new();
        if file.stored.is_none() {
            for (part, expected) in file.chunks {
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

fn assemble(directory: &Workspace, index: usize, file: &IncomingFile, stage: &Path) -> Result<()> {
    if file.size > MAX_TRANSFER_SIZE {
        return Err(problem(413, "A transfer must be at most 64 GiB"));
    }
    if !stage.is_absolute() {
        return Err(problem(400, "Invalid receive directory"));
    }
    let stage = Workspace::open(stage)?;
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
    output
        .persist_noclobber(stage_path.join("assembled"))
        .map_err(|error| error.error)?;
    Ok(())
}
