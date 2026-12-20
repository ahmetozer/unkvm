#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Ahmet OZER

# Build unkvm for both cross targets; print size, `file`, check it is static, and (armv7, if
# qemu-arm exists) smoke-run `config --print-default` and `doctor`.
# Extra args are passed to cargo (e.g. --no-default-features). Exit status is non-zero if any
# build failed, a binary is not static, or a smoke run failed.
# TARGETS=armv7|aarch64|both (default both).
# Honours CARGO_TARGET_DIR (default ./target) and PROFILE (cargo profile: release (default, speed)
# or release-small; `make cross-check OPT=size` sets it).
set -u
cd "$(dirname "$0")/.."
ZIG_DIR=${ZIG_DIR:-$HOME/toolchains/zig}
QEMU_ROOT=${QEMU_ROOT:-$HOME/toolchains/qemu}
export PATH="$ZIG_DIR:$PATH"
# libjpeg-turbo is built by cmake: use the one on PATH, else the pip wheel directory
# (CMAKE_PIP_DIR, default $HOME/.cache/pytools; it needs PYTHONPATH too). See README "Build".
if ! cmake --version >/dev/null 2>&1; then
    CMAKE_PIP_DIR=${CMAKE_PIP_DIR:-$HOME/.cache/pytools}
    if [ -x "$CMAKE_PIP_DIR/bin/cmake" ]; then
        export PATH="$CMAKE_PIP_DIR/bin:$PATH" PYTHONPATH="$CMAKE_PIP_DIR${PYTHONPATH:+:$PYTHONPATH}"
    fi
fi
cmake --version >/dev/null 2>&1 || {
    echo "error: cmake not found (needed to build libjpeg-turbo); install it or set CMAKE_PIP_DIR, see README \"Build\""
    exit 1
}
QEMU=${QEMU_ARM:-$(command -v qemu-arm || echo $QEMU_ROOT/usr/bin/qemu-arm)}
OUT=${CARGO_TARGET_DIR:-target}
PROFILE=${PROFILE:-release}
rc=0
# TARGETS limits the run: "aarch64", "armv7" or "both" (default; armv7 first, it is the slower one).
case "${TARGETS:-both}" in
    both) TRIPLES="armv7-unknown-linux-musleabihf aarch64-unknown-linux-musl" ;;
    armv7) TRIPLES=armv7-unknown-linux-musleabihf ;;
    aarch64) TRIPLES=aarch64-unknown-linux-musl ;;
    *) echo "TARGETS must be both, armv7 or aarch64"; exit 1 ;;
esac
for t in $TRIPLES; do
    echo "=== $t profile=$PROFILE $*"
    if cargo zigbuild --profile "$PROFILE" --target "$t" "$@"; then
        bin=$OUT/$t/$PROFILE/unkvm
        ls -l "$bin" | awk '{print "size: " $5 " bytes"}'
        file "$bin"
        file "$bin" | grep -q 'statically linked' || { echo "NOT STATIC: $t"; rc=1; }
        if [ "$t" = aarch64-unknown-linux-musl ] && [ "$(uname -m)" = aarch64 ]; then
            echo "--- native smoke: unkvm doctor (SIMD line)"
            "$bin" doctor 2>&1 | grep 'MJPEG software decoder' | tee ${TMPDIR:-/tmp}/unkvm-cross-a64.$$
            grep -q 'SIMD on' ${TMPDIR:-/tmp}/unkvm-cross-a64.$$ || { echo "NO SIMD in MJPEG decoder: $t"; rc=1; }
            rm -f ${TMPDIR:-/tmp}/unkvm-cross-a64.$$
            "$bin" licenses | grep -q 'Independent JPEG Group' || { echo "licenses output missing"; rc=1; }
        fi
        if [ "$t" = armv7-unknown-linux-musleabihf ] && [ -x "$QEMU" ]; then
            export LD_LIBRARY_PATH=$QEMU_ROOT/usr/lib/aarch64-linux-gnu
            echo "--- qemu-arm smoke: unkvm config --print-default"
            "$QEMU" "$bin" config --print-default > ${TMPDIR:-/tmp}/unkvm-cross-smoke.$$ && head -5 ${TMPDIR:-/tmp}/unkvm-cross-smoke.$$ || rc=1
            rm -f ${TMPDIR:-/tmp}/unkvm-cross-smoke.$$
            echo "--- qemu-arm smoke: unkvm doctor"
            "$QEMU" "$bin" doctor > ${TMPDIR:-/tmp}/unkvm-cross-doctor.$$ || rc=1
            cat ${TMPDIR:-/tmp}/unkvm-cross-doctor.$$
            # libjpeg-turbo must run its NEON routines (REQUIRE_SIMD fails the build
            # without them; this checks the CPU side under qemu).
            grep -q 'MJPEG software decoder:.*SIMD on' ${TMPDIR:-/tmp}/unkvm-cross-doctor.$$ || { echo "NO SIMD in MJPEG decoder: $t"; rc=1; }
            rm -f ${TMPDIR:-/tmp}/unkvm-cross-doctor.$$
        fi
    else
        echo "BUILD FAILED: $t"; rc=1
    fi
done
exit $rc
