use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{self as sys, AtFlags, FileType, FlockOperation, Mode, OFlags, RenameFlags};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{CopyResult, Workspace, numbered_name, selection, shared_path, validate_name};

const TRASH: &str = ".airdrop-trash";
const PRIVATE: Mode = Mode::from_bits_truncate(0o700);

#[derive(Deserialize, Serialize)]
pub struct Record {
    id: String,
    path: String,
    name: String,
    deleted: u64,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum TrashResult {
    Moved {
        #[serde(flatten)]
        record: Record,
        ok: bool,
    },
    Failed {
        path: String,
        error: String,
        ok: bool,
    },
}

fn bad(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'f' | b'0'..=b'9' | b'-'))
}

fn lock_trash(root: &Workspace, operation: FlockOperation) -> io::Result<(Workspace, File)> {
    match sys::mkdirat(&root.directory, TRASH, PRIVATE) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let trash = Workspace::open(&root.descriptor_path().join(TRASH))?;
    // The HTTP server and desktop workers can open this same workspace from
    // different processes. Keep the lock with the directory's on-disk records.
    let lock: File = sys::openat(
        &trash.directory,
        ".lock",
        OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?
    .into();
    if !lock.metadata()?.is_file() {
        return Err(bad("Invalid trash lock"));
    }
    sys::flock(&lock, operation)?;
    Ok((trash, lock))
}

fn record(entry: &Workspace, id: &str) -> io::Result<Record> {
    let mut file = entry.open_file("metadata.json")?.take(32 * 1024);
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    let mut record: Record = serde_json::from_slice(&data)?;
    selection(std::slice::from_ref(&record.path))?;
    sys::statat(&entry.directory, "item", AtFlags::SYMLINK_NOFOLLOW)?;
    record.id = id.to_owned();
    Ok(record)
}

fn put(root: &Workspace, trash: &Workspace, path: &str) -> io::Result<Record> {
    let (relative, name) = path.rsplit_once('/').unwrap_or(("", path));
    let child;
    let source = if relative.is_empty() {
        root
    } else {
        child = root.subdirectory(relative)?;
        &child
    };
    let info = sys::statat(&source.directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let kind = match FileType::from_raw_mode(info.st_mode) {
        FileType::RegularFile => "file",
        FileType::Directory => "directory",
        _ => return Err(bad("Links and special files cannot be deleted")),
    };
    let id = Uuid::new_v4().to_string();
    sys::mkdirat(&trash.directory, id.as_str(), PRIVATE)?;
    let path_on_disk = trash.descriptor_path().join(&id);
    let result = (|| {
        let entry = Workspace::open(&path_on_disk)?;
        let meta: File = sys::openat(
            &entry.directory,
            "metadata.json",
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?
        .into();
        let record = Record {
            id,
            path: path.to_owned(),
            name: name.to_owned(),
            kind: kind.to_owned(),
            deleted: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        };
        serde_json::to_writer(&meta, &record)?;
        meta.sync_all()?;
        sys::renameat_with(
            &source.directory,
            name,
            &entry.directory,
            "item",
            RenameFlags::NOREPLACE,
        )?;
        Ok(record)
    })();
    if result.is_err() {
        // Until the rename succeeds, the new entry contains only private metadata.
        let _ = fs::remove_dir_all(path_on_disk);
    }
    result
}

pub fn move_to_trash(root: &Workspace, paths: &[String]) -> io::Result<Vec<TrashResult>> {
    let paths = selection(paths)?;
    let (trash, _lock) = lock_trash(root, FlockOperation::LockExclusive)?;
    Ok(paths
        .into_iter()
        .map(|path| match put(root, &trash, path) {
            Ok(record) => TrashResult::Moved { record, ok: true },
            Err(error) => TrashResult::Failed {
                path: path.to_owned(),
                error: error.to_string(),
                ok: false,
            },
        })
        .collect())
}

pub fn list(root: &Workspace) -> io::Result<Vec<Record>> {
    let (trash, _lock) = lock_trash(root, FlockOperation::LockShared)?;
    let mut records = Vec::new();
    for child in fs::read_dir(trash.descriptor_path())? {
        let child = child?;
        let Ok(id) = child.file_name().into_string() else {
            continue;
        };
        if !valid_id(&id) {
            continue;
        }
        match Workspace::open(&child.path()).and_then(|entry| record(&entry, &id)) {
            Ok(record) => records.push(record),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    records.sort_by(|a, b| b.deleted.cmp(&a.deleted));
    Ok(records)
}

pub fn restore(root: &Workspace, id: &str) -> io::Result<CopyResult> {
    if !valid_id(id) {
        return Err(bad("Invalid trash item"));
    }
    let (trash, _lock) = lock_trash(root, FlockOperation::LockExclusive)?;
    let entry = Workspace::open(&trash.descriptor_path().join(id))?;
    let record = record(&entry, id)?;
    let (relative, name) = record.path.rsplit_once('/').unwrap_or(("", &record.path));
    validate_name(name)?;
    let info = sys::statat(&entry.directory, "item", AtFlags::SYMLINK_NOFOLLOW)?;
    if !matches!(
        FileType::from_raw_mode(info.st_mode),
        FileType::RegularFile | FileType::Directory
    ) {
        return Err(bad("Invalid trash item"));
    }
    let child;
    let target = if relative.is_empty() {
        root
    } else {
        child = root.subdirectory(relative)?;
        &child
    };
    for index in 0..=u32::MAX {
        let candidate = numbered_name(name, index);
        match sys::renameat_with(
            &entry.directory,
            "item",
            &target.directory,
            candidate.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {
                let _ = sys::unlinkat(&entry.directory, "metadata.json", AtFlags::empty());
                let _ = sys::unlinkat(&trash.directory, id, AtFlags::REMOVEDIR);
                return Ok(CopyResult {
                    path: shared_path(relative, &candidate),
                    name: candidate,
                });
            }
            Err(rustix::io::Errno::EXIST) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

pub fn delete(root: &Workspace, ids: &[String]) -> io::Result<()> {
    if ids.is_empty() || ids.len() > 1000 || !ids.iter().all(|id| valid_id(id)) {
        return Err(bad("Select valid trash items"));
    }
    let (trash, _lock) = lock_trash(root, FlockOperation::LockExclusive)?;
    for id in ids.iter().collect::<HashSet<_>>() {
        let path = trash.descriptor_path().join(id);
        if let Err(error) = fs::remove_dir_all(path)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
    }
    Ok(())
}
