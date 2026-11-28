use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Write};

use zip::write::SimpleFileOptions;

use crate::{Workspace, shared_path, validate_name};

const MAX_ENTRIES: usize = 1000;

pub struct ArchiveEntry {
    pub name: String,
    pub file: Option<File>,
}

/// Resolve and open every entry before starting a response.
pub fn collect(workspace: &Workspace, paths: &[String]) -> io::Result<Vec<ArchiveEntry>> {
    if paths.is_empty() || paths.len() > MAX_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Select 1–1000 items",
        ));
    }
    let selected: HashSet<&str> = paths.iter().map(String::as_str).collect();
    for path in &selected {
        if path.encode_utf16().count() > 4096 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid shared path",
            ));
        }
        for component in path.split('/') {
            validate_name(component)?;
        }
    }
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for path in paths {
        if !seen.insert(path)
            || path
                .match_indices('/')
                .any(|(at, _)| selected.contains(&path[..at]))
        {
            continue;
        }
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
    let mut zip = zip::ZipWriter::new_stream(output);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for entry in entries {
        if let Some(mut file) = entry.file {
            zip.start_file(
                entry.name,
                options.large_file(file.metadata()?.len() >= u32::MAX as u64),
            )?;
            io::copy(&mut file, &mut zip)?;
        } else {
            zip.add_directory(entry.name, options)?;
        }
    }
    zip.finish()?;
    Ok(())
}
