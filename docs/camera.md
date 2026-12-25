# Camera (viewer to target)

The viewer's camera reaches the target computer as a **USB webcam**: the target sees a UVC
camera ("unkvm Camera") with one MJPEG format and opens it like any webcam (video calls, the
camera app). The picture is the browser's camera; while no browser sends one, the target gets a
dark "no camera" picture, so an application that opened the camera keeps running.

The camera is **off by default** and after every reload of the page. The camera button in the
toolbar (or Settings > Camera) turns it on; the browser asks for permission the first time.
Turning it off stops the browser's camera at once (its light goes out).

## Path

```
browser camera -> getUserMedia -> canvas at the size the target asked for -> JPEG (the page)
  -> WebSocket /api/camera/stream, or the tunnel's `camera` channel (id 4, in chunks)
  -> local:  this host's UVC sink
  -> helper: link channel 4 (the same message, in chunks, newest frame first) -> the helper's sink
  -> UVC sink: the newest frame at the committed rate -> V4L2 output buffers of the f_uvc node
  -> USB isochronous IN -> the target's webcam
```

No device decodes or encodes video: the browser makes the only JPEG, and the sink hands its
bytes to the kernel unchanged. On a Pi Zero 2 W the camera therefore costs a copy per frame.

### Browser

- `getUserMedia({video: {width, height, frameRate, deviceId}})` with the resolution and camera
  chosen in Settings > Camera (only what is asked of the browser).
- The page draws the camera into a canvas of **exactly** the size the target's host committed
  (scaled to cover, centre cropped) and encodes it with `canvas.toBlob('image/jpeg', q)`
  (quality low 0.5, medium 0.7 (default), high 0.85). A picture larger than the device takes
  (`max_bytes`) is not sent, and the quality steps down by 0.1 until it fits.
- Rate: at most the user's choice (5, 10, 15 (default), 30 fps) and the host's rate. A frame is
  captured only when fewer than **2** frames are unacknowledged and the socket buffers less than
  256 KiB: a slow link or device means fewer frames, never older ones. An ack missing for 5 s is
  given up (`lostAcks`). The pacing timers run in a dedicated worker (`workertimer.ts`), so a page
  in a background tab keeps its rate where the browser lets the worker run.
- Recovery: a closed socket is reconnected (1, 2, 5 s) while the camera is on; a socket with
  frames unacked and nothing from the device for 4 s (a restarted device, a Wi-Fi drop the
  browser has not noticed) is given up and reconnected the same way (`silentReconnects`). Each
  new socket sends `start` and takes the camera. "On" is remembered in the browser
  (`unkvm.camera.on`): a reloaded page turns the camera on again by itself when the browser
  already grants the permission (`navigator.permissions`), else the button shows "Camera off
  (was on)" and one click resumes; turning it off or a refusal forgets it.
- Frames are sent only while the host streams (`state.streaming`); otherwise the browser camera
  stays open and nothing is encoded.
- States on the button and in Settings: off, asking for permission, live, blocked (permission
  refused), no camera (the browser has none, or no secure context), no destination, taken (a
  newer page took the camera), error. Live with "the target is not using the camera" when the
  host has not opened it.

### Server (the router)

`src/camera/mod.rs`. One page holds the camera: the newest `{"start":true}` takes it, the page
that held it gets `{"type":"stopped","reason":"taken"}` and its frames are ignored (counted as
`ignored`). Each frame is checked (header, a whole JPEG of the size its header says, at most
`max_bytes`) and sent where `[functions] camera` says, without waiting:

- `local`: this host's sink (`src/camera/uvc.rs`), which keeps the newest frame only;
- `helper`: link channel 4 (`LinkPrimary::send_camera`): the engine holds the frame being sent
  and the next one; a newer frame replaces the next one, or the one being sent while none of it
  went out (`drops.link_backlog`). Chunks (4 KiB) move into SCTP only while no other message
  waits and the channel holds less than 16 KiB (`CAMERA_WINDOW`, sent and unacknowledged
  included), and at most at `camera.link_kbps` (default 5000): SCTP sends the ordered channels
  first come, first served, so a key press waits behind at most that much picture, and the
  camera never fills the Wi-Fi queues by itself. The page's ack waits until the budget has room
  for the next frame (`ack_wait`, the budget committed at most 100 ms ahead), so the page sends
  only as many frames as the link should carry; a page that does not wait for its acks loses
  frames committed more than 2 s ahead (`drops.link_budget`). Measured: with the helper
  reading 1 Mbit/s and 60 KB frames, keys arrive in 3 ms with the budget (500 kbit/s), 300-490
  ms without.
- `off`, a helper that is not connected or offers no camera: dropped (`drops.no_destination`).

A frame of the wrong size (the host switched sizes) is dropped as `wrong_size`, one while the
host is not streaming as `not_streaming`. Every frame message is acked once handled, dropped or
not (towards a helper after `ack_wait`), so the page's window never waits for good.

When the link to the helper drops, the page is told the target does not stream (no frames are
sent) and the helper's host gets the "no camera" picture after 1 s, keeping its stream; when the
helper is back its `camera` message makes the page send again, nothing to do on the page.

### USB gadget

`[hid.otg] camera = true` adds a UVC function `uvc.usb0` after the HID functions and the
microphone (the device then has the interface association class 0xEF/2/1):

- one MJPEG format, frame sizes from `camera.sizes` (default 640x480, 1280x720: a third of the
  bytes per frame where the host takes the default), every size at
  the rates of `camera.fps` (default 15 (default), 30, 10 fps); `dwMaxVideoFrameBufferSize` is
  half a byte per pixel (at least 64 KiB: 450 KiB at 720p), the largest JPEG accepted;
- isochronous, `streaming_maxpacket` 1024 (one packet per microframe, 8 MB/s; 3072 binds on a
  Zero 2 W but gets no FIFO when streaming), no interrupt endpoint;
- no camera terminal or processing unit controls (`bmControls` 0): hosts ask for none.

The dwc2 controller of a Zero 2 W has 7 IN endpoints; the gadget uses 3 (HID) + 1 (UAC2) + 1
(UVC streaming).

**With f_uvc in the composite, the whole gadget (keyboard included) stays off the bus until
userspace opens the function's video node and subscribes to its events.** So unkvm does that
right after binding, before it declares the gadget up, and holds the node for as long as it
runs. If that fails (no `usb_f_uvc`, no video node, the node will not open), the gadget is torn
down and built again **without the camera** (keyboard, mouse and microphone as before; the
reason is logged and shown as the camera's `reason`). Composition changes only at start, and at
a re-plug ("Re-plug USB", switching pen & touch, [gadget.md](gadget.md) "Reset"): the sink stops
before the unbind (as at shutdown, below) and serves the new video node after the bind; when it
cannot, the gadget is bound again without the camera and the result says so.

The video node is found below the UDC (`/sys/class/udc/<udc>/device/gadget*/video4linux/`), never
by number (a Pi has a dozen codec nodes).

The sink (`src/camera/uvc.rs`, a thread per gadget):

- answers the host's class requests itself (`src/camera/controls.rs`): probe and commit
  (`GET_CUR/MIN/MAX/DEF/RES/LEN/INFO`, `SET_CUR`; the nearest offered size and rate are
  chosen, the rest filled in), the request error code; everything else stalls;
- on STREAMON: sets the committed format, 3 MMAP buffers, queues a first picture and starts the
  stream (this completes the host's SET_INTERFACE); STREAMOFF and DISCONNECT free them;
- at the committed rate hands the host, with at most 2 buffers queued: the newest browser frame
  of that size; the same again when none newer came (a camera repeats, `repeats`); the "no
  camera" picture when the newest is older than 1 s or there is none (`placeholder`);
- a buffer the kernel gives back with `V4L2_BUF_FLAG_ERROR` was not sent: the controller missed
  an isochronous transfer (dmesg `uvc: VS request completed with status -61`, dwc2's
  `-ENODATA`) and f_uvc then gives back every queued buffer (`uvcg_queue_cancel`). It is
  counted (`aborted`) and queued again at once with the newest picture (`resent`) rather than a
  frame period later;
- logs a line every 10 s while streaming (new frames and their average size, repeats, "no
  camera", aborted and sent again, latency).

On shutdown the sink stops before the gadget is removed. While the host streams it does not
STREAMOFF first: it unmaps its buffers and closes the node, which deactivates the function (dwc2
completes its requests) before f_uvc frees them. STREAMOFF first frees requests dwc2 may still
hold (Linux 6.6): the close then oopsed in `dwc2_hsotg_complete_request` on a Zero 2 W and left
the UDC hung until a reboot.

## Config

```toml
[functions]
camera = "auto"         # auto | local | helper | off

[hid.otg]
camera = false          # true: the gadget gets the UVC function (helpers, or a primary with OTG)

[camera]
device = "auto"         # "auto": the gadget's UVC function; "null": an emulated host (tests)
sizes = ["640x480", "1280x720"]   # one to four, the default first, up to 1920x1080
fps = [15, 30, 10]                # one to four, 1..60, the default first
link_kbps = 5000                 # primary with the camera on a helper: most of the link it takes (0: no limit)
```

`auto` resolves to `local` when the gadget has the camera (`hid.backend = "otg"` with
`[hid.otg] camera = true`) or `camera.device = "null"`, else to `helper` when `link.accept` is
on, else `off`. A helper offers the camera in its hello only when its sink runs.

Changing `[hid.otg] camera` or the sizes changes the USB descriptor: the target sees the device
leave and come back once at the next start (some hosts cache descriptors per serial number).

## API

`GET /api/camera` (login required):

```json
{"source": "helper", "why": "...", "ready": true, "reason": null, "holder": "page 192.0.2.7:51234",
 "frames": 1200, "ignored": 0, "dropped": 3,
 "drops": {"no_destination": 0, "link_backlog": 3, "invalid": 0, "too_large": 0,
           "wrong_size": 0, "not_streaming": 0},
 "link_backlog_bytes": 0, "sizes": [], "max_bytes": 460800,
 "host": {"state": "streaming", "device": "/dev/video16", "error": null, "streaming": true,
          "width": 1280, "height": 720, "fps": 15.0, "frames_sent": 1190, "repeats": 40,
          "placeholder": 75, "wrong_size": 0, "streams": 1, "requests": 6,
          "latency_ms_p50": 48.0, "latency_ms_max": 95.0, "queue_ms_p50": 3.0}}
```

`host` is this host's sink, or the helper's from its last health message (every 5 s).
`latency_ms_*`: the browser's capture time to the frame being handed to the kernel, over the
last 10 s (the browser's and the device's clocks: meaningful when both are synchronised).

### Protocol

`GET /api/camera/stream` (WebSocket; login and same-origin `Origin`), or the tunnel's
`camera` channel (id 4, ordered, reliable; binary messages are chunks of `remote::chunk`, at
most 16 KiB; a new start begins a new chunk sequence).

Page to device:

- `{"start":true}`: take the camera; `{"stop":true}`: release it (ignored from a page that
  does not hold it);
- frame messages: a 24-byte little-endian header then the JPEG:

  | bytes | field |
  |---|---|
  | 0 | version 1 |
  | 1 | kind 1 (frame) |
  | 2..4 | width |
  | 4..6 | height |
  | 6..8 | 0 |
  | 8..12 | seq |
  | 12..16 | 0 |
  | 16..24 | capture time, ms since the Unix epoch |

Device to page:

- `{"type":"state","ready","reason","streaming","width","height","fps","max_bytes"}` after the
  start and on every change: send frames only while `streaming`, at exactly `width`x`height`,
  JPEG at most `max_bytes`;
- `{"ack":seq}` for every frame message;
- `{"type":"stopped","reason":"taken"}`, `{"type":"error","code","error"}` (`login_required`,
  `no_camera`).

The link's `camera` channel (4, primary to helper) carries the same frame messages in chunks
(the primary numbers its own chunk sequence). The helper sends `{"type":"camera",
"streaming","width","height","fps"}` on its `link` channel after hello and whenever the host
changes, and the sink's figures in its health message (`camera`).

## Tests

- `camera::controls`: probe and commit with a fake host (nearest size and rate, clamping,
  defaults, `GET_MAX`, stalls and the error code, a data stage without SET_CUR).
- `camera::uvc`: the sink with an emulated host: placeholder until a frame, repeats, stale
  frame back to the placeholder, about 30 buffers/s, a re-stream at another size, latest frame
  wins in a burst; the video node found below the UDC.
- `camera::stream`: start, state, acks, a newer page takes the camera, close releases it.
- `hid::otg`: the UVC configfs tree (attributes, links, frames) and its removal; a camera that
  cannot be served (no node) leaves keyboard, pointer and microphone working; a kernel without
  `usb_f_uvc`.
- `link::tests`: frames through the link to the helper's sink (all 60 of a 30 fps stream,
  median capture-to-sink latency on loopback about 25 ms); after a stall with 87 KB frames at
  30 fps, a key goes into SCTP at once, the camera backlog stays within the window and two
  frames, older frames are replaced, and once the link drains the key and then the newest frame
  arrive.
- `remote::tests::camera_frames_through_the_tunnel`: login, start, chunked frames reassembled,
  acked and sent.
- Web: `camera.test.ts` (states, window, pacing, header, crop), `camerachannel.test.ts`.
