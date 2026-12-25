# Pen and touch (USB digitizer)

The browser's pen (pressure, tilt, barrel button, eraser, hover) and finger touches reach the
target as a real pen digitizer and touchscreen: a USB HID digitizer function on the gadget
([gadget.md](gadget.md)), off by default.

## Changes

Any change to the wire contract below is listed here, newest first.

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

On the instance with the USB gadget (the USB helper when there is one). Read at start only:
the function changes the USB device the target sees, so changing it means a restart of unkvm
and a re-enumeration (the target sees the device unplugged and plugged in again). There is no
run-time switch and no API to change it; the web UI's Save does not touch it. With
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

## Over the link

The primary forwards pen and touch messages to the helper on the `control` channel unchanged
(type 8 with one sample per message, type 9), after mapping the positions, and only while the
helper's `hid` state lists the digitizer (`digitizer.pen`, `digitizer.touch`). That state comes
from the helper's own control loop, so an older helper, whose state has no `digitizer`, is sent
none; an older helper would also ignore the unknown message types. No link version change. The
UI's `hid.digitizer` follows the helper's while the pointer comes from it, and is `null` while no
helper is connected.
