# Virtual media (USB CD-ROM / flash drive)

With the USB gadget backend (`hid.backend = "otg"`) unkvm can add a USB drive to the gadget and
show an image file to the target through it, read-only: an `.iso` as a CD-ROM (install an OS,
boot a rescue disk) or an `.iso`/`.img` as a USB stick. The images live in one directory on the
device; the web UI lists them, inserts and ejects one, uploads new ones and deletes old ones.

## Config

```toml
[media]
isodir = "/var/lib/unkvm/iso"   # absolute; empty (default) = no virtual media
max_size_mb = 0                 # largest upload in MiB; 0 = only the free space limits it
```

- **`isodir` unset (the default): nothing changes.** The gadget has no mass storage function and
  is byte for byte what it was without this feature; `GET /api/media` says `not_configured` and
  the web UI shows no Virtual media section.
- `isodir` set: unkvm makes the directory at start if it is missing, resolves it to its real path,
  and adds the drive (`mass_storage.usb0`) to the gadget. Changing it needs a restart.
- A helper (`link.primary` set) adds the drive only when it runs a web server (`server.listen`
  written in its file): without one nothing could drive it.

`unkvm doctor` prints a "virtual media" block: the directory, the number of images and
unfinished uploads, the free space, a read-only file system, and whether `usb_f_mass_storage` is
loaded.

## Where it works

Only where the gadget is local: a single device that is both the video capture and the USB
gadget, or the helper itself (open the helper's own web page). A primary whose keyboard and mouse
come from a helper over the link reports `remote`: "the USB gadget is the helper's", and its
Virtual media section shows that line instead of the list. Android and phones never act as a
gadget, so they always report it unavailable (`no_gadget`).

## The drive

`functions/mass_storage.usb0`, the last function of the gadget (after the keyboard, pointers,
microphone and camera; no interface association needed). One LUN, `lun.0`:

| Attribute | Value | Why |
|---|---|---|
| `removable` | 1 | the host sees a medium that can come and go: insert and eject without re-plugging |
| `ro` | 1 | always read-only (no write-back to images in this version) |
| `cdrom` | 1 (CD) or 0 (Flash) | per insert |
| `nofua` | 1 | no Force Unit Access (nothing is written anyway) |
| `inquiry_string` | `unkvm   Virtual CD-ROM  0100` / `unkvm   Virtual Flash   0100` | the name the target shows, per mode |
| `file` | empty at start | the image's path while inserted |
| `stall` | kernel default | |

Endpoints: one bulk IN and one bulk OUT. With everything on (3 HID, microphone, camera, drive)
the gadget uses 6 of the Zero 2 W's 7 IN endpoints and 1 of its 7 OUT endpoints (docs/gadget.md).

If the kernel has no mass storage function (`usb_f_mass_storage`), or the function does not
look like one, the gadget is built again without it, like the camera and the microphone: the
keyboard never depends on it. The log says `hid/otg: no virtual media drive: ...` and the API
reports `no_function` with that reason.

## Modes

| Mode | The target sees | Use it for |
|---|---|---|
| `cd` (default) | a USB CD-ROM drive, 2048-byte sectors | ISO 9660 / UDF images; **Windows installers need it** |
| `flash` | a USB stick, 512-byte sectors | `.img` disk images, and hybrid ISOs (most Linux installers) when CD does not boot |

The kernel takes `cdrom` and `ro` only while the drive is empty, so inserting always ejects
first, then sets the mode, then attaches the file. Switching the mode of the inserted image is
the same: eject, set, insert. The target sees the medium removed and a new one inserted.

**Eject** writes `forced_eject` when the kernel has it (it closes the file even when the target
has locked the medium), else writes an empty `file`. When the target's OS has locked the drive
(SCSI PREVENT MEDIUM REMOVAL) and there is no `forced_eject`, the kernel answers `EBUSY` and the
API says "the target has locked the virtual drive ...: eject or unmount it on the target first".

## Images and names

- Only regular files directly in `isodir` whose name is `[A-Za-z0-9._-]`, does not start with a
  dot, ends in `.iso` or `.img` (any case) and is at most 250 characters (255 minus the `.part` of
  an upload). Other files, directories and symlinks are not listed and cannot be inserted.
- Every open is `O_NOFOLLOW` (a symlink is refused, so no path leads out of the directory) and
  non-blocking (a FIFO cannot hang the server); the file must be a regular, non-empty file. The
  kernel opens the path itself when it is inserted; unkvm checks it just before (someone with a
  shell on the device could still swap the file in between; that person is root anyway).
- Copying images into `isodir` by hand (`scp`) works too; they appear in the list.
- The web page turns a picked file's name into a valid one (other characters become `_`).

### Read-only file system

On a read-only root (or `isodir` on a read-only mount) listing and inserting work; upload and
delete answer 409 `read-only: ...` and the web page hides those buttons. The check is the same
`statvfs` one the config file uses.

## API

Every route needs a login session; the non-GET ones are refused cross-origin, like every other
route (src/auth). Errors are `{"error": "..."}`.

| Route | |
|---|---|
| `GET /api/media` | `{available, code, reason, read_only, max_size, free, total, images: [{name, size, mtime}], partial: [...], inserted: {name, mode, external} \| null, uploading: [names]}`. `code` when not available: `not_configured`, `remote`, `no_gadget`, `no_function`, `bad_dir` |
| `POST /api/media/insert` | `{"name": "x.iso", "mode": "cd" \| "flash"}` (mode default `cd`); answers the new status. 404 no such image, 400 not a regular file / empty / bad name, 409 the target locked the drive |
| `POST /api/media/eject` | answers the new status; 409 when the target locked the drive |
| `HEAD /api/media/images/{name}` | `upload-offset`: bytes of the upload in progress (`{name}.part`), or of the finished image with `upload-complete: 1`; 404 when there is neither |
| `PUT /api/media/images/{name}` | the body is the image (below) |
| `DELETE /api/media/images/{name}` | removes the image and its `.part`; 409 while it is inserted or being uploaded, 204 done |

`mtime` is Unix seconds; sizes are bytes. `inserted.external` is true for a file outside `isodir`
(attached by hand); its `name` is then the full path.

### Upload and resume

- The body goes to `{name}.part`, which is renamed to `{name}` when complete. An existing
  `{name}` is never overwritten (409: delete it first). One upload per name at a time.
- Without `Content-Range` the upload starts over (the `.part` is emptied) and `Content-Length` is
  the image's size.
- `Content-Range: bytes START-END/TOTAL` continues it: `START` must be the `.part`'s size (`HEAD`
  says it), else 409 with `{"error", "offset"}`. When the body ends before `TOTAL`, the answer is
  200 `{"complete": false, "offset"}`; at `TOTAL`, 201 `{"complete": true, "name", "size"}`.
- A dropped connection keeps what arrived in the `.part`. The web page asks `HEAD` and sends the
  rest, again after every drop (1, 2, 5, 10, 30 s apart, up to 30 times without progress), and
  after a reload when the same file is picked again. It cannot tell that a different file of the
  same name was picked: delete the unfinished upload first in that case.
- The request body limit is lifted on this route only. `max_size_mb` is checked against `TOTAL`
  (or `Content-Length`) before anything is written and against the bytes received while writing
  (413). The free space (`statvfs`, what unprivileged users may use) must hold the rest of the
  image before writing starts and is checked again every 8 MiB (507; the `.part` stays for a
  resume once there is room).
- A long upload keeps its login session alive.
- Upload works on a direct connection only: the web page offers no upload over remote access
  (the tunnel's HTTP channel is not made for gigabytes).

## Web UI

Settings > Virtual media (`views/MediaSection.svelte`, `lib/media.ts`): what is in the drive and
in which mode, the CD / Flash choice for Insert, Eject, the images with size and date (the
inserted one marked), Insert, Delete with a confirmation, unfinished uploads ("choose the same
file to continue"), the free space, and Upload with a progress bar. The section is hidden when
`isodir` is not set and shows only the reason when virtual media is unavailable here.

## Not tested on hardware yet

Everything above was tested against a fake configfs tree (the kernel's refusals emulated) and
the HTTP API in unit tests. Still to check on a real gadget (Pi Zero 2 W, dwc2):

- that the kernel's `usb_f_mass_storage` takes the attributes in this order, and the 28-character
  `inquiry_string`;
- booting a Windows ISO as CD and a Linux hybrid ISO as Flash on a BIOS and a UEFI target;
- eject while the target has the medium locked, with and without `forced_eject`;
- the mode switch while the target has the drive open;
- BIOSes and KVM switches with the extra function (it is opt-in for that reason, like the
  microphone and the camera);
- a multi-gigabyte upload over Wi-Fi to an SD card, with a dropped connection in the middle.

## Not in this version (future work)

- **Over the link:** a primary whose gadget is a helper cannot offer virtual media yet. That needs
  the image streamed over the link to the helper (a block device served from the primary's file,
  for example with a read-ahead cache on the helper), so the helper's SD card needs no copy.
- Writable images (`ro = 0`), several LUNs, download from a URL, creating an image from a folder.
