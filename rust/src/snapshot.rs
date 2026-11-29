use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::MetadataExt;

use crate::{Workspace, shared_path, validate_name};

#[derive(Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSignature {
    pub size: u64,
    mtime_ms: f64,
    ctime_ms: f64,
}

pub fn scan(root: &Workspace) -> io::Result<BTreeMap<String, FileSignature>> {
    let mut files = BTreeMap::new();
    walk(root, "", &mut files)?;
    Ok(files)
}

fn walk(
    directory: &Workspace,
    prefix: &str,
    files: &mut BTreeMap<String, FileSignature>,
) -> io::Result<()> {
    for entry in std::fs::read_dir(directory.descriptor_path())? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if validate_name(&name).is_err() {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if disappeared(&error) => continue,
            Err(error) => return Err(error),
        };
        let path = shared_path(prefix, &name);
        if metadata.is_file() {
            files.insert(
                path,
                FileSignature {
                    size: metadata.len(),
                    mtime_ms: metadata.mtime() as f64 * 1000.0
                        + metadata.mtime_nsec() as f64 / 1_000_000.0,
                    ctime_ms: metadata.ctime() as f64 * 1000.0
                        + metadata.ctime_nsec() as f64 / 1_000_000.0,
                },
            );
        } else if metadata.is_dir() {
            match directory
                .subdirectory(&name)
                .and_then(|child| walk(&child, &path, files))
            {
                Ok(()) => {}
                Err(error) if disappeared(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

fn disappeared(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
    ) || matches!(error.raw_os_error(), Some(code) if code == rustix::io::Errno::NOTDIR.raw_os_error() || code == rustix::io::Errno::LOOP.raw_os_error())
}
