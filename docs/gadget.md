# USB gadget (`hid.backend = "otg"`)

With the gadget backend the Pi's USB data port is itself the keyboard and pointer of the
target. unkvm builds the USB device in configfs at start and removes it when it stops; no
kvmd, no `kvmd-otg`, no microcontroller.

## What it needs

- A UDC: `dtoverlay=dwc2,dr_mode=peripheral` in `config.txt` (then reboot). That makes the
  data port a device port: it can no longer host a capture dongle, so on a Zero 2 W the
  picture has to come from elsewhere (a CSI bridge, the `test` source, or later the phone).
- configfs mounted at `/sys/kernel/config` (systemd does this) and USB gadget support in the
  kernel. unkvm runs `modprobe libcomposite` itself when `/sys/kernel/config/usb_gadget` is
  missing; the function module (`usb_f_hid`) loads when the function directory is made.
- Root (configfs and `/dev/hidg*`).

`unkvm doctor` prints a "usb gadget" block: the UDCs and their state, every gadget in
configfs and whether it is unkvm's, remote wakeup, and the `/dev/hidg*` nodes.

## Config

```toml
[hid]
backend = "otg"          # "gadget" means the same

[hid.otg]                # all optional; these are the defaults
name = "unkvm"           # configfs directory
manufacturer = "unkvm"
product = "unkvm Composite Device"
vendor_id = 0x1D6B       # Linux Foundation; 0x0104 = Multifunction Composite Gadget
product_id = 0x0104
serial = ""              # none
self_powered = true      # powered hub or own supply
max_power = 100          # mA
remote_wakeup = true     # only if the kernel has wakeup_on_write
relative_mouse = false   # start in relative mode (browser pointer lock)
relative_buttons = false # absolute pointer's buttons and wheel on the relative one (iPadOS)
microphone = false       # UAC2 microphone function (see below)
camera = false           # UVC camera function (see below, camera.md)
digitizer = "off"        # pen and touch: "pen", "touch", "pen+touch" (digitizer.md)
```

All keys are in [config.md](config.md).

## The device the host sees

`1d6b:0104`, manufacturer "unkvm", product "unkvm Composite Device", one configuration
(string "unkvm"), `bmAttributes` 0xC0 (self-powered) or 0xE0 (self-powered + remote wakeup),
`MaxPower` 100 mA, device class 0 (class per interface).

| Interface | Function | Class | Endpoint | Report |
|---|---|---|---|---|
| 0 | `hid.usb0` keyboard | HID, boot subclass 1, protocol 1 (keyboard) | 1 interrupt IN, 8 bytes | kvmd's boot keyboard, no report ID: modifiers, 0, six key codes |
| 1 | `hid.usb1` absolute pointer | HID, subclass 0, protocol 0 | 1 interrupt IN, 6 bytes | kvmd's absolute mouse, no report ID: buttons, X, Y (u16 LE, 0..32767), wheel |
| 2 | `hid.usb2` relative pointer | HID, boot subclass 1, protocol 2 (mouse) | 1 interrupt IN, 4 bytes | kvmd's boot mouse, no report ID: buttons, dX, dY, wheel |
| 3, 4 | `uac2.usb0` microphone (only with `[hid.otg] microphone = true` and the microphone played here, [microphone.md](microphone.md)) | Audio (control + streaming interface) | 1 isochronous IN | 48 kHz, 16-bit, mono, towards the host only; no controls |
| next 2 | `uvc.usb0` camera (only with `[hid.otg] camera = true` and the camera sent here, [camera.md](camera.md)) | Video (control + streaming interface) | 1 isochronous IN, maxpacket 1024; no interrupt endpoint | one MJPEG format, `camera.sizes` at `camera.fps`; no camera controls |
| next | `mass_storage.usb0` virtual media drive (only with `[media] isodir` set, [virtual-media.md](virtual-media.md)) | Mass storage (SCSI, bulk-only) | 1 bulk IN, 1 bulk OUT | one removable, read-only LUN, empty until an image is inserted as CD-ROM or flash drive |
| last | `hid.usb3` pen and touch digitizer (only with `[hid.otg] digitizer`, [digitizer.md](digitizer.md)) | HID, subclass 0, protocol 0 | 1 interrupt IN, 12 bytes (pen only) or 64 | report ID 1 pen, 2 touchscreen (10 contacts), feature 3 Contact Count Maximum |

With the microphone the device class is 0xEF/0x02/0x01 (interface association) instead of 0.
That is why it is **opt-in** (`[hid.otg] microphone = false` by default): an interface
association and an isochronous endpoint change what the host enumerates, and some BIOSes and
KVM switches handle a composite device with audio badly (keyboard missing in setup screens, a
switch that does not pass the device through). Turn it on only where the target's microphone is
wanted, and check the BIOS keyboard once after turning it on. The camera is opt-in for the
same reasons (`[hid.otg] camera = false` by default), and one more: with a UVC function the
whole gadget stays off the bus until userspace holds the function's video node. unkvm does that
right after binding; if it cannot, it builds the gadget again without the camera, so the
keyboard never depends on it ([camera.md](camera.md) "USB gadget").

Why this layout:

- **Keyboard without a report ID, on its own interface.** The same 8 bytes are right in
  boot protocol and report protocol, so BIOS, EFI setup, a Mac's Startup Manager and the
  FileVault login screen can type. A report ID would make boot-protocol hosts misread it.
- **Two pointer functions, one per mode, each byte for byte kvmd's** (`kvmd/apps/otg/hid/
  mouse.py`, also the PiKVM Pico HID's absolute mouse). The host sees an absolute and a
  relative mouse at once (kvmd's `mouse` + `mouse_alt`), so switching needs no re-plug: an
  absolute move goes to `hid.usb1`, a relative one to `hid.usb2`. Buttons and the wheel go
  to the pointer used last; held buttons are released on the old one before a switch.
  `relative_mouse` only picks the mode the browser starts in. The relative one is a boot
  mouse, so a BIOS that only understands boot mice has a mouse.
- **Why not one pointer function with two report IDs** (the first version did that): on
  iPadOS the pointer moved but clicks did nothing. Apple's `IOHIDEventDriver`
  (IOHIDFamily, iPadOS and macOS) gives every Button element of an interface that also
  has relative X/Y to its relative pointer and computes the button state over all of
  them: the absolute report's pressed bit is overwritten by the relative report's
  released one, and the absolute X/Y become a digitizer transducer without buttons. One
  interface per pointer keeps buttons with their own axes on every host. Cost: one more
  HID function and interrupt IN endpoint (keyboard + 2 pointers = 3 IN of the Zero 2 W's
  7; with the microphone and the camera 5; with the virtual media drive too 6 IN and 1 OUT; HID
  functions 3 of 4).
- **iPadOS ignores the absolute pointer's buttons** (the web page's clicks and the MCP
  tools' alike; the pointer moves, a physical USB mouse clicks). Apple's `IOHIDEventDriver`
  (IOHIDFamily, open source) handles absolute Generic Desktop X/Y of a Mouse collection as a
  digitizer transducer: `checkMultiAxisElement` excludes Mouse elements, and with no
  Digitizer collection the pending X/Y get a transducer with a NULL parent (type stylus); the
  pending Button elements go to that transducer. `createDigitizerTransducerEventForReport`
  takes `touch` only from Tip Switch or Touch usages and leaves `inRange` false without an In
  Range usage when not touching, so every event is a digitizer event with touch 0 and the
  buttons only in its button mask. macOS turns that mask into clicks; iPadOS moves its pointer
  from the position and acts on no click. `[hid.otg] relative_buttons = true` keeps the
  position on the absolute pointer and sends the buttons and the wheel on the relative pointer
  (a boot mouse, which iPadOS takes like a physical mouse) with no motion: iPadOS has one
  pointer for all its pointing devices, so the press lands where the absolute pointer put it.
  Off by default (other hosts take the absolute pointer's own buttons). The relative pointer
  (`[hid] pointer = "relative"`, Settings › Input) clicks on iPadOS too, without absolute
  positioning.
- **`no_out_endpoint = 1`** on every HID function when the kernel has it: the keyboard LEDs come
  as SET_REPORT on the control endpoint and are read from `/dev/hidg0`. That saves the OUT
  endpoints (the Zero 2 W's dwc2 has 7 IN and 7 OUT).
- **Remote wakeup:** when `usb_f_hid` has `wakeup_on_write` (a PiKVM kernel patch; the
  Zero 2 W's PiKVM kernel 6.6.45 has it), unkvm sets it on every HID function and sets
  `bmAttributes` bit 5. A report written while the host has suspended the bus then asks
  the host to wake; "Wake target" in the web UI sends such reports. Without the attribute,
  bit 5 stays clear and input only reaches a host that keeps the bus awake.

Horizontal wheel is not in the descriptor yet: the input path has no such event. It would
extend the absolute pointer's report (kvmd's AC Pan). Pen and touch are a function of their own
(`[hid.otg] digitizer`, [digitizer.md](digitizer.md)), never a second X/Y kind in a pointer's
interface; with it the gadget uses 4 of `usb_f_hid`'s 4 functions and one more interrupt IN
endpoint (with every other function too, 7 IN: all of the Zero 2 W's). It is opt-in for the
same reasons as the microphone, and when the gadget cannot be built with it, it is left out
last of the optional functions (the fallback below). It can be switched at run time (Settings ›
Input "Pen & touch"): the gadget is unbound, `hid.usb3` remade, and bound again, a re-plug of
the whole gadget ([digitizer.md](digitizer.md) "Switching at run time"); the camera, when the
gadget serves it, is stopped and served again around it as for "Re-plug USB".

## Lifecycle

- **Start:** load `libcomposite` if needed, pick the UDC (`hid.otg.udc`, else the first),
  remove a leftover gadget of ours, refuse if another gadget is bound to that UDC, build
  the tree (strings, configuration, functions, descriptors), then bind. unkvm sends no
  report at start.
- **Ownership:** a gadget is unkvm's when its configuration string is `unkvm`. A gadget of
  the configured name without that mark, and any other gadget (PiKVM's `kvmd`), is never
  changed or removed: unkvm stops with an error that names it.
- **Stop** (SIGTERM, service stop): release what is held (only if something is held), wait
  up to 0.3 s for the host to take it, unbind and remove the gadget. A crash or SIGKILL
  leaves the gadget behind; the next start removes it.
- Build and bind are separate steps in the code (`Gadget::create`, `Gadget::bind`), with
  every function declared in one place (`gadget::spec`). The camera (UVC) function needs
  userspace to subscribe to its events before the host may enumerate: that runs right after
  the bind (`Gadget::setup_with`); when it fails the gadget is removed and built again without
  the camera, then without the microphone, then without the virtual media drive, then without
  the digitizer, then without two of them, then with HID only, each left-out function keeping its error. Without the drive
  configured this is the old order: camera, microphone, both. The camera's handle closes before the gadget is removed at stop.

## Writing reports

Input calls never wait for USB. They update the held state and queue a report; one writer
thread per `/dev/hidgN` writes it non-blocking:

- `EAGAIN` (the previous report is still waiting for the host: slow or suspended): the
  report stays queued and the writer waits for the device to become writable.
- `ESHUTDOWN` (the host has not configured the device: no cable, no host, or still
  enumerating): queued reports are dropped. The host starts from "nothing held" when it
  configures the device again, and the next report carries the full state anyway.
- Any other error (a short or long write is `EINVAL` from `f_hid`): counted, logged once
  per device with the report bytes and the error, the report is dropped.

Counters per device (keyboard, absolute pointer, relative pointer): reports queued,
written, busy retries (`EAGAIN`), dropped while the host had not configured the device
(`ESHUTDOWN`), failed writes and the last errno. While reports flow, an INFO line every
10 s shows what each device did, without logging in:

```
hid/otg: last 10 s: absolute pointer /dev/hidg1: 212 queued, 212 written
```

Each written report and its result is logged at trace level
(`RUST_LOG=unkvm::hid::otg=trace`): `hid/otg: absolute pointer /dev/hidg1 <- [01, ...]`.

Each queue holds 64 reports. With 4 or more waiting, a new pointer move is merged into the
newest queued one (absolute: the last position wins; relative: deltas add up within
±127; wheel steps add up). When a queue is full, the oldest report whose successor holds
the same buttons/keys is dropped (relative movement is folded into the successor); only if
there is none is the oldest report dropped. Every report is a full state, and the newest
is never dropped or changed, so the final state, every release included, always reaches the
host. Under such overload individual key presses can be lost; no key or button stays held.

Release-all (`clear`) runs when the last viewer disconnects and when the server stops. It
sends a keyboard report only if the last one was not empty, and a pointer report only if a
button is held.

## Reset

"Reset HID" (`POST /api/hid/reset`, also asked by a primary over the link when this gadget is a
helper's) has two levels here (`HidBackend::reset`, `src/hid/otg/mod.rs`):

| Level | What it does | Camera, microphone | Offered |
|---|---|---|---|
| `reset` (button "Reset") | forgets the held keys and buttons, drops every queued report, writes "nothing held" to the keyboard, the absolute and the relative pointer, waits up to 2 s for the writes | untouched; the USB connection stays | always |
| `replug` ("Re-plug USB" in the confirmation) | the same, then unbinds the gadget from the UDC (`UDC` file), 0.5 s later binds it again, waits up to 8 s for the host to configure it, writes "nothing held" again | the whole gadget drops: the microphone pauses (the player opens the sound card again at the next stream) | always (with the camera: stopped and served again around it) |

Why these two: a gadget has no microcontroller to reset; what can be stuck is state (a key the
target believes held, a backlog of reports for a host that stopped reading), which `reset` clears
without touching USB. Some hosts only recover from an enumeration problem by seeing the device
replugged; `replug` does that, as a separate, explicit level because it drops every function of
the gadget. The `/dev/hidgN` nodes are not re-opened: they belong to the configfs functions, not to
the bind, so the open files stay valid (writes fail with `ESHUTDOWN` while unbound, which the
writers already treat as "host not reading"); a write that fails otherwise after the re-plug is
reported as a failed reset.

With the camera on the gadget, its sink stops first (as at shutdown: no STREAMOFF while the host
streams, the node is closed), and after the bind it opens the new video node and serves it again
(the gadget stays off the bus until it does; the same `Sink`, so the browser's frames keep
going to it). If the camera cannot be served again, the gadget is unbound once more, the UVC
function removed and the gadget bound without it, so keyboard and mouse work; the result says
so, and the camera stays off until unkvm restarts. The result says what happened: "the target read
the release", "the target is not reading the USB keyboard and mouse now (USB suspended), so nothing
is held when it does", "re-plugged the USB gadget, the target configured it again in 1.3 s", or the
failed write / the state the host left it in.

## State in the UI

| Field | Meaning with the gadget |
|---|---|
| `online` | the gadget is built and its devices are open (always true while unkvm runs) |
| `keyboard_online`, `mouse_online` | the UDC state is `configured`: the host enumerated the device and the bus is not suspended |
| `connected` | the UDC state is not `not attached` |
| `leds` | the last LED report the host sent (SET_REPORT) |
| `mouse_absolute` | the configured start mode |

So the lights show green when the host uses the device, yellow ("Target offline") when it
is suspended, enumerating or absent. The UDC state is read every 0.25 s and logged when it
changes (`hid/otg: USB host state: ...`).

`hid_stats` (summed over the devices): `events_sent` = reports queued, `ok_replies` = reports the kernel took,
`error_replies` = failed writes other than `EAGAIN`/`ESHUTDOWN` (as `errors.invalid`).
`reset` is not supported (no microcontroller).
