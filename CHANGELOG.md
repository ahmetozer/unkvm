# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/).

## [0.1.0] - unreleased

First public version.

### Added

- Web UI toolbar: more compact, movable anywhere by drag (snapping to six docks) or by keyboard, collapsible to a pill,
  remembered per browser; it reappears only near itself and hides no clickable area; connected AI
  clients are an AI button in it.
- Video: capture from a USB HDMI dongle (UVC, MJPEG or YUYV), an HDMI-CSI bridge (TC358743) or a
  test pattern; WebRTC delivery with bitrate control and presets; encoder order hardware H.264
  (V4L2 M2M), software VP8 (libvpx), MJPEG passthrough ("Lowest latency"); hardware or software
  MJPEG decoding, both choosable live in the settings panel (video encoder: Auto, Hardware
  H.264, Software VP8).
- JPEG quality of the capture device, changed while it runs (Settings > Video, MCP
  `settings_set` `jpeg_quality`, `[video] jpeg_quality`): through the V4L2 control, or over HID
  on MS2130 dongles; hidden where the device has neither.
- Input: keyboard and mouse through the USB gadget (configfs), or PiKVM-compatible HID
  microcontrollers over SPI or serial; absolute and relative pointer, touch, on-screen keys,
  keep-awake, HID reset line.
- Pen and touch in the web UI for a device with a USB digitizer (docs/digitizer.md): a stylus
  as a real pen (pressure, tilt, barrel button, eraser, hover) and a Touchscreen touch mode
  with multi-touch; without one they drive the mouse as before.
- USB pen and touch digitizer on the gadget (`[hid.otg] digitizer = "pen" | "touch" |
  "pen+touch"`, off by default; docs/digitizer.md): one more HID function with a Windows Ink
  pen and a 10-contact touchscreen, the Contact Count Maximum answered through `f_hid`'s
  GET_REPORT ioctl; pen and touch forwarded to a USB helper over the link. The mode can be
  changed at run time (Settings › Input "Pen & touch", `PUT /api/hid/digitizer`, MCP
  `settings_set` `digitizer`; the gadget re-plugs), also on a USB helper, and is written by the
  web UI's Save into the config file of the instance with the gadget. With the camera on the
  gadget, the switch and "Re-plug USB" stop the camera and serve it again after the re-plug
  (before, re-plug was refused there); a camera that cannot start again is removed so keyboard
  and mouse keep working.
- Settings › Input: "Pen & touch" switches the USB digitizer (Off / Pen / Touch / Pen + touch)
  at run time after a confirmation; palm rejection in Touchscreen mode ignores fingers while the
  pen is near and for 0.3 s after ("Ignore touch while the pen is near", on by default, per
  browser).
- Primary and helper roles connected by the link; the helper provides USB keyboard, mouse,
  sound card and webcam to the target.
- Sound from the target to the browser (Opus), viewer microphone and camera to the target.
- Virtual media: an ISO or disk image from `[media] isodir` shown to the target as a USB CD-ROM
  or flash drive by the gadget; upload (resumable), insert, eject and delete in the web UI. With
  a USB helper the drive and images are the helper's and the primary's page drives them over the
  link (uploads streamed with flow control, input first).
- MCP server for AI clients (`/mcp`, Streamable HTTP, off by default): screenshot, status,
  typing, key combinations, mouse (move, click, scroll, drag along a path) and virtual media
  tools, the mouse mapped through the target's picture when the screenshot has black bars
  around it (an iPad mirrored over HDMI) and clicking with a hand's timing; access by a
  persistent token (`unkvm mcp-token add`) or a one-time pairing code approved in the web UI,
  also through remote access; connected clients, a disconnect and the recent tool calls in the web UI.
- MCP tools `wake_target` (wake the screen and wait for a picture), `settings_get` and
  `settings_set` (video, pointer and keep-awake settings, never written to the config file);
  keep-awake does not start while a
  mouse button is held.
- `[hid] pointer_bars` (Settings › Input › Black bars, default Auto): the server finds black bars
  around the picture (an iPad mirrored over HDMI) and maps the page's absolute pointer through
  the picture inside them, so the target's cursor lands under the user's across the whole width;
  the same detector serves the MCP mouse tools and the page's picture shape, which no longer
  samples the picture in the browser.
- `[hid.otg] relative_buttons`: the absolute pointer's buttons and wheel go out on the relative
  pointer, for iPadOS, which moves its pointer from an absolute pointer but ignores its buttons.
- Remote dial-in without a VPN or relay, with optional UPnP, NAT-PMP, PCP and STUN assistance.
- Web UI embedded in the binary: first-run password setup, login, settings panel, installable app.
- Settings changed at run time (web UI or MCP) stay in memory; the panel lists what differs
  from the config file and its Save button writes it there.
- HTTPS with a generated certificate or a local CA (`unkvm tls`).
- `unkvm install` (systemd or OpenRC), `doctor`, `config`, `passwd`, `video-formats`, `hid-probe`,
  `video-dump`, `licenses`.
- Read-only root filesystem support.
- Static musl builds for aarch64, armv7 and x86_64; release workflow with `SHA256SUMS`.
