use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openssl::bn::BigNumContext;
use openssl::ec::{EcGroup, EcKey, PointConversionForm};
use openssl::nid::Nid;
use rustix::fs::{self as sys, AtFlags, Mode, OFlags};

use crate::Workspace;

const PRIVATE: Mode = Mode::from_bits_truncate(0o700);

pub fn initialize(root: &Path, home: &Path) -> io::Result<()> {
    initialize_data(&data_root(root, home)?)
}

pub(crate) fn data_root(root: &Path, home: &Path) -> io::Result<Workspace> {
    let forbidden = [
        "/".into(),
        "/usr".into(),
        "/opt".into(),
        "/etc".into(),
        "/var".into(),
        "/tmp".into(),
        "/workspace".into(),
        home.to_path_buf(),
        home.join(".local"),
        home.join(".local/share"),
    ];
    if !root.is_absolute()
        || root.components().any(|part| part == Component::ParentDir)
        || forbidden.iter().any(|path| path.starts_with(root))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing unsafe application root",
        ));
    }
    let workspace = absolute_directory(root)?;
    match sys::statat(&workspace.directory, ".git", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Refusing to manage a Git checkout as an application data root",
            ));
        }
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(workspace)
}

pub(crate) fn initialize_data(workspace: &Workspace) -> io::Result<()> {
    directory(workspace, "files")?;
    let config = directory(workspace, "config")?;
    directory(&directory(workspace, "state")?, "push")?;
    initialize_identity(&config)
}

pub(crate) fn absolute_directory(path: &Path) -> io::Result<Workspace> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid application directory",
        ));
    }
    let mut workspace = Workspace::open(Path::new("/"))?;
    for part in path.components() {
        if let Component::Normal(name) = part {
            workspace = directory(&workspace, name)?;
        }
    }
    Ok(workspace)
}

pub(crate) fn directory(
    parent: &Workspace,
    name: impl rustix::path::Arg + Copy,
) -> io::Result<Workspace> {
    match sys::mkdirat(&parent.directory, name, PRIVATE) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let directory = sys::openat(
        &parent.directory,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        if matches!(error, rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Application data must use real directories without symbolic links",
            )
        } else {
            error.into()
        }
    })?;
    Ok(Workspace {
        directory: directory.into(),
    })
}

fn initialize_identity(config: &Workspace) -> io::Result<()> {
    let directory = config.descriptor_path();
    let path = directory.join("server.env");
    if identity_exists(&path)? {
        return Ok(());
    }
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
    let key = EcKey::generate(&group)?;
    let mut context = BigNumContext::new()?;
    let public =
        key.public_key()
            .to_bytes(&group, PointConversionForm::UNCOMPRESSED, &mut context)?;
    let private = key.private_key().to_vec_padded(32)?;
    let mut staging = tempfile::Builder::new()
        .prefix(".airdrop-identity-")
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(directory)?;
    writeln!(
        staging,
        "VAPID_PUBLIC_KEY={}",
        URL_SAFE_NO_PAD.encode(public)
    )?;
    writeln!(
        staging,
        "VAPID_PRIVATE_KEY={}",
        URL_SAFE_NO_PAD.encode(private)
    )?;
    writeln!(staging, "VAPID_CONTACT_EMAIL=mailto:example@example.com")?;
    staging.as_file().sync_all()?;
    match staging.persist_noclobber(&path) {
        Ok(_) => Ok(()),
        Err(error)
            if error.error.kind() == io::ErrorKind::AlreadyExists && identity_exists(&path)? =>
        {
            Ok(())
        }
        Err(error) => Err(error.error),
    }
}

fn identity_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Identity configuration must be a regular file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
