use std::fs::{self, DirBuilder, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use uuid::Uuid;

pub enum AcquireError {
    Updating,
    Io(io::Error),
}

impl From<io::Error> for AcquireError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub struct Lease(PathBuf);

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Participate in the update protocol shared by all application processes.
pub fn acquire(root: &Path) -> Result<Lease, AcquireError> {
    let state = root.join("state");
    let operations = state.join("operations");
    let marker = state.join("update-lock.json");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&operations)?;

    check_marker(&marker)?;
    let path = operations.join(format!("{}-{}", std::process::id(), Uuid::new_v4()));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    let lease = Lease(path);
    // The updater creates the marker before checking for leases. Recheck to
    // cover a marker created between the first check and the lease creation.
    check_marker(&marker)?;
    Ok(lease)
}

fn check_marker(marker: &Path) -> Result<(), AcquireError> {
    match fs::symlink_metadata(marker) {
        Ok(_) => Err(AcquireError::Updating),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
