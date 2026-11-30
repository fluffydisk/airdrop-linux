#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
architecture="$(uname -m)"
case "$architecture" in
  x86_64)
    electron_arch=x64
    electron_sha=d2f9319dc81d6786c684a80f63d728421761f55a27a3ae3bd373250f0f40fdca
    go_arch=amd64
    go_sha=65efbc80fdc1fa2cd2631cad5b481777a68e8725f34e89f50fc6ac714e379b40
    ;;
  aarch64)
    electron_arch=arm64
    electron_sha=17c7e2740c397957255d2eda16f8f9042230f84ffb458400a9cc14f9e0dd6879
    go_arch=arm64
    go_sha=a06e99309dbcbdca1a8ccd2282c3ee146e55930886e26b4f1193269587165f49
    ;;
  *) printf 'Unsupported Linux architecture\n' >&2; exit 1 ;;
esac

output="${1:-$PWD/release/rust-desktop}"
mkdir -p "$output" .cache/go-toolchain
output="$(cd "$output" && pwd)"
staging="$(mktemp -d)"
archive_tmp=
trap 'if [[ -n "$archive_tmp" ]]; then rm -- "$archive_tmp"; fi; rm -r -- "$staging"' EXIT
bundle="$staging/airdrop-linux-rust"
mkdir -p "$bundle/bin" "$bundle/licenses/go" "$bundle/licenses/tsnet"

fetch_verified() (
  url="$1"
  sha="$2"
  destination="$3"
  if [[ ! -f "$destination" ]]; then
    temporary="$(mktemp "${destination}.XXXXXX")"
    trap 'rm -f -- "$temporary"' EXIT
    curl --fail --location --retry 3 --proto '=https' "$url" --output "$temporary"
    printf '%s  %s\n' "$sha" "$temporary" | sha256sum --check --status
    mv -f -- "$temporary" "$destination"
  fi
  printf '%s  %s\n' "$sha" "$destination" | sha256sum --check
)

electron_version=44.10.2
electron_zip="electron-v$electron_version-linux-$electron_arch.zip"
fetch_verified "https://github.com/electron/electron/releases/download/v$electron_version/$electron_zip" \
  "$electron_sha" ".cache/$electron_zip"
classic="$bundle/bin/classic"
unzip -q ".cache/$electron_zip" -d "$classic"
mkdir -p "$classic/resources/app"
cp packaging/classic-desktop/* "$classic/resources/app/"

go_version=1.27.3
go_cache="$PWD/.cache/go-toolchain/$electron_arch"
fetch_verified "https://go.dev/dl/go$go_version.linux-$go_arch.tar.gz" "$go_sha" "$go_cache.tar.gz"
if [[ ! -x "$go_cache/go/bin/go" ]]; then
  go_staging="$(mktemp -d "$PWD/.cache/go-toolchain/.extract.XXXXXX")"
  tar -xzf "$go_cache.tar.gz" -C "$go_staging"
  if ! mv -T -- "$go_staging" "$go_cache"; then
    rm -r -- "$go_staging"
    test -x "$go_cache/go/bin/go"
  fi
fi
install -m 644 "$go_cache/go/LICENSE" "$bundle/licenses/go/LICENSE"
(
  cd network/tsnet
  export GOTOOLCHAIN=local CGO_ENABLED=0 GOOS=linux GOARCH="$go_arch"
  go="$go_cache/go/bin/go"
  "$go" mod download
  "$go" mod verify
  "$go" build -mod=readonly -buildvcs=false -trimpath \
    -ldflags='-s -w -X tailscale.com/version.longStamp=1.104.2-airdrop -X tailscale.com/version.shortStamp=1.104.2' \
    -o "$bundle/bin/airdrop-tsnet" .
  "$go" list -m -f '{{.Path}}|{{.Dir}}' all |
    while IFS='|' read -r module directory; do
      [[ -n "$directory" ]] || continue
      destination="$bundle/licenses/tsnet/${module//[^a-zA-Z0-9_.-]/_}"
      find "$directory" -maxdepth 1 -type f \( -iname 'license*' -o -iname 'copying*' \
        -o -iname 'notice*' -o -iname 'patents*' \) -exec install -D -m 644 -t "$destination" {} +
    done
)

cargo build --locked --release --features desktop --bin airdrop-desktop
install -m 755 "${CARGO_TARGET_DIR:-target}/release/airdrop-desktop" "$bundle/bin/airdrop-desktop"

cargo metadata --locked --format-version 1 --features desktop --filter-platform "$(rustc --print host-tuple)" |
  python3 scripts/bundle-rust-licenses.py "$bundle/licenses/rust"
install -m 644 LICENSE "$bundle/LICENSE"
install -m 644 docs/rust-desktop-tr.md "$bundle/README.md"

archive="$output/airdrop-linux-rust-$architecture.tar.gz"
archive_tmp="$(mktemp "$output/.airdrop-rust.XXXXXX")"
tar -czf "$archive_tmp" -C "$staging" airdrop-linux-rust
chmod 644 "$archive_tmp"
mv -f -- "$archive_tmp" "$archive"
archive_tmp=
printf '%s\n' "$archive"
