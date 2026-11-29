use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    root: tempfile::TempDir,
    share: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let share = root.path().join("files");
        fs::write(
            root.path().join("server.env"),
            format!(
                "AIRDROP_HOME='{}'\nWATCH_DIR='{}'\n",
                root.path().display(),
                share.display()
            ),
        )
        .unwrap();
        Self { root, share }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_airdrop"));
        command
            .current_dir(self.root.path())
            .env("AIRDROP_ENV_FILE", self.root.path().join("server.env"))
            .env_remove("AIRDROP_HOME")
            .env_remove("WATCH_DIR")
            .env_remove("AIRDROP_MAINTENANCE_ROOT");
        command
    }

    fn source(&self, name: &str, content: &str) -> PathBuf {
        let file = self.root.path().join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, content).unwrap();
        file
    }

    fn helper(&self, name: &str, body: &str) -> PathBuf {
        let file = self.source(&format!("helpers/{name}"), &format!("#!/bin/sh\n{body}\n"));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        file
    }

    fn clipboard(&self, action: &str, session: &str) -> Command {
        let mut command = self.command();
        command
            .arg(action)
            .env("PATH", self.root.path().join("helpers"))
            .env("CLIPBOARD_FIXTURE", self.root.path())
            .env("XDG_SESSION_TYPE", session)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("PASTE_EXIT");
        command
    }
}

#[test]
fn shares_regular_files_without_overwrite_and_reports_partial_failure() {
    let f = Fixture::new();
    let input = f.source("-ü.txt", "original");
    symlink(&input, f.root.path().join("link.txt")).unwrap();
    let output = f
        .command()
        .args(["--", "-ü.txt", "link.txt", "-ü.txt"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Shared: -ü.txt\nShared: -ü (1).txt\n"
    );
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .starts_with("link.txt: ")
    );
    assert_eq!(
        fs::read_to_string(f.share.join("-ü.txt")).unwrap(),
        "original"
    );
    assert_eq!(
        fs::read_to_string(f.share.join("-ü (1).txt")).unwrap(),
        "original"
    );
    assert!(!f.share.join("link.txt").exists());

    let same = f.command().arg(f.share.join("-ü.txt")).output().unwrap();
    assert!(same.status.success());
    assert_eq!(same.stdout, "Shared: -ü.txt\n".as_bytes());
    assert!(!f.share.join("-ü (2).txt").exists());

    fs::write(f.root.path().join("state/update-lock.json"), "{}").unwrap();
    let blocked = f.command().arg(&input).output().unwrap();
    assert_eq!(blocked.status.code(), Some(1));
    assert_eq!(blocked.stderr, b"Airdrop is updating. Try again shortly.\n");
    assert!(!f.share.join("-ü (2).txt").exists());
}

#[test]
fn publishes_zip_with_unique_names_and_rejects_files_over_the_limit() {
    let f = Fixture::new();
    let first = f.source("x/note.txt", "first");
    let second = f.source("y/note.txt", "second");
    let collision = f.source("z/note (1).txt", "third");
    let output = f
        .command()
        .arg("--zip")
        .args([first, second, collision])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let name = stdout.trim().strip_prefix("Shared: ").unwrap();
    assert!(name.starts_with("airdrop-") && name.ends_with(".zip"));
    let mut archive = zip::ZipArchive::new(fs::File::open(f.share.join(name)).unwrap()).unwrap();
    assert_eq!(archive.len(), 3);
    for (name, expected) in [
        ("note.txt", "first"),
        ("note (1).txt", "second"),
        ("note (1) (1).txt", "third"),
    ] {
        let mut content = String::new();
        archive
            .by_name(name)
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        assert_eq!(content, expected);
    }
    let big = f.root.path().join("big.bin");
    fs::File::create(&big)
        .unwrap()
        .set_len(100 * 1024 * 1024 + 1)
        .unwrap();
    let oversized = f.command().arg("--zip").arg(big).output().unwrap();
    assert_eq!(oversized.status.code(), Some(1));
    assert_eq!(
        oversized.stderr,
        b"ZIP source files exceed 100 MiB. Send files separately.\n"
    );
    let files: Vec<_> = fs::read_dir(&f.share)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(files, [Path::new(name).as_os_str()]);
}

#[test]
fn wayland_clipboard_round_trips_text_and_preserves_shared_data_on_failure() {
    let f = Fixture::new();
    f.helper("wl-copy", r#"/bin/cat > "$CLIPBOARD_FIXTURE/copied""#);
    f.helper(
        "wl-paste",
        r#"test "$*" = '--no-newline' || exit 2
/bin/cat "$CLIPBOARD_FIXTURE/local"
exit "${PASTE_EXIT:-0}""#,
    );
    let copy = || {
        f.clipboard("copy-clipboard", "x11")
            .env("WAYLAND_DISPLAY", "wayland-test")
            .output()
            .unwrap()
    };
    let missing = copy();
    assert_eq!(missing.status.code(), Some(1));
    assert_eq!(
        missing.stderr,
        b"Error: the shared clipboard is empty or has not been created yet.\n"
    );

    let local = f.source("local", "İçerik 🌱\nson satır");
    let paste = || {
        let mut command = f.clipboard("paste-clipboard", "x11");
        command.env("WAYLAND_DISPLAY", "wayland-test");
        command
    };
    let sent = paste().output().unwrap();
    assert!(sent.status.success(), "{:?}", sent.stderr);
    assert_eq!(sent.stdout, b"Local clipboard sent to Airdrop.\n");
    let shared = f.share.join(".clipboard.txt");
    let original = fs::read(&local).unwrap();
    assert_eq!(fs::read(&shared).unwrap(), original);
    assert_eq!(
        fs::metadata(&shared).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let copied = copy();
    assert!(copied.status.success(), "{:?}", copied.stderr);
    assert_eq!(
        copied.stdout,
        b"Shared clipboard copied to the local clipboard.\n"
    );
    let local_copy = f.root.path().join("copied");
    assert_eq!(fs::read(&local_copy).unwrap(), original);

    fs::write(&local, b"partial output").unwrap();
    let failed = paste().env("PASTE_EXIT", "7").output().unwrap();
    assert!(!failed.status.success());
    assert_eq!(fs::read(&shared).unwrap(), original);
    for (invalid, message) in [
        (vec![0xff], "Clipboard text must be UTF-8.\n"),
        (
            vec![b'x'; 1024 * 1024 + 1],
            "Clipboard text must be at most 1 MiB.\n",
        ),
    ] {
        fs::write(&local, invalid).unwrap();
        let rejected = paste().output().unwrap();
        assert_eq!(rejected.status.code(), Some(1));
        assert_eq!(rejected.stderr, message.as_bytes());
        assert_eq!(fs::read(&shared).unwrap(), original);
    }
    let marker = f.root.path().join("state/update-lock.json");
    fs::write(&marker, "{}").unwrap();
    fs::write(&local, []).unwrap();
    assert_eq!(
        paste().output().unwrap().stderr,
        b"Airdrop is updating. Try again shortly.\n"
    );
    assert_eq!(fs::read(&shared).unwrap(), original);
    fs::remove_file(marker).unwrap();

    assert!(paste().output().unwrap().status.success());
    assert!(fs::read(&shared).unwrap().is_empty());
    assert!(copy().status.success());
    assert!(fs::read(&local_copy).unwrap().is_empty());
}

#[test]
fn x11_clipboard_prefers_xclip_and_falls_back_to_xsel() {
    let f = Fixture::new();
    let xclip = f.helper(
        "xclip",
        r#"case "$*" in
    '-selection clipboard -o') printf 'xclip output' ;;
    '-selection clipboard -i') /bin/cat > "$CLIPBOARD_FIXTURE/xclip-copied" ;;
    *) exit 2 ;;
esac"#,
    );
    f.helper(
        "xsel",
        r#"case "$*" in
    '--clipboard --output') printf 'xsel output' ;;
    '--clipboard --input') /bin/cat > "$CLIPBOARD_FIXTURE/xsel-copied" ;;
    *) exit 2 ;;
esac"#,
    );
    let run = |action| {
        let output = f.clipboard(action, "x11").output().unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
    };
    run("paste-clipboard");
    run("copy-clipboard");
    assert_eq!(
        fs::read(f.root.path().join("xclip-copied")).unwrap(),
        b"xclip output"
    );
    fs::remove_file(xclip).unwrap();
    run("paste-clipboard");
    run("copy-clipboard");
    assert_eq!(
        fs::read(f.root.path().join("xsel-copied")).unwrap(),
        b"xsel output"
    );

    let no_session = f.clipboard("paste-clipboard", "").output().unwrap();
    assert_eq!(no_session.status.code(), Some(1));
    assert_eq!(
        no_session.stderr,
        b"Error: no Wayland or X11 session was detected.\n"
    );
}
