#!/bin/sh
# Build peermux for the hosts `peermux install` may meet, into dist/ (or the
# directory given), named peermux-<uname -s>-<arch>. `peermux install` picks
# the right one from there by itself.
#
# The Linux binaries are static (musl) and linked with the linker that comes
# with Rust, so no cross toolchain is needed; only the targets:
#   rustup target add aarch64-unknown-linux-musl x86_64-unknown-linux-musl
set -eu
cd "$(dirname "$0")/.."
out=${1:-dist}
mkdir -p "$out"

build() { # <rust target> <name in dist>
  var=CARGO_TARGET_$(echo "$1" | tr 'a-z-' 'A-Z_')_LINKER
  case $1 in
    *-linux-musl) env "$var=rust-lld" cargo build --release --target "$1" ;;
    *) cargo build --release --target "$1" ;;
  esac
  cp "target/$1/release/peermux" "$out/$2"
  echo "$out/$2"
}

installed=$(rustup target list --installed)
have() { echo "$installed" | grep -qx "$1"; }

build aarch64-unknown-linux-musl peermux-Linux-arm64
build x86_64-unknown-linux-musl peermux-Linux-x86_64
# The Mac builds need Apple's linker, so only on a Mac.
if [ "$(uname -s)" = Darwin ]; then
  for pair in aarch64-apple-darwin:arm64 x86_64-apple-darwin:x86_64; do
    if have "${pair%%:*}"; then build "${pair%%:*}" "peermux-Darwin-${pair##*:}"; fi
  done
fi
