#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
sdk="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
platform="${ANDROID_PLATFORM_JAR:-$sdk/platforms/android-35/android.jar}"
tools="${ANDROID_BUILD_TOOLS:-$sdk/build-tools/35.0.0}"
ndk="${ANDROID_NDK_HOME:-$sdk/ndk/28.2.13676358}"
llvm="$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin"
go="${GO_BIN:-go}"
: "${JAVA_HOME:?Set JAVA_HOME to a Java 21 JDK}"
export PATH="$JAVA_HOME/bin:$PATH"
test -f "$platform"
test -x "$llvm/aarch64-linux-android26-clang"
test -x "$tools/aapt2"

destination="$(realpath -m "${1:-release/android/airdrop-android-0.1.0.apk}")"
signing="${AIRDROP_ANDROID_KEYSTORE:-$root/.cache/android/preview.jks}"
stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT
mkdir -p "$stage"/{generated,classes,dex,lib/arm64-v8a,lib/x86_64,assets/licenses}
mkdir -p "$(dirname "$destination")" "$(dirname "$signing")"

(
  cd network/tsnet
  export GOTOOLCHAIN=local CGO_ENABLED=1 GOOS=android
  flags='-s -w -X tailscale.com/version.longStamp=1.104.2-airdrop -X tailscale.com/version.shortStamp=1.104.2'
  GOARCH=arm64 CC="$llvm/aarch64-linux-android26-clang" "$go" build -mod=readonly \
    -buildmode=c-shared -trimpath -ldflags="$flags" -o "$stage/lib/arm64-v8a/libairdrop.so" ./androidbridge
  GOARCH=amd64 CC="$llvm/x86_64-linux-android26-clang" "$go" build -mod=readonly \
    -buildmode=c-shared -trimpath -ldflags="$flags" -o "$stage/lib/x86_64/libairdrop.so" ./androidbridge
  install -m 644 "$("$go" env GOROOT)/LICENSE" "$stage/assets/licenses/Go.txt"
  "$go" list -m -f '{{.Path}}|{{.Dir}}' all |
    while IFS='|' read -r module directory; do
      [[ -n "$directory" ]] || continue
      destination="$stage/assets/licenses/${module//[^a-zA-Z0-9_.-]/_}"
      find "$directory" -maxdepth 1 -type f \( -iname 'license*' -o -iname 'copying*' \
        -o -iname 'notice*' -o -iname 'patents*' \) -exec install -D -m 644 -t "$destination" {} +
    done
)
install -m 644 LICENSE "$stage/assets/licenses/Airdrop.txt"

"$tools/aapt2" compile --dir android/res -o "$stage/resources.zip"
"$tools/aapt2" link -I "$platform" --manifest android/AndroidManifest.xml --java "$stage/generated" \
  -A "$stage/assets" -o "$stage/base.apk" "$stage/resources.zip"
mapfile -d '' sources < <(find android/src "$stage/generated" -name '*.java' -print0)
javac --release 11 -classpath "$platform" -d "$stage/classes" "${sources[@]}"
(cd "$stage/classes" && jar cf "$stage/classes.jar" .)
"$tools/d8" --release --min-api 26 --lib "$platform" --output "$stage/dex" "$stage/classes.jar"
(
  cd "$stage/dex"
  zip -q "$stage/base.apk" classes.dex
)
(
  cd "$stage"
  zip -q -0 base.apk lib/arm64-v8a/libairdrop.so lib/x86_64/libairdrop.so
)
"$tools/zipalign" -P 16 -f 4 "$stage/base.apk" "$stage/aligned.apk"

if [[ ! -f "$signing" && -z "${AIRDROP_ANDROID_KEYSTORE:-}" ]]; then
  (umask 077; keytool -genkeypair -keystore "$signing" -storetype PKCS12 \
    -storepass android -keypass android -alias airdrop-preview -dname 'CN=Airdrop Android Preview' \
    -keyalg RSA -keysize 3072 -validity 3650 -noprompt)
fi
test -f "$signing"
export AIRDROP_ANDROID_KEYSTORE_PASSWORD="${AIRDROP_ANDROID_KEYSTORE_PASSWORD:-android}"
"$tools/apksigner" sign --ks "$signing" --ks-key-alias "${AIRDROP_ANDROID_KEY_ALIAS:-airdrop-preview}" \
  --ks-pass env:AIRDROP_ANDROID_KEYSTORE_PASSWORD --out "$stage/signed.apk" "$stage/aligned.apk"
"$tools/apksigner" verify --verbose --print-certs "$stage/signed.apk"
"$tools/zipalign" -c -P 16 4 "$stage/signed.apk"
install -m 644 "$stage/signed.apk" "$destination"
printf '%s\n' "$destination"
