#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
case "$(uname -m)" in
  x86_64) architecture=x86_64 ;;
  aarch64) architecture=aarch64 ;;
  *) printf 'Unsupported Linux architecture\n' >&2; exit 1 ;;
esac

output="${1:-$PWD/release/rust-desktop}"
mkdir -p "$output"
output="$(cd "$output" && pwd)"
staging="$(mktemp -d)"
archive_tmp=
trap 'if [[ -n "$archive_tmp" ]]; then rm -- "$archive_tmp"; fi; rm -r -- "$staging"' EXIT
bundle="$staging/airdrop-linux-rust"
mkdir -p "$bundle/bin"

cargo build --locked --release --features desktop --bin airdrop-desktop
install -m 755 "${CARGO_TARGET_DIR:-target}/release/airdrop-desktop" "$bundle/bin/airdrop-desktop"
case "$architecture" in
  x86_64) electron_arch=x64 ;;
  aarch64) electron_arch=arm64 ;;
esac
electron_version="$(node -p 'require("./desktop/package-lock.json").packages["node_modules/electron"].version')"
electron_zip="$PWD/.cache/electron-v$electron_version-linux-$electron_arch.zip"
classic="$bundle/bin/classic"
mkdir -p "$classic"
if [[ -f "$electron_zip" ]]; then
  unzip -q "$electron_zip" -d "$classic"
else
  npm ci --prefix desktop
  electron_binary="$(node -p 'require("./desktop/node_modules/electron")')"
  cp -R "$(dirname "$electron_binary")/." "$classic/"
fi
mkdir -p "$classic/resources/app"
cp packaging/classic-desktop/* "$classic/resources/app/"
install -m 644 ui/icon-192.png "$classic/resources/app/icon-192.png"
node -e 'require("./scripts/build-tsnet").build({target: process.argv[1]}).catch(error => {
  console.error(error.message); process.exitCode = 1;
})' "$bundle/bin/airdrop-tsnet"
cargo metadata --locked --format-version 1 --features desktop --filter-platform "$(rustc --print host-tuple)" |
  node -e '
    const fs = require("node:fs");
    const path = require("node:path");
    const destination = process.argv[1];
    for (const crate of JSON.parse(fs.readFileSync(0, "utf8")).packages) {
      if (!crate.source) continue;
      const source = path.dirname(crate.manifest_path);
      const output = path.join(destination, crate.name + "-" + crate.version);
      const copies = fs.readdirSync(source, { withFileTypes: true })
        .filter(entry => entry.isFile() && /^(license|licence|copying|notice|copyright|unlicense)/i.test(entry.name))
        .map(entry => path.join(source, entry.name));
      if (crate.license_file) copies.push(path.resolve(source, crate.license_file));
      if (crate.name === "epaint_default_fonts") {
        const fonts = path.join(source, "fonts");
        for (const file of fs.readdirSync(fonts).filter(name => name.endsWith(".txt"))) {
          copies.push(path.join(fonts, file));
        }
      }
      if (!copies.length) continue;
      fs.mkdirSync(output, { recursive: true });
      for (const file of copies) fs.copyFileSync(file, path.join(output, path.basename(file)));
    }
  ' "$bundle/licenses/rust"
install -m 644 LICENSE "$bundle/LICENSE"
install -m 644 docs/rust-desktop-tr.md "$bundle/README.md"

archive="$output/airdrop-linux-rust-$architecture.tar.gz"
archive_tmp="$(mktemp "$output/.airdrop-rust.XXXXXX")"
tar -czf "$archive_tmp" -C "$staging" airdrop-linux-rust
chmod 644 "$archive_tmp"
mv -f -- "$archive_tmp" "$archive"
archive_tmp=
printf '%s\n' "$archive"
