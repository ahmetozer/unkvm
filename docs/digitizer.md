# Pen and touch (USB digitizer)

The browser's pen (pressure, tilt, barrel button, eraser, hover) and finger touches reach the
target as a real pen digitizer and touchscreen: a USB HID digitizer function on the gadget
([gadget.md](gadget.md)), off by default.

## Changes

None yet. Any change to the wire contract below is listed here, newest first.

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
  0 when `touch` is false. Contacts beyond this are dropped by the server (lowest ids kept).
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
- With `contacts = 1` send only the first finger (the server keeps the lowest id otherwise).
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

See [config.md](config.md) and below for what the device looks like.
