#!/bin/sh
# Replaces the API reference page's script (src/api_docs.rs) with another
# @scalar/api-reference release: ./update.sh 1.86.2
# Then change the version in src/api_docs.rs (SCRIPT_PATH, the include and PAGE).
set -eu
v="$1"
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
(cd "$work" && npm pack "@scalar/api-reference@$v" --silent >/dev/null && tar xzf "scalar-api-reference-$v.tgz")
rm -f "$here"/scalar-*.js.gz
gzip -9n -c "$work/package/dist/browser/standalone.js" > "$here/scalar-$v.js.gz"
cp "$work/package/THIRD_PARTY_NOTICES" "$here/THIRD_PARTY_NOTICES-scalar.txt"
curl -sSfL https://raw.githubusercontent.com/scalar/scalar/main/LICENSE -o "$here/LICENSE-scalar.txt"
