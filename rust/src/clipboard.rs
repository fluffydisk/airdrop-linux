use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;

use rustix::fs::{self, AtFlags, FileType};

use crate::Workspace;

pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
const NAME: &str = ".clipboard.txt";

pub fn read_clipboard_bytes(source: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    source
        .take((MAX_TEXT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_TEXT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "Clipboard text must be at most 1 MiB.",
        ));
    }
    Ok(bytes)
}

impl Workspace {
    pub fn read_clipboard(&self) -> io::Result<Vec<u8>> {
        read_clipboard_bytes(self.open_regular_file(NAME)?)
    }

    pub fn replace_clipboard(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > MAX_TEXT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "Clipboard text must be at most 1 MiB.",
            ));
        }
        if std::str::from_utf8(bytes).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Clipboard text must be UTF-8.",
            ));
        }
        let directory = self.descriptor_path();
        let mut temporary = tempfile::Builder::new()
            .prefix(".airdrop-clipboard-")
            .permissions(std::fs::Permissions::from_mode(0o600))
            .tempfile_in(&directory)?;
        temporary.write_all(bytes)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(directory.join(NAME))
            .map_err(|error| error.error)?;
        Ok(())
    }

    pub fn delete_clipboard(&self) -> io::Result<()> {
        let info = fs::statat(&self.directory, NAME, AtFlags::SYMLINK_NOFOLLOW)?;
        if !matches!(
            FileType::from_raw_mode(info.st_mode),
            FileType::RegularFile | FileType::Symlink
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid clipboard file.",
            ));
        }
        fs::unlinkat(&self.directory, NAME, AtFlags::empty())?;
        Ok(())
    }
}
