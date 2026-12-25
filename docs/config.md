# Config reference: `[hid]`, `[functions]`, `[microphone]`, `[camera]`, `[media]`, `[mcp]`, `[link]`, `[net]`

The config file is TOML (`/etc/unkvm/config.toml`; `unkvm config --print-default` prints
every section with its defaults). This page covers the keyboard and mouse sections, the microphone and the link to a helper instance. Unknown
keys are ignored.

## `[hid]`

| Key | Default | Meaning |
|---|---|---|
| `backend` | `"auto"` | `"auto"`: `mcu-serial` when `device` is set, else `mock`; it never picks the SPI link or the USB gadget by itself. `"mock"`: input goes nowhere. `"mcu-serial"`, `"mcu-spi"`: PiKVM's HID microcontroller over a serial port or SPI (PiKVM v0/v1). `"otg"` (also `"gadget"`): this machine's USB port is the keyboard and pointer, see [gadget.md](gadget.md) |
| `device` | `""` | serial device of the MCU (`mcu-serial`), e.g. `/dev/kvmd-hid` |
| `speed` | `115200` | serial baud rate |
| `read_timeout`, `read_retries`, `common_retries`, `retries_delay`, `errors_threshold` | 2.0, 5, 5, 0.5, 5 | MCU link timing (kvmd's meaning) |
| `reset_self` | `false` | the MCU reboots itself on "reset required" (Pico HID) instead of unkvm pulsing `reset_pin` |
| `noop` | `false` | do not talk to the MCU |
| `gpio_device` | `"/dev/gpiochip0"` | GPIO chip for the reset and power-detect lines |
| `reset_pin`, `reset_inverted`, `reset_delay`, `reset_settle`, `reset_on_start` | -1, false, 0.1, 1.0, true | MCU reset line (PiKVM v1: 25, true) |
| `power_detect_pin`, `power_detect_pull_down` | -1, false | GPIO that reads high while the target side of the MCU is powered |
| `pointer` | `"default"` | which pointer the page drives: `"default"` (the backend's: `otg.relative_mouse`, or what the MCU reports), `"absolute"` or `"relative"`; the last two only with a backend that has both (the USB gadget, also through a helper). Set at run time in Settings › Input (`PUT /api/hid/pointer`); Save in the panel writes it here |
| `pointer_area` | `[0, 0, 100, 100]` | the part of the target's absolute pointer range the captured display covers, `[x, y, width, height]` in percent (hundredths kept; at least 1 a side). For a target whose absolute range spans several displays, e.g. `[50, 0, 50, 100]`: the captured display is the right one of two equal displays side by side. Applied on the primary to every absolute move (mouse, touch, wake); the first and last pixel of the captured display stay on it. A bad value refuses the start. Settings › Input › Captured display |
| `pointer_bars` | `"auto"` | `"auto"`: when the picture has black bars around it (a tablet or phone mirrored over HDMI into a wider capture mode), every absolute move from the page (mouse, touch, wake) is mapped through the picture inside them, found on the server while someone streams; a position on a bar goes to the nearest edge. `"off"`: the whole frame is the target's screen. Applied before `pointer_area`. Settings › Input › Black bars |

## `[hid.keep_awake]`

Keep-awake: after `idle_secs` without user input the pointer draws a tiny circle so the target
never goes to sleep. Set at run time in Settings › Input › Keep awake (`PUT /api/hid/keep_awake`)
or with the MCP tool `settings_set` ([mcp.md](mcp.md)); in memory until Save in the panel writes it here. A bad value refuses the start.

| Key | Default | Meaning |
|---|---|---|
| `mode` | `"off"` | `"off"`; `"on_stream"`: only while at least one viewer streams the picture (WebRTC, MJPEG or remote); `"always"`: whenever nobody gives input, also with no browser open |
| `idle_secs` | `10` | seconds without input (keys, buttons, moves, wheel from any viewer; paste; Wake target) before it starts; 1 to 86400 |
| `radius` | `3` | radius of the circle in screen pixels (relative pointer: mouse counts); 1 to 50 |
| `period_ms` | `2000` | one circle takes this long; 200 to 60000, at least 4 moves |
| `interval_ms` | `80` | one move this often; 20 to 1000 |

Off by default: a moving pointer is a change on the target nobody asked for. It runs on the
device whose USB is the pointer: this one, or the USB helper when `[functions] pointer` is the
helper (the primary sends it the settings over the link, docs/link.md; a helper ignores its own
`[hid.keep_awake]`). Input stops it at once (and it does not start while a mouse button is held) and the pointer goes back to where the user left it:
absolute pointer, a circle through that position (on the side towards the screen's middle);
relative pointer, deltas that sum to zero each circle, the started circle undone. With an
absolute position not known yet (nobody moved the pointer since the start) a backend with both
pointers (the USB gadget) uses the relative one, so the pointer does not jump. No button is ever
pressed. Some targets switch modes on pointer movement (an iPad shows its pointer, a convertible
leaves tablet mode); keep the radius small.

## `[hid.spi]` (backend `mcu-spi`)

| Key | Default | Meaning |
|---|---|---|
| `bus`, `chip` | 0, 0 | `/dev/spidev<bus>.<chip>` |
| `hw_cs` | `false` | use the controller's chip select |
| `sw_cs_pin` | -1 | GPIO used as chip select (PiKVM v1: 7) |
| `sw_cs_per_byte` | `false` | toggle chip select around every byte (Pico firmware) |
| `max_freq` | 100000 | Hz |
| `block_usec` | 1 | delay after each transfer, µs |
| `read_timeout` | 0.5 | seconds |

## `[hid.otg]` (backend `otg`)

| Key | Default | Meaning |
|---|---|---|
| `name` | `"unkvm"` | configfs gadget directory. unkvm only touches a gadget of this name that carries its mark (configuration string `unkvm`) |
| `udc` | `""` | UDC to bind; empty = the first in `/sys/class/udc` |
| `vendor_id`, `product_id` | `0x1D6B`, `0x0104` | USB IDs (Linux Foundation, Multifunction Composite Gadget) |
| `usb_version`, `device_version` | `0x0200`, `0x0100` | `bcdUSB`, `bcdDevice` |
| `manufacturer`, `product` | `"unkvm"`, `"unkvm Composite Device"` | USB strings |
| `serial` | `""` | serial number string; empty = none |
| `self_powered` | `true` | `bmAttributes` bit 6: the device has its own supply (powered hub) |
| `max_power` | 100 | `MaxPower`, mA |
| `remote_wakeup` | `true` | set `wakeup_on_write` and `bmAttributes` bit 5 when the kernel has the attribute |
| `relative_mouse` | `false` | the browser starts in relative mode. The host sees both pointers either way; `[hid] pointer` overrides it at run time |
| `relative_buttons` | `false` | with the absolute pointer, send the buttons and the wheel on the relative pointer (no motion) and only the position on the absolute one: for iPadOS, which moves its pointer from an absolute pointer but ignores its buttons ([gadget.md](gadget.md)). Set it on the instance with the gadget (the USB helper when there is one) |
| `microphone` | `false` | give the gadget a UAC2 microphone function ([microphone.md](microphone.md)). Off by default: it changes the USB descriptor (device class 0xEF interface association, an isochronous endpoint), which some BIOSes and KVM switches enumerate badly. Needed on an instance that plays the viewer's microphone into its own gadget, also on a USB helper that should offer the microphone to its primary |
| `camera` | `false` | give the gadget a UVC camera function ([camera.md](camera.md)), with the sizes and rates of `[camera]`. Off by default for the same reasons as the microphone; also, with it the whole gadget stays off the bus until unkvm holds the function's video node (it does from the bind on, and builds the gadget without the camera if it cannot). Needed on an instance that sends the viewer's camera into its own gadget, also on a USB helper that should offer the camera |
| `digitizer` | `"off"` | give the gadget a pen and/or touch digitizer function ([digitizer.md](digitizer.md)): `"off"`, `"pen"`, `"touch"` or `"pen+touch"`. Off by default: it adds a HID function the target enumerates (a re-plug when changed). Also changed at run time in Settings › Input "Pen & touch" (the gadget re-plugs), kept until the web UI's Save writes it here (on a helper: the primary's Save asks the helper to). With `backend = "mock"` the mock reports it, for trying the web UI |
| `keyboard_device`, `mouse_device`, `mouse_rel_device` | `""` | override `/dev/hidgN` of the keyboard, absolute and relative pointer (default: from the function's `dev` number) |
| `init_timeout` | 5.0 | seconds to wait for the `/dev/hidgN` nodes after binding |
| `gadget_root`, `udc_root`, `dev_root` | `/sys/kernel/config/usb_gadget`, `/sys/class/udc`, `/dev` | where to look (tests) |

Changing `[hid.otg]` takes effect at the next start; the host then sees the device
re-plug. kvmd-era keys such as `config` are ignored.

## `[functions]`

Where each target-facing function comes from ([link.md](link.md) "Functions"). Each key is
`"auto"` (default), `"local"`, `"helper"` or `"off"`. Changing it needs a restart.

| Key | `auto` means |
|---|---|
| `keyboard`, `pointer` | `local` when `[hid]` names a backend, else `helper` when `link.accept`, else `local` (mock) |
| `microphone` | `local` with the USB gadget backend and its microphone asked for (`hid.backend = "otg"` and `[hid.otg] microphone = true`: the gadget then gets a UAC2 function) or an explicit `microphone.device`, else `helper` when `link.accept`, else `off` |
| `camera` | `local` with the USB gadget backend and its camera asked for (`hid.backend = "otg"` and `[hid.otg] camera = true`) or `camera.device = "null"`, else `helper` when `link.accept`, else `off` |

## `[camera]`

The USB camera the target sees (when `[functions] camera` is `local`, and on a helper). See
[camera.md](camera.md). Changing it needs a restart; sizes and rates change the USB descriptor.

| Key | Default | |
|---|---|---|
| `device` | `"auto"` | `"auto"`: the gadget's UVC function; `"null"`: an emulated host that streams the first size at the first rate (tests, trying the path without a gadget) |
| `sizes` | `["640x480", "1280x720"]` | frame sizes offered (MJPEG), the default first; one to four, 16x16 to 1920x1080 |
| `fps` | `[15, 30, 10]` | rates offered for every size, the default first; one to four, 1 to 60 |
| `link_kbps` | `5000` | with the camera on a USB helper (on the primary): the most its frames take of the link, kbit/s; 0: no limit (keyboard and mouse share the link: docs/camera.md) |

## `[media]`

Virtual media: images shown to the target as a USB CD-ROM or flash drive by the USB gadget. See
[virtual-media.md](virtual-media.md). Changing it needs a restart. With a USB helper it belongs in
the helper's config (its gadget holds the drive; the primary's page drives it over the link).

| Key | Default | Meaning |
|---|---|---|
| `isodir` | `""` | directory of the images (`.iso`, `.img`), absolute; made at start when missing. Empty: no virtual media, and the gadget has no mass storage function |
| `max_size_mb` | `0` | largest image an upload may make, MiB; 0: only the free space limits it |

## `[mcp]`

The MCP server for AI clients such as Claude Code (`/mcp`). Off by default; changing it needs a
restart. Keys, `[[mcp.token]]` entries and the set-up: [mcp.md](mcp.md).

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | serve `/mcp` on `server.listen` (HTTPS unless `tls.enabled = false`) |
| `http_listen` | `""` | also serve `/mcp` (only that) over plain HTTP on this address, e.g. `"0.0.0.0:8081"` |
| `pairing` | `true` | a client without a token may ask for a one-time code approved in the web UI |
| `pairing_code_secs` | `300` | validity of a pairing code, seconds |
| `log_size` | `50` | tool calls kept in memory for the web UI |

`[[mcp.token]]` (`unkvm mcp-token add` writes one): `name`, `scopes` (`view`, `control`,
`media`) and `hash` (argon2id of the token) or `file` (a file holding the token).

## `[microphone]`

How the viewer's microphone is played on this host (when `[functions] microphone` is `local`,
and on a helper). See [microphone.md](microphone.md).

| Key | Default | Meaning |
|---|---|---|
| `device` | `"auto"` | the USB gadget's UAC2 sound card; or a playback PCM (`/dev/snd/pcmC1D0p`), `"hw:N[,D]"`, a card id; `"null"` plays nothing in real time (tests) |
| `latency_ms` | `50` | from a packet's arrival to the host: jitter buffer plus the device's two 10 ms periods (30-500) |

## `[link]`

A primary sets `accept` (and maybe `generation`, `watchdog_ms`); a helper sets `primary` and
`key`. Both at once is refused at start. See [link.md](link.md).

| Key | Default | Meaning |
|---|---|---|
| `accept` | `false` | primary: take one helper on `webrtc.udp_port` (its dials are dropped otherwise) |
| `generation` | `0` | primary: generation of the link key; raising it revokes the current key (`unkvm link key` prints the new one) |
| `watchdog_ms` | `1000` | primary: the helper releases every key and button after this long without a message from the primary (100-60000) |
| `primary` | `""` | helper: the primary's `"host:port"` (its address and `webrtc.udp_port`). Set: this instance is a helper and runs no web server unless `server.listen` is written in the file |
| `key` | `""` | helper: the line `unkvm link key` printed on the primary. A secret |

## `[net]`

How host names (STUN servers, `remote.public_address`, `webrtc` external addresses,
`link.primary`) are looked up. Code: `src/resolve/`.

| Key | Default | Meaning |
|---|---|---|
| `dns_servers` | `[]` | DNS servers (`"ip"` or `"ip:port"`, port 53 by default) asked first when the system resolver fails |

The system resolver is asked first. unkvm is a static (musl) binary: it reads only
`/etc/resolv.conf`, and some hosts have none (Android) or list no nameserver; it is then asked
for at most 1 s (it still answers from `/etc/hosts`). When it fails, a built-in DNS client sends
an A and an AAAA query (1.5 s, two tries per server) to, in order: `dns_servers`, the
nameservers the OS publishes as `net.dns1`..`net.dns4` (read with `/system/bin/getprop` where
that program exists), and the default gateway (`/proc/net/route`, main table only). A "no such
name" answer ends the search; silence or a server error moves on to the next server. Answers
are kept for their TTL (30 s to 10 min). `unkvm doctor` (`dns:` section) shows the
`resolv.conf` nameservers and the fallback servers in order, with where each comes from.
