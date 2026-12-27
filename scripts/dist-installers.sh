#!/usr/bin/env bash
set -euo pipefail

# Native smoke checks exercise each archive. The global dist job must also
# publish their checksums and both installers before the release can go live.
cd "${1:?global artifact directory}"
test -s keen-cli-installer.sh
test -s keen-cli-installer.ps1
sh -n keen-cli-installer.sh
sha256sum --check --strict sha256.sum
for archive in keen-cli-{aarch64,x86_64}-{apple-darwin,unknown-linux-musl}.tar.xz \
               keen-cli-x86_64-pc-windows-msvc.zip; do
    if ! awk -v name="*$archive" '$2 == name {n++} END {exit n != 1}' sha256.sum; then
        echo "Missing release checksum for $archive" >&2
        exit 1
    fi
    case $archive in
        *.zip) grep -Fq "$archive" keen-cli-installer.ps1 ;;
        *) grep -Fq "$archive" keen-cli-installer.sh ;;
    esac
done
