//! File storage shared by the Rust application entry points.
pub mod archive;
use std::fs::{File, Permissions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{self, AtFlags, Mode, OFlags};

#[derive(serde::Serialize, Debug, PartialEq, Eq)]
pub struct StoredFile {
    pub name: String,
    pub size: u64,
}

#[derive(serde::Serialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub size: u64,
    pub modified: f64,
}

pub struct Workspace {
    directory: File,
}

impl Workspace {
    /// Hold the opened directory so a rename cannot redirect a transfer.
    pub fn open(path: &Path) -> io::Result<Self> {
        let directory = fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self {
            directory: directory.into(),
        })
    }

    pub fn subdirectory(&self, relative: &str) -> io::Result<Self> {
        if relative.is_empty() || relative.encode_utf16().count() > 4096 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid shared path",
            ));
        }
        let root = self.descriptor_path().canonicalize()?;
        let mut directory = self.directory.try_clone()?;
        for name in relative.split('/') {
            validate_name(name)?;
            directory = fs::openat(
                &directory,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?
            .into();
        }
        let workspace = Self { directory };
        if !workspace
            .descriptor_path()
            .canonicalize()?
            .starts_with(root)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "folder is outside the shared root",
            ));
        }
        Ok(workspace)
    }

    pub fn list(&self, relative: &str) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(self.descriptor_path())? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if validate_name(&name).is_err() {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let kind = if metadata.is_dir() {
                "directory"
            } else if metadata.is_file() {
                "file"
            } else {
                continue;
            };
            entries.push(Entry {
                path: shared_path(relative, &name),
                name,
                kind,
                size: metadata.len(),
                modified: metadata.mtime() as f64 * 1000.0
                    + metadata.mtime_nsec() as f64 / 1_000_000.0,
            });
        }
        Ok(entries)
    }

    pub fn create_directory(&self, name: &str) -> io::Result<String> {
        validate_name(name)?;
        for count in 0..=u32::MAX {
            let candidate = numbered_name(name, count);
            match fs::mkdirat(
                &self.directory,
                candidate.as_str(),
                Mode::RUSR | Mode::WUSR | Mode::XUSR,
            ) {
                Ok(()) => return Ok(candidate),
                Err(rustix::io::Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no available folder name",
        ))
    }

    fn descriptor_path(&self) -> PathBuf {
        PathBuf::from("/proc/self/fd").join(self.directory.as_raw_fd().to_string())
    }

    pub fn directory_identity(&self) -> io::Result<String> {
        let metadata = self.directory.metadata()?;
        Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
    }

    pub fn open_file(&self, name: &str) -> io::Result<File> {
        validate_name(name)?;
        let file: File = fs::openat(
            &self.directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into();
        let metadata = file.metadata()?;
        if metadata.is_dir() {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        Ok(file)
    }

    pub fn publish(&self, name: &str, mut source: impl Read) -> io::Result<StoredFile> {
        validate_name(name)?;
        // Keep staging on the same filesystem and resolve it through the held
        // directory descriptor. The temporary file is private and removed on drop.
        let root = self.descriptor_path();
        let staging = tempfile::Builder::new()
            .prefix(".airdrop-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        let stage = Workspace::open(staging.path())?;
        let mut staged: File = fs::openat(
            &stage.directory,
            "upload",
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?
        .into();
        let size = io::copy(&mut source, &mut staged)?;
        staged.sync_all()?;

        for count in 0..=u32::MAX {
            let candidate = numbered_name(name, count);
            // linkat leaves an existing file or symlink untouched even when
            // another upload claimed the same name after staging finished.
            match fs::linkat(
                &stage.directory,
                "upload",
                &self.directory,
                candidate.as_str(),
                AtFlags::empty(),
            ) {
                Ok(()) => {
                    return Ok(StoredFile {
                        name: candidate,
                        size,
                    });
                }
                Err(rustix::io::Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no available file name",
        ))
    }
}

fn validate_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name == "ui"
        || name.starts_with('.')
        || name.len() > 240
        || name
            .bytes()
            .any(|byte| matches!(byte, b'/' | b'\\' | 0..=31 | 127))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid file name",
        ));
    }
    Ok(())
}

fn numbered_name(name: &str, count: u32) -> String {
    if count == 0 {
        return name.to_owned();
    }
    match name.rsplit_once('.') {
        Some((stem, extension)) => format!("{stem} ({count}).{extension}"),
        None => format!("{name} ({count})"),
    }
}

pub fn shared_path(relative: &str, name: &str) -> String {
    if relative.is_empty() {
        name.to_owned()
    } else {
        format!("{relative}/{name}")
    }
}
