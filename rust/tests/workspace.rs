use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::symlink;
use std::sync::Barrier;

use airdrop_workspace::Workspace;

#[test]
fn opens_existing_files_and_preserves_them_when_publishing() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("görsel.png"), b"existing")?;
    let workspace = Workspace::open(root.path())?;
    let stored = workspace.publish("görsel.png", &b"new"[..])?;
    assert_eq!(stored.name, "görsel (1).png");
    assert_eq!(stored.size, 3);
    let mut data = Vec::new();
    workspace.open_file("görsel.png")?.read_to_end(&mut data)?;
    assert_eq!(data, b"existing");
    Ok(())
}

#[test]
fn failed_stream_leaves_no_files() -> io::Result<()> {
    struct BrokenStream;
    impl Read for BrokenStream {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("fixture interrupted"))
        }
    }
    let root = tempfile::tempdir()?;
    let workspace = Workspace::open(root.path())?;
    assert!(workspace.publish("file.txt", BrokenStream).is_err());
    assert_eq!(fs::read_dir(root.path())?.count(), 0);
    Ok(())
}

#[test]
fn simultaneous_writes_and_existing_symlink_do_not_overwrite_data() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("target"), b"original")?;
    symlink("target", root.path().join("file.txt"))?;
    let workspace = Workspace::open(root.path())?;
    assert!(workspace.open_file("file.txt").is_err());
    assert!(workspace.open_file("../escape").is_err());

    let barrier = Barrier::new(2);
    std::thread::scope(|tasks| -> io::Result<()> {
        let first = tasks.spawn(|| {
            barrier.wait();
            workspace.publish("file.txt", &b"first"[..])
        });
        barrier.wait();
        let second = workspace.publish("file.txt", &b"second"[..])?;
        let first = first.join().unwrap()?;
        assert_ne!(first.name, second.name);
        assert_eq!(fs::read(root.path().join(first.name))?, b"first");
        assert_eq!(fs::read(root.path().join(second.name))?, b"second");
        Ok(())
    })?;
    assert_eq!(fs::read(root.path().join("target"))?, b"original");
    Ok(())
}

#[test]
fn nested_upload_rejects_traversal_and_symlinks() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    fs::create_dir_all(root.path().join("Belgeler/İç"))?;
    symlink(outside.path(), root.path().join("Belgeler/dış"))?;
    let workspace = Workspace::open(root.path())?;
    let child = workspace.subdirectory("Belgeler/İç")?;
    child.publish("not.txt", &b"merhaba"[..])?;
    assert_eq!(
        fs::read(root.path().join("Belgeler/İç/not.txt"))?,
        b"merhaba"
    );
    for relative in [
        "Belgeler/../İç",
        "Belgeler//İç",
        "Belgeler/dış",
        "/Belgeler",
    ] {
        assert!(workspace.subdirectory(relative).is_err(), "{relative}");
    }
    assert_eq!(fs::read_dir(outside.path())?.count(), 0);
    Ok(())
}
