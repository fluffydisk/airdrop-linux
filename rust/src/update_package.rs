use std::fs::{File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use rustix::fs::{self as sys, Mode, OFlags, RenameFlags};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use zip::ZipArchive;

use crate::Workspace;

const MAX_PACKAGE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_UNPACKED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const ARCHIVE_DIRECTORY_MODE: Mode = Mode::from_bits_truncate(0o755);

pub fn stage_verified(
    stage: &Path,
    expected_size: u64,
    expected_hash: &str,
    input: impl Read,
    mut progress: impl FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    let workspace = stage_root(stage)?;
    let staged = download(
        &workspace,
        expected_size,
        expected_hash,
        input,
        &mut progress,
    )?;
    staged
        .persist_noclobber(workspace.descriptor_path().join("package.zip"))
        .map_err(|error| error.error)?;
    progress(expected_size)
}

pub fn prepare(
    stage: &Path,
    expected_size: u64,
    expected_hash: &str,
    version: &str,
    input: impl Read,
    mut progress: impl FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    let workspace = stage_root(stage)?;
    let mut staged = download(
        &workspace,
        expected_size,
        expected_hash,
        input,
        &mut progress,
    )?;
    progress(expected_size)?;
    unpack(
        &workspace,
        staged.as_file_mut(),
        version,
        MAX_UNPACKED_BYTES,
    )
}

fn stage_root(stage: &Path) -> io::Result<Workspace> {
    if !stage.is_absolute() {
        return Err(invalid("Invalid update staging path"));
    }
    Workspace::open(stage)
}

fn download(
    workspace: &Workspace,
    expected_size: u64,
    expected_hash: &str,
    input: impl Read,
    mut progress: impl FnMut(u64) -> io::Result<()>,
) -> io::Result<NamedTempFile> {
    if expected_size == 0
        || expected_size > MAX_PACKAGE_BYTES
        || expected_hash.len() != 64
        || !expected_hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid("Invalid update package metadata"));
    }
    let directory = workspace.descriptor_path();
    let mut staged = tempfile::Builder::new()
        .prefix(".airdrop-package-")
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(&directory)?;

    let mut input = input.take(expected_size + 1);
    let mut buffer = [0; 64 * 1024];
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut percentage = 0;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size += count as u64;
        if size > expected_size {
            return Err(invalid("Update package size mismatch"));
        }
        let bytes = &buffer[..count];
        staged.write_all(bytes)?;
        hash.update(bytes);
        let next_percentage = size * 100 / expected_size;
        if next_percentage != percentage && size < expected_size {
            progress(size)?;
            percentage = next_percentage;
        }
    }
    if size != expected_size || format!("{:x}", hash.finalize()) != expected_hash {
        return Err(invalid("Update package checksum mismatch"));
    }
    staged.as_file().sync_all()?;
    Ok(staged)
}

fn unpack(
    workspace: &Workspace,
    input: &mut File,
    version: &str,
    mut remaining: u64,
) -> io::Result<()> {
    let mut archive = ZipArchive::new(input)?;
    let temporary = tempfile::Builder::new()
        .prefix(".airdrop-extract-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(workspace.descriptor_path())?;
    let output = Workspace::open(temporary.path())?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let mode = entry.unix_mode().unwrap_or(0);
        let kind = mode & 0o170000;
        let directory = entry.is_dir() || kind == 0o040000;
        if !matches!(kind, 0 | 0o040000 | 0o100000)
            || (directory && (kind == 0o100000 || entry.size() != 0))
        {
            return Err(invalid("Unsafe entry in update package"));
        }
        let segments = archive_path(entry.name(), entry.name_raw())?;
        if directory {
            ensure_directories(&output, &segments)?;
            continue;
        }
        let expected = entry.size();
        if expected > remaining {
            return Err(invalid("Unpacked update is too large"));
        }
        let (name, parents) = segments.split_last().expect("validated path");
        let parent = ensure_directories(&output, parents)?;
        let mode = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
        let mut file: File = sys::openat(
            &parent,
            *name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(mode),
        )?
        .into();
        let size = io::copy(&mut entry.by_ref().take(remaining + 1), &mut file)?;
        remaining = remaining
            .checked_sub(size)
            .ok_or_else(|| invalid("Unpacked update is too large"))?;
        if size != expected {
            return Err(invalid("Update archive entry size mismatch"));
        }
    }

    let app = output.subdirectory("app")?;
    validate_application(&app, version)?;
    sys::renameat_with(
        &output.directory,
        "app",
        &workspace.directory,
        "app",
        RenameFlags::NOREPLACE,
    )?;
    Ok(())
}

fn archive_path<'a>(name: &'a str, raw: &[u8]) -> io::Result<Vec<&'a str>> {
    let unsafe_bytes = |bytes: &[u8]| bytes.iter().any(|byte| matches!(*byte, b'\\' | 0..=31));
    let trimmed = name.strip_suffix('/').unwrap_or(name);
    let components: Vec<_> = trimmed.split('/').collect();
    let mut raw_components = raw
        .strip_suffix(b"/")
        .unwrap_or(raw)
        .split(|byte| *byte == b'/');
    if components.first() != Some(&"app")
        || raw_components.next() != Some(b"app".as_slice())
        || raw_components.any(|part| part.is_empty() || part == b"." || part == b"..")
        || unsafe_bytes(name.as_bytes())
        || unsafe_bytes(raw)
        || components
            .iter()
            .any(|part| matches!(*part, "" | "." | ".."))
    {
        return Err(invalid("Unsafe entry in update package"));
    }
    Ok(components)
}

fn ensure_directories(root: &Workspace, segments: &[&str]) -> io::Result<File> {
    let mut directory = root.directory.try_clone()?;
    for segment in segments {
        match sys::mkdirat(&directory, *segment, ARCHIVE_DIRECTORY_MODE) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        directory = sys::openat(
            &directory,
            *segment,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into();
    }
    Ok(directory)
}

fn validate_application(app: &Workspace, version: &str) -> io::Result<()> {
    let server = app.subdirectory("server")?;
    server.open_file("push-server.js")?;
    Workspace::open(&app.descriptor_path().join("ui"))?.open_file("index.html")?;
    app.subdirectory("desktop")?.open_file("Airdrop")?;
    #[derive(serde::Deserialize)]
    struct Package {
        version: String,
    }
    let mut manifest = Vec::new();
    const MANIFEST_LIMIT: u64 = 1024 * 1024;
    server
        .open_file("package.json")?
        .take(MANIFEST_LIMIT + 1)
        .read_to_end(&mut manifest)?;
    if manifest.len() as u64 > MANIFEST_LIMIT {
        return Err(invalid("Update package manifest is too large"));
    }
    if serde_json::from_slice::<Package>(&manifest)?.version != version {
        return Err(invalid("Installed server version does not match release"));
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    #[test]
    fn unpacked_limit_leaves_no_partially_extracted_application()
    -> Result<(), Box<dyn std::error::Error>> {
        let stage = tempfile::tempdir()?;
        let workspace = Workspace::open(stage.path())?;
        let mut archive = tempfile::tempfile()?;
        let mut writer = zip::ZipWriter::new(&mut archive);
        writer.start_file("app/file.txt", SimpleFileOptions::default())?;
        writer.write_all(b"four")?;
        writer.finish()?;

        let error = unpack(&workspace, &mut archive, "1.0.0", 3).unwrap_err();
        assert_eq!(error.to_string(), "Unpacked update is too large");
        assert_eq!(std::fs::read_dir(stage.path())?.count(), 0);
        Ok(())
    }
}
