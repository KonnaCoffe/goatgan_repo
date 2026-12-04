#!/bin/sh
# Builds a signed update package (docs/architecture.md 14.2):
#   update-package.sh <key.pem> <out-dir> <version> <os> <arch> <release file>...
# The package is a tar of manifest.json, SHA256SUMS (manifest and release files),
# SHA256SUMS.sig (raw Ed25519 signature) and the release files themselves.
# Run from the repository root: the manifest lists crates/goatgan-server/migrations.
set -eu

key=$1 out=$2 version=$3 os=$4 arch=$5
shift 5
case $key in /*) ;; *) key="$PWD/$key" ;; esac

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

names=""
for f in "$@"; do
    cp "$f" "$work/"
    names="$names $(basename "$f")"
done

# SQLite's files by name, the other databases' as <folder>/<name>.
migrations=$(cd crates/goatgan-server/migrations && ls *.sql */*.sql | sed 's/.*/"&"/' | paste -sd, -)
cat > "$work/manifest.json" <<EOF
{
  "version": "$version",
  "os": "$os",
  "arch": "$arch",
  "migrations": [$migrations],
  "notes": "https://github.com/KonnaCoffe/goatgan_repo/releases/tag/v$version"
}
EOF

(
    cd "$work"
    # shellcheck disable=SC2086
    sha256sum manifest.json $names > SHA256SUMS
    openssl pkeyutl -sign -inkey "$key" -rawin -in SHA256SUMS -out SHA256SUMS.sig
    # shellcheck disable=SC2086
    COPYFILE_DISABLE=1 tar -cf package.tar manifest.json SHA256SUMS SHA256SUMS.sig $names
)
mv "$work/package.tar" "$out/goatgan-$version-$os-$arch.update"
