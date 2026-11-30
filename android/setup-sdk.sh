#!/usr/bin/env bash
# Install the pinned Linux x86_64 SDK components in a user-owned build directory.
set -euo pipefail

output="$(realpath -m "${1:?Expected an Android SDK directory}")"
mkdir -p "$output"
stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT

fetch() {
  local asset="$1" digest="$2" extracted="$3" installed="$4"
  if [[ -d "$installed" ]]; then return; fi
  local archive="$stage/$asset"
  curl --fail --silent --show-error --location --retry 3 --proto '=https' \
    "https://dl.google.com/android/repository/$asset" --output "$archive"
  printf '%s  %s\n' "$digest" "$archive" | sha1sum --check
  unzip -q "$archive" -d "$stage"
  mkdir -p "$(dirname "$installed")"
  mv -- "$stage/$extracted" "$installed"
  rm -- "$archive"
}

fetch platform-35_r02.zip 0bb560a90a7a2cbd0dd8348224d518b638fe7949 android-35 "$output/platforms/android-35"
fetch build-tools_r35_linux.zip 2cfaa0bbb2336e9ec18ed3ecea84fa2e2af607bc android-15 "$output/build-tools/35.0.0"
fetch android-ndk-r28c-linux.zip a7b54a5de87fecd125a17d54f73c446199e72a64 android-ndk-r28c "$output/ndk/28.2.13676358"
