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

**Eject** writes `forced_eject` when the kernel has it, else writes an empty `file`. Be aware of
what that means: **with `forced_eject` the target's medium lock is overridden.** When the target's
OS has locked the drive (SCSI PREVENT MEDIUM REMOVAL, for example while it reads the installer or
has the disk mounted), the medium is pulled from under it anyway, exactly like yanking a USB
stick; an installer or a mounted file system on the target can fail. Eject on the target first
when it is using the medium. Without `forced_eject` (older kernels) a locked drive cannot be
emptied: the kernel answers `EBUSY` and the API says "the target has locked the virtual drive
...: eject or unmount it on the target first". Inserting another image ejects first, so the same
applies.

## Images and names

- Only regular files directly in `isodir` whose name is `[A-Za-z0-9._-]`, does not start with a
  dot, ends in `.iso` or `.img` (any case) and is at most 249 characters (255 minus the dot and
  `.meta` of the upload record below). Other files, directories and symlinks are not listed and
  cannot be inserted.
- Every open is `O_NOFOLLOW` (a symlink is refused, so no path leads out of the directory) and
  non-blocking (a FIFO cannot hang the server); the file must be a regular, non-empty file with
  no other hard link (a hard link could make a file from elsewhere look like one of `isodir`).
- **Insert hands the kernel the checked descriptor, not a path:** unkvm keeps the image open
  and writes `/proc/self/fd/<n>` to `lun.0/file`. The kernel's `fsg_lun_open` does `filp_open` of
  that name in the writing process's context, so `/proc/self` is unkvm and the magic link resolves
  to the very file unkvm checked; swapping the file in between changes nothing. `lun.0/file`
  then reads back as the image's real path (`d_path`), which is how the API names it.
- Each upload leaves a hidden record `.<name>.meta` (the declared size and the client's
  fingerprint) beside the image; it is never listed and goes with the image when it is deleted.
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
| `GET /api/media` | `{available, code, reason, read_only, max_size, free, total, reserved, images: [{name, size, mtime}], partial: [...], inserted: {name, mode, external} \| null, uploading: [names]}`. `code` when not available: `not_configured`, `remote`, `no_gadget`, `no_function`, `bad_dir` |
| `POST /api/media/insert` | `{"name": "x.iso", "mode": "cd" \| "flash"}` (mode default `cd`); answers the new status. 404 no such image, 400 not a regular file / empty / bad name, 409 the target locked the drive |
| `POST /api/media/eject` | answers the new status; 409 when the target locked the drive |
| `HEAD /api/media/images/{name}` | `upload-offset`: bytes of the upload in progress (`{name}.part`), or of the finished image with `upload-complete: 1`; from its record `upload-total` and `upload-fingerprint` (absent when unknown, e.g. a file copied in by hand); 404 when there is neither |
| `PUT /api/media/images/{name}` | the body is the image (below) |
| `DELETE /api/media/images/{name}` | removes the image and its `.part`; 409 while it is inserted or being uploaded, 204 done |

`mtime` is Unix seconds; sizes are bytes. `inserted.external` is true for a file outside `isodir`
(attached by hand); its `name` is then the full path.

### Upload and resume

- The body goes to `{name}.part`, which is renamed to `{name}` when complete
  (`renameat2(RENAME_NOREPLACE)`, a check and `rename` where the file system lacks it). An
  existing `{name}` is never overwritten (409 `exists`: delete it first). One upload per name at
  a time; the name stays busy until the writer has closed the file, also when the client went
  away mid-body.
- `upload-fingerprint` (optional, 1 to 128 of `[A-Za-z0-9._:-]`): the client's fingerprint of
  the file. The web page sends size, last change and the SHA-256 of the first MiB.
- `START` 0 (or no `Content-Range`, then `Content-Length` is the image's size) begins the upload
  or starts it over: the `.part` is emptied and the record (`TOTAL`, fingerprint) written.
- `Content-Range: bytes START-END/TOTAL` with `START` > 0 continues it, **only for the same
  file**: `TOTAL` and the fingerprint must equal the record, else 409 `mismatch` ("another
  file"). With no `.part`, 409 `no_upload` (nothing is created); a `START` other than the
  `.part`'s size, 409 `offset` with `{"offset"}`. When the body ends before `TOTAL`, the answer
  is 200 `{"complete": false, "offset"}`; at `TOTAL`, 201 `{"complete": true, "name", "size"}`.
- A dropped connection keeps what arrived in the `.part`. The web page asks `HEAD` and sends the
  rest, again after every drop (1, 2, 5, 10, 30 s apart, up to 30 times without progress), and
  after a reload when the same file is picked again. An unfinished upload of another file of
  that name makes it ask: Start over, or Cancel. A finished image counts as "uploaded" only when
  its record has this file's size and fingerprint; otherwise it is "exists: delete it first". A
  401/403 stops at once (log in again and pick the file to continue).
- Unfinished uploads not written for 24 hours are removed, with their record, at start and
  whenever the list is read; never one being written.
- The request body limit is lifted on this route only. `max_size_mb` is checked against `TOTAL`
  (or `Content-Length`) before anything is written and against the bytes received while writing
  (413). The free space (`statvfs`, what unprivileged users may use) must hold the rest of the
  image before writing starts, minus what the other unfinished uploads still need to complete
  (their recorded size minus what they have; `reserved` in the status), and is checked again
  every 8 MiB (507; the `.part` stays for a resume once there is room).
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
- insert through `/proc/self/fd/<n>` on the Pi's kernel (the reasoning above is from
  `fsg_lun_open`; not run on hardware yet);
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
