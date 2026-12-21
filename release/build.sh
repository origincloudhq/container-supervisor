#!/usr/bin/env bash
#
# Builds the release binary, static and reproducible:
#
#   release/build.sh <out-dir>
#
# leaves <out-dir>/origin-container-supervisor. Two builds of one commit give
# byte-identical binaries, wherever the repository is checked out and whoever
# builds:
#   - the compiler is the one rust-toolchain.toml pins, the dependencies are
#     those of Cargo.lock (--locked);
#   - the paths of the checkout, of Cargo's home and of the toolchain are
#     remapped, so none of them ends up in the binary;
#   - no build id is written, and the profile (Cargo.toml) strips symbols;
#   - SOURCE_DATE_EPOCH is the last commit's time unless the caller sets it.
#
# The target is x86_64-unknown-linux-musl: a static binary, which runs on the
# container OS (Debian 13) without depending on its libc, and inside any
# container as the launcher of secret env values. TARGET overrides it, for a
# build on a host without that target installed.
#
# ring, the TLS library's cryptography, compiles C and assembly: the build
# needs musl-gcc (Debian: musl-tools). The bytes depend on that compiler's
# version; releases are built with the one of the release workflow's runner.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly ROOT
readonly BIN=origin-container-supervisor
readonly TARGET="${TARGET:-x86_64-unknown-linux-musl}"

fail() { printf '::error::%s\n' "$*" >&2; exit 1; }

[[ $# -eq 1 ]] || fail "usage: $0 <out-dir>"
readonly OUT_DIR="$1"
command -v cargo >/dev/null || fail "cargo is required"

SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "${ROOT}" log -1 --format=%ct)}"
export SOURCE_DATE_EPOCH

cargo_home="${CARGO_HOME:-${HOME}/.cargo}"
sysroot="$(cd "${ROOT}" && rustc --print sysroot)"

flags=(
  "--remap-path-prefix=${ROOT}=/build"
  "--remap-path-prefix=${cargo_home}=/cargo"
  "--remap-path-prefix=${sysroot}=/rust"
  "-C" "link-arg=-Wl,--build-id=none"
  "-C" "target-feature=+crt-static"
)
# Not appended to a RUSTFLAGS of the caller's: that would make the bytes
# depend on the caller.
RUSTFLAGS="${flags[*]}"
export RUSTFLAGS
# The same remapping for the C that ring compiles.
CFLAGS="-ffile-prefix-map=${ROOT}=/build -ffile-prefix-map=${cargo_home}=/cargo"
export CFLAGS

cd "${ROOT}"
cargo build --locked --release --target-dir target --target "${TARGET}" --bin "${BIN}"

mkdir -p "${OUT_DIR}"
install -m 0755 "target/${TARGET}/release/${BIN}" "${OUT_DIR}/${BIN}"
