#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Ahmet OZER
# Download the pinned libvpx release tarball for crates/vpx-sys and check its sha256.
# Default destination: $HOME/.cache/unkvm/libvpx-<version>.tar.gz (where vpx-sys/build.rs
# looks unless LIBVPX_TARBALL is set).
set -eu
VERSION=1.17.0
SHA256=1020f184046187baa2985dbde38e0691f49c44088bca7a1842b0236c6081dc0a
DEST=${1:-$HOME/.cache/unkvm/libvpx-$VERSION.tar.gz}
mkdir -p "$(dirname "$DEST")"
if [ -f "$DEST" ] && echo "$SHA256  $DEST" | sha256sum -c - >/dev/null 2>&1; then
    echo "ok: $DEST"
    exit 0
fi
curl -fsSL -o "$DEST.part" "https://github.com/webmproject/libvpx/archive/refs/tags/v$VERSION.tar.gz"
echo "$SHA256  $DEST.part" | sha256sum -c - >/dev/null || { echo "checksum mismatch"; rm -f "$DEST.part"; exit 1; }
mv "$DEST.part" "$DEST"
echo "ok: $DEST"
