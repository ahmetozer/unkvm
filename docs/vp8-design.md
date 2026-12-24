# VP8 software encoder (libvpx) instead of OpenH264

Decision: no H.264 software encoder in the binaries (H.264 patent exposure of release
binaries that contain one); the software encoder is VP8 from libvpx. This note records how
libvpx is built, the measurements behind the settings, and how VP8 fits the WebRTC path.

Encoder order:

1. hardware H.264 (V4L2 M2M: Pi `/dev/video11`, MediaTek `mtk-vcodec-enc`) - unchanged;
2. software VP8 (libvpx, static, NEON/SSE2+);
3. MJPEG passthrough (the page's own fallback, unchanged).

## 1. Building libvpx

### Crates looked at

| crate | latest | licence | builds libvpx itself? |
|---|---|---|---|
| `env-libvpx-sys` 5.1.3 (2023) | system libvpx via `VPX_LIB_DIR`/pkg-config | MPL-2.0 | no |
| `libvpx-native-sys` 5.0.17 (2026, kornelski) | pkg-config or `VPX_LIB_DIR` | MPL-2.0 | no |
| `vpx-encode` 0.6.2 (2022) | wraps `env-libvpx-sys` | MIT | no |
| `vpx-rs` 0.2.1 (2025) | wraps `env-libvpx-sys` (bindgen at build time) | BSD-2 | no |
| `vpx-sys`/`libvpx` 0.1.1 (rust-av, 2021) | pkg-config | MIT | no |

None vendors libvpx. All expect a prebuilt libvpx for the target, which for static musl
cross builds means building it ourselves anyway, and most bring bindgen (libclang at
build time). So the spike builds libvpx itself.

### Chosen: `crates/vpx-sys` (path crate, ~400 lines)

- `build.rs` unpacks a **pinned release tarball** (libvpx v1.17.0, sha256 checked in
  build.rs; `scripts/fetch-libvpx.sh` downloads it to `~/.cache/unkvm/`, or
  `LIBVPX_TARBALL=<path>`), runs libvpx's own `configure` + `make libvpx.a` with the C
  compiler cargo would use (`cc::Build::get_compiler()`: cargo-zigbuild's `zig cc` for
  cross builds, the host `cc` for native builds and tests), and links it statically.
- configure: `--disable-vp9 --disable-vp8-decoder --enable-vp8-encoder
  --enable-realtime-only --enable-static --disable-shared --enable-pic` and no
  examples/tools/docs/tests/webm/libyuv. Pure C objects, no C++ runtime needed.
- A ~150-line C shim (`shim.c`) wraps open / encode / set-bitrate / close, so the Rust
  side needs no bindings to `vpx_codec_enc_cfg_t`, `vpx_image_t` or the packet union
  (no bindgen, no struct layout risk across versions or targets).
- zig quirk: zig's clang driver reads `-march=` as a CPU name, so libvpx's
  `-march=armv8-a` / `armv8.2-a+dotprod` / `+i8mm` / `+sve` / `armv9-a+sve2` would make
  configure silently drop NEON. build.rs puts a small sh wrapper around the compiler
  that rewrites them to zig `-mcpu=generic+v8_2a+dotprod...` (`cortex_a7` base on
  armv7). Not applied for a non-zig compiler. libvpx calls `$AS` without `-c` for the
  armv7 `.S` files; the `as` wrapper adds it.
- Build tools needed: sh, make, perl (configure and the RTCD generator), tar,
  sha256sum; on x86_64 also nasm or yasm. Build time on the Pi 5: about 45 s
  (aarch64), 50 s (armv7), 110 s (x86_64, cross), once per target and profile.

Alternatives for the release setup (open question 1): commit the tarball or a trimmed
source tree (VP8 encoder + vpx_dsp + vpx_ports + vpx_scale + vpx_mem + build/, roughly
6-8 MB unpacked) instead of downloading it; or use `cc` with a fixed file list and
checked-in RTCD headers per target (no perl/make, but every libvpx update means
regenerating them).

### SIMD: confirmed per target

From `vpx_config.h` and the archive's defined symbols (`nm libvpx.a`, `T` symbols):

| target | enabled | `*_neon` | `*_neon_dotprod` | x86 | dispatch |
|---|---|---|---|---|---|
| aarch64-musl (zig) | NEON, NEON_DOTPROD, NEON_I8MM, SVE, SVE2 | 207 | 72 | - | NEON always; dotprod/i8mm/SVE by `getauxval` at run time (RTCD) |
| armv7-musleabihf (zig, cortex-a7) | NEON, NEON_ASM | 207 | - | - | NEON by run-time CPU detect |
| x86_64-musl (zig + yasm) | SSE2, SSSE3, SSE4.1, AVX, AVX2 (AVX-512 refused by zig's clang) | - | - | sse2 205, ssse3 58, sse4_1 2, avx2 43 | run-time CPU detect |
| native aarch64-gnu (gcc, tests) | same as aarch64-musl | | | | |

Both test devices have dotprod (Cortex-A76 on the Pi 5; A55/A75 on the phone: `asimddp`
in `/proc/cpuinfo`), so the dotprod SAD/variance kernels are used on both. The Pi Zero 2
W (Cortex-A53, ARMv8.0) gets plain NEON. The benchmark prints
`vpx_codec_build_config()` at start.

### Licence

libvpx is BSD-3-Clause ("Copyright (c) 2010, The WebM Project authors") plus Google's
"Additional IP Rights Grant (Patents)" for VP8. THIRD-PARTY-NOTICES (and `unkvm licenses`)
must get a libvpx section with:

- the version and that it is built from the upstream release source (VP8 encoder only);
- the full text of libvpx's `LICENSE` (BSD-3);
- the full text of libvpx's `PATENTS` (the patent grant; it terminates for anyone who
  sues over VP8 patents, so it must travel with the binary).

GPL-3.0 compatibility: BSD-3 is GPL-compatible; the patent grant adds no restriction on
redistribution. The shim and crate are ours (GPL-3.0-only).

## 2. Benchmark

`cargo test --release vp8bench -- --ignored --nocapture`
(`src/video/vp8_encoder/bench.rs`; settings by environment, see the file; the OpenH264
comparison was removed with OpenH264). Two
synthetic scenes, generated frame by frame (generation not timed):

- **desktop**: editor window full of anti-aliased text, a file window with icons, a
  taskbar with a clock; one character typed per frame, a blinking cursor, a mouse pointer
  moving 6-10 px per frame, the text scrolling up one line whenever the cursor reaches the
  bottom (a burst);
- **motion**: every pixel changes every frame (moving plasma, panning checkerboard, fine
  noise): the worst case, like a video or game.

Settings: VP8 realtime (`VPX_DL_REALTIME`), CBR, `g_lag_in_frames=0`, error resilient,
keyframes only on request, fixed speed (`cpu_used` negative = no automatic speed
adaptation), threads = all cores, token partitions = log2(threads), screen-content mode
1, libwebrtc's rate-control buffer values (min q 2, max q 56, undershoot 100 %,
overshoot 15 %, buffer 500/600/1000 ms). Target 2500 kbit/s at 720p, 4000 at 1080p.
OpenH264 for reference (measured before it was removed): the then `SoftwareEncoder` (Constrained Baseline, realtime,
`Complexity::Low`, frame skipping on, encoder's automatic thread count), same frames,
same target. 150 frames (5 s at 30 fps) per run, first frame (keyframe) reported
separately.

Columns: ms/frame = wall time of one encode call (mean, p95); CPU % = CPU time per frame
x 30 fps, in % of one core (what the encoder costs at 30 fps); kbit/s = output bytes over
the 5 s; PSNR (overall Y+U+V, separate untimed pass) where measured.

### Raspberry Pi 5 (Cortex-A76, 4 cores, aarch64), native build

Best of 2-3 runs (other builds were running on the host at times; the best run is the
one least disturbed). VP8 with `rc_max_quantizer` 63 (see "Findings"), 4 threads.

| res | scene | encoder | ms/frame mean | p95 | CPU ms/frame | CPU % of a core at 30 fps | kbit/s (target) | PSNR dB |
|---|---|---|---|---|---|---|---|---|
| 720p | desktop | VP8 speed 6 | 6.9 | 7.9 | 17.7 | 53 | 2090 (2500) | 50.3 |
| 720p | desktop | **VP8 speed 8** | 6.1 | 6.7 | 15.5 | 47 | 2097 (2500) | 50.3 |
| 720p | desktop | VP8 speed 12 | 5.7 | 6.1 | 14.0 | 42 | 2121 (2500) | 50.5 |
| 720p | desktop | VP8 speed 16 | 4.3 | 5.2 | 10.6 | 32 | 974 (2500) | 54.0 |
| 720p | desktop | OpenH264 | 5.5 | 6.1 | 5.5 | 17 | 214 (2500) | 47.0 |
| 720p | motion | VP8 speed 6 | 7.5 | 9.0 | 18.2 | 54 | 2446 (2500) | 41.4 |
| 720p | motion | **VP8 speed 8** | 7.1 | 8.8 | 17.2 | 52 | 2445 (2500) | 39.1 |
| 720p | motion | VP8 speed 12 | 8.4 | 10.9 | 19.8 | 59 | 2465 (2500) | 30.7 |
| 720p | motion | VP8 speed 16 | 7.0 | 9.7 | 17.0 | 51 | 2467 (2500) | 30.9 |
| 720p | motion | OpenH264 | 18.4 | 19.3 | 18.3 | 55 | 2501 (2500) | 36.2 |
| 1080p | desktop | VP8 speed 6 | 9.8 | 12.4 | 26.0 | 78 | 2405 (4000) | 50.8 |
| 1080p | desktop | **VP8 speed 8** | 9.4 | 12.6 | 23.6 | 71 | 2289 (4000) | 51.0 |
| 1080p | desktop | VP8 speed 12 | 11.5 | 15.3 | 28.1 | 84 | 2337 (4000) | 51.0 |
| 1080p | desktop | VP8 speed 16 | 9.1 | 11.4 | 23.6 | 71 | 2184 (4000) | 51.4 |
| 1080p | desktop | OpenH264 | 13.1 | 15.2 | 13.1 | 39 | 438 (4000) | 45.6 |
| 1080p | motion | VP8 speed 6 | 15.5 | 18.2 | 36.1 | 108 | 3920 (4000) | 39.8 |
| 1080p | motion | **VP8 speed 8** | 17.0 | 20.6 | 40.2 | 121 | 3920 (4000) | 39.5 |
| 1080p | motion | VP8 speed 12 | 15.4 | 19.2 | 35.0 | 105 | 4872 (4000) | 31.0 |
| 1080p | motion | VP8 speed 16 | 19.8 | 41.8 | 46.8 | 140 | 5126 (4000) | 30.8 |
| 1080p | motion | OpenH264 | 40.1 | 44.6 | 40.1 | 120 | 3922 (4000) | 33.4 |

"Speed N" = `cpu_used -N` (fixed). Speed 4 (not in the table) is 2-3x slower than 6 with
+0.1 to +2.6 dB. VP8 speed 8 with **1 thread** on the Pi 5: 720p desktop 16.0 ms (p95
17.2), 720p motion 13.2 (18.8), 1080p desktop 18.5 (24.5), 1080p motion 28.8 (41.4) per
frame: less total CPU than with 4 threads (thread sync overhead), but 1080p motion does
not keep 30 fps on one core.

With libwebrtc's `rc_max_quantizer` 56 (and no frame dropping) VP8 overshoots on the
motion scene at speed 12/16: 720p 4138-4392 kbit/s for 2500, 1080p 8132-9845 for 4000, and
the overshoot also costs CPU (more coefficients to code). With 63 it meets the target
except at speed 12/16 at 1080p (+22-28 %).

The MediaTek phone (Cortex-A55/A75) and the Pi Zero 2 W (Cortex-A53) were not measured.

### Findings

- **Speed 8 is the sweet spot**: speeds 12 and 16 save no CPU on hard content (rate
  control runs at the top quantizer and codes more) and lose about 8-9 dB PSNR on the
  motion scene; speed 6 costs ~5-10 % more CPU than 8 for +0.3-2 dB. The spike's default
  is `cpu_used = -8`, `rc_max_quantizer = 63`.
- **Full motion**: VP8 speed 8 needs about the same CPU per frame as OpenH264 (17 vs 18 ms
  at 720p, 40 vs 40 ms at 1080p on the A76), with 3-6 dB better PSNR at the same bitrate,
  and spreads over cores (OpenH264 as configured here runs on one core: 40 ms per 1080p
  frame, so it cannot keep 30 fps at 1080p; VP8 does at 17 ms wall time).
- **Desktop**: VP8 uses 2-3x the CPU of OpenH264 here, but not at the same operating
  point: CBR VP8 fills the 2.5/4 Mbit/s budget to PSNR 50-51 dB, while OpenH264 stops at
  0.2-0.4 Mbit/s (it skips static macroblocks; PSNR 45-47 dB). Either is fine on the
  Pi 5 (under half a core at 720p).
- NEON + dotprod kernels are in use on both test CPUs (see "SIMD").
- Keyframes (first frame, all intra): 10-25 ms at 720p-1080p with 4 threads.


## 3. How VP8 fits in (implemented)

### Encoder (`src/video/vp8_encoder.rs`)

- `video.encoder`: `"auto"` = hardware H.264 when `encoder_device` passes the probe, else
  VP8; `"m2m"` = hardware only; `"software"` = VP8 even with a hardware encoder (the way to
  test VP8 on a Pi). `HardwareFirst` is unchanged: a hardware encoder that fails before
  its first picture is replaced by VP8 for good.
- Settings: realtime, CBR, no lag, error resilient, `cpu_used -8` (fixed speed),
  `rc_max_quantizer 63`, frame dropping below 30 % buffer (`rc_dropframe_thresh 30`,
  libwebrtc's value; without it VP8 cannot get down to a 40 kbit/s cap), screen-content
  mode 1, keyframes on request (or every `video.gop` frames), keyframe size capped with
  `VP8E_SET_MAX_INTRA_BITRATE_PCT`.
- Threads: starts with **one** thread (libvpx's VP8 threads synchronise by spinning, which
  costs CPU and behaves badly when cores are busy, e.g. with the MJPEG decoder); while the
  encode time stays above 60 % of the frame interval it is rebuilt with twice the threads
  (up to min(cores, 4)), which costs one keyframe. `encoder_note` says so.
- Bitrate changes are applied in place (`vpx_codec_enc_config_set`), no keyframe.
- `describe()`: `software (libvpx VP8 v1.17.0)`; stats `video.codec`: `"vp8"`.
- `unkvm video-dump` writes IVF for VP8 (Annex-B H.264 for the hardware encoder).

### SDP and RTP (`src/webrtc/engine.rs`)

- The answer keeps H.264 (packetization-mode 1, Constrained Baseline / Baseline) and VP8,
  each with its RTX payload type; an offer with neither is refused.
- Every frame is sent on the payload type of its codec (`Session::video_pts`). If the
  encoder changes codec (hardware failed -> VP8), the session switches payload type and
  waits for a keyframe; no renegotiation. A session whose offer lacks the encoder's codec is
  ended with a reason, so the page falls back to MJPEG.
- PLI/FIR, NACK/RTX, transport-cc, the keyframe gate, the rate controller and the playout
  delay are codec-neutral and unchanged. The H.264 level check / `level_idc` only look at
  H.264 frames.
- RFC 7741 PictureID: str0m 0.26.0 packetises VP8 without one. Upstream str0m sends one by
  default since algesten/str0m#1251 (merge 9b0ea4b), which no release contains yet, so
  unkvm depends on str0m by git at that commit; back to a crates.io version once one
  contains it. The PictureID starts at a random 15-bit value and counts frames (7-bit while
  below 128, else 15-bit).

### Web client

- The offer puts the server's H.264 profiles first, then VP8, then everything else
  (`serverCodecsFirst`, `setCodecPreferences`; nothing is removed, so RTX and other codecs
  stay).
- Statistics overlay: "Codec" row (`H264` / `VP8` and the browser's decoder). Settings: the
  WebRTC mode is "WebRTC (H.264)" or "WebRTC (VP8)" after the codec this browser receives
  (else the device's latest keyframe, else plain "WebRTC"); the encoder row is "H.264
  encoder" / "VP8 encoder" ("Video encoder" while unknown); the H.264 level line appears only
  for H.264.
- Settings > Video processing has an encoder choice Auto / Hardware (H.264) / Software (VP8)
  (`encoder` in `PUT /api/video/settings`, saved as `video.encoder`), applied live: the
  pipeline's `Switchable` encoder builds the chosen encoder before its next frame (a keyframe)
  and the sessions switch payload type at it, no renegotiation.
- Safari / iOS: VP8 in WebRTC since Safari 12.1 / iOS 12.2 (software decode, libvpx inside
  WebKit). Every supported iOS version offers it. Hardware H.264 stays the path on a Pi
  with its encoder, so iPads only decode VP8 with the software encoder (CPU/battery cost on
  old iPads, not measured here). Lockdown Mode disables WebRTC for both codecs (MJPEG).

### Tests

- WebRTC loopback tests now run the VP8 encoder: the answer must contain H.264 and VP8,
  the first frame is a VP8 keyframe of the right size, every frame is a well-formed VP8
  frame (RFC 6386 frame tag), PictureIDs count up by one, PLI gives a keyframe within 3
  frames, a VP9-only offer is refused. OpenH264's decoder is no longer available to the
  tests, so decodability is checked structurally.
- `vp8_encoder` unit tests: keyframe start code, interframes, no keyframe on a rate
  change, forced keyframe, packed input, resolution change. `crates/vpx-sys`: its own test.
- Hardware H.264 tests (`m2m`, `h264.rs`) are unchanged.

### Binary size

Release binaries (`make build-aarch64` / `build-armv7`, fat LTO, stripped, static) with
VP8: aarch64 13,028,088 bytes, armv7 12,957,204 bytes. An earlier aarch64 release build
with OpenH264 (from main a few commits before) was 13,192,320 bytes, so the change saves
roughly 160 KB there (libvpx with only the VP8 encoder is smaller than OpenH264 plus libc++).
No C++ runtime symbols are left in either binary.

## 4. Risks

- CPU on the Pi Zero 2 W (Cortex-A53, no dotprod) is not measured; from the A76 numbers
  (15-17 ms per 720p frame on one thread) and A53 being roughly 3-4x slower per clock-cycle
  budget, 720p30 needs 2-4 threads there next to the MJPEG decoder (estimate).
- No hardware VP8 decode on iOS and most clients: 1080p VP8 decode in software.
- Codec switch mid-session (hardware fails -> VP8) relies on receivers handling a payload
  type change; tested only with str0m as the receiver.
- Build dependencies: make, perl, curl/network (or a pre-fetched tarball), nasm/yasm on
  x86_64; the zig `-march` rewrite would break silently with a zig change (check
  `HAVE_NEON 1` in `vpx_config.h` after a toolchain update).
- str0m is a git dependency pinned to a commit until a release has the PictureID change.

## 5. Open questions for the owner

1. libvpx source: downloaded pinned tarball (now) or committed to the repo?
2. Upstream the str0m PictureID change: done (algesten/str0m#1251, merged).
3. Should a MediaTek SoC's hardware VP8 encoder (if `mtk-vcodec-enc` offers it) be used, or
   hardware H.264 always first (now)?
