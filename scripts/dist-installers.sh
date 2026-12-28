#!/usr/bin/env bash
set -euo pipefail

# Both Linux builds must have checksums and a download path in the installer.
cd "${1:?global artifact directory}"
test -s keen-cli-installer.sh
sh -n keen-cli-installer.sh
grep -v '^$' sha256.sum | sha256sum --check --strict -
for archive in keen-cli-{aarch64,x86_64}-unknown-linux-musl.tar.xz; do
    if ! awk -v name="*$archive" '$2 == name {n++} END {exit n != 1}' sha256.sum; then
        echo "Missing release checksum for $archive" >&2
        exit 1
    fi
    grep -Fq "$archive" keen-cli-installer.sh
done

# Exercise the same unmanaged install as the container before the tag goes live.
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
HOME="$work" KEEN_CLI_DOWNLOAD_URL="file://$PWD" KEEN_CLI_UNMANAGED_INSTALL="$work/bin" sh keen-cli-installer.sh
"$work/bin/keen" --version
