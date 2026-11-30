#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
archive="$(realpath "${1:?Expected a Rust desktop archive}")"
output="$(realpath -m "${2:?Expected a Flatpak candidate directory}")"
revision="${3:?Expected a repository revision}"
[[ "$revision" =~ ^[1-9][0-9]*$ ]]
[[ "$(uname -m)" == x86_64 ]]
source_commit="$(git rev-parse HEAD)"

app=io.github.fluffydisk.airdrop-linux
arch=x86_64
branch=stable
runtime=26.08
ref="app/$app/$arch/$branch"
stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT
build="$stage/build"
flatpak build-init --arch="$arch" --base=org.electronjs.Electron2.BaseApp --base-version="$runtime" \
  "$build" "$app" org.freedesktop.Sdk org.freedesktop.Platform "$runtime"

tar -xzf "$archive" -C "$stage"
bundle="$stage/airdrop-linux-rust"
version="$("$bundle/bin/airdrop-desktop" --version)"
version="${version#airdrop-desktop }"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
payload="$build/files/lib/airdrop-workspace"
mkdir -p "$payload" "$build/files/bin"
cp -a "$bundle/bin/." "$payload/"
classic="$payload/classic"
rm -- "$classic/chrome-sandbox"
mv -- "$classic/electron" "$classic/electron-runtime"
cat > "$classic/electron" <<'SH'
#!/bin/sh
exec /app/bin/zypak-wrapper /app/lib/airdrop-workspace/classic/electron-runtime "$@"
SH
cat > "$build/files/bin/airdrop-desktop" <<'SH'
#!/bin/sh
exec /app/lib/airdrop-workspace/airdrop-desktop "$@"
SH
chmod 755 "$classic/electron" "$build/files/bin/airdrop-desktop"
cc -Wall -Wextra -Werror packaging/flatpak/update-portal.c -o "$build/files/bin/airdrop-update-portal" \
  $(pkg-config --cflags --libs gio-2.0)
install -Dm644 "packaging/flatpak/$app.desktop" "$build/files/share/applications/$app.desktop"
install -Dm644 "packaging/flatpak/$app.metainfo.xml" "$build/files/share/metainfo/$app.metainfo.xml"
install -Dm644 packaging/classic-desktop/icon-192.png "$build/files/share/icons/hicolor/192x192/apps/$app.png"
licenses="$build/files/share/licenses/$app"
install -Dm644 "$bundle/LICENSE" "$licenses/LICENSE"
cp -a "$bundle/licenses/." "$licenses/"
install -Dm644 "$classic/LICENSE" "$licenses/electron/LICENSE"
install -Dm644 "$classic/LICENSES.chromium.html" "$licenses/electron/LICENSES.chromium.html"
marker="$build/files/share/airdrop-linux/distribution.json"
mkdir -p "$(dirname "$marker")"
jq -n --arg app_id "$app" --arg version "$version" --arg arch "$arch" \
  --arg branch "$branch" --arg source_commit "$source_commit" --argjson revision "$revision" \
  '{source:"flatpak",$app_id,$version,$arch,$branch,$source_commit,$revision}' > "$marker"

flatpak build-finish --command=airdrop-desktop --share=ipc --share=network \
  --socket=wayland --socket=fallback-x11 --device=dri --env=GTK_USE_PORTAL=1 "$build"
mkdir -p "$output"
flatpak build-export --arch="$arch" "$output/repo" "$build" "$branch"
ostree --repo="$output/repo" fsck
commit="$(ostree --repo="$output/repo" rev-parse "$ref")"
jq --arg commit "$commit" --arg build_run "${GITHUB_RUN_ID:-local}" \
  '. + {$commit,$build_run}' "$marker" > "$output/candidate.json"
