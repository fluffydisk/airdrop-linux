//! File storage shared by the Rust application entry points.
pub mod archive;
pub mod clipboard;
pub mod config;
pub mod demo;
pub mod gateway;
mod guest_share;
pub mod initialization;
pub mod maintenance;
pub mod notifications;
pub mod peer_addresses;
pub mod peer_client;
pub mod peer_discovery;
pub mod peer_profile;
pub mod peer_receive;
pub mod peer_server;
pub mod push;
pub mod registration;
pub mod relay;
pub mod relay_client;
mod relay_protocol;
pub mod share_gateway;
pub mod snapshot;
pub mod subscriptions;
pub mod transfer;
pub mod trash;
pub mod ui_assets;
pub mod update_package;
pub mod update_transaction;
use std::collections::HashSet;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags};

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

pub fn sort_entries(entries: &mut [Entry]) {
    use icu_collator::{Collator, options::CollatorOptions};

    let locale = ["LC_ALL", "LC_COLLATE", "LANG"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
        .and_then(|locale| {
            locale
                .split(['.', '@'])
                .next()?
                .replace('_', "-")
                .parse::<icu_locale_core::Locale>()
                .ok()
        })
        .unwrap_or_else(|| "en-US".parse().expect("known locale"));
    let collator = Collator::try_new(locale.into(), CollatorOptions::default()).ok();
    entries.sort_by(|a, b| {
        (b.kind == "directory")
            .cmp(&(a.kind == "directory"))
            .then_with(|| {
                collator.as_ref().map_or_else(
                    || a.name.cmp(&b.name),
                    |sort| sort.compare(&a.name, &b.name),
                )
            })
    });
}

#[derive(serde::Serialize)]
pub struct MoveResult {
    pub path: String,
    pub unchanged: bool,
}

#[derive(serde::Serialize)]
pub struct CopyResult {
    pub name: String,
    pub path: String,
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
        for name in relative.split('/') {
            validate_name(name)?;
        }
        self.open_subdirectory(relative.split('/'))
    }

    fn open_subdirectory<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> io::Result<Self> {
        let root = self.descriptor_path().canonicalize()?;
        let mut directory = self.directory.try_clone()?;
        for name in names {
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

    pub fn copy_files(
        &self,
        destination: &str,
        paths: &[String],
        name: &str,
    ) -> io::Result<CopyResult> {
        validate_name(name)?;
        let selected = selection(paths)?;
        let entries = archive::collect(self, paths)?;
        let child;
        let target = if destination.is_empty() {
            self
        } else {
            child = self.subdirectory(destination)?;
            &child
        };
        let staging = tempfile::Builder::new()
            .prefix(".airdrop-copy-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(target.descriptor_path())?;
        for entry in entries {
            let source = selected
                .iter()
                .find(|&&path| {
                    entry.name == path
                        || entry
                            .name
                            .strip_prefix(path)
                            .is_some_and(|suffix| suffix.starts_with('/'))
                })
                .ok_or_else(|| io::Error::other("copy entry does not belong to the selection"))?;
            let basename = source
                .rsplit('/')
                .next()
                .expect("selected path is nonempty");
            let relative = format!("{basename}{}", &entry.name[source.len()..]);
            let file_path = staging.path().join(relative);
            let mut builder = DirBuilder::new();
            builder.recursive(true).mode(0o700);
            if let Some(mut file) = entry.file {
                builder.create(file_path.parent().expect("file has a staging parent"))?;
                let mut output = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(file_path)?;
                io::copy(&mut file, &mut output)?;
                output.sync_all()?;
            } else {
                builder.create(file_path)?;
            }
        }
        let staged_name = staging
            .path()
            .file_name()
            .expect("temporary directory name");
        for count in 0..=u32::MAX {
            let candidate = numbered_name(name, count);
            match fs::renameat_with(
                &target.directory,
                staged_name,
                &target.directory,
                candidate.as_str(),
                RenameFlags::NOREPLACE,
            ) {
                Ok(()) => {
                    let _ = staging.keep();
                    return Ok(CopyResult {
                        path: shared_path(destination, &candidate),
                        name: candidate,
                    });
                }
                Err(rustix::io::Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no available folder name",
        ))
    }

    pub fn move_files(&self, destination: &str, paths: &[String]) -> io::Result<Vec<MoveResult>> {
        let paths = selection(paths)?;
        let target;
        let target = if destination.is_empty() {
            self
        } else {
            target = self.subdirectory(destination)?;
            &target
        };
        let mut results = Vec::with_capacity(paths.len());
        for path in paths {
            let (relative, name) = path.rsplit_once('/').unwrap_or(("", path));
            let parent;
            let parent = if relative.is_empty() {
                self
            } else {
                parent = self.subdirectory(relative)?;
                &parent
            };
            let original = fs::statat(&parent.directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(original.st_mode) != FileType::RegularFile {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Only regular files can be moved",
                ));
            }
            let unchanged = relative == destination;
            if !unchanged {
                parent.move_file(target, name, &original)?;
            }
            results.push(MoveResult {
                path: shared_path(destination, name),
                unchanged,
            });
        }
        Ok(results)
    }

    fn move_file(&self, target: &Self, name: &str, original: &fs::Stat) -> io::Result<()> {
        fs::linkat(
            &self.directory,
            name,
            &target.directory,
            name,
            AtFlags::empty(),
        )?;
        let linked = fs::statat(&target.directory, name, AtFlags::SYMLINK_NOFOLLOW);
        let result = (|| {
            let linked = linked.as_ref().map_err(|error| *error)?;
            let latest = fs::statat(&self.directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if !same_file(original, linked) || !same_file(original, &latest) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "File changed during move",
                ));
            }
            fs::unlinkat(&self.directory, name, AtFlags::empty())?;
            Ok(())
        })();
        if result.is_err()
            && let Ok(linked) = linked
            && fs::statat(&target.directory, name, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|current| same_file(&linked, &current))
        {
            fs::unlinkat(&target.directory, name, AtFlags::empty())?;
        }
        result
    }

    fn descriptor_path(&self) -> PathBuf {
        PathBuf::from("/proc/self/fd").join(self.directory.as_raw_fd().to_string())
    }

    pub fn directory_identity(&self) -> io::Result<String> {
        let metadata = self.directory.metadata()?;
        Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
    }

    pub fn check_path(&self, path: &Path) -> io::Result<()> {
        let opened = fs::fstat(&self.directory)?;
        let current = fs::statat(fs::CWD, path, AtFlags::SYMLINK_NOFOLLOW)?;
        if !same_file(&opened, &current) {
            return Err(io::Error::other("share directory changed"));
        }
        Ok(())
    }

    pub fn check_access(&self) -> io::Result<()> {
        fs::accessat(
            &self.directory,
            ".",
            fs::Access::READ_OK | fs::Access::WRITE_OK | fs::Access::EXEC_OK,
            AtFlags::empty(),
        )?;
        Ok(())
    }

    pub fn open_file(&self, name: &str) -> io::Result<File> {
        validate_name(name)?;
        self.open_regular_file(name)
    }

    fn open_regular_file(&self, name: &str) -> io::Result<File> {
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
        self.publish_when(name, &mut source, || Ok(()))
    }

    fn publish_when<G>(
        &self,
        name: &str,
        mut source: impl Read,
        commit_guard: impl FnOnce() -> io::Result<G>,
    ) -> io::Result<StoredFile> {
        self.publish_with(
            name,
            |staged| io::copy(&mut source, staged).map(|_| ()),
            commit_guard,
        )
    }

    fn publish_with<G>(
        &self,
        name: &str,
        write: impl FnOnce(&mut File) -> io::Result<()>,
        commit_guard: impl FnOnce() -> io::Result<G>,
    ) -> io::Result<StoredFile> {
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
        write(&mut staged)?;
        let size = staged.metadata()?.len();
        staged.sync_all()?;
        let _commit_guard = commit_guard()?;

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

fn same_file(left: &fs::Stat, right: &fs::Stat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

fn selection(paths: &[String]) -> io::Result<Vec<&str>> {
    if paths.is_empty() || paths.len() > 1000 {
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
    let mut seen = HashSet::new();
    Ok(paths
        .iter()
        .map(String::as_str)
        .filter(|path| {
            seen.insert(*path)
                && !path
                    .match_indices('/')
                    .any(|(at, _)| selected.contains(&path[..at]))
        })
        .collect())
}

pub fn validate_name(name: &str) -> io::Result<()> {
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
