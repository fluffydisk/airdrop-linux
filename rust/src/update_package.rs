use std::fs::Permissions;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::Workspace;

const MAX_PACKAGE_BYTES: u64 = 1024 * 1024 * 1024;

pub fn stage_verified(
    stage: &Path,
    expected_size: u64,
    expected_hash: &str,
    input: impl Read,
    mut progress: impl FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    if !stage.is_absolute()
        || expected_size == 0
        || expected_size > MAX_PACKAGE_BYTES
        || expected_hash.len() != 64
        || !expected_hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid("Invalid update package metadata"));
    }
    let workspace = Workspace::open(stage)?;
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
    staged
        .persist_noclobber(directory.join("package.zip"))
        .map_err(|error| error.error)?;
    progress(size)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
