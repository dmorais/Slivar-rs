#!/usr/bin/env bash
# Build a statically linked Linux binary: no shared libraries, so it runs on
# any x86-64 or arm64 Linux with kernel 3.2 or newer (clusters included).
#
#   scripts/build-static.sh            # build
#   scripts/build-static.sh --test     # build, then run the test suite on it
#
# Needs a Rust toolchain, a C compiler and the static C library (libc6-dev on
# Debian and Ubuntu, glibc-static on RHEL and Rocky). The result is
# dist/slivar-rs-<version>-<arch>-linux.
set -euo pipefail
cd "$(dirname "$0")/.."
target="$(rustc -vV | sed -n 's/^host: //p')"
case "$target" in *-linux-gnu) ;; *) echo "this script builds on Linux with glibc (host is $target)" >&2; exit 1 ;; esac
export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static"
dir="${CARGO_TARGET_DIR:-target}/static"
cargo build --release --locked --target "$target" --target-dir "$dir"
if [ "${1:-}" = "--test" ]; then
    cargo test --release --locked --target "$target" --target-dir "$dir"
fi
bin="$dir/$target/release/slivar-rs"
if ldd "$bin" 2>&1 | grep -q '=>'; then
    echo "the binary still needs shared libraries:" >&2; ldd "$bin" >&2; exit 1
fi
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
mkdir -p dist
out="dist/slivar-rs-$version-${target%%-*}-linux"
cp "$bin" "$out"
strip "$out" 2>/dev/null || true
(cd dist && sha256sum "$(basename "$out")" > "$(basename "$out").sha256")
echo "$out"
