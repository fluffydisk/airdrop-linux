# Airdrop for Linux

Share files and clipboard text across your Tailscale network. The Linux desktop app bundles its own Tailscale client. Its workspace brings file import and the device connection together on the Transfer tab.

## Download

Download the Linux archive for **x86_64** or **aarch64** from [GitHub Releases](https://github.com/fluffydisk/airdrop-linux/releases/latest). Extract it and run `airdrop-linux-rust/bin/airdrop-desktop` in a graphical Linux session. The release includes SHA-256 checksums for both archives.

1. In **Settings**, select **Connect Tailscale** and finish sign-in in the browser.
2. Copy the workspace link and open it from another device on the same tailnet. The direct IP link is available when you need to connect without MagicDNS.
3. Drop files into the workspace, paste files or images with **Ctrl+V**, or use **Choose files**. Drag a file from **Files** into an application that accepts file drops.
4. Open **Clipboard** to send or receive text. Press **Share text** to publish your edits to the workspace.

The Rust releases use their own data directory. Files and settings from the Rust preview carry over when the app uses the same directory. For the 1.x desktop app, copy any files you want into the new shared folder. Distribution information for the previous generation is available from its [v1.10.3 release](https://github.com/fluffydisk/airdrop-linux/releases/tag/v1.10.3).

## Development

```sh
cargo test --locked --features desktop
bash scripts/package-rust-desktop.sh
```

Rust runs the desktop controller, storage, clipboard, and HTTP workspace. The packaged desktop window uses a small Electron shell for the desktop UI and the system clipboard and drag-and-drop APIs. The app connects to Tailscale through the bundled Go `tsnet` helper. See the [Linux guide](docs/rust-desktop-tr.md) and [product roadmap](PRODUCT.md).
