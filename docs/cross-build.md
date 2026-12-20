# Cross builds (armv7 and aarch64, static musl)

Test hardware is a Pi Zero 2 W running a 32-bit OS (`armv7l`), so the primary
release target is `armv7-unknown-linux-musleabihf`; `aarch64-unknown-linux-musl`
is built beside it. Both are fully static binaries.

## Why zig

Several C libraries are built from source (libjpeg-turbo, libopus, AWS-LC, and libvpx for
the `sw-encoder` feature). A static musl target needs a musl cross C compiler for it.
Debian 12 offers only glibc cross compilers (`gcc-arm-linux-gnueabihf`) and a
host-arch `musl-tools` (no armv7). `zig cc` bundles musl for every target, so
`cargo-zigbuild` gives a static musl build with no extra sysroot. Nothing is C++ (since the
OpenH264 encoder was replaced by libvpx's VP8), so no C++ runtime is linked.

### libvpx (VP8 software encoder)

`crates/vpx-sys` builds libvpx (pinned release, sha256 checked, VP8 encoder only) with
libvpx's own `configure` and `make`, using the C compiler cargo would use (zig for cross
builds). Extra build tools: make, perl, curl (first build downloads the tarball to
`~/.cache/unkvm/`, or run `scripts/fetch-libvpx.sh`; `LIBVPX_TARBALL=<path>` for offline
builds), and nasm or yasm for x86_64. zig's clang reads `-march=` as a CPU name, so the build
wraps the compiler and turns libvpx's `-march=armv8.2-a+dotprod` etc. into zig `-mcpu=`
features; without that configure silently drops NEON. SIMD in the result (from
`vpx_config.h`): aarch64 NEON plus run-time dotprod/i8mm/SVE kernels, armv7 NEON (C
intrinsics and assembly, run-time detected), x86_64 SSE2 to AVX2 (run-time detected).

## Setup (once)

- cmake (builds libjpeg-turbo, the MJPEG decoder, for every target, also native builds). On
  a host where it cannot be installed as a package: `pip install --target ~/.cache/pytools cmake`;
  the Makefile and `scripts/cross-check.sh` then find it (`CMAKE_PIP_DIR`, README "Build").
  The vendored libjpeg-turbo build uses `-DREQUIRE_SIMD=ON`: it fails instead of building
  scalar code on a target without NEON/SSE2.
- zig 0.15.2 (aarch64-linux tarball from ziglang.org), unpacked to a directory
  and put on `PATH` (the Makefile defaults to `ZIG_DIR=~/toolchains/zig`).
- `cargo install cargo-zigbuild --locked` (run inside the repo so the pinned
  toolchain is used).
- Node.js 24 and npm 11 (`web/dist` is embedded in the binary and not committed; the make
  targets run `make web` when it is missing).
- The rust targets come from `rust-toolchain.toml` (rustup installs them on first use).
- Optional: `qemu-arm` (Debian `qemu-user`) for the smoke run; `file` for the report.

Builds need scratch space: if `/tmp` is small, run with `TMPDIR` pointing to a
bigger disk. The first build compiles libc++ for the target (slow, cached after).

## Commands

    make build-armv7      # target/armv7-unknown-linux-musleabihf/release/unkvm
    make build-aarch64    # target/aarch64-unknown-linux-musl/release/unkvm
    make cross-check      # both, then sizes, `file`, and a qemu-arm smoke run
    make cross-check CARGO_FEATURES=--no-default-features   # without sw-encoder (no VP8 software encoder)

## Speed or size (`OPT`)

One switch, for `build`, `run`, `build-armv7`, `build-aarch64` and `cross-check`:

    make build-armv7                # OPT=speed, the default: cargo profile `release`, opt-level 3
    make build-armv7 OPT=size       # cargo profile `release-small`, opt-level "z"

`OPT=size` writes to `target/<triple>/release-small/unkvm` instead of `.../release/unkvm`.
Without the Makefile: `cargo zigbuild --profile release-small --target ...`. Both profiles
use fat LTO, `panic = "abort"` and `strip`; they differ only in `opt-level`. The size
profile keeps the JPEG decoder at opt-level 3 (`turbojpeg-sys`, libjpeg-turbo built by cmake:
opt-level 3 gives it `-O3`, `"z"` would give `-Os`).

The default is speed. The target is a Zero 2 W with a USB HDMI dongle; every frame is
JPEG-decoded in software, so decode time is the worry there, and about 3 MB more on a
single static file does not matter on an SD card. Choose `OPT=size` for a smaller download
or when decode speed does not matter (CSI bridge, hardware encoder input).

## CPU baseline of the armv7 build

Rust's `armv7-unknown-linux-musleabihf` target assumes a bare ARMv7-A: VFPv3 with 16 double
registers, no NEON, no hardware integer divide. `.cargo/config.toml` raises that to
`-C target-cpu=cortex-a7` (NEON, VFPv4 with fused multiply-add, hardware divide, Cortex-A7
scheduling), because the MJPEG decode of a USB dongle's frames is the bottleneck on a Zero 2 W.
Every armv7 build (`make build-armv7`, `cross-check`, `cargo zigbuild --target armv7-...`)
picks it up; a `RUSTFLAGS` environment variable replaces it.

- **Runs on**: every Raspberry Pi with an ARMv7 or ARMv8 core, in 32-bit mode: Pi 2 (both the
  Cortex-A7 and the Cortex-A53 revision), Pi 3, 3+, Zero 2 W, Pi 4, 400, Pi 5, CM3, CM4. Other
  boards with Cortex-A7, A12, A15, A17 or any ARMv8-A core.
- **Does not run on** (illegal instruction): ARMv7 cores without VFPv4/NEON or hardware divide,
  e.g. Cortex-A8 and Cortex-A9 boards (BeagleBone Black, i.MX6, Tegra 2). Pi 1, Zero and Zero W
  are ARMv6 and were never supported by the armv7 target. For such a board, build with
  `RUSTFLAGS="-C target-cpu=generic"` (or `-C target-feature=+neon` for an A8/A9 with NEON).
- `readelf -A unkvm` shows the result: `Tag_CPU_name: "cortex-a7"`, `Tag_FP_arch: VFPv4`,
  `Tag_Advanced_SIMD_arch: NEONv1 with Fused-MAC`.

Measured on the Zero 2 W itself (`decode_timing`, one 720p 4:2:2 fixture frame, pinned to one
core, kvmd running; best of 2 runs, both within 1%):

| armv7 code generation | decode + convert per frame | of which convert |
|---|---|---|
| target default (no NEON) | 53.9 ms | 4.8 ms |
| `-C target-feature=+neon` | 45.5 ms | 2.0 ms |
| `-C target-cpu=cortex-a7` (chosen) | 37.3 ms | 2.0 ms |
| `-C target-cpu=cortex-a53` | 37.0 ms | 2.0 ms |

So NEON alone helps mainly the chroma conversion (auto-vectorised); most of the decode gain
comes from VFPv4 and hardware divide. `cortex-a53` (ARMv8 in 32-bit mode) is no faster, but would
drop the Cortex-A7 Pi 2, so it was not chosen. zune-jpeg (the decoder at the time of that measurement) has NEON code only for aarch64 (its
IDCT, upsampling and colour conversion check `target_arch = "aarch64"`); on armv7 it ran its
portable code, which the compiler vectorises where it can. It has since been replaced by
libjpeg-turbo, which has NEON for both. With a real frame from the dongle
the same change took decode from 38.7 to 23.5 ms and convert from 5.0 to 2.3 ms.

`make cross-check` is the one command to re-run after merging new dependencies.
It exits non-zero if either build fails.

`make cross-check` also fails if a binary is not static, and smoke-runs the armv7 binary under
`qemu-arm` (`config --print-default` and `doctor`). `CARGO_TARGET_DIR` is honoured.

## Results

Static, stripped, all default features, `main` after the aws-lc-rs change plus this one (2026-12-13).
Sizes come from `make cross-check` on that tree (the plain-`"z"` row is an earlier figure for the same code);
decode times were measured on the tree just before the aws-lc-rs change, which does not touch decoding. MJPEG decode is the
`decode_timing` test (`cargo test --release decode_timing -- --nocapture`, built per target
with `cargo-zigbuild test --no-run`): one 720p 4:2:0 frame, best of 6 runs pinned to one core
of a Pi 5; the armv7 binary runs in the Pi 5's 32-bit mode. It is not a Zero 2 W figure.

| Variant | armv7 size (bytes) | aarch64 size (bytes) | armv7 decode, 720p | aarch64 decode, 720p |
|---|---|---|---|---|
| `OPT=speed` (default, opt 3) | 8,734,640 | 9,350,520 | 7.1 ms | 3.2 ms |
| `OPT=size` (z, JPEG crates at 3) | 6,045,376 | 6,224,976 | 8.6 ms | 5.8 ms |
| plain `"z"` (not offered) | 6,046,112 | 6,228,880 | 9.3 ms | 7.6 ms |

Speed is 44% (armv7) and 50% (aarch64) larger than size. The armv7 gain is smaller than the
aarch64 one (24% less decode time against 58%) because Rust's `armv7-unknown-linux-musleabihf`
target had no NEON at the time (the Cortex-A7 baseline above came later). The Pi 5 timings
jump between two speeds from run to run, so treat them as a few percent accurate at best.
