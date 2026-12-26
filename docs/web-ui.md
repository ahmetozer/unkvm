# Web UI

Source in `web/` (TypeScript, Svelte 5, Vite). The built files in `web/dist` are
**not tracked** (git-ignored); they are embedded into the binary by `rust-embed`, and
`build.rs` fails with a hint when they are missing. `make web` builds them (Node 26 and
npm 11 are what CI uses) and the `make` build, test and lint targets do it when `web/dist`
is missing; after changing anything in `web/src`, run `make web` again. `make web-check`
runs the type check and unit tests.
`npm run dev` in `web/` proxies `/api` to a running unkvm (`UNKVM_URL`, default `https://localhost:8443`);
`UNKVM_MOCK=1 npm run dev` serves a fake device from memory instead (`web/build/devmock.ts`, dev server only, never in `vite build`) to look at the UI without one.
`node_modules` is git-ignored. The page makes no external request: system fonts only,
no CDN, no STUN; the server sends a CSP of `default-src 'self'` with the HTML.

## How pages are served

One single-page app. `/`, `/login` and `/assets/*` are plain public GETs of embedded
files (hashed files under `assets/` are cached immutably, HTML is `no-cache`). The app
asks `GET /api/session` on load: 200 shows the remote screen, 401 shows the login form
(address bar becomes `/login`), 403 `setup_required` shows the first-run password form.
The auth guard is unchanged except that, before a password exists, static GETs pass
through instead of returning an inline page. `/` still redirects to `/login` without a
session.

The login survives a restart of the device's server (README, "Logins survive a restart"). The
control socket and the MJPEG stream ask `GET /api/session` when they drop: only a 401 or 403
ends the page's login; no answer at all (the server restarting, the network gone) is retried
with backoff, and the page carries on when the device is back.

The login is a sealed token in the cookie whose idle timeout slides only when an HTTP request
carries it (the server answers with a resealed cookie). A page that only uses its control
socket therefore asks `GET /api/session` every `refresh_s` seconds, the step the server gives
in that answer (`keepLoginFresh` in `lib/api.ts`); the answer is not acted on.

## Layout of `web/src`

| File | Role |
|---|---|
| `lib/player.ts` | `RTCPeerConnection` receive-only H.264, offer/answer, stats polling |
| `lib/reconnect.ts` | backoff and reconnect state machine (pure, unit-tested) |
| `lib/watchdog.ts` | connected but no picture: report, nudge, re-offer, give up with Retry; autoplay refusal (pure, unit-tested with fake timers) |
| `lib/bandwidth.ts` | settings and stats API for the Settings panel (pure parts unit-tested) |
| `lib/processing.ts`, `lib/settingspanel.ts` | the Settings panel's figures from the stats, focus and key rules (pure, unit-tested) |
| `lib/stats.ts` | `getStats()` samples to numbers (pure, unit-tested) |
| `lib/control.ts` | `/api/control` WebSocket: state store, `send()`, ping/RTT. A socket that delivers nothing for 15 s (the server answers each 5 s ping), or whose ping goes unanswered for 4 s after the page becomes visible again, is dropped and connected again: iOS Safari (after the background) and VPNs can leave a socket "open" that carries nothing, so input went nowhere and state stopped while HTTP requests still worked |
| `lib/session.ts` | wires player (H.264 or MJPEG) and control; decides what the screen says |
| `lib/mjpeg.ts` | "Lowest latency": `/api/video/mjpeg` frames (WebSocket) or the tunnel's `mjpeg` channel behind the same shape, `createImageBitmap` (one at a time, newest waits), ack, stats, fallback, the remote throughput guard (pure parts and the player against fakes unit-tested) |
| `lib/remote/mjpegchannel.ts`, `mjpegchunk.ts` | the tunnel's `mjpeg` channel as a socket for the player: start/stop, chunk reassembly, acks for pictures that will not complete (unit-tested; chunks pinned to `src/remote/vectors.json`) |
| `lib/videomode.ts` | which mode runs, remembered per device (`localStorage` `unkvm.videoMode`), switching and fallback to H.264 (pure, unit-tested) |
| `lib/input/` | keyboard, mouse, pen and touch input (see Input below); `index.ts` is the DOM glue, the rest is pure and unit-tested (`digitizer.ts`: pen and touchscreen messages, contact slots, backlog merging, palm rejection) |
| `lib/digitizermode.ts` | Settings > Input "Pen & touch": `PUT /api/hid/digitizer` and the row's confirm / progress / result flow (pure, unit-tested) |
| `lib/signalling.ts` | per-page `client_id` and offer error handling (HTTP 429 stops the retries) |
| `lib/link.ts` | how the device is reached: direct (own origin) or remote (dial-in tunnel); `request()` for every HTTP call, `openControl()` for the control socket, `openMjpeg()` for the MJPEG pictures (see Remote access below) |
| `lib/remote/` | dial-in client: `wire.ts` (ufrag, tag, answer SDP), `frame.ts` + `http.ts` (HTTP over the `api` channel), `controlchannel.ts` (`control` channel as a socket), `record.ts` (endpoint record in IndexedDB), `keeper.ts` (refresh, Settings info), `resume.ts` (remembered login), `settings.ts` (the Remote access switch), `dial.ts` |
| `views/` | `Main` (remote screen), `Screen`, `Toolbar`, `SettingsPanel` (+ `VideoSection`, `ProcessingSection`, `InputSection`, `AboutSection`, `Fold`), `HidLights`, `StatsOverlay`, `AuthForm`, `Latency` |

## No picture although connected, still picture

The page sits on "Waiting for video" (yellow) while ICE is connected but the `<video>` has not
fired `playing`. `lib/watchdog.ts` (driven by `lib/player.ts`) does not let that last:

| After | The page does | On screen |
|---|---|---|
| 0 s | nothing; `play()` was called on the new stream | Waiting for video |
| `play()` rejected with `NotAllowedError` (autoplay refused: iOS Low Power Mode, browser setting) | reports it, stops waiting | **Tap to start video** with a Start video button; the tap calls `play()` inside the gesture |
| 4 s | reports the browser's video statistics (`video-stall` to `/api/client-log`), calls `play()` again, re-attaches the stream, asks the device for a keyframe (`POST /api/webrtc/session/{id}/keyframe`) | Waiting for video, "asking the device again" |
| 4 s more | reports again, tears the connection down and makes a new offer | Waiting for video, "reconnecting the video" |
| 3 attempts | reports and stops | **No picture from the video stream**, buttons Retry and (if the device offers MJPEG passthrough) Use Lowest latency. Nothing switches by itself |

When the device says the H.264 encoder failed (`encoder_error` in the control channel's `video`
message), the page shows **Video encoder failed to start** with the device's reason instead of
"Waiting for video" (and instead of the watchdog's messages, whose steps go on underneath); the
device retries the encoder itself (1 s, 2 s, 5 s, 10 s, then every 30 s) and the message goes when
it produces frames. A signal message (No signal, No cable) comes first; the MJPEG mode ignores it.

The report is one line: the watchdog step, the inbound video counters (packets, bytes, frames
received/decoded/dropped, key frames decoded, PLI/FIR/NACK, frame size, decoder implementation,
jitter buffer, codec and `profile-level-id`), the selected candidate pair's protocol and candidate
types (never addresses), the `<video>` element's `readyState`/`networkState`/`paused`/size/error, and
whether the page is visible. A hidden page pauses the watchdog; when it is shown again `play()` is
called and the 4 s start afresh. When the picture appears the page posts
`POST /api/webrtc/session/{id}/playing` once per session (the device logs the time to the first
picture) and, if the watchdog had stepped in or the user tapped, a `video` report.

The `<video>` element is `muted`, `playsinline` and `autoplay` (set in the markup and again by the
player), which iOS needs for inline playback without a gesture; when that is still refused the tap
overlay above is the answer. The overlay's buttons keep their presses from the input layer, so a tap
on them is not also a click on the target.

**Still picture.** While the picture plays and the device reports `still_s` >= 10 in the control
channel's `video` message (the captured picture has not changed), a small note in the bottom right
corner says "Picture has not changed for 25 s — the target may be asleep" (minutes and hours for
longer). It covers nothing in the middle, does not take input, and goes away with the next change.
It works in both modes: the device measures it on the H.264 path's raw frames or, with only MJPEG
viewers, on the dongle's JPEGs.

## Input

`attachInput({ surface, video, control })` (`lib/input/index.ts`) wires DOM events to pure modules
(`video` is anything with `videoWidth`, `videoHeight` and `style`: `Main` passes an adapter that reads
the size from the `<video>` or, in the MJPEG mode, the `<canvas>`, and whose `style` is the wrapper
holding both, so zoom and pan apply to either):
`config.ts` (every threshold, `Tuning`), `geometry.ts` (letterbox, zoom/pan, client to picture),
`mouse.ts` (per-frame sender, virtual cursor), `gestures.ts` (touch recognizer), `keyboard.ts` (key
state, sticky modifiers, chords, typed text), `text.ts` (US characters), `protocol.ts` (message bytes),
`layout.ts` (key bar contents). The key bar, toolbar buttons and paste dialog are `views/KeyBar`,
`InputButtons`, `PasteDialog`; `Toolbar` takes an `extra` snippet for more buttons.

**Mouse mode mapping.** The page sends the kind of pointer message `hid.mouse_absolute` names: an MCU
backend drops the other kind; the USB gadget has both pointers and Settings › Input › Pointer chooses
(`PUT /api/hid/pointer`, for every viewer). When it changes, buttons held on the old pointer are released
first:

| Input | Absolute backend | Relative backend |
|---|---|---|
| Desktop mouse, pen | position over the picture, letterbox and zoom accounted for (mapped on the server through the picture inside black bars when there are any, then into the captured display's area of the target's range, `[hid] pointer_area`) | the pointer's own travel 1:1 as remote pixels; with "Lock the pointer on click" (this browser, off by default) pointer lock on click and `movementX/Y` |
| Touchpad drag | a virtual cursor (0..1 over the picture) moves by finger travel / picture size, its absolute position is sent | finger travel in css px times (remote width / drawn width) as relative moves |
| Direct tap / drag | position under the finger | not possible (the target's cursor position is unknown): touch acts as Touchpad and the toolbar says so |

Zooming in makes the same finger travel move the cursor less (finer control). The virtual cursor
is kept in both modes (an estimate in relative mode) and the zoomed view follows it.

**Touch gestures** (thresholds in `Tuning`):

| Gesture | Touchpad (default under 600 px short side) | Direct (default on tablets) |
|---|---|---|
| One-finger tap | left click | move there, left click |
| One-finger drag | move cursor (accelerated) | left button down at the touch point, drag, release on lift |
| Double-tap, hold and drag | left button held while dragging | n/a (drag already holds) |
| Long press, no movement | nothing | right click (with a short vibration where supported) |
| Two-finger tap | right click | right click at the midpoint |
| Two-finger drag | scroll (fingers down = wheel up) | same |
| Pinch | zoom the local view only | same |
| Three-finger drag | pan the zoomed view | same |

Mouse and pen (including an iPad trackpad) act as a desktop pointer; pen hover moves the pointer.
The pointer's `buttons` mask decides what is held, on press, move and release, so a second button
pressed or released during a press (which comes as a move) is sent too. A press ends without its
own release when the browser cancels the pointer (`pointercancel`, frequent on iPadOS), when the
picture loses the pointer capture while a button is held, or when the release lands off the
picture (caught on the document): each releases the pointer's buttons, and each is counted in the
`pointer` device-log report. A touch gesture whose pointerup never comes ends 100 ms after the
browser reports no finger on the screen, or when a new finger lands after the gesture was silent
for 1.5 s; a held drag is released (counted in the `touch` report).
Wheel: positive wire value = up (USB convention), pixel deltas of 100 make one tick.

**Keyboard.** Hardware keys use `KeyboardEvent.code` (fallback `key` for Enter, arrows etc. on soft
keyboards) mapped by `/api/keymap`; auto-repeat is left to the target. Everything is released, and
`release all` sent, on window blur, tab hidden and page hide; a closed socket clears the local state
(the server releases that client's keys itself). In fullscreen `navigator.keyboard.lock()` is used
where it exists. The key bar's Ctrl, Alt, Win and Shift are sticky (tap = next key, tap twice = held,
tap again = off). The system keyboard is a hidden text field; characters it produces are typed as US
keys. Paste reads the clipboard (or asks for text in a box) and posts it to `/api/hid/paste`.

**Seeing events on the server.** The mock backend logs one debug line per event under its own target:
`RUST_LOG=info,unkvm::hid::mock=debug cargo run -- --config ...` prints lines such as
`key ControlLeft down`, `mouse button Left up`, `mouse abs x=0 y=0`, `mouse rel dx=5 dy=-3`,
`wheel dy=-2`, `clear (release all)`.

### Pen and touchscreen (digitizer)

With a USB digitizer on the device (`hid.digitizer` in the `hid` message, [digitizer.md](digitizer.md))
the page can send the pen and fingers themselves instead of emulating the mouse. Without it
(`digitizer` null or absent) everything above applies unchanged.

| Capability | Setting (per browser) | Behaviour |
|---|---|---|
| `pen` | Pen: **As pen** (default) / As mouse, `localStorage` `unkvm.pen` | As pen: every sample (coalesced moves included) as a type 8 message: position, pressure, tilt (from `tiltX/Y`, else altitude and azimuth), barrel button, eraser, hover. Off the picture a hovering pen is out of range; a stroke dragged off it is pinned to the edge. |
| `touch` | Touch: Touchpad / Direct / **Touchscreen**, `unkvm.touchMode` | Touchscreen: each finger is a contact (type 9), up to `contacts`; further fingers are ignored. Taps, scrolling and pinching are the target's gestures, so two fingers do not zoom the view (zoom first in Touchpad or Direct; "Fit the screen" undoes it). Works with a relative pointer too. |
| `pen` and `touch` | Ignore touch while the pen is near: **on** (default) / off, `unkvm.palmReject` | Palm rejection, Touchscreen only (below). |

**Palm rejection** (`PalmRejection` in `lib/input/digitizer.ts`). The pen counts as near from any
pen `pointerdown`, `pointermove` or `pointerup` on the picture (as pen or as mouse alike) until its
`pointerleave` or `pointercancel` (a pen without hover gets its `pointerleave` right after
`pointerup`); a pen that sends nothing for 5 s counts as gone, so a lost leave cannot block touch
for good. While it is near and for 300 ms after it leaves (`Tuning.PALM_GRACE_MS`):

- a finger that comes down is not sent, and stays ignored until it lifts, even when the grace
  period ends first: a palm resting on the screen never starts a touch in the middle of the next
  stroke (lift it and touch again);
- when the pen comes near, the fingers already down are lifted on the target (one type 9 frame
  listing each once with tip 0) and are then ignored the same way until they lift.

Turning it off forgets the ignored fingers (they stay off the target until they lift, as they are
not in the contact list). In Touchpad and Direct it does nothing.

**Pen & touch** (Settings > Input, `lib/digitizermode.ts`): Off / Pen / Touch / Pen + touch, the
device's digitizer mode (`[hid.otg] digitizer`), shown only while the `hid` message has a
`digitizer_mode` (the mode in force) and disabled with `digitizer_note` as the reason when that is
set. Picking another mode asks first ("The target will see the USB device re-plug; keyboard and
mouse drop for a few seconds."), then sends `PUT /api/hid/digitizer` `{"mode": ...}` through
`request()` (so over the tunnel too), shows "Switching…" until the answer (up to ~20 s), then its
`message` or `error` for 8 s. The `hid` message brings the new `digitizer` and `digitizer_mode`
by itself; the unsaved-changes line is refreshed at once (`hid.otg.digitizer`, "pen & touch"), and
only Save keeps it after a restart.

A chosen Touchscreen on a device without touch acts as the default mode for the screen size, and
comes back with the capability. Pen and contacts are lifted before every release-all (window
blur, page hidden, Settings opened) and on `pointercancel`. Positions are over the picture as
shown; black bars and the captured display's area are mapped by the device, as for the mouse.

Messages go out at once, not per frame. Only while the control socket has more than 2 KiB waiting
do moves merge (the newest wins); tip, barrel, eraser and range changes and fingers going down or
up are always sent, in order.

## Toolbar

The toolbar (`views/Toolbar.svelte`, pure parts in `lib/toolbardock.ts`) is as wide as its contents
and can be put anywhere. Released within 32 px of one of six docks (top or bottom, left, centre or
right; default top centre) it snaps there; elsewhere it stays where it was dropped, and is kept
whole on screen through resize, rotation and full screen. Below 480 px it spans the width, so only
its height on the screen differs. It is 36 px per button with a mouse and
44 px wherever there is a touch screen (below 480 px the buttons share the width).

- **Move it** by the ⋮⋮ handle, the status or the pill (mouse, finger or pen). A press that moves
  less than 6 px is a tap. While dragging an outline shows the dock it would snap to when one is
  near, and no input goes to the target.
- **Collapse it** with a tap on the handle: only a small pill stays (status dot, and "AI" while an
  AI client has access); a tap on the pill expands it. A double tap on the handle, or Settings >
  About > Reset toolbar position, puts it back at the top centre.
- **Auto-hide:** after 3.5 s it shrinks to the pill and comes back when the pointer is within 24 px
  of the pill. Only the bar or the pill themselves take clicks.
- **Keyboard:** the handle is a button ("Move toolbar"): arrows move between docks, Enter or Space
  collapses and expands, Home resets; the new place is announced. These keys are not sent to the
  target.
- **AI:** an orange AI button is in the bar while an AI client has access; it opens Settings at AI
  access.

The place and collapsed state are per browser (`localStorage` `unkvm.toolbar` =
`{"v":1,"mode":"dock","dock":"tc","collapsed":false}` or
`{"v":1,"mode":"free","x":0.62,"y":0.81,"collapsed":false}`, `x` and `y` being the centre as
fractions of the window; anything else means the default). The bar stays above the on-screen keys,
and the notices near the top or bottom edge move out of its way. Arrows on a free bar move from the
nearest dock.

## Keyboard and mouse lights, Wake target, Reset HID

The toolbar has a keep-awake button (`views/KeepAwakeButton.svelte`, a cup) before the K and M
lights. One press sets the next mode of Settings › Input › Keep awake, with the same `PUT
/api/hid/keep_awake`: Off (gray, struck through), While streaming (blue), Always (orange: it also
runs with no page open), then Off again (`nextMode`). The `keep_awake` control message keeps the
button and the section in step in every open page, and like every run-time setting the mode stays
in memory until Save. The label and tooltip say the mode, what it does now and what the next press
sets (`buttonText`); the steam moves while the device circles the target's pointer. It is not
shown until the device has said its keep-awake state.

`views/HidLights.svelte`, the first toolbar button (a tap opens the Settings panel at its Input section; the text below is `views/InputSection.svelte`): a "K" and an "M" each with a light, with
PiKVM's (kvmd's) meanings (`lib/hidstatus.ts`): **red** (square) the HID microcontroller does
not answer; **yellow** (diamond) it answers but is busy (resetting, asked for a reset,
switching outputs), or the target does not use that device (pong bits 0x08 keyboard, 0x10
mouse); **green** (circle) online and not busy; **gray** (ring) the control channel is closed.
The button's label says the state in words. What the lights prove, and no more: the MCU
firmware (PiKVM Pico HID, `tud_ready() && tud_hid_n_ready()`) reports a keyboard or mouse online
while the target's USB host has configured it, has not suspended the bus and is polling that
endpoint. Green therefore means "target is reading the keyboard/mouse", not that the operating
system acts on the keys. Yellow (pong bit 0x08 / 0x10) means "target has suspended USB or is not
reading the keyboard/mouse (asleep or powered off?)". The tooltip and the Input section say
this in words (`lib/hidstatus.ts`), not only by colour. The firmware itself sends a USB remote
wakeup when a key or mouse report arrives while the bus is suspended.

The Input section shows both lights in one line (and a state in words while its light is not
green); behind its Details line the outputs, the lock keys, the last valid reply, events sent,
error counts by kind and the last error (`hid_stats`). And:

- **Received from this browser** (`input_stats`, under Details; the touch hint is in the open): key presses and key events, pointer moves,
  button events, wheel steps, "last key received N s ago" (or "no key received yet"), and the
  HID's ok/error replies. It answers "did my key press arrive?". On a touch device, when pointer
  events arrived but no key event did in this session, a hint says that keys are sent with the
  key bar or the on-screen keyboard (`touchKeyHint`).
- **Wake target** (`views/WakeButton.svelte`, `lib/hidwake.ts`, `POST /api/hid/wake`): one Left
  Shift tap and a one-unit mouse nudge that returns (inward at a screen edge; around the screen centre when no pointer position is known, never a corner), nothing else; at most once per 2 s (the
  button ignores a second press inside that time, the server refuses it). It shows the result:
  "Sent and acknowledged by the HID. The target is reading the keyboard and mouse now.", or
  "... but the target still has USB suspended or is not reading it (asleep or powered off?)"
  followed by the next step, Reset HID, or "did not answer in time", "reported an error",
  "nothing was sent". It is an explicit action, so it works while the panel is open although the
  panel pauses all other input. The same button (compact) sits next to the still-picture hint
  ("Picture has not changed for ... the target may be asleep") on the picture.
- **Reset HID…** sits beside Wake target (one row; one "?" explains both). A confirm step
("Reset the keyboard and mouse [on the USB helper]? Held keys and buttons are released." with
Reset, and Re-plug USB when `hid_stats.reset_levels` offers `replug`), a spinner while
`POST /api/hid/reset` runs, then the result naming the device that did it ("Done by the USB
helper in 1.2 s: released every key and button; the target read the release.") or the error
("The USB helper is not connected: nothing was reset."), cleared after 8 s
(`lib/hidreset.ts`). When nothing can be reset now (`reset_levels` empty) the button shows
`reset_note` at once instead of asking. `reset_note` (for example the missing `hid.reset_pin`
of an MCU) is also in the help text, and only there.
While the toolbar is hidden, a red chip at the bottom says the HID does
not answer and a smaller chip names a yellow device, so the state stays visible without
covering the picture's centre.

## Picture shape (Settings > Video)

A USB capture dongle may scale the HDMI source into the requested capture size without keeping its
aspect ratio, so a 16:9 screen captured at 640x480 arrives squeezed into a 4:3 frame, and showing the
frame with square pixels keeps the squeeze. **Picture shape** (`lib/shape.ts`, `views/VideoSection.svelte`)
changes only how this page lays out the picture (non-square pixels), in both video modes (the WebRTC
`<video>` and the MJPEG `<canvas>`), also in full screen and zoomed. It is per browser (`localStorage`,
`unkvm.pictureShape`) and not sent to the server.

- **Off**: as captured (square pixels).
- **Manual**: 16:9, 16:10, 4:3 or 5:4.
- **Auto**: uses the black bars the device finds around the picture (`src/video/bars.rs`, the
  `content` of the `pointer` message, the same detection the pointer is mapped through; see "Black
  bars" below): the picture inside the bars has the source's aspect with square pixels; it is snapped
  to 16:9, 16:10, 4:3, 5:4, 3:2 or 21:9 when within 4 % and remembered (`unkvm.measuredAspect`, a
  plain number). Bars found on another capture size do not count. In a mode that shows bars the frame
  is displayed as captured (bars included, never cropped); in a mode without bars the remembered
  source shape is applied. Until something has been
  measured Auto assumes: when the device offers 16:9 modes and others and the mode in use is not 16:9
  (1360x768 counts as 16:9), the picture is shown 16:9, because such a dongle most likely stretches a
  16:9 source. The panel says which it is: "16:9 (assumed)", "16:10 (measured)", "as captured
  (source 16:10, measured)" or "as captured (nothing measured yet)".

**Black bars** (Settings › Input, shown with the absolute pointer; `[hid] pointer_bars`, `PUT
/api/hid/pointer` `{"bars": "auto" | "off"}`, for every viewer). A tablet or phone mirrored over HDMI
fills only part of the capture frame (an iPad: x 175..1744 of 1920, bars left and right) and maps the
absolute pointer onto its own screen, so a position over the whole frame is right only at the centre
line and drifts toward the edges. With Auto the server maps every absolute position from the page
(mouse, pen, touch Direct and Touchpad's cursor) through the picture inside the bars; a position on a
bar goes to the nearest edge. Off: the whole frame is the target's screen. The line under the choice
says what is found now ("Now: 1570×1080 inside black bars", "no black bars found"); it is runtime
state, never saved. How the server finds them (`src/video/bars.rs`): while anyone streams, one frame
every 2 s is decoded and its bars measured (the same detector as the MCP screenshot's, see
[mcp.md](mcp.md#the-mouse)); new bars count after three agreeing samples during which the picture
changed (a still dark terminal with black margins never counts), narrower ones at once, ones at most
4 % of the frame wider are dark content next to a bar and keep the bars in force; black or unclear
pictures change nothing, two samples without bars drop them, and a new frame size forgets them at once.
An MCP screenshot is one more sample.

**Not observed:** whether this dongle letterboxes or stretches a source whose shape differs from the
capture mode in its 16:9 modes. If it always stretches, bars never appear, nothing is measured and
Auto stays on the assumption; the measurement then only helps with sources the dongle letterboxes.
The capture resolution select labels each size with its shape ("640×480 (4:3)", "1280×720 (16:9)").

Pointer mapping stays exact under every shape: the input layer is told the displayed size (the frame's
height at the chosen aspect), draws and maps over the same rectangle the picture element is laid out
in, and absolute positions are the point's place inside that rectangle normalised to 0..1, so a click
at its centre or corners gives the same target for every shape, in both touch modes (pinned in
`lib/shape.test.ts`). With a relative mouse the speed in x follows the displayed width.

## JPEG quality (Settings > Video)

How hard the capture device compresses its MJPEG pictures (`video.jpeg_quality`, 1 to 100; 0,
the default, leaves the device's own). Lower quality means less bandwidth in Lowest latency, and a
coarser picture in both video modes. The control is shown only for a capture device that has it:

1. the V4L2 control `V4L2_CID_JPEG_COMPRESSION_QUALITY` of the video node, or else
2. an MS2130 dongle (USB `345f:2130`), whose quantisation table is written over its HID interface
   (`/dev/hidraw*`; unkvm needs read access to it). The table is in the chip's memory: nothing is
   written to its flash.

A change applies within a frame or two, while capturing or at the next start. unkvm writes the
value again every time it starts capturing, as a re-plugged dongle has its own quality back. An
MS2130 cannot be read back, so after choosing Default it keeps the last value until re-plugged.
Like the other settings it is kept in memory until Save writes it to the config file.

## Latency test

Open `/?test=latency` while the test-pattern source runs: the stream beside a local
millisecond clock, plus per-frame `requestVideoFrameCallback` timing.

## Settings panel

One gear button in the toolbar opens `views/SettingsPanel.svelte`, a modal dialog (`role="dialog"`,
`aria-modal`, focus moves to the close button, Tab stays inside, focus returns to the gear on close).
On a phone (narrower than 700 px or shorter than 500 px, so also a landscape phone) it is a
full-screen sheet: a fixed header with the title and a 44 px close button, a one-line note area, and
one vertically scrolling body (`overflow-y: auto`, momentum scrolling, `overscroll-behavior:
contain`, no horizontal scroll, safe-area insets on all sides; the page behind does not scroll).
On a tablet or desktop it is a 420 px drawer on the right and the video stays visible beside it.
It closes with the close button, Escape or a tap on the dim backdrop. Everything in it is a plain
button, select, slider or switch; nothing depends on hover. A control is 44 px high wherever there
is a touch screen (`any-pointer: coarse`) and 36 px with a mouse only (`--ctl` on the sheet).

What is in the open and what is not (the rule for new settings too):

- A control someone changes stays in the open, on one line where it fits: label, "?", control
  (capture resolution and rate, JPEG quality, picture shape, pointer, touch mode, keep awake, the decoder and
  encoder choices, Insert as). Explanations are behind the "?" (`views/HelpTip.svelte`), not in
  sub-labels or sentences.
- Live figures, device details and set-once numbers are behind one closed line per section
  (`views/Fold.svelte`: a button with `aria-expanded`, the content stays in the page, hidden). The
  line shows the one figure worth a glance ("sending 2.8 Mbit/s", "decode hardware · H.264
  hardware", the helper's version). Folds: Video "Live figures"; Sound "Details"; microphone "Voice
  processing" (the three switches and the device's figures); Camera "Details"; Input "Details"
  (received counters, HID link, outputs, lock keys) and keep awake "Advanced"; Remote access
  "Network and details" (port mapping and STUN with their status, what this browser keeps);
  Video processing "Details"; USB helper "Details"; AI access "Connect Claude Code" and "Recent
  tool calls".
- A sentence that only repeats a control is not shown: no "Capturing 1920×1080 · 50 fps" beside
  the capture selects (a line appears only when nothing is captured yet), no "Sound is on." under
  a switch that is on (`plain` in `soundView`, `micView`, `cameraView`), no "Off." or "Starts
  after N s" under keep awake (`statusNews`), no "At your cap", no "Goes to" for the microphone
  and camera, no "remote access is on" beside the switch.
- A problem is always in the open: a light that is not green in words, a decoder that fell back,
  an encoder error, the helper's warning rows (not connected, slow round trip, hot, weak Wi-Fi),
  the network limiting the bitrate, a blocked microphone or camera.
- Sections are in the order of use; diagnostics (Video processing, USB helper, About) are last.

While it is open **no input reaches the remote machine**: `Main` calls `InputController.setPaused(true)`,
which first sends "release all" and then makes keyboard, mouse, wheel, touch, on-screen keys and
paste send nothing (and lets Tab, Escape and the arrows keep their browser meaning). Closing it
resumes. The video, control socket and stats keep running.

Sections (`SECTIONS` in `lib/settingspanel.ts`), stacked:

| Section | Contents | Source |
|---|---|---|
| Video | mode (WebRTC (H.264) / Lowest latency); presets, bitrate cap, frame rate limit, Auto, and under Live figures the cap / network / encoder rates; in Lowest latency the bandwidth and frame rate limits, and under Live figures the received rate, pictures held back by the cap, skipped because the link was behind, and the delivery (WebSocket or data channel) (`ViewerLimits`); capture resolution and rate and the JPEG quality (`CaptureSection`); picture shape | `GET/PUT /api/video/settings`, `GET /api/video/stats` |
| Input | keyboard and mouse state (the K and M lights, in words when one is not green), Wake target, Reset HID with its confirmation, Pointer, Pen & touch (the digitizer mode, where the device can switch it), touch mode, Pen and "Ignore touch while the pen is near" (with a pen digitizer; the latter with touch too), Keep awake; under Details what the server received from this browser (keys, moves, buttons, wheel, last key), HID link counters, outputs, lock keys. Keep awake (Off / While streaming / Always, the idle time, under Advanced the radius and speed; `views/KeepAwakeSection.svelte`, `lib/keepawake.ts`), Pointer (Absolute / Relative, the relative pointer's lock, Black bars Auto / Off with what is found now, the captured display's area: presets for two equal displays, custom percentages or from the target's display pixels; `views/PointerSection.svelte`, `lib/pointer.ts`), touch mode (Touchpad / Direct, Touchscreen with a touch digitizer), Pen (As pen / As mouse), palm rejection (per browser), Pen & touch (Off / Pen / Touch / Pen + touch with its confirmation; `lib/digitizermode.ts`), Reset HID with its confirmation | control channel `hid` (with `digitizer`, `digitizer_mode`, `digitizer_note`), `hid_stats`, `input_stats`, `pointer`, `keep_awake`; `POST /api/hid/wake`, `PUT /api/hid/pointer`, `PUT /api/hid/keep_awake`, `PUT /api/hid/digitizer` |
| Virtual media | what is in the drive and how (CD / Flash), the mode choice for Insert, Eject, the images with size and date, Insert, Delete with a confirmation, unfinished uploads, free space, Upload with a progress bar that resumes after a dropped connection (direct connections only). Hidden without `[media] isodir`; only the reason when unavailable (`views/MediaSection.svelte`, `lib/media.ts`, [virtual-media.md](virtual-media.md)) | `GET /api/media`, `POST /api/media/insert`, `POST /api/media/eject`, `HEAD`/`PUT`/`DELETE /api/media/images/{name}` |
| AI access | MCP pairing requests (client, address, code; what to allow, for how long; Approve, Deny), the AI clients connected with what they may do and a Disconnect each, tokens held off (Allow again), the `claude mcp add` command, the recent tool calls. Only the "off" hint without `[mcp] enabled`. A request also shows on the main screen, and the toolbar has an AI button while a client has access (`views/McpSection.svelte`, `views/McpNotice.svelte`, `lib/mcp.ts`, [mcp.md](mcp.md)) | `GET /api/mcp` (every 3 s while on), `POST /api/mcp/pairing/approve`, `POST /api/mcp/pairing/deny`, `POST /api/mcp/sessions/{id}/disconnect`, `POST /api/mcp/tokens/{name}/resume` |
| Video processing | capture size and rate; active JPEG decoder, decode ms, why not hardware / why it fell back; video encoder, titled after the codec of the latest keyframe ("H.264 encoder", "VP8 encoder", else "Video encoder"; hardware device or software), H.264 level (H.264 only), encode ms (mean of the last 10 s), error and retry, failure count, note; JPEG decoder selector Auto / Software / Hardware; video encoder selector Auto / Hardware (H.264) / Software (VP8), a choice the device cannot make disabled with the reason below. When the encoder or decoder is not active the lines say why and the last figures are shown as old (below) | stats `capture.current`, `video.encoder_active`, `decoder_active`, `last_encode_age_ms`, `last_decode_age_ms`, `h264_viewers`, `mjpeg_viewers`, `video.jpeg_decoder`, `jpeg_decoder_note`, `jpeg_decoder_failed`, `jpeg_decode_ms`, `jpeg_decoder_choice`, `encoder`, `level_idc`, `encode_ms_avg`, `encoder_error`, `encoder_retry_in_ms`, `encoder_failures`, `encoder_note`, `codec`, `encoder_choice`; settings `jpeg_decoder`, `encoder`, `encoder_unavailable` |
| About and status | version and commit, config storage (read-only or writable), control link, video link (UDP/TCP, local/external, round trip), connected pages, the statistics overlay switch, Log out | stats `server`, `webrtc.sessions[]` (this page's by `client_id`), browser stats, control state |

**Active now or last used.** The decoder and encoder lines show live figures only while they are
active (`encoder_active`, `decoder_active`). Otherwise: encoder "Idle — not used in Lowest latency
mode" (MJPEG viewers only), "Idle — no viewer", or "Idle — no frames are being encoded";
decoder "Not decoding — JPEG frames are passed through", "Not decoding — no viewer" or "Not decoding
— no JPEG frames arrive". Below, a muted italic "Last used" line keeps the last label, level, size
and time as old figures: "hardware (/dev/video11), level 4.0, 1920×1080, 17.1 ms per frame, 3 min
ago (old figures)". No "Encode time", "Decode time" or "H.264 level" row is shown for an idle stage.
Against an older server without the flags the section falls back to "running with a viewer that is
not MJPEG-only".

`lib/processing.ts` turns the stats document into these figures; a figure the server does not give is
left out (for example the decoder lines when the source never decodes JPEG, or the level before the
first keyframe). The panel polls `GET /api/video/stats` once a second while it is open (the old
bandwidth panel did the same; the statistics overlay has its own poll). Changes apply at once and stay in
memory: a footer below the sections lists what differs from the config file (`GET /api/settings`,
every 2 s) and its Save button writes it there (`POST /api/settings/save`; login and the same
Origin check as the other settings routes). Save is off with nothing to save or a read-only disk.

Where the old controls went: bandwidth button and panel -> Settings > Video; K/M lights button ->
stays on the toolbar and opens Settings > Input (its panel is the Input section); lock-key lights,
touch-mode button -> Settings > Input; statistics button -> Settings > About ("Statistics overlay");
log out -> Settings > About. Staying on the toolbar: the handle, status, sound, microphone and
camera, keep awake, K/M lights, on-screen keys, "Fit the screen" (while zoomed), AI (while a client
has access), the gear, full screen. The start/retry prompts are on the video itself.

## Installable app (PWA)

The UI ships a web app manifest (`manifest.webmanifest`, icons in `web/public`) and a
service worker (`/sw.js`, scope `/`), so a browser can install it ("Add to Home Screen",
"Install app") and open its shell when the device cannot be reached. Then the page shows
**Cannot reach the device** with a Retry button instead of a blank screen.

- The worker precaches the files of the build (the list and a hash of it are written into
  `dist/sw.js` by `web/build/shell.ts`; a new build replaces the old cache). Page loads go
  to the network first and fall back to the cached shell after about 2 s or on failure;
  hashed `/assets/*` come from the cache. It never handles `/api/*` (HTTP, WebSocket,
  WebRTC signalling), so nothing from the device is stored. There is no push code.
- The server sends `sw.js` with `Cache-Control: no-cache` and `Service-Worker-Allowed: /`,
  and the manifest as `application/manifest+json`. These files load without a login.
- **Service workers need a trusted certificate** (or `http://localhost`). A self-signed
  certificate that you clicked through a warning for will not install the worker: the app
  still works, the browser just does not keep the shell, and the console logs one line.
  Install a certificate your device trusts (own CA, or a real name with a real
  certificate) to get the offline shell.
- Away from home the shell is what opens the page; the page then dials the device itself
  (Remote access, below). The worker needs no change for that: the tunnel is WebRTC, which a
  service worker never sees.
- The icons are drawn by `web/scripts/make-icons.py` (Pillow); the PNGs are committed.

## Remote access (dial-in from outside)

The page side of `docs/remote.md`. One module, `lib/link.ts`, decides how the device is reached:

1. **Home first.** `GET /api/session` on the page's own origin with a 2.5 s limit; any answer
   below 500 means "direct" (LAN or VPN): plain `fetch` and the `/api/control` WebSocket.
2. **Otherwise dial.** The endpoint record stored in this origin's IndexedDB (database
   `unkvm-remote`) is dialled (`lib/remote/dial.ts`): a data-channel-only `RTCPeerConnection`
   without ICE servers, the negotiated `api` (id 1) and `control` (id 2) channels, our own offer,
   and the device's answer written from the record with every record candidate (public UDP
   first, TCP last; ICE tries them together). 15 s limit. On failure the next try is after 1,
   3, 10, 30, 60 s (then every 60 s; home is checked first each time); a hidden page does not
   dial, showing it, the `online` event and the Retry button try at once.
3. **Remote.** `request()` sends every HTTP call as frames on `api` (`lib/remote/http.ts`: a real
   `Response`, response bodies stream, request bodies at most 1 MiB in 16 KiB frames, at most 8
   requests in flight, the rest wait); `openControl()` gives the ControlClient the `control`
   channel in the WebSocket's shape (same messages; the device's initial state messages are
   replayed to a client that attaches later, `login_required` counts as logged out). Page
   navigations are avoided while remote (a page load would end the tunnel): log in and log out
   change the view in place.
4. **Tunnel lost** (ICE failed, `disconnected` for 8 s, a channel closed, network change): the
   page shows "Connecting to the device" and dials again at once. The device ends a login with
   its tunnel, so a new tunnel needs a login: the remembered login (below) is tried first, the
   password form only when that fails, with a line saying why.

**Endpoint record.** While logged in, the page fetches `GET /api/remote/endpoint` at once, every
10 minutes and when shown again (not more than once a minute), directly or through the tunnel,
and keeps it in IndexedDB: the gate key as a non-extractable HMAC `CryptoKey` (it signs dials,
nothing can read it back), the pinned DTLS fingerprint, the candidates, the public addresses,
the clock offset (`server_time - now`, kept unless `clock_synchronized` is false; null counts as
synchronised because the device then checks the time). `enabled: false` deletes the stored
record and keeps the reason; a new fingerprint (new TLS key) replaces the record and Settings
says so. Candidates that are not IP literals are dropped (they would go into SDP).

**Remembered login** (`lib/remote/resume.ts`, docs/remote.md "Resuming a login"). After every
password login (direct or remote) the page asks `POST /api/remote/resume-token` and keeps
`{token, id, expires}` next to the record (404 `resume_disabled`, 503 `clock_unsynchronized`:
nothing kept). A new tunnel first sends `POST /api/remote/resume` `{"token"}`: 200 logs the
tunnel in and its renewed token replaces the stored one (a 200 without a token keeps the old);
401 `invalid_token`/`expired`/`revoked` and 404 `resume_disabled` delete it; 503
`clock_unsynchronized`, 429 (with the wait from `Retry-After`) and network errors keep it; in
each failure the password form shows why. Expiry is left to the device (the browser's clock may
be off). Log out sends `POST /api/remote/revoke-resume` with this browser's `{"id"}` (or
`{"token"}`; never an empty body, which would revoke every token) and deletes it; "Forget this
device's saved address" deletes it too. **Sign out everywhere…** in Settings > Remote access
sends `{"all": true}` after a confirmation that says it lasts until the device restarts and
that a new password is the permanent way. The token is never logged.

**Screens.** The toolbar shows a small badge beside the status: Direct, Remote (or Connecting…,
Cannot reach). "Cannot reach the device" first says what it is doing ("Not at home: dialling
the device at its saved address…"), then why it failed: no record stored (open the page once
at home or over the VPN; an iPhone/iPad Home Screen app has storage separate from Safari, so
open the app itself), remote access off on the device (with its reason; it can be turned on in
Settings › Remote access at home or on the VPN, and a second line names `[remote] enabled = true`
in the config file; a dial that fails after this browser stored "off" newer than its record
says this too), no WebRTC, or the
dial failed (with the next try's countdown and the hint to refresh the record over the VPN
after a change of the home IP).

**Settings > Remote access**: the **Remote access** switch (`role="switch"`, from `GET
/api/remote/settings`, polled every 5 s while the panel is open; logic in
`lib/remote/settings.ts`). Turning it on shows a short explanation (the device asks the router to
open a port, contacts public STUN servers every 15 s, accepts connections from the internet
protected by the password; adapted when port mapping or STUN is off) and needs one tap on "Turn
on"; then `PUT {"enabled": true}`, and at once the endpoint record and the resume token are
fetched and stored (not only at the next login). A refusal (409) shows the device's reason; when
it cannot work at all the switch is greyed with the reason. Turning it off directly needs no
confirmation; through the tunnel it asks first ("You are connected from outside. Turning remote
access off disconnects you, and it can only be turned on again from the home network or VPN."),
then stores "off" (status, the record is kept) and the device closes the tunnel. The selects for
port mapping and STUN, the status block and the rows about this browser are behind "Network and
details"; the resume days select, the two buttons and the certificate row are in the open. Under the switch:
the persistence note when the change is not in the config file ("On until the device restarts.
To keep it on after a restart, set [remote] enabled = true in the config file."), and while on a
compact status block from `GET /api/nat/status` and the settings: port mapping method and external
port or "not mapped", the public address STUN saw, a double-NAT note ("another router, often the
provider's, is in front of yours; outside connections come in on the public address shown ..."), live tunnels, and "this device: address
saved / remembered until …"; selects for resume days, port mapping and STUN (16 px text, 44 px
targets: no zoom on a phone). Then: how this page reaches the device, remote access on or off on the
device, record saved or not and its age, public addresses, whether the device remembers this
browser and until when, the last dial's result, **Forget this device's saved address** (with a
confirmation), **Sign out everywhere…**, and an **Install certificate** row ("needed once per
device for the app to work offline") from `GET /api/tls`: with a local CA, links to
`/ca.mobileconfig` (first on an iPhone or iPad) and `/ca.crt`; without one, a greyed line naming
`unkvm tls init-ca`; while remote, a greyed line (those files are on the home origin); hidden
while the state is unknown.

**Video when remote.** The H.264 player is unchanged: its offer, keyframe, playing and delete
calls go through `request()`, so they travel the tunnel; the device's answer carries its public
UDP addresses. It is a second peer connection (see the caveat in `docs/remote.md`); when its
packets do not get through, the "Cannot reach the device for video" message offers "Use Lowest
latency". "Lowest latency" (MJPEG) is offered while remote too (it was "Lowest latency (LAN)"
and LAN-only; the stored choice is still `mjpeg`): `openMjpeg()` gives the player the tunnel's
`mjpeg` channel (`lib/remote/mjpegchannel.ts`) instead of the WebSocket, with the same decode,
draw, limits and stats. The Video section then says the pictures travel in the connection's data
channel and to set a bandwidth limit below the home upload speed; Settings > About says "Lowest
latency (remote data channel)", the statistics overlay has "Delivery" and "Skipped (link
behind)". If the link is clearly too slow (8 of 10 s with pictures skipped for backpressure and
under half the cap, or under 5 fps without a cap) the page switches to H.264 once and says why
("Lowest latency mode stopped (the connection is too slow for it: ...). Using H.264."); it does
not switch back by itself. The dial creates the third channel (`mjpeg`, id 3); it is not waited
for, so an older device still works.

Tests: `lib/remote/*.test.ts` (ufrag, tag and answer against `src/remote/vectors.json`, the same
vectors `src/remote/vectors.rs` checks on the server; frames; HTTP over a fake channel with
errors, 401, RESET codes, oversized bodies, abort, the in-flight limit; the record store over a
small fake IndexedDB; the control channel; resume flows; MJPEG chunks against the vectors with
loss, reorder, duplicates, bad chunks and interleaved pictures, and the `mjpeg` channel adapter), `lib/link.test.ts` (the selection
state machine with fake timers), `lib/linktext.test.ts` (screens, Settings section).
