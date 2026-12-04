#!/bin/sh
# Build the web UI into a directory for `goldboot-registry --web-dir`.
#
# Needs the wasm32-unknown-unknown Rust target and a wasm-bindgen CLI of the
# same version as the wasm-bindgen crate in Cargo.lock.
#
# Usage: goldboot-registry-web/build.sh [OUT_DIR]   (default: target/web)
set -eu

cd "$(dirname "$0")/.."
out=${1:-target/web}

# The workspace's release profile strips, which drops the section wasm-bindgen
# reads the enabled wasm features from
CARGO_PROFILE_RELEASE_STRIP=false \
	cargo build --release --target wasm32-unknown-unknown -p goldboot-registry-web
mkdir -p "$out"
wasm-bindgen --target web --no-typescript --out-dir "$out" \
	target/wasm32-unknown-unknown/release/goldboot_registry_web.wasm
cp goldboot-registry-web/index.html "$out/"
echo "Web UI written to $out"
