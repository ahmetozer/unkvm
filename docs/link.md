# The link: a primary and a helper

Two unkvm instances can work as one KVM: the *primary* captures the target's picture and
sound and serves the web UI; a *helper* is the target's USB keyboard and mouse (its USB port
in gadget mode, [gadget.md](gadget.md)). The helper dials the primary over the network and
the primary routes keyboard and pointer input to it. Same binary on both; what an instance
does follows from its config, not from a role or a board name.

Today's layout: a phone (USB capture dongle) is the primary, a Pi Zero 2 W plugged into the
target is the helper. The link carries keyboard and pointer input, and the viewer's
microphone ([microphone.md](microphone.md)) and camera ([camera.md](camera.md)).

Code: `src/link/` (`key.rs` the link key, `dialer.rs` the dialing side, `primary.rs` the
service and `LinkHid`, `helper.rs` the helper loop, `proto.rs` the messages, `tests.rs` the
loopback tests), `src/hid/route.rs` (`RoutedHid`), the gate in `src/remote/dial.rs`, the
tunnel slot in `src/webrtc/tunnel.rs`.

## Setting it up

On the primary:

```toml
[link]
accept = true          # take one helper on webrtc.udp_port

[functions]            # optional: "auto" picks the helper when no [hid] backend is set
keyboard = "helper"
pointer = "helper"
```

Restart it, then print the key (it needs the TLS private key beside the config file, as
remote access does):

```
unkvm --config /etc/unkvm/config.toml link key
```

The first line on stdout is the key; hints (this host's addresses and UDP port) go to
stderr. On the helper:

```toml
[link]
primary = "192.0.2.10:8090"   # the primary's address and webrtc.udp_port
key = "ulk1.…"                 # the line from `unkvm link key`

[hid]
backend = "otg"                # the USB gadget (docs/gadget.md)
```

A helper runs no web server unless `server.listen` is written in its config file (for
debugging). Its state shows in the primary's UI (Settings > USB helper). `unkvm doctor` on
both ends checks the setup ("link:" block).

An instance cannot be both: `link.primary` together with `link.accept` is refused at start.

## Functions

Each function has a source: `local` (this instance's hardware), `helper`, or `off`. The
default `auto` resolves at start:

| Function | `auto` |
|---|---|
| `keyboard`, `pointer` | `local` when `[hid]` names a backend (`otg`, `mcu-spi`, `mcu-serial`, `mock`, or `auto` with `device`), else `helper` when `link.accept`, else `local` (the mock backend, as without a link) |
| `microphone` | `local` with the USB gadget backend and `[hid.otg] microphone = true` (its UAC2 function) or an explicit `microphone.device`, else `helper` when `link.accept`, else `off` |
| `camera` | `local` with the USB gadget backend and `[hid.otg] camera = true` (its UVC function) or `camera.device = "null"`, else `helper` when `link.accept`, else `off` |

Keyboard calls go to the keyboard's source, pointer calls to the pointer's (`RoutedHid`).
The state is merged: keyboard light and LEDs from the keyboard's source, the mouse fields from
the pointer's. A `helper` function with no helper connected shows red "USB helper not
connected"; with the helper's USB host not `configured` (asleep, suspended) yellow "Target not
reading". Changing `[functions]` needs a restart. The local `[hid]` backend is built only
when some function is `local`.

## The link key

```
ulk1.<F>.<S>          92 characters
F  SHA-256 of the primary's DTLS certificate (the remote identity), base64url, no padding
S  the link secret, base64url, no padding:
   HKDF-SHA256(IKM = TLS private key DER, salt = identity::SALT,
               info = "unkvm link secret v1" || link.generation as u32 big-endian)
```

Nothing is stored: the key follows from the TLS key and `link.generation`. To revoke a key,
raise `link.generation` on the primary, restart it, and give the helper the new line. The key
is a secret: unkvm never logs it, the UI never shows it, `Debug` output hides it.

## Dial and gate

The helper dials like a browser does for remote access ([remote.md](remote.md) "Dialing"):
a full-ICE str0m connection with negotiated data channels (below), whose answer it builds itself
from `link.primary` and the pinned fingerprint F. The ICE username differs in prefix and tag:

```
ul1+<F_helper:43>+<T:8>+<G:22>
G  first 16 bytes of HMAC-SHA256(S, "unkvm link v1" 0x00 || F_helper || T || helper ufrag)
```

The primary's gate checks layout, per-IP rate (20 a minute), tag and replay as for browsers,
but not the time window: a helper may have no clock (a Pi without RTC before NTP). A replayed
username cannot finish DTLS without the helper's private key. A wrong key gets no reply at
all; a right key with a wrong pinned fingerprint passes the gate and fails in DTLS.

- The gate runs while remote access is on **or** `link.accept` is set. With remote access off,
  browser dials are dropped as any foreign packet while helper dials are admitted. Turning
  remote access off or on at run time does not touch the helper's link.
- One helper slot, outside the two browser tunnel slots. A newer helper dial replaces the
  older link (a helper that restarted). Two helpers with the same key therefore keep
  replacing each other.
- A helper tunnel ends after 3 s without a packet (`TunnelLimits::helper_idle`); the
  primary also ends it after 3 s without an answer on `control` (a stalled helper may still
  send ICE and SCTP packets).
- Each attempt has a fresh ICE ufrag and time; the helper's DTLS certificate is new at each
  start of the helper.

## Channels

| id | label | | Content |
|---|---|---|---|
| 1 | `link` | reliable, ordered | JSON messages, both ways (below) |
| 2 | `control` | reliable, ordered | primary to helper: the binary client messages (key 1, button 2, abs 3, rel 4, wheel 5, release-all 6, ping 7, pen 8, touch 9), unchanged; pen and touch only to a helper whose `hid` state lists the digitizer ([digitizer.md](digitizer.md) "Over the link"). Helper to primary: the helper's control loop's JSON (`hid`, `hid_stats`, `pong`, and the others, which the primary ignores) |
| 3 | `mic` | unordered, no retransmissions | primary to helper: the viewer's microphone, one Opus packet per message: version `1`, RTP sequence number (u16 BE), RTP timestamp (u32 BE, 48 kHz), the Opus packet ([microphone.md](microphone.md)) |
| 4 | `camera` | reliable, ordered | primary to helper: the viewer's camera frames (the 24-byte frame header and a JPEG, [camera.md](camera.md)) in chunks of `remote::chunk`, the primary's own chunk sequence. The engine holds the frame being sent and the next one (a newer frame replaces them) and moves chunks into SCTP only while nothing else waits and the channel holds less than 32 KiB, so input never waits behind more than that. The helper answers with `camera` messages on `link` |
| 5 | `media` | reliable, ordered | virtual media requests, both ways ([virtual-media.md](virtual-media.md) "Over the link", `src/link/media.rs`): binary messages of a tag, the request id (u32 BE) and a payload: `request` (JSON `method`, `uri`, `headers`), body `data` (16 KiB at most), `end`, `abort` (primary to helper), `response` (JSON `status`, `headers`), `credit` (u32 BE, helper to primary). A body is at most 256 KiB ahead of the helper's credit. The engine moves the primary's messages into SCTP only while nothing else waits and the channel holds less than 32 KiB (`BULK_WINDOW`), so input never waits behind more than that of an upload |

`link` messages:

```json
{"type":"hello","link":1,"version":"0.1.0","functions":{"keyboard":{"boot":true},"pointer":{"absolute":true,"relative":true},"microphone":{"rate":48000,"channels":1},"camera":null},"usb":{"state":"configured"}}
{"type":"hello","link":1,"use":["keyboard","pointer","microphone"],"watchdog_ms":1000}
{"type":"health","temp_c":48.3,"throttled":"0x0","wifi_rssi_dbm":-58,"wifi_power_save":true,"uptime_s":5120,"load1":0.21,"mem_free_mb":310,"clock_synced":true,"watchdog_releases":0}
{"type":"usb","state":"suspended"}
{"type":"hid_reset","id":1,"level":"reset"}
{"type":"hid_reset_result","id":1,"ok":true,"message":"released every key and button; the target read the release"}
{"type":"hid_reset_result","id":2,"ok":false,"code":"refused","message":"Re-plug USB is off: ..."}
{"type":"digitizer","id":3,"mode":"pen"}
{"type":"digitizer_result","id":3,"ok":true,"message":"pen & touch is pen; ..."}
```

`digitizer`, `digitizer_save` and `digitizer_result` (helper feature `digitizer`): the pen &
touch digitizer switched and saved on the helper ([digitizer.md](digitizer.md) "Over the
link").

- `hello` (helper): `link` is the protocol's major version, `functions` what it offers
  (`null` = not offered), `usb` the USB host state of its gadget (the UDC's `state` file),
  `features` the optional messages it answers (`["hid_reset", "keep_awake", "media"]`; absent from an older helper).
  `media`: it serves virtual media on channel 5 (also when its own `[media]` is off, which its
  answers then say); to a helper without it the primary sends nothing there and its
  `/api/media` answers `helper_unsupported` at once. Channel 5 is negotiated out of band, so it
  opens with an older peer too and simply stays unused; no link version change.
- `hello` (primary): the functions it takes from the helper and the watchdog time.
- `health` (helper, every 5 s): each field `null` when the kernel does not tell.
  `wifi_power_save` needs `iw`. A helper that offers the microphone adds `mic`, its player's
  figures (as `playout` in `GET /api/mic`).
- The helper offers `microphone` only when its gadget's UAC2 function is bound, which needs
  `[hid.otg] microphone = true` in the helper's config (off by default). A primary that uses a
  microphone the helper does not offer shows it in the microphone's status only (the keyboard
  and mouse lights stay as they are) and sends nothing on channel 3 (the packets count as
  `drops.no_destination` in `GET /api/mic`). An older helper ignores channel 3.
- Channel 3 never holds up channels 1 and 2: SCTP sends unordered data before ordered data,
  so the primary keeps at most 3 KiB of microphone audio in SCTP and 1 KiB waiting in the
  engine; beyond that the oldest packets are dropped (`drops.link_backlog`). After a stall
  keyboard and mouse wait behind at most those 4 KiB, not behind seconds of audio.
- `usb` (helper): on change.
- `hid_reset` (primary) and `hid_reset_result` (helper): see "Reset HID" below.
- `keep_awake` (primary): see "Keep awake" below.
- A different `link` major version: the primary closes the link and shows "helper runs unkvm
  X, link version N; ... update one of them".

The helper runs the same control loop as for a browser's control socket (`control::serve`)
on channel 2, with a session of its own that never times out, into its local HID backend.

## Reset HID

`POST /api/hid/reset` resets whichever backend serves the keyboard
and pointer (`RoutedHid` resets each distinct source). For a function that comes from the
helper, `LinkHid` sends `hid_reset` (`id`, `level`) on `link`; the helper runs the reset on its
own backend (`HidBackend::reset`, the same code as a local reset: the MCU's reset pulse, or the
gadget's release / re-plug, [gadget.md](gadget.md) "Reset") and answers `hid_reset_result` with
the same `id`: `ok` and `message` (what was done), or `code` and `message` as the API's. The
page shows "Done by the USB helper in 1.2 s: ..." or the helper's error.

- The helper's own `hid_stats` (on `control`) carry its `reset_levels` and `reset_note`; the
  primary passes them on with `reset_by: "helper"`, so the button offers what the helper can do
  (for example no "Re-plug USB" while its gadget serves the camera).
- No helper connected: refused at once, 503 `helper_not_connected`; nothing waits.
- Compatibility: link messages of an unknown type are ignored by both sides, so an older helper
  would never answer. A helper that answers says so in its hello (`features: ["hid_reset"]`); to
  a helper without it the primary sends nothing and refuses at once with 409
  `helper_unsupported` ("The USB helper runs unkvm X, which does not support Reset HID over
  the link; update unkvm on the helper"). An older primary never sends `hid_reset` and ignores
  the new hello field. No link version change.
- Bounded waits: the helper answers within 11 s (its own timeout on the backend's reset); the
  primary gives up after 13 s ("did not answer the reset"), and fails a reset in flight at once
  when the link drops ("disconnected before it answered"). The API's own limit is 15 s.
- `hid_reset` travels on `link`, input on `control`: input queued just before the reset may
  arrive after it (as with a local reset, the page releases nothing of its own).

## Keep awake

When the pointer comes from the helper, keep-awake ([config.md](config.md) `[hid.keep_awake]`)
runs on the helper, not on the primary: the helper's own engine moves its gadget's pointer, so
`always` keeps going while the link is down (a 3 s loss, a primary that restarts) and the
watchdog (which releases keys and buttons, never moves) does not interfere; nothing about the
circle crosses the link. The primary sends the settings on `link` once the link is up and on
every change:

```json
{"type":"keep_awake","mode":"always","idle_secs":10,"radius":3,"period_ms":2000,"interval_ms":80,
 "streaming":true,"absolute":true,"abs_per_px":[34.13,60.68],"centre":[0,0]}
```

`streaming`: a viewer streams the picture on the primary; `absolute`: the viewers drive the
absolute pointer; `abs_per_px`: absolute units per screen pixel (from the picture's size and
`pointer_area`); `centre`: the pointer area's middle. The helper counts what arrives on
`control` (keys, buttons, moves, wheel) as input, as the primary's control loop does, and
reports in its control loop's `keep_awake` message whether it circles; the primary shows that
with `by: "helper"`. Its settings are not saved on the helper (they come again on the next link).

- Link lost: `always` goes on; `on_stream` stops (the helper cannot know about viewers now) and
  starts again when the new link brings `streaming: true`.
- A helper that runs it says so in its hello (`features: ["hid_reset", "keep_awake"]`). To one
  without it the primary sends nothing and reports `supported: false` with "The USB helper runs
  unkvm X, which does not support keep-awake; update unkvm on the helper".

## Release and reconnect

1. The primary pings on `control` every 250 ms (`t` = its monotonic µs). The pongs give the
   round trip; p50 and p99 over 60 s are in the status.
2. Watchdog on the helper: nothing on `control` for `watchdog_ms` (1000): release every key
   and button (as a release-all in the control loop's order, so no queued key-down can come
   after it), log once, count it (`watchdog_releases`). Input after that is handled again.
3. The helper sees nothing from the primary for 3 s: the link is dead; it closes it (its
   control loop ends, which releases everything) and dials again.
4. A new link starts with release-all on both sides: the helper clears its backend, the
   primary's first `control` message is release-all (6).
5. The last viewer leaves the primary: its `clear` goes over the link as release-all.
6. Helper stop: the gadget backend's stop path (release, unbind, docs/gadget.md).
7. Reconnect delays on the helper: 0.5, 1, 2, 4, then 5 s, each ±20 %; back to 0.5 s after a
   link that lasted 10 s. `link.primary` is resolved again on every attempt. One log line per
   change of the reason, at most one "still trying" line a minute.
8. Input while no helper is connected is dropped (counted as `events_dropped`), never queued
   for later.

On the primary, input for the helper waits in a queue that moves into SCTP while less than
8 KiB wait there; meanwhile adjacent moves merge (absolute: the last wins; relative and
wheel: summed), keys and buttons never merge and are never dropped while the link is up.

### Diagnosing a lost link

Both ends log what moved over the link when it ends, so a link that dropped because no UDP got
through can be told from one where UDP flowed but SCTP data did not:

```
link: helper lost: no answer from the helper for 3 s; udp in 9120 datagrams / 1032220 B (last 3.0 s ago), out 9876 / 2101234 B; channel data last 3.0 s ago
link: tunnel 7 from 192.0.2.20:51234 ended after 812.4 s: no packet from the helper for 3.0 s; udp in ...
link: lost after 812.1 s: nothing from the primary for 3 s; udp in 9870 datagrams / ... (last 0.1 s ago), out ...; channel data last 3.2 s ago; send errors: ENOBUFS 41; dialing again
```

"last N s ago" for datagrams about the same as for channel data: nothing arrived at all (the
network, or the other side's Wi-Fi stopped sending). Datagrams recent but channel data old:
UDP gets through (ICE consent, SCTP heartbeats) but no data does. On the helper a failed UDP
send (Wi-Fi down, a full send queue) is logged once with its errno, then summarised at most
every 10 s (`link: N UDP sends failed in the last 10 s: ENOBUFS 40, ENETUNREACH 2`); the counts
by errno are in the "lost" line. Nothing secret is logged (addresses and counts only).

## Status

The `helper` control message and `GET /api/link` (login required;
adds `health` and `watchdog_ms`):

```json
{"type":"helper","connected":true,"since_s":0,"rtt_ms_p50":3.1,"rtt_ms_p99":9.8,"reconnects":0,
 "usb_state":"configured","functions":{"offered":["keyboard","pointer"],"used":["keyboard","pointer"]},
 "version":"0.1.0","address":"192.0.2.20:51234","error":null,
 "events_sent":120,"events_merged":14,"events_dropped":0}
```

## Wi-Fi power save

With power save on, a Wi-Fi helper answers late now and then (the round trip's p99 shows it).
unkvm does not change network settings; the helper's `doctor` and the UI warn. To turn it off
on a helper: `iw dev wlan0 set power_save off` (for good: a drop-in of the unkvm unit with
`ExecStartPre=-/usr/sbin/iw dev wlan0 set power_save off`).

## Tests

- Unit: the key (encode, parse, a wrong generation), the `ul1+` tag (link secret only; the gate
  key cannot make a helper dial and the reverse), a helper dial with time 1970 accepted once,
  browsers off with helpers on, `RoutedHid` routing and state merge, `LinkHid` merging and
  offline drops, `[functions]` resolution, the backoff.
- Loopback (`src/link/tests.rs`, the real engine, the real helper loop, `MockHid`):
  - 10 000 scripted events in order through `RoutedHid` → `LinkHid` → link → the helper's
    control loop: keys and buttons exact and in order, relative moves and wheel summing to
    the same, the last absolute position the same, nothing held;
  - link kill: a held key is released by the helper's watchdog about 1 s after the link
    stalls, the primary reports offline within 3.5 s, after the stall the link comes back and
    starts with release-all before any input;
  - a wrong key (or another generation's, or the gate key) gets no reply; a wrong pin never
    opens; one helper slot beside two browser tunnels, a newer helper replaces the older;
  - remote access off keeps the helper, on again admits browsers without touching it;
  - Reset HID: a reset asked on the primary reaches the helper's backend and its answer comes
    back (a refusal with its code too); no helper, a helper that went away, and an older helper
    (no `features`, ignores `hid_reset`) are refused at once; a reset nobody answers times out.
  - Virtual media: the same requests to a local drive and through the link answer the same
    (codes, headers, bodies) and the helper's fake configfs drive does what they say; an upload
    cut by a stalled link answers 503 `helper_offline`, keeps its `.part` on the helper and
    continues through the primary after the reconnect (a different fingerprint is still
    `mismatch`); no helper, an older one and one without `isodir` are refused at once with their
    code; keys during an upload on a 1 MB/s link stay under 150 ms (about 40 ms measured) while
    the upload runs at the link's speed.
  - Keep awake: the primary's settings reach the helper, which circles and says so; `always`
    goes on while the link is stalled, `on_stream` stops with the link and resumes after the
    reconnect; input from the primary stops it with no drift; an older helper is reported
    unsupported.
