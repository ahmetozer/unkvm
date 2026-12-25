# Pen and touch (USB digitizer)

The browser's pen (pressure, tilt, barrel button, eraser, hover) and finger touches reach the
target as a real pen digitizer and touchscreen: a USB HID digitizer function on the gadget
([gadget.md](gadget.md)), off by default.

## Changes

Any change to the wire contract below is listed here, newest first.

- Added: `hid.digitizer_mode`, `hid.digitizer_note` and `PUT /api/hid/digitizer` (the mode can be
  changed at run time, "Changing the mode at run time").
- Clarified (no wire change): fingers beyond `contacts` are ignored as they come down (a finger
  keeps its contact from down to up), not "lowest ids kept".

## Wire contract

### What the UI reads: `hid.digitizer`

The `hid` control message ([web-ui.md](web-ui.md)) carries one more field:

```json
{"type":"hid", ..., "digitizer": {"pen": true, "touch": true, "contacts": 10}}
{"type":"hid", ..., "digitizer": null}
```

- `null` or absent (an older server, or a helper whose unkvm is older): there is no digitizer.
  The page keeps doing what it does today (pen and touch drive the mouse).
- `pen`: pen messages (type 8) reach a pen digitizer.
- `touch`: touch messages (type 9) reach a touchscreen.
- `contacts`: the most touch contacts the touchscreen reports at once (1 with single touch);
  0 when `touch` is false. A finger that comes down while `contacts` fingers are down is
  ignored by the server until it lifts.
- The field follows the device that runs the pointer: the local USB gadget, or the USB helper
  when the pointer comes from it (`[functions] pointer = "helper"`). It turns `null` while the
  helper is not connected. Whether the target reads the device is `mouse_online`, as for the mouse.
- The mode is set in the config file only (`[hid.otg] digitizer`, below); adding or removing
  the function re-enumerates USB, so there is no run-time switch and no API to change it.
  The page shows what `digitizer` says.

### Changing the mode at run time

The `hid` message also carries:

```json
{"type":"hid", ..., "digitizer_mode": "pen", "digitizer_note": null}
```

- `digitizer_mode`: `"off"`, `"pen"`, `"touch"` or `"pen+touch"`: the device that runs the
  pointer (this one's USB gadget, or the USB helper's) can switch its digitizer at run time and
  this is the mode in force. `null` or absent (no USB gadget, an older unkvm or helper): it
  cannot be set from here; the page hides the setting.
- `digitizer_note`: `null`, or why it cannot be changed now: the page shows the setting disabled with this text.

`PUT /api/hid/digitizer` `{"mode": "pen+touch"}` switches it (login required). The target sees
the USB device re-plug: keyboard and mouse drop for a few seconds; what is held is released
first. The answer comes once it is over (at most ~20 s):

- `200 {"ok": true, "mode": "pen", "by": "local" | "helper", "message": "...", "took_ms": 2100}`
- `{"ok": false, "code": "...", "error": "..."}` with `400 bad_request`, `409 busy` (another
  switch or a reset runs), `409 unsupported` / `refused` / `helper_unsupported`, `503
  helper_not_connected`, `502 failed`, `504 timeout`.

The new mode stays in memory like the other run-time settings: `GET /api/settings` lists
`hid.otg.digitizer` among the unsaved changes, and only Save writes it, into the config file
of the instance with the gadget (the helper's when it comes from the helper). The MCP tools
`settings_get` / `settings_set` have it as `digitizer`.

### Pen: binary message type 8

On the control socket (binary, like the other input messages), one or more samples in order:

```
8  sample × n            n = 1..32, each sample 9 bytes:
   flags     u8          bit 0 tip      (the pen touches: PointerEvent pressure > 0 / buttons & 1)
                         bit 1 barrel   (the barrel/side button: buttons & 2)
                         bit 2 eraser   (the eraser end touches: buttons & 32)
                         bit 3 in_range (the pen is over the picture, touching or hovering)
                         bit 4 invert   (the eraser end is in range; set with bit 2 when it touches)
                         bits 5-7: 0 (a message with any of them set is ignored)
   x         i16 BE      position as in the absolute mouse message (type 3): -32768..32767
   y         i16 BE      over the picture as the page shows it, letterbox excluded; the server
                         maps it through the picture inside black bars and pointer_area
   pressure  u16 BE      0..65535 (PointerEvent.pressure × 65535); 0 when tip is 0
   tilt_x    i8          degrees -90..90 (PointerEvent.tiltX), 0 when unknown
   tilt_y    i8          degrees -90..90 (PointerEvent.tiltY), 0 when unknown
```

- Send every `pointermove` sample (use `getCoalescedEvents()` and put them into one message,
  at most 32 per message), and every `pointerdown`, `pointerup`, `pointercancel`.
- When the pen leaves the picture or the window (`pointerleave`, `pointercancel`, page hidden),
  send one sample with all flags 0 (out of range) at the last position. The server lifts the
  pen itself when the socket closes and on release-all (type 6).
- Tip, eraser and barrel transitions are never merged or dropped on the server; moves in
  between may be coalesced when the USB side is backlogged.
- Eraser: a pen that reports the eraser end (`buttons & 32`) sends invert while hovering,
  invert + eraser while touching (tip stays 0 then). A pen without one never sets bits 2 and 4.

### Touch: binary message type 9

One message is one frame: every finger that is down now, plus the fingers lifted since the
last frame (once, with tip 0):

```
9  n u8                  n = 0..10 contacts
   contact × n, each 6 bytes:
   id        u8          the page's slot for this finger (0..254), the same from down to up;
                         reuse an id only after it was sent with tip 0
   flags     u8          bit 0 tip (the finger touches); bits 1-7: 0
   x         i16 BE      as for the pen
   y         i16 BE
```

- Send a frame on every `pointerdown`, `pointermove` (coalesced samples may be skipped:
  touch moves may merge), `pointerup` and `pointercancel` of a `pointerType == "touch"`
  pointer. A lifted finger appears once with tip 0, then no more.
- `n = 0` lifts every finger. The server also lifts every finger when the socket closes and on
  release-all (type 6).
- Ids are the page's own; the server maps them onto the device's contact identifiers.
- With `contacts = 1` send only the first finger (the server ignores the others anyway).
- Frames with a tip change are never merged or dropped; frames with moves only may be merged
  (the newest wins) when the USB side is backlogged.

### Recommended page behaviour

- Pen (`pointerType == "pen"`) with `digitizer.pen`: type 8 instead of the mouse messages.
- Touch (`pointerType == "touch"`) with `digitizer.touch`: a third touch mode "Touchscreen"
  beside Touchpad and Direct sends type 9. Without `digitizer.touch` that mode is not offered.
- Messages of type 8 or 9 to a server without a digitizer are ignored (counted as ignored).

## Config

```toml
[hid.otg]
digitizer = "off"        # "off" (default), "pen", "touch" or "pen+touch"
```

On the instance with the USB gadget (the USB helper when there is one). The mode at start; it
can be changed at run time in Settings › Input "Pen & touch" (`PUT /api/hid/digitizer`, the MCP
tool `settings_set`), which stays in memory until the web UI's Save writes it here (into the
helper's config file when the gadget is the helper's). With
`hid.backend = "mock"` the same key makes the mock report the digitizer and record pen and
touch events (`RUST_LOG=info,unkvm::hid::mock=debug`), for trying the web UI.

## The device

One more HID function, `hid.usb3`, after every other function (their interface numbers stay):
protocol 0, subclass 0, one interrupt IN endpoint, no OUT endpoint. One function for pen and
touch, with report IDs, because `usb_f_hid` has 4 minors and the keyboard and the two pointers
take 3. Its descriptor (`src/hid/otg/descriptors.rs`, adapted from Microsoft's sample pen and
touchscreen descriptors) holds, per mode, one or both top-level collections:

| Report | ID | Bytes | Content |
|---|---|---|---|
| Pen (Digitizers / Pen, physical Stylus) | 1 | 12 | flags (bit 0 Tip Switch, 1 Barrel Switch, 2 Invert, 3 Eraser, 5 In Range), X, Y (u16 LE, 0..32767, physical 20.90 x 11.75 in), Tip Pressure (u16 LE, 0..4095), X Tilt, Y Tilt (i16 LE, -9000..9000 = 0.01 degree) |
| Touch (Digitizers / Touch Screen) | 2 | 64 | 10 Finger collections of: flags (bit 0 Tip Switch, bit 1 Confidence), Contact Identifier (u8, 0..127), X, Y (u16 LE); then Scan Time (u16 LE, 100 us) and Contact Count (u8) |
| Contact Count Maximum (feature) | 3 | 2 | 10; also the field's logical maximum |

`report_length` is 12 with the pen only, else 64. Pen and touch positions are mapped like the
absolute pointer's (`[hid] pointer_bars`, `pointer_area`), then onto 0..32767.

How samples become reports (`src/hid/otg/digitizer.rs`):

- Pen: In Range while the page says so; Tip while touching; erasing sets Eraser and Invert
  with Tip clear; a hovering eraser end sets Invert. Pressure is scaled from 0..65535 to
  0..4095 and sent only while touching. A switch between tip and eraser end while in range is
  preceded by one out-of-range report at the last position (Windows wants the switch to pass
  through out of range). Out of range is sent once.
- Touch: the page's ids are mapped to contact slots 0..9 (the Contact Identifier): a finger
  keeps its slot from down to up, a new finger takes the lowest free slot, fingers beyond 10
  are ignored. Every report lists the fingers down (Tip and Confidence) and, once, those lifted
  (Confidence only, at their last position); a finger the page stops listing is lifted. Contact
  Count is the number listed (parallel mode).
- Release-all, the last viewer leaving, a control socket closing (the helper's when the link
  drops), Reset HID and stopping unkvm lift the pen (out of range) and every finger.
- Reports go through a queue like the pointer's, but moves merge only once 16 reports wait
  (about 16 ms at the 1 ms polling interval), so a stroke keeps every sample while the host keeps
  up; a report whose pen flags or fingers and tips differ from the next one is never merged or
  dropped. The control dispatcher and the link queue merge pen and touch moves the same way:
  only pure moves, only while backlogged.
- `hid_stats` and the periodic `hid/otg: last 10 s:` line count the digitizer as a fourth device.

### GET_REPORT (Contact Count Maximum)

Windows reads the Contact Count Maximum feature report before it starts a touchscreen; Linux
`hid-multitouch` reads it too. `f_hid` answers GET_REPORT from userspace since kernel 6.12
(`GADGET_HID_WRITE_GET_REPORT`, `<linux/usb/g_hid.h>`): unkvm hands it the feature report
(`03 0a`) and empty input reports for IDs 1 and 2 right after opening the device, and the kernel
answers the host itself (the answers stay with the function until it is removed, a re-plug
included). On an older kernel (the ioctl fails with `ENOTTY`, logged once) the host waits 2.5 s
and reads zeros: Linux then uses the field's logical maximum (10, set for this reason); Windows
may not start the touchscreen. The pen needs no feature report.

### Hosts (from the descriptors' documentation; none tested on hardware yet)

| Host | Pen | Touch |
|---|---|---|
| Windows 10/11 | Windows Ink pen (pressure, tilt, barrel, eraser, hover) | touchscreen with 10 contacts, mapped to the primary display; needs the GET_REPORT answer (kernel 6.12+ on the gadget) |
| Linux | `hid-multitouch` binds the interface when touch is in it (the pen is still a pen there), `hid-generic` with the pen only: `BTN_TOOL_PEN` / `BTN_TOOL_RUBBER`, `INPUT_PROP_DIRECT` | multitouch, slots |
| Android | stylus with pressure and tilt | touchscreen |
| macOS | a pen moves and touches; pressure is reported very low, and a click may need high pressure | no generic external touchscreen support |
| iPadOS | not acted on as far as known: keep the mouse | not acted on |

### Not done yet

- The pen's last report is not repeated while it hovers still (Windows' guidance recommends a
  periodic report while in range; hosts tested by others work without).
- No MCP tool draws with the pen.
- Keep-awake does not know the pen or fingers are held; it only starts after its idle time
  without any input, which a stroke resets.

## Switching at run time

`OtgHid::set_digitizer` (`src/hid/otg/mod.rs`, `Gadget::set_digitizer` in `gadget.rs`), on a
thread of its own; the `hid` state is `busy` meanwhile:

1. Release what is held (keys, buttons, pen, fingers) and give the reports 0.3 s to go out.
2. Stop the digitizer's writer and close its `/dev/hidgN`; drop the reports still queued for
   the keyboard and pointers (the host enumerates afresh).
3. Unbind the gadget from the UDC, remove `hid.usb3` (its link in the configuration and the
   function), make it again for the new mode (nothing for off), bind again. `f_hid` cannot add
   or remove a function of a bound gadget, so the whole gadget re-plugs; the keyboard's and the
   pointers' `/dev/hidgN` stay open and valid (they belong to their functions, not to the bind).
4. Open the new node, hand `f_hid` the GET_REPORT answers again, start its writer, publish the
   new `digitizer` and `digitizer_mode`.
5. Wait up to 8 s for the host to configure the device again and say so.

If the new function cannot be made, the gadget is bound again without it (`digitizer_mode`
"off") and the error is the answer. Refused while a reset or another switch runs. The mock
backend switches at once.

With the camera on the gadget, its sink stops first (as at shutdown: no STREAMOFF while the host
streams, the node is closed), and after the bind it opens the new video node and serves it again
(the gadget stays off the bus until it does; the same `Sink`, so the browser's frames keep
going to it). If the camera cannot be served again, the gadget is unbound once more, the UVC
function removed and the gadget bound without it, so keyboard and mouse work; the result says
so ("the camera could not be started again ..."), and the camera stays off until unkvm restarts.

The unsaved-changes list compares the mode in force with `digitizer_saved` (the mode in the
config file of the instance with the gadget, which that instance tracks); Save writes
`[hid.otg] digitizer` there.

## Over the link

The primary forwards pen and touch messages to the helper on the `control` channel unchanged
(type 8 with one sample per message, type 9), after mapping the positions, and only while the
helper's `hid` state lists the digitizer (`digitizer.pen`, `digitizer.touch`). That state comes
from the helper's own control loop, so an older helper, whose state has no `digitizer`, is sent
none; an older helper would also ignore the unknown message types. No link version change. The
UI's `hid.digitizer` follows the helper's while the pointer comes from it, and is `null` while no
helper is connected.

A switch and a save go to the helper on `link` (only to a helper whose hello lists the feature
`digitizer`; an older one answers `helper_unsupported` at once on the primary):

```json
{"type":"digitizer","id":7,"mode":"pen+touch"}
{"type":"digitizer_save","id":8,"mode":"pen+touch"}
{"type":"digitizer_result","id":7,"ok":true,"message":"pen & touch is pen+touch; the target configured the USB device again in 1.4 s"}
{"type":"digitizer_result","id":8,"ok":false,"code":"refused","message":"not saved: the helper's config file is on a read-only filesystem"}
```

The helper switches its own gadget (above) and answers within ~20 s; `digitizer_save` writes
`[hid.otg] digitizer` into the helper's config file. The helper's `hid` state carries
`digitizer_mode`, `digitizer_saved` and `digitizer_note`, which the primary passes on.
