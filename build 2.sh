#!/bin/bash
# Build the installable package: ./build.sh 2026.12.28
# Works on Linux and macOS; needs Rust with the x86_64-unknown-linux-musl target, and xz.
set -euo pipefail
cd "$(dirname "$0")"
version=${1:?usage: ./build.sh VERSION}
[[ $version =~ ^[0-9]{4}\.[0-9]{2}\.[0-9]{2}[a-z]?$ ]] || { echo "version must look like 2026.12.28"; exit 1; }
target=x86_64-unknown-linux-musl
name=usagelens-$version-x86_64-1.txz

USAGELENS_VERSION=$version cargo build --release --locked --target $target
rm -rf dist && mkdir -p dist/root
cp -R package/. dist/root/
mkdir -p dist/root/usr/local/sbin
cp target/$target/release/usagelensd dist/root/usr/local/sbin/
find dist/root -name .DS_Store -delete
find dist/root -type d -exec chmod 755 {} +
find dist/root -type f -exec chmod 644 {} +
chmod 755 dist/root/usr/local/sbin/usagelensd dist/root/usr/local/emhttp/plugins/usagelens/{event,scripts}/*

# Written by hand so ownership is root:root everywhere, without macOS metadata.
python3 - "dist/$name" <<'PY'
import os, sys, tarfile
def clean(info):
    info.uid = info.gid = 0
    info.uname = info.gname = "root"
    return info
with tarfile.open(sys.argv[1], "w:xz", format=tarfile.GNU_FORMAT) as tar:
    tar.add("dist/root", arcname=".", filter=clean)
PY
sha=$(python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "dist/$name")
sed -e "s/@VERSION@/$version/" -e "s/@SHA256@/$sha/" usagelens.plg.in > dist/usagelens.plg
rm -rf dist/root
ls -l dist
