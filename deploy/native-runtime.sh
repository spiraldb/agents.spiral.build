#!/usr/bin/env bash
# Download and verify the libspiral archive that spiral-sdk's `embedded` feature links, for the SDK
# release Cargo.lock pins and TARGET (the host's by default), into CACHE_DIR (by default the cache
# the SDK's build script reads). It runs the SDK's own setup script, which checks the archive
# against the checksum the release pins. Usage: deploy/native-runtime.sh [TARGET] [CACHE_DIR]
set -euo pipefail
cd "$(dirname "$0")/.."
target=${1:-$(rustc -vV | sed -n 's/^host: //p')}
read -r version checksum < <(
  awk '$0 == "name = \"spiral-sdk\"" { found = 1 } found && $1 == "version" { version = $3 }
       found && $1 == "checksum" { print version, $3; exit }' Cargo.lock | tr -d '"'
)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl -fsSL -o "$work/sdk.crate" "https://static.crates.io/crates/spiral-sdk/spiral-sdk-$version.crate"
echo "$checksum  $work/sdk.crate" | shasum -a 256 -c - >/dev/null
crate="spiral-sdk-$version"
tar -xzf "$work/sdk.crate" -C "$work" "$crate/scripts/setup-native-runtime.py" "$crate/native-runtime.json"
# The setup script reads the release record two directories above itself, where the SDK's
# repository keeps it; the crate keeps it beside `scripts/`. Give it that layout.
mkdir -p "$work/release/sdk/scripts"
mv "$work/$crate/scripts/setup-native-runtime.py" "$work/release/sdk/scripts/"
mv "$work/$crate/native-runtime.json" "$work/release/"
python3 -I "$work/release/sdk/scripts/setup-native-runtime.py" --target "$target" ${2:+--cache-dir "$2"}
