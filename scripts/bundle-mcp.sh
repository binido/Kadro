#!/bin/sh
# Builds, signs and packages the optional kadro-mcp stdio server binary into a standalone archive.
# Signing uses KADRO_SIGN_IDENTITY, ad hoc by default.
set -eu
cd "$(dirname "$0")/.."

cargo build --release --locked -p kadro-mcp
target_dir=$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
arch=$(uname -m)
stage=build/mcp
archive="kadro-mcp-${version}-${arch}.tar.gz"

rm -rf "$stage"
mkdir -p "$stage"
cp "$target_dir/release/kadro-mcp" "$stage/kadro-mcp"
chmod 755 "$stage/kadro-mcp"

codesign --force --options runtime --sign "${KADRO_SIGN_IDENTITY:--}" "$stage/kadro-mcp"
codesign --verify --strict "$stage/kadro-mcp"

tar -C "$stage" -czf "$archive" kadro-mcp
echo "Built $stage/kadro-mcp and $archive"
