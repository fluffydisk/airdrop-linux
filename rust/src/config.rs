use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Default)]
pub struct Settings {
    file: HashMap<String, String>,
}

impl Settings {
    pub fn load() -> Result<Self, Box<dyn std::error::Error>> {
        let mut settings = Self::default();
        let path = match settings.path("AIRDROP_ENV_FILE") {
            Some(path) => path,
            None => settings.root()?.join("config/server.env"),
        };
        match dotenvy::from_path_iter(path) {
            Ok(entries) => {
                for entry in entries {
                    let (name, value) = entry.map_err(|_| "Invalid Airdrop environment file")?;
                    settings.file.insert(name, value);
                }
            }
            Err(dotenvy::Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err("Could not read the Airdrop environment file".into()),
        }
        Ok(settings)
    }

    fn value(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
            .or_else(|| self.file.get(name).map(OsString::from))
            .filter(|value| !value.is_empty())
    }

    pub fn text(&self, name: &str) -> Option<String> {
        self.value(name)?.into_string().ok()
    }

    pub fn path(&self, name: &str) -> Option<PathBuf> {
        self.value(name).map(PathBuf::from)
    }

    pub fn maintenance_root(&self, root: PathBuf, share: &Path) -> PathBuf {
        self.path("AIRDROP_MAINTENANCE_ROOT").unwrap_or_else(|| {
            if self.path("AIRDROP_HOME").is_some() {
                root
            } else {
                share.parent().unwrap_or(Path::new(".")).to_path_buf()
            }
        })
    }

    pub fn root(&self) -> Result<PathBuf, &'static str> {
        let home = std::env::home_dir().ok_or("Could not determine the home directory")?;
        let data = self
            .path("XDG_DATA_HOME")
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"));
        let root = self
            .path("AIRDROP_HOME")
            .unwrap_or_else(|| data.join("airdrop"));
        if !root.is_absolute() {
            return Err("AIRDROP_HOME must be an absolute path");
        }
        let root = normalized(&root);
        let legacy = [
            home.join("AirdropShare"),
            home.join("airdrop-push"),
            data.join("airdrop-desktop"),
            home.join(".config/airdrop-desktop"),
        ];
        if legacy
            .iter()
            .map(|path| normalized(path))
            .any(|path| root.starts_with(&path) || path.starts_with(&root))
        {
            return Err("AIRDROP_HOME must not overlap a legacy Airdrop directory");
        }
        Ok(root)
    }
}

fn normalized(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(part),
        }
    }
    normalized
}
