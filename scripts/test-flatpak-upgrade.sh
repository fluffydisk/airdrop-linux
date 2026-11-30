#!/usr/bin/env bash
# Install and update the same app ref with a disposable signing key.
set -euo pipefail

candidate="$(realpath "${1:?Expected a candidate directory}")"
baseline="$(realpath "${2:?Expected the authenticated previous bundle}")"
app=io.github.fluffydisk.airdrop-linux
ref="app/$app/x86_64/stable"
stage="$(mktemp -d)"
export GNUPGHOME="$stage/gnupg"
mkdir -m 700 "$GNUPGHOME"
trap 'gpgconf --kill gpg-agent || true; rm -rf -- "$stage"' EXIT

gpg --batch --pinentry-mode loopback --passphrase '' --quick-generate-key \
  'Airdrop Flatpak test <flatpak@example.invalid>' ed25519 sign 1d
fingerprint="$(gpg --with-colons --list-secret-keys | awk -F: '$1=="fpr" && !key {key=$10} END {print key}')"
gpg --batch --export "$fingerprint" > "$stage/test.gpg"
sign=(--gpg-sign="$fingerprint" --gpg-homedir="$GNUPGHOME")
repo="$stage/repo"
ostree --repo="$repo" init --mode=archive
flatpak build-import-bundle "${sign[@]}" "$repo" "$baseline"
flatpak build-update-repo "${sign[@]}" "$repo"
flatpak remote-add --user --gpg-import="$stage/test.gpg" airdrop-test "file://$repo"
flatpak install --user --noninteractive --no-deps airdrop-test "$ref"
previous="$(flatpak info --user --show-commit "$ref")"

data="$HOME/.var/app/$app/data/airdrop"
mkdir -p "$data/files"
printf 'Existing file\n' > "$data/files/keep.txt"
printf 'Existing clipboard\n' > "$data/files/.clipboard.txt"

flatpak build-commit-from --src-repo="$candidate/repo" --src-ref="$ref" \
  --force --timestamp=NOW --no-update-summary "${sign[@]}" "$repo" "$ref"
flatpak build-update-repo "${sign[@]}" "$repo"
flatpak update --user --noninteractive "$ref"
current="$(flatpak info --user --show-commit "$ref")"
test "$current" != "$previous"
test "$current" = "$(ostree --repo="$repo" rev-parse "$ref")"
test "$(flatpak info --user --show-origin "$ref")" = airdrop-test
version="$(jq -er .version "$candidate/candidate.json")"
test "$(flatpak run --user "$app" --version)" = "airdrop-desktop $version"
test "$(cat "$data/files/keep.txt")" = 'Existing file'
test "$(cat "$data/files/.clipboard.txt")" = 'Existing clipboard'

xvfb-run -a bash -s "$app" <<'SH'
set -euo pipefail
app="$1"
flatpak run --user "$app" > "${RUNNER_TEMP:-/tmp}/airdrop-flatpak-desktop.log" 2>&1 &
process=$!
trap 'flatpak kill "$app" || true; wait "$process" || true; cat "${RUNNER_TEMP:-/tmp}/airdrop-flatpak-desktop.log"' EXIT
timeout 35s xdotool search --sync --onlyvisible --name '^Airdrop · Send files$'
SH
test -f "$data/workspace.lock"
test "$(cat "$data/files/keep.txt")" = 'Existing file'
test "$(cat "$data/files/.clipboard.txt")" = 'Existing clipboard'
