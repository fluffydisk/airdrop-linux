use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::path::Path;

use rustix::fs::{AtFlags, FileType, Mode, OFlags};

use crate::archive::{self, ArchiveEntry, MAX_TRANSFER_BYTES, transfer_size_error};
use crate::{StoredFile, Workspace, numbered_name, same_file, validate_name};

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
