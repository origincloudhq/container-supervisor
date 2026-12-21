#!/usr/bin/env bash
#
# Builds everything a release carries into <out-dir>, from the checkout it
# lives in: the binary, the Debian package, and SHA256SUMS over both.
#
#   release/assemble.sh <out-dir>
#
# <out-dir> is emptied first. SOURCE_DATE_EPOCH is the last commit's time
# unless the caller sets it. Used by the release workflow and by
# release/check-reproducible.sh, which runs it twice.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly ROOT

fail() { printf '::error::%s\n' "$*" >&2; exit 1; }

[[ $# -eq 1 ]] || fail "usage: $0 <out-dir>"
readonly OUT_DIR="$1"

manifest_version="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\(.*\)"[[:space:]]*$/\1/p' "${ROOT}/Cargo.toml" | head -1)"
[[ -n "${manifest_version}" ]] || fail "Cargo.toml has no package version"

SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "${ROOT}" log -1 --format=%ct)}"
export SOURCE_DATE_EPOCH

rm -rf "${OUT_DIR}"
mkdir -p "${OUT_DIR}"
"${ROOT}/release/build.sh" "${OUT_DIR}"
"${ROOT}/release/deb.sh" "${manifest_version}" "${OUT_DIR}/origin-container-supervisor" "${OUT_DIR}" >/dev/null
( cd "${OUT_DIR}" && sha256sum -- * | LC_ALL=C sort -k2 > SHA256SUMS.tmp && mv SHA256SUMS.tmp SHA256SUMS )
