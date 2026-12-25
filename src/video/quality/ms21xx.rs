// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! JPEG quality of MacroSilicon MS21xx USB capture chips: their quantisation table is in the
//! encoder's RAM and is written with the vendor HID command "write XDATA" (8-byte feature
//! report `b6 addr_hi addr_lo value`, report id 0). The encoder loads the table when its
//! enable register goes from 0 to 1. Nothing is written to flash, and the table cannot be
//! read back; a re-plug restores the device's own.
//!
//! The chip is found from the video node through sysfs: the node and the HID interface belong
//! to the same USB device.

use super::Backend;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// USB ids whose register layout is the one below.
const CHIPS: &[(u16, u16)] = &[(0x345f, 0x2130)];

/// Encoder enable.
const REG_ENABLE: u16 = 0xf820;
/// Table address.
const REG_TABLE_ADDR: u16 = 0xf826;
/// Table data, the address counts up by itself.
const REG_TABLE_DATA: u16 = 0xf827;

/// ITU-T T.81 Annex K tables, row by row.
#[rustfmt::skip]
const LUMA: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61,
    12, 12, 14, 19, 26, 58, 60, 55,
    14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62,
    18, 22, 37, 56, 68, 109, 103, 77,
    24, 35, 55, 64, 81, 104, 113, 92,
    49, 64, 78, 87, 103, 121, 120, 101,
    72, 92, 95, 98, 112, 100, 103, 99,
];
#[rustfmt::skip]
const CHROMA: [u16; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99,
    18, 21, 26, 66, 99, 99, 99, 99,
    24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
];
#[rustfmt::skip]
const ZIGZAG: [usize; 64] = [
     0,  1,  8, 16,  9,  2,  3, 10, 17, 24, 32, 25, 18, 11,  4,  5,
    12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13,  6,  7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// The 128 table bytes for quality `q` (1 to 100), scaled as libjpeg does: luma then chroma,
/// each in zigzag order.
pub fn table(q: u8) -> [u8; 128] {
    let q = u32::from(q.clamp(1, 100));
    let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
    std::array::from_fn(|i| {
        let base = if i < 64 { &LUMA } else { &CHROMA };
        let v = (u32::from(base[ZIGZAG[i % 64]]) * scale + 50) / 100;
        v.clamp(1, 255) as u8
    })
}

/// The register writes that put `table` into effect. The encoder is enabled again even if a
/// write fails in between: left disabled it would send no more pictures.
fn program(table: &[u8; 128], mut write: impl FnMut(u16, u8) -> io::Result<()>) -> io::Result<()> {
    write(REG_ENABLE, 0)?;
    let loaded = write(REG_TABLE_ADDR, 0)
        .and_then(|()| table.iter().try_for_each(|&b| write(REG_TABLE_DATA, b)));
    let enabled = write(REG_ENABLE, 1);
    loaded.and(enabled)
}

fn hex_file(p: &Path) -> Option<u16> {
    u16::from_str_radix(std::fs::read_to_string(p).ok()?.trim(), 16).ok()
}

/// The USB device directory above the sysfs `device` link `link`.
fn usb_device(link: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(link).ok()?;
    real.ancestors()
        .find(|p| p.join("idVendor").is_file())
        .map(Path::to_owned)
}

fn usb_id(dir: &Path) -> Option<(u16, u16)> {
    Some((
        hex_file(&dir.join("idVendor"))?,
        hex_file(&dir.join("idProduct"))?,
    ))
}

/// The supported chip behind the video node `video`: its USB directory and ids.
fn chip(sys: &Path, video: &Path) -> Option<(PathBuf, (u16, u16))> {
    let node = std::fs::canonicalize(video).unwrap_or_else(|_| video.to_owned());
    let link = sys
        .join("class/video4linux")
        .join(node.file_name()?)
        .join("device");
    let usb = usb_device(&link)?;
    let id = usb_id(&usb).filter(|id| CHIPS.contains(id))?;
    Some((usb, id))
}

/// The `hidrawN` names belonging to the USB device `usb`.
fn hidraw_names(sys: &Path, usb: &Path) -> Vec<std::ffi::OsString> {
    let mut v: Vec<_> = std::fs::read_dir(sys.join("class/hidraw"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| usb_device(&e.path().join("device")).as_deref() == Some(usb))
        .map(|e| e.file_name())
        .collect();
    v.sort();
    v
}

#[repr(C)]
#[derive(Default)]
struct HidrawDevinfo {
    bustype: u32,
    vendor: u16,
    product: u16,
}

const fn hidioc(dir: u32, nr: u32, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((b'H' as u32) << 8) | nr
}
const HIDIOCGRAWINFO: u32 = hidioc(2, 0x03, std::mem::size_of::<HidrawDevinfo>());
/// Report id and 8 bytes.
const HIDIOCSFEATURE: u32 = hidioc(3, 0x06, 9);

fn ioctl<T>(f: &File, req: u32, arg: &mut T) -> io::Result<()> {
    // SAFETY: each caller passes the type `req` was built from.
    unsafe { super::super::v4l2::sys::xioctl(f.as_raw_fd(), req, arg as *mut T) }
}

/// Open a hidraw node and check it really is the chip `id`.
fn open_hidraw(path: &Path, id: (u16, u16)) -> io::Result<File> {
    let f = OpenOptions::new().read(true).open(path)?;
    let mut info = HidrawDevinfo::default();
    ioctl(&f, HIDIOCGRAWINFO, &mut info)?;
    if (info.vendor, info.product) != id {
        return Err(io::Error::other("the HID node is another device"));
    }
    Ok(f)
}

struct Ms21xx {
    sys: PathBuf,
    usb: PathBuf,
    id: (u16, u16),
}

impl Ms21xx {
    fn open(&self) -> io::Result<File> {
        // After a re-plug the HID interface can appear a moment after the video node.
        let mut last = io::Error::other("the capture device has no hidraw node");
        for attempt in 0..5 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(200));
            }
            for name in hidraw_names(&self.sys, &self.usb) {
                match open_hidraw(&Path::new("/dev").join(name), self.id) {
                    Ok(f) => return Ok(f),
                    Err(e) => last = e,
                }
            }
        }
        Err(last)
    }
}

impl Backend for Ms21xx {
    fn name(&self) -> &'static str {
        "ms21xx"
    }

    fn apply(&self, q: u8) -> io::Result<()> {
        let f = self.open()?;
        program(&table(q), |addr, value| {
            let [hi, lo] = addr.to_be_bytes();
            let mut report = [0u8, 0xb6, hi, lo, value, 0, 0, 0, 0];
            ioctl(&f, HIDIOCSFEATURE, &mut report)
        })
    }
}

/// The backend if `video` belongs to a supported chip; `sys` is `/sys`.
pub fn detect(sys: &Path, video: &Path) -> Option<Arc<dyn Backend>> {
    let (usb, id) = chip(sys, video)?;
    Some(Arc::new(Ms21xx {
        sys: sys.to_owned(),
        usb,
        id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn tables_are_scaled_as_libjpeg_does_in_zigzag_order() {
        assert_eq!(table(50)[..4], [16, 11, 12, 14]);
        assert_eq!(table(75)[..4], [8, 6, 6, 7]);
        assert_eq!(table(75)[64..68], [9, 9, 9, 12]);
        assert_eq!(table(55)[..4], [14, 10, 11, 13]);
        assert_eq!(table(25)[..4], [32, 22, 24, 28]);
        assert_eq!(table(55)[63], 89);
        assert_eq!(table(100), [1; 128]);
        assert_eq!(table(1), [255; 128]);
    }

    #[test]
    fn the_write_order_and_the_encoder_enabled_again_after_a_failure() {
        let t = table(40);
        let mut log = Vec::new();
        program(&t, |a, v| {
            log.push((a, v));
            Ok(())
        })
        .unwrap();
        assert_eq!(log.len(), 131);
        assert_eq!(log[..2], [(0xf820, 0), (0xf826, 0)]);
        assert!(log[2..130].iter().map(|x| x.0).all(|a| a == 0xf827));
        assert_eq!(log[2..130].iter().map(|x| x.1).collect::<Vec<_>>(), t);
        assert_eq!(log[130], (0xf820, 1));

        let mut log = Vec::new();
        let r = program(&t, |a, v| {
            log.push((a, v));
            if a == REG_TABLE_DATA {
                return Err(io::Error::other("x"));
            }
            Ok(())
        });
        assert!(r.is_err());
        assert_eq!(log.last(), Some(&(0xf820, 1)));
    }

    /// `<root>/devices/<port>` as a USB device with a video and a HID interface.
    fn plug(root: &Path, port: &str, vid: &str, pid: &str, video: &str, hidraw: &str) {
        let usb = root.join("devices").join(port);
        let vif = usb.join(format!("{port}:1.0"));
        let hid = usb.join(format!("{port}:1.4/0003:{vid}:{pid}.0001"));
        fs::create_dir_all(&vif).unwrap();
        fs::create_dir_all(&hid).unwrap();
        fs::write(usb.join("idVendor"), format!("{vid}\n")).unwrap();
        fs::write(usb.join("idProduct"), format!("{pid}\n")).unwrap();
        for (class, name, target) in [("video4linux", video, vif), ("hidraw", hidraw, hid)] {
            let dir = root.join("class").join(class).join(name);
            fs::create_dir_all(&dir).unwrap();
            symlink(target, dir.join("device")).unwrap();
        }
    }

    #[test]
    fn the_hid_node_of_the_same_usb_device_is_found() {
        let tmp = std::env::temp_dir().join(format!("unkvm-ms21xx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let root = fs::canonicalize(&tmp).unwrap();
        plug(&root, "1-1.1", "345f", "2130", "video0", "hidraw1");
        plug(&root, "1-1.2", "345f", "2130", "video2", "hidraw0");
        plug(&root, "1-1.3", "046d", "c31c", "video4", "hidraw2");
        let dev = Path::new("/dev/unkvm-test");

        let (usb, id) = chip(&root, &dev.join("video2")).unwrap();
        assert_eq!(id, (0x345f, 0x2130));
        assert_eq!(hidraw_names(&root, &usb), ["hidraw0"]);
        assert!(chip(&root, &dev.join("video4")).is_none(), "other ids");
        assert!(chip(&root, &dev.join("video9")).is_none(), "no such node");
        fs::remove_dir_all(&tmp).unwrap();
    }
}
