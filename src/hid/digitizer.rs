// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER
// Copyright (C) 2026 Ahmet OZER

//! Pen and touch input (docs/digitizer.md): the samples the web page sends, the mode the USB
//! gadget's digitizer function is built in, and what the UI is told about it.

use serde::{Deserialize, Serialize};

/// Pen flags (wire and [`PenSample::flags`]): the pen touches.
pub const PEN_TIP: u8 = 1;
/// The barrel (side) button is pressed.
pub const PEN_BARREL: u8 = 2;
/// The eraser end touches.
pub const PEN_ERASER: u8 = 4;
/// The pen is over the picture, touching or hovering.
pub const PEN_IN_RANGE: u8 = 8;
/// The eraser end is in range.
pub const PEN_INVERT: u8 = 16;
/// Every pen flag the wire may carry.
pub const PEN_FLAGS: u8 = PEN_TIP | PEN_BARREL | PEN_ERASER | PEN_IN_RANGE | PEN_INVERT;

/// One pen sample: position as the absolute pointer's (-32768..=32767 over the target's screen
/// once mapped), pressure 0..=65535, tilt in degrees (-90..=90).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PenSample {
    pub flags: u8,
    pub x: i16,
    pub y: i16,
    pub pressure: u16,
    pub tilt_x: i8,
    pub tilt_y: i8,
}

impl PenSample {
    pub fn in_range(&self) -> bool {
        self.flags & (PEN_IN_RANGE | PEN_TIP | PEN_ERASER) != 0
    }
    /// The same position, out of range (the pen lifted and gone).
    pub fn out_of_range(&self) -> Self {
        Self {
            flags: 0,
            pressure: 0,
            ..*self
        }
    }
}

/// Most touch contacts in one frame (the wire's and the device's).
pub const MAX_CONTACTS: usize = 10;

/// One finger of a touch frame. `id` is the page's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Contact {
    pub id: u8,
    pub tip: bool,
    pub x: i16,
    pub y: i16,
}

/// Every finger down now, plus those lifted since the last frame (once, `tip` false).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TouchFrame {
    pub n: u8,
    pub c: [Contact; MAX_CONTACTS],
}

impl TouchFrame {
    /// No contact: lifts every finger.
    pub fn empty() -> Self {
        Self::default()
    }
    pub fn from_contacts(cs: &[Contact]) -> Option<Self> {
        if cs.len() > MAX_CONTACTS {
            return None;
        }
        let mut f = Self::default();
        f.c[..cs.len()].copy_from_slice(cs);
        f.n = cs.len() as u8;
        Some(f)
    }
    pub fn contacts(&self) -> &[Contact] {
        &self.c[..usize::from(self.n).min(MAX_CONTACTS)]
    }
    pub fn contacts_mut(&mut self) -> &mut [Contact] {
        let n = usize::from(self.n).min(MAX_CONTACTS);
        &mut self.c[..n]
    }
    /// Some finger touches.
    pub fn any_down(&self) -> bool {
        self.contacts().iter().any(|c| c.tip)
    }
    /// The same fingers with the same tips (only positions differ): one may stand for the other.
    pub fn same_shape(&self, o: &Self) -> bool {
        self.n == o.n
            && self
                .contacts()
                .iter()
                .zip(o.contacts())
                .all(|(a, b)| a.id == b.id && a.tip == b.tip)
    }
}

/// `[hid.otg] digitizer`: which digitizer the gadget has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DigitizerMode {
    #[default]
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "pen")]
    Pen,
    #[serde(rename = "touch")]
    Touch,
    #[serde(rename = "pen+touch", alias = "touch+pen")]
    PenTouch,
}

impl DigitizerMode {
    pub fn pen(self) -> bool {
        matches!(self, Self::Pen | Self::PenTouch)
    }
    pub fn touch(self) -> bool {
        matches!(self, Self::Touch | Self::PenTouch)
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Pen => "pen",
            Self::Touch => "touch",
            Self::PenTouch => "pen+touch",
        }
    }
    /// What the UI is told (`hid.digitizer`); `None` when off.
    pub fn caps(self) -> Option<DigitizerCaps> {
        (self != Self::Off).then(|| DigitizerCaps {
            pen: self.pen(),
            touch: self.touch(),
            contacts: if self.touch() { MAX_CONTACTS as u8 } else { 0 },
        })
    }
}

/// `hid.digitizer` in the `hid` control message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigitizerCaps {
    pub pen: bool,
    pub touch: bool,
    /// Most contacts at once; 0 without touch.
    pub contacts: u8,
}

/// Device contact slots for the page's ids: a finger keeps its slot from down to up, a new one
/// takes the lowest free slot; fingers beyond the slots are ignored until one frees.
#[derive(Debug, Clone, Default)]
pub struct Slots {
    /// Per slot: the page's id and the finger's last position.
    held: [Option<Contact>; MAX_CONTACTS],
    max: usize,
}

impl Slots {
    pub fn new(max: usize) -> Self {
        Self {
            held: [None; MAX_CONTACTS],
            max: max.min(MAX_CONTACTS),
        }
    }

    pub fn any_held(&self) -> bool {
        self.held.iter().any(Option::is_some)
    }

    /// The device frame for a page frame: contacts with the slot index as their id. A finger the
    /// page no longer lists is lifted at its last position. `None`: nothing to report.
    pub fn apply(&mut self, f: &TouchFrame) -> Option<TouchFrame> {
        let mut out = TouchFrame::default();
        let mut seen = [false; MAX_CONTACTS];
        let mut cs: Vec<Contact> = f.contacts().to_vec();
        cs.sort_by_key(|c| c.id);
        // Known fingers first, so a new one cannot take a slot a known one holds.
        for c in &cs {
            if let Some(s) = self.slot_of(c.id) {
                if seen[s] {
                    continue;
                }
                seen[s] = true;
                self.held[s] = Some(*c);
            }
        }
        for c in &cs {
            if !c.tip || self.slot_of(c.id).is_some() {
                continue;
            }
            if let Some(s) = (0..self.max).find(|&s| self.held[s].is_none()) {
                seen[s] = true;
                self.held[s] = Some(*c);
            }
        }
        for s in 0..self.max {
            let Some(mut c) = self.held[s] else { continue };
            if !seen[s] {
                c.tip = false;
            }
            let n = usize::from(out.n);
            out.c[n] = Contact { id: s as u8, ..c };
            out.n += 1;
            if !c.tip {
                self.held[s] = None;
            }
        }
        (out.n > 0).then_some(out)
    }

    /// Lift every finger held (release-all). `None` when none is.
    pub fn lift_all(&mut self) -> Option<TouchFrame> {
        self.apply(&TouchFrame::empty())
    }

    fn slot_of(&self, id: u8) -> Option<usize> {
        self.held[..self.max]
            .iter()
            .position(|h| h.is_some_and(|c| c.id == id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(id: u8, tip: bool, x: i16) -> Contact {
        Contact { id, tip, x, y: 0 }
    }

    #[test]
    fn slots_keep_fingers_and_lift_missing_ones() {
        let mut s = Slots::new(2);
        let f = TouchFrame::from_contacts(&[c(7, true, 1), c(3, true, 2), c(9, true, 3)]).unwrap();
        let out = s.apply(&f).unwrap();
        // 3 and 7 get slots 0 and 1; 9 has none.
        assert_eq!(out.contacts(), &[c(0, true, 2), c(1, true, 1)]);
        // 3 lifts, 7 is no longer listed: both go up once.
        let out = s
            .apply(&TouchFrame::from_contacts(&[c(3, false, 5)]).unwrap())
            .unwrap();
        assert_eq!(out.contacts(), &[c(0, false, 5), c(1, false, 1)]);
        assert!(!s.any_held());
        assert_eq!(s.apply(&TouchFrame::empty()), None);
    }

    #[test]
    fn modes_parse() {
        #[derive(Deserialize)]
        struct T {
            d: DigitizerMode,
        }
        let t: T = toml::from_str("d = \"pen+touch\"").unwrap();
        assert_eq!(t.d, DigitizerMode::PenTouch);
        assert_eq!(
            DigitizerMode::Touch.caps(),
            Some(DigitizerCaps {
                pen: false,
                touch: true,
                contacts: 10
            })
        );
        assert_eq!(DigitizerMode::Off.caps(), None);
    }
}
