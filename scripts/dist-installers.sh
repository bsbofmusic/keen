#!/usr/bin/env bash
set -euo pipefail

# Both Linux builds must have checksums and a download path in the installer.
cd "${1:?global artifact directory}"
test -s keen-cli-installer.sh
sh -n keen-cli-installer.sh
sha256sum --check --strict sha256.sum
for archive in keen-cli-{aarch64,x86_64}-unknown-linux-musl.tar.xz; do
    if ! awk -v name="*$archive" '$2 == name {n++} END {exit n != 1}' sha256.sum; then
        echo "Missing release checksum for $archive" >&2
        exit 1
    fi
    grep -Fq "$archive" keen-cli-installer.sh
done
