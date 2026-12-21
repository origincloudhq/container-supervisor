#!/usr/bin/env bash
#
# Builds the Debian package origin-container-supervisor_<version>_amd64.deb
# from the release binary:
#
#   release/deb.sh <version> <binary> <out-dir>
#
# <version> is Cargo.toml's, X.Y.Z or X.Y.Z-<suffix>. The suffix goes behind
# Debian's `~`, so that a prerelease sorts before its release: 1.2.0-rc.1 is
# packaged as 1.2.0~rc.1.
#
# The package holds the binary in /usr/bin, the systemd unit in
# /usr/lib/systemd/system and the licence as
# /usr/share/doc/origin-container-supervisor/copyright, with DEBIAN/md5sums
# over them. It has no maintainer scripts: it doesn't enable the unit, the
# container OS image does that with a systemd preset.
#
# It is reproducible: fixed modification times (SOURCE_DATE_EPOCH, by default
# the last commit's time), root-owned, xz. A version in the package archive is
# immutable, so a rerun of a release has to rebuild the same bytes.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly ROOT
readonly PACKAGE=origin-container-supervisor
readonly ARCH=amd64

fail() { printf '::error::%s\n' "$*" >&2; exit 1; }

[[ $# -eq 3 ]] || fail "usage: $0 <version> <binary> <out-dir>"
readonly CARGO_VERSION="$1" BINARY="$2" OUT_DIR="$3"
[[ "${CARGO_VERSION}" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z]+(\.[0-9A-Za-z]+)*)?$ ]] \
  || fail "'${CARGO_VERSION}' isn't X.Y.Z or X.Y.Z-<suffix>"
readonly VERSION="${CARGO_VERSION/-/\~}"
[[ -f "${BINARY}" ]] || fail "${BINARY} doesn't exist"
command -v dpkg-deb >/dev/null || fail "dpkg-deb is required"

epoch="${SOURCE_DATE_EPOCH:-$(git -C "${ROOT}" log -1 --format=%ct)}"
work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT
root="${work}/root"
mkdir -p "${root}/DEBIAN" "${root}/usr/bin" "${root}/usr/lib/systemd/system" \
  "${root}/usr/share/doc/${PACKAGE}" "${OUT_DIR}"

install -m 0755 "${BINARY}" "${root}/usr/bin/${PACKAGE}"
install -m 0644 "${ROOT}/packaging/${PACKAGE}.service" "${root}/usr/lib/systemd/system/${PACKAGE}.service"
install -m 0644 "${ROOT}/LICENSE" "${root}/usr/share/doc/${PACKAGE}/copyright"

# Installed-Size, in KiB, from the files' sizes alone: a directory's size
# depends on the filesystem it was built on.
size="$(find "${root}/usr" -type f -printf '%s\n' | awk '{ kib += int(($1 + 1023) / 1024) } END { print kib }')"
cat > "${root}/DEBIAN/control" <<CONTROL
Package: ${PACKAGE}
Version: ${VERSION}
Architecture: ${ARCH}
Maintainer: Origin Cloud <release@origincloud.eu>
Installed-Size: ${size}
Section: admin
Priority: optional
Homepage: https://github.com/origincloudhq/container-supervisor
Description: Runs the one container of an Origin Cloud container OS instance
 Reads the instance's image configuration from the metadata service, prepares
 what the container needs, runs it through containerd and keeps it running.
 .
 The package installs the systemd unit origin-container-supervisor.service but
 does not enable it; the container OS image does.
CONTROL
( cd "${root}" && find usr -type f | LC_ALL=C sort | xargs md5sum ) > "${root}/DEBIAN/md5sums"
chmod 0644 "${root}/DEBIAN/md5sums" "${root}/DEBIAN/control"

# Directories are 0755 whatever the caller's umask, so the bytes don't depend
# on who builds.
find "${root}" -type d -exec chmod 0755 {} +
find "${root}" -exec touch -h -d "@${epoch}" {} +
deb="${OUT_DIR}/${PACKAGE}_${VERSION}_${ARCH}.deb"
SOURCE_DATE_EPOCH="${epoch}" dpkg-deb --root-owner-group -Zxz --build "${root}" "${deb}" >/dev/null
printf '%s\n' "${deb}"
