// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER
// Copyright (C) 2026 Ahmet OZER

//! The gadget's pen and touch digitizer (`[hid.otg] digitizer`, docs/digitizer.md): page
//! samples into reports of [`super::descriptors::PEN`] and [`super::descriptors::touch`], and
//! the Contact Count Maximum feature report handed to `f_hid` ahead of the host's GET_REPORT.

use super::descriptors as d;
use super::queue::DigitizerReport;
use super::{remap_abs, Lane};
use crate::hid::digitizer::{Slots, MAX_CONTACTS, PEN_BARREL, PEN_ERASER, PEN_INVERT, PEN_TIP};
use crate::hid::{DigitizerMode, PenSample, TouchFrame};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// What the digitizer holds: the pen's last report (for "out of range" at its last position)
/// and the touch slots.
struct State {
    /// The last pen report's flags and position; `None` while out of range.
    pen: Option<(u8, PenSample)>,
    slots: Slots,
}

pub(crate) struct Digitizer {
    pub mode: DigitizerMode,
    pub lane: Arc<Lane<DigitizerReport>>,
    st: Mutex<State>,
    start: Instant,
}

fn pen_bits(s: &PenSample) -> u8 {
    let mut b = 0;
    if !s.in_range() {
        return 0;
    }
    b |= d::PEN_BIT_IN_RANGE;
    if s.flags & PEN_ERASER != 0 {
        // Erasing: Eraser and Invert, Tip clear (Windows' pen guidance).
        b |= d::PEN_BIT_ERASER | d::PEN_BIT_INVERT;
    } else if s.flags & PEN_TIP != 0 {
        b |= d::PEN_BIT_TIP;
    }
    if s.flags & PEN_INVERT != 0 {
        b |= d::PEN_BIT_INVERT;
    }
    if s.flags & PEN_BARREL != 0 {
        b |= d::PEN_BIT_BARREL;
    }
    b
}

fn pen_report(s: &PenSample, bits: u8) -> DigitizerReport {
    let mut r = DigitizerReport {
        bytes: [0; d::TOUCH_REPORT_LEN],
        len: d::PEN_REPORT_LEN as u8,
        state: [0; 1 + MAX_CONTACTS],
    };
    r.state[0] = 0xFF;
    r.state[1] = bits;
    let touching = bits & (d::PEN_BIT_TIP | d::PEN_BIT_ERASER) != 0;
    let pressure = if touching {
        (u32::from(s.pressure) * u32::from(d::PEN_PRESSURE_MAX) / 65535) as u16
    } else {
        0
    };
    let tilt = |t: i8| (i16::from(t.clamp(-90, 90)) * 100).to_le_bytes();
    let b = &mut r.bytes;
    b[0] = d::PEN_REPORT_ID;
    b[1] = bits;
    b[2..4].copy_from_slice(&remap_abs(s.x).to_le_bytes());
    b[4..6].copy_from_slice(&remap_abs(s.y).to_le_bytes());
    b[6..8].copy_from_slice(&pressure.to_le_bytes());
    b[8..10].copy_from_slice(&tilt(s.tilt_x));
    b[10..12].copy_from_slice(&tilt(s.tilt_y));
    r
}

impl Digitizer {
    pub fn new(mode: DigitizerMode, lane: Arc<Lane<DigitizerReport>>) -> Self {
        Self {
            mode,
            lane,
            st: Mutex::new(State {
                pen: None,
                slots: Slots::new(if mode.touch() { MAX_CONTACTS } else { 0 }),
            }),
            start: Instant::now(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The reports for a pen sample: a pen that switches between tip and eraser end while in
    /// range first leaves range (Windows wants the switch to pass through out of range).
    pub fn pen(&self, s: PenSample) -> Vec<DigitizerReport> {
        if !self.mode.pen() {
            return Vec::new();
        }
        let mut st = self.lock();
        let bits = pen_bits(&s);
        let mut out = Vec::new();
        let inverted = |b: u8| b & d::PEN_BIT_INVERT != 0;
        if let Some((last, at)) = st.pen {
            if bits != 0 && inverted(last) != inverted(bits) {
                out.push(pen_report(&at, 0));
            }
        }
        match st.pen {
            // Out of range and staying there: nothing to say.
            None if bits == 0 => return out,
            _ => {}
        }
        out.push(pen_report(&s, bits));
        st.pen = (bits != 0).then_some((bits, s));
        out
    }

    /// The report for a touch frame (the page's ids onto contact slots), if any.
    pub fn touch(&self, f: &TouchFrame) -> Option<DigitizerReport> {
        if !self.mode.touch() {
            return None;
        }
        let out = self.lock().slots.apply(f)?;
        Some(self.touch_report(&out))
    }

    fn touch_report(&self, f: &TouchFrame) -> DigitizerReport {
        let mut r = DigitizerReport {
            bytes: [0; d::TOUCH_REPORT_LEN],
            len: d::TOUCH_REPORT_LEN as u8,
            state: [0; 1 + MAX_CONTACTS],
        };
        r.bytes[0] = d::TOUCH_REPORT_ID;
        r.state[0] = f.n;
        for (i, c) in f.contacts().iter().enumerate() {
            let at = 1 + i * d::CONTACT_LEN;
            // Tip, and Confidence always (a real finger, not a palm).
            r.bytes[at] = u8::from(c.tip) | 0x02;
            r.bytes[at + 1] = c.id;
            r.bytes[at + 2..at + 4].copy_from_slice(&remap_abs(c.x).to_le_bytes());
            r.bytes[at + 4..at + 6].copy_from_slice(&remap_abs(c.y).to_le_bytes());
            r.state[1 + i] = c.id << 1 | u8::from(c.tip);
        }
        let tail = 1 + d::TOUCH_CONTACTS * d::CONTACT_LEN;
        // Scan time in 100 us units, wrapping.
        let scan = (self.start.elapsed().as_micros() / 100) as u16;
        r.bytes[tail..tail + 2].copy_from_slice(&scan.to_le_bytes());
        r.bytes[tail + 2] = f.n;
        r
    }

    /// Lift what is held: the pen leaves range at its last position, every finger lifts. The
    /// reports to send (none when nothing is held).
    pub fn release(&self) -> Vec<DigitizerReport> {
        let mut st = self.lock();
        let mut out = Vec::new();
        if let Some((_, at)) = st.pen.take() {
            out.push(pen_report(&at, 0));
        }
        if let Some(f) = st.slots.lift_all() {
            drop(st);
            out.push(self.touch_report(&f));
        }
        out
    }

    /// Forget what is held without reporting it (the host re-enumerated: it starts empty).
    pub fn forget(&self) {
        let mut st = self.lock();
        st.pen = None;
        st.slots = Slots::new(if self.mode.touch() { MAX_CONTACTS } else { 0 });
    }
}

/// `struct usb_hidg_report` of `<linux/usb/g_hid.h>` (kernel 6.12 and later).
#[repr(C)]
struct HidgReport {
    report_id: u8,
    userspace_req: u8,
    length: u16,
    data: [u8; 64],
    padding: [u8; 4],
}

/// `GADGET_HID_WRITE_GET_REPORT` = `_IOW('g', 0x42, struct usb_hidg_report)`.
const GADGET_HID_WRITE_GET_REPORT: u32 =
    (1 << 30) | ((std::mem::size_of::<HidgReport>() as u32) << 16) | ((b'g' as u32) << 8) | 0x42;

/// Hand `f_hid` the answers to the host's GET_REPORT requests: the Contact Count Maximum feature
/// report (Windows needs it to start a touchscreen; Linux reads it too) and empty input reports.
/// `f_hid` then answers by itself. Without the ioctl (a kernel before 6.12, `ENOTTY`) the host
/// waits 2.5 s per request and reads zeros: Linux falls back to the logical maximum, Windows
/// may refuse the touchscreen. The answers stay with the function until it is removed.
pub(crate) fn preload_get_report(f: &File, mode: DigitizerMode) -> std::io::Result<()> {
    let mut reports: Vec<Vec<u8>> = Vec::new();
    if mode.pen() {
        let mut r = vec![0u8; d::PEN_REPORT_LEN];
        r[0] = d::PEN_REPORT_ID;
        reports.push(r);
    }
    if mode.touch() {
        reports.push(d::CONTACT_MAX_REPORT.to_vec());
        let mut r = vec![0u8; d::TOUCH_REPORT_LEN];
        r[0] = d::TOUCH_REPORT_ID;
        reports.push(r);
    }
    for r in reports {
        let mut rep = HidgReport {
            report_id: r[0],
            userspace_req: 0,
            length: r.len() as u16,
            data: [0; 64],
            padding: [0; 4],
        };
        rep.data[..r.len()].copy_from_slice(&r);
        // SAFETY: `rep` is a valid `usb_hidg_report` the kernel only reads.
        let n = unsafe {
            libc::ioctl(
                f.as_raw_fd(),
                GADGET_HID_WRITE_GET_REPORT as _,
                &rep as *const HidgReport,
            )
        };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::digitizer::{Contact, PEN_IN_RANGE};

    fn lane() -> Arc<Lane<DigitizerReport>> {
        Arc::new(Lane::new("digitizer", 0))
    }

    #[test]
    fn ioctl_number() {
        assert_eq!(std::mem::size_of::<HidgReport>(), 72);
        assert_eq!(GADGET_HID_WRITE_GET_REPORT, 0x4048_6742);
    }

    #[test]
    fn pen_switch_to_eraser_leaves_range_first() {
        let dz = Digitizer::new(DigitizerMode::Pen, lane());
        let hover = PenSample {
            flags: PEN_IN_RANGE,
            ..Default::default()
        };
        assert_eq!(dz.pen(hover).len(), 1);
        let erase = PenSample {
            flags: PEN_IN_RANGE | PEN_INVERT | PEN_ERASER,
            pressure: 65535,
            ..Default::default()
        };
        let r = dz.pen(erase);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].bytes[1], 0);
        assert_eq!(
            r[1].bytes[1],
            d::PEN_BIT_IN_RANGE | d::PEN_BIT_ERASER | d::PEN_BIT_INVERT
        );
        assert_eq!(&r[1].bytes[6..8], &4095u16.to_le_bytes());
        // Out of range twice: one report.
        assert_eq!(dz.pen(PenSample::default()).len(), 1);
        assert!(dz.pen(PenSample::default()).is_empty());
        assert!(dz.release().is_empty());
    }

    #[test]
    fn touch_report_layout() {
        let dz = Digitizer::new(DigitizerMode::Touch, lane());
        let f = TouchFrame::from_contacts(&[Contact {
            id: 40,
            tip: true,
            x: 32767,
            y: -32768,
        }])
        .unwrap();
        let r = dz.touch(&f).unwrap();
        assert_eq!(r.len as usize, d::TOUCH_REPORT_LEN);
        assert_eq!(&r.bytes[..6], &[2, 3, 0, 0xFF, 0x7F, 0]);
        assert_eq!(r.bytes[d::TOUCH_REPORT_LEN - 1], 1);
        let up = dz.release();
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].bytes[1], 2);
    }
}
