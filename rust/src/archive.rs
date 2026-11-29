use std::fs::File;
use std::io::{self, Read as _, Write};

use zip::write::SimpleFileOptions;

use crate::{Workspace, selection, shared_path, validate_name};

const MAX_ENTRIES: usize = 1000;
pub(crate) const MAX_TRANSFER_BYTES: u64 = 100 * 1024 * 1024;

pub fn timestamped_name() -> String {
    chrono::Local::now()
        .format("airdrop-%Y%m%d-%H%M%S.zip")
        .to_string()
}

pub fn download_name() -> String {
    let milliseconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!("airdrop-{milliseconds}.zip")
}

pub struct ArchiveEntry {
    pub name: String,
    pub file: Option<File>,
}

/// Resolve and open every entry before starting a response.
pub fn collect(workspace: &Workspace, paths: &[String]) -> io::Result<Vec<ArchiveEntry>> {
    let mut entries = Vec::new();
    for path in selection(paths)? {
        if let Some((directory, name)) = path.rsplit_once('/') {
            visit(
                &workspace.subdirectory(directory)?,
                name,
                path,
                &mut entries,
            )?;
        } else {
            visit(workspace, path, path, &mut entries)?;
        }
    }
    Ok(entries)
}

fn visit(
    parent: &Workspace,
    name: &str,
    path: &str,
    entries: &mut Vec<ArchiveEntry>,
) -> io::Result<()> {
    if entries.len() == MAX_ENTRIES || path.encode_utf16().count() > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Archive selection is too large",
        ));
    }
    match parent.open_file(name) {
        Ok(file) => entries.push(ArchiveEntry {
            name: path.to_owned(),
            file: Some(file),
        }),
        Err(error) if error.kind() == io::ErrorKind::IsADirectory => {
            let directory = parent.subdirectory(name)?;
            entries.push(ArchiveEntry {
                name: format!("{path}/"),
                file: None,
            });
            for child in std::fs::read_dir(directory.descriptor_path())? {
                let Ok(name) = child?.file_name().into_string() else {
                    continue;
                };
                if validate_name(&name).is_ok() {
                    visit(&directory, &name, &shared_path(path, &name), entries)?;
                }
            }
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

pub fn write(entries: Vec<ArchiveEntry>, output: impl Write) -> Result<(), zip::result::ZipError> {
    write_entries(entries, output, None)
}

pub(crate) fn write_transfer(entries: Vec<ArchiveEntry>, output: impl Write) -> io::Result<()> {
    write_entries(entries, output, Some(MAX_TRANSFER_BYTES)).map_err(|error| match error {
        zip::result::ZipError::Io(error) => error,
        other => io::Error::other(other),
    })
}

pub(crate) fn transfer_size_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::FileTooLarge,
        "ZIP source files exceed 100 MiB. Send files separately.",
    )
}

fn write_entries(
    entries: Vec<ArchiveEntry>,
    output: impl Write,
    mut remaining: Option<u64>,
) -> Result<(), zip::result::ZipError> {
    let mut zip = zip::ZipWriter::new_stream(output);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for entry in entries {
        if let Some(mut file) = entry.file {
            zip.start_file(
                entry.name,
                options.large_file(file.metadata()?.len() >= u32::MAX as u64),
            )?;
            if let Some(left) = &mut remaining {
                let bytes = io::copy(&mut file.take(*left + 1), &mut zip)?;
                *left = left.checked_sub(bytes).ok_or_else(transfer_size_error)?;
            } else {
                io::copy(&mut file, &mut zip)?;
            }
        } else {
            zip.add_directory(entry.name, options)?;
        }
    }
    zip.finish()?;
    Ok(())
}
