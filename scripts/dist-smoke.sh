#!/usr/bin/env bash
set -euo pipefail

asset_prefix=$1
target=$2
version=$3
asset_dir=$(dirname -- "$asset_prefix")
asset_stem=$(basename -- "$asset_prefix")
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

test "$target" = "$(uname -m)-unknown-linux-musl"
grep -Fxq "ARG KEEN_VERSION=v$version" "$(dirname -- "$0")/../Dockerfile"
archive="$asset_stem.tar.xz"
(
  cd "$asset_dir"
  # dist adds a blank line. Match the digest and filename without trailing newlines.
  actual=$(sha256sum -b "$archive")
  if [[ $actual != "$(<"$archive.sha256")" ]]; then
    echo "Checksum mismatch for $archive" >&2
    exit 1
  fi
)

tar -xJf "$asset_dir/$archive" -C "$work"
keen="$work/$asset_stem/keen"
headers=$(LC_ALL=C readelf -lW "$keen")
dynamic=$(LC_ALL=C readelf -dW "$keen")
if [[ $headers =~ [[:space:]]INTERP[[:space:]] || $dynamic == *'(NEEDED)'* ]]; then
  echo "Expected a static musl ELF with no PT_INTERP or DT_NEEDED" >&2
  exit 1
fi

cd "$work"
args=(--config keen.toml --index-dir index)
notes_dir='notes 資料'
mkdir "$notes_dir"
printf '# Cashflow\n\nCashflow records funds entering and leaving a business.\n' > "$notes_dir/cashflow.md"
"$keen" --version | jq -e --arg version "$version" '.name == "keen" and .version == $version'
"$keen" init --path "$notes_dir" --name smoke "${args[@]}" | jq -e '.ok and .mode == "offline"'

# Reopen the new index and add a second document in a separate process.
printf '%s\n' \
  '---' \
  'title: 经营现金流' \
  '---' \
  '# 经营现金流' \
  '' \
  '经营现金流记录企业主营业务收付现情况。' \
  '利润与经营现金流需要一起核对。' \
  > "$notes_dir/经营 现金流.md"
"$keen" index --collection smoke "${args[@]}" | jq -e '.ok'
"$keen" status "${args[@]}" | jq -e '
  .ok and .vector_backend == "turso" and any(.collections[];
    .name == "smoke" and .built and .error == null and .docs == 2
  )
'
"$keen" search --query cashflow "${args[@]}" | jq -e '.ok and any(.hits[]; .path == "cashflow.md")'
"$keen" search --query '现金流' "${args[@]}" | jq -e '
  .ok and any(.hits[];
    (.collection | type == "string" and length > 0)
    and .path == "经营 现金流.md"
    and .line_start == 4
    and .line_end == 7
    and (.snippet | contains("现金流"))
  )
'
