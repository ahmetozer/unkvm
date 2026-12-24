# unkvm

unkvm is a KVM-over-IP server in a single static binary, an alternative to [PiKVM](https://pikvm.org/)
written in Rust. It captures the target computer's HDMI output with a USB capture dongle or an
HDMI-CSI bridge, streams it to a web browser over WebRTC, and sends the browser's keyboard and
mouse back to the target as USB HID. The web UI, login, HTTPS and default config are inside the
executable. Two instances can work together over an encrypted link: a *primary* that captures
video and serves the page, and a *helper* (for example a Raspberry Pi Zero 2 W) that plugs into
the target as a USB keyboard, mouse, sound card and webcam.

## Features

- **Video over WebRTC** with a bitrate you control. Encoder order: hardware H.264 (V4L2 M2M, e.g.
  Raspberry Pi, MediaTek phones), then software VP8 (libvpx), then MJPEG passthrough
  ("Lowest latency" mode for USB dongles).
- **Keyboard and mouse** as a USB gadget (absolute or relative pointer, touch, on-screen keys,
  keep-awake), or through a PiKVM-style HID microcontroller over SPI or serial.
- **Primary and helper**: the helper dials the primary, which routes input to it ([docs/link.md](docs/link.md)).
- **Sound from the target** to the browser (Opus) and the **viewer's microphone and camera** to the
  target as a USB microphone and USB webcam.
- **Virtual media**: boot the target from an ISO or disk image on the device, shown as a USB CD-ROM
  or flash drive; upload, insert, eject and delete images in the web UI
  ([docs/virtual-media.md](docs/virtual-media.md)).
- **AI access over MCP**: Claude Code and other MCP clients take screenshots, type, click and use
  virtual media through tools, with a token or a one-time code approved in the web UI (off by
  default; [docs/mcp.md](docs/mcp.md)).
- **Remote dial-in** without a VPN, relay or signalling server, with optional UPnP/NAT-PMP/STUN
  help (off by default; [docs/remote.md](docs/remote.md), [docs/nat.md](docs/nat.md)).
- **HTTPS** with a generated certificate or your own, and an optional local CA so the web UI can be
  installed as an app ([docs/tls.md](docs/tls.md)).
- **Installable web UI** (PWA) that works on phones, tablets and desktops.
- One static binary for `aarch64`, `armv7` and `x86_64` (musl); `unkvm install` sets up a systemd or
  OpenRC service.

## Screenshots

<!-- TODO: add screenshots of the web UI (no private data). -->

## Quick start

1. Download the binary for your system from the
   [GitHub Releases](../../releases) page (`unkvm-<version>-aarch64-unknown-linux-musl`,
   `...-armv7-unknown-linux-musleabihf` or `...-x86_64-unknown-linux-musl`) and check it against
   `SHA256SUMS`.
2. Make it executable and run it as root (it needs access to the video and USB devices):

   ```sh
   chmod +x unkvm-*
   sudo ./unkvm-* serve
   ```

   With the default config it shows a moving test pattern and listens on port 8080 (HTTPS). To
   install a service with real hardware, see `unkvm install --help` and `unkvm doctor`, which says
   what is found and what is missing.
3. Open `https://<device>:8080/` and accept the self-signed certificate warning.
4. **Set a password immediately.** There is no default password: the first page you open asks you
   to choose one (or run `unkvm passwd`).

> **Warning:** until a password is set, whoever opens the page first sets it and gets full control
> of the target. There is no setup token. Do the first start on a trusted network, and set the
> password at once.

Open TCP 8080 and UDP/TCP 8090 (WebRTC) in any firewall between you and the device.

## Hardware

What the code and docs support:

- **Helper:** Raspberry Pi Zero 2 W (or another board with a USB device-mode port) as the USB
  gadget, [docs/gadget.md](docs/gadget.md).
- **Primary:** a Raspberry Pi 4/5 with a USB HDMI capture dongle or an HDMI-CSI bridge (TC358743).
  It works on Android as well, with a USB HDMI capture dongle.
- **HID:** the USB gadget, or PiKVM's microcontroller over SPI or serial (`mcu-spi`, `mcu-serial`).
- **Sound:** the USB audio interface of most USB HDMI dongles; no HDMI-CSI audio.

Not included: ATX power control, a TURN relay, an OS image,
compatibility with kvmd's API or config files.

## Configuration

The config is a TOML file (`/etc/unkvm/config.toml`). `unkvm config --print-default` prints every
section with its defaults; [docs/config.md](docs/config.md) is the reference.

## Security

- **Login:** one password, stored as an argon2 hash; sessions are sealed cookies; failed logins
  are rate limited. See the first-run warning above.
- **HTTPS:** a self-signed certificate is generated on first start. `unkvm tls init-ca` creates a
  local CA you install on your own devices ([docs/tls.md](docs/tls.md)).
- **Remote dial-in** is off by default. When enabled, the browser connects to the device's WebRTC
  port and logs in with the same password ([docs/remote.md](docs/remote.md)).
- **Link:** a helper authenticates to the primary with a key made from the primary's TLS key.

Report vulnerabilities privately, see [SECURITY.md](SECURITY.md).

## Building from source

Builds normally happen in CI. Locally you need the Rust toolchain from `rust-toolchain.toml`,
Node.js 26 with npm 11 (web UI), zig and `cargo-zigbuild` (cross builds), cmake, perl, make, nasm
(x86_64 only), and network access or a pre-fetched libvpx tarball (`scripts/fetch-libvpx.sh`).

```sh
make build            # target/release/unkvm (builds web/dist first)
make lint test        # rustfmt, clippy -D warnings, all tests
make build-aarch64    # static musl; also build-armv7
```

Details: [docs/cross-build.md](docs/cross-build.md) and [CONTRIBUTING.md](CONTRIBUTING.md).
Pushing a `v*` tag makes CI build the three targets and prepare a draft GitHub release with
`SHA256SUMS`.

## Documentation

- [docs/config.md](docs/config.md): config reference
- [docs/web-ui.md](docs/web-ui.md): the web UI
- [docs/gadget.md](docs/gadget.md): USB gadget (keyboard and mouse)
- [docs/virtual-media.md](docs/virtual-media.md): virtual media (USB CD-ROM / flash drive)
- [docs/link.md](docs/link.md): primary and helper
- [docs/remote.md](docs/remote.md): remote dial-in
- [docs/mcp.md](docs/mcp.md): AI access (MCP server)
- [docs/nat.md](docs/nat.md): NAT traversal
- [docs/tls.md](docs/tls.md): HTTPS and the local CA
- [docs/audio.md](docs/audio.md), [docs/microphone.md](docs/microphone.md), [docs/camera.md](docs/camera.md)
- [docs/cross-build.md](docs/cross-build.md): cross builds
- [docs/vp8-design.md](docs/vp8-design.md): the VP8 encoder

## License

Copyright (C) 2026 Ahmet OZER. unkvm is licensed under GPL-3.0-only; see `LICENSE`.

Third-party components in the binary, with their licences and copyright notices, are listed in
`THIRD-PARTY-NOTICES` (also printed by `unkvm licenses`). The parts derived from PiKVM kvmd
(the MCU HID protocol code and the key map) are GPL-3.0-or-later, Copyright (C) 2018-2024
Maxim Devaev.

unkvm is not affiliated with or endorsed by the PiKVM project; PiKVM is a trademark of its owners.
