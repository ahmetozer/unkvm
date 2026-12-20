// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Key map generated at build time from kvmd's `keymap.csv` (see KEYMAP-ORIGIN.txt).
//!
//! Browser `KeyboardEvent.code` -> [`Key`] -> MCU code (PiKVM's own numbering) and USB usage code.

pub(super) struct KeyInfo {
    pub web_name: &'static str,
    pub mcu_code: u8,
    /// USB HID usage code; for modifier keys the modifier bit (0x01..0x80) instead.
    pub usb_code: u8,
    pub modifier: bool,
}

include!(concat!(env!("OUT_DIR"), "/keymap_gen.rs"));

/// A key, identified by its row in the key table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key(u8);

impl Key {
    /// Look up by browser `KeyboardEvent.code`, e.g. `"KeyA"`.
    pub fn from_web_name(name: &str) -> Option<Key> {
        index_of(name).map(|i| Key(i as u8))
    }
    /// The key's index in the table (stable for one build; served at `/api/keymap`).
    pub fn id(self) -> u8 {
        self.0
    }
    /// Key for a table index, if there is one.
    pub fn from_id(id: u8) -> Option<Key> {
        ((id as usize) < KEYS.len()).then_some(Key(id))
    }
    /// All keys in the table.
    pub fn all() -> impl Iterator<Item = Key> {
        (0..KEYS.len()).map(|i| Key(i as u8))
    }
    fn info(self) -> &'static KeyInfo {
        &KEYS[self.0 as usize]
    }
    pub fn web_name(self) -> &'static str {
        self.info().web_name
    }
    /// Code sent to PiKVM MCU firmware (KeyA = 1).
    pub fn mcu_code(self) -> u8 {
        self.info().mcu_code
    }
    /// USB usage code, or the modifier bit when [`Key::is_modifier`].
    pub fn usb_code(self) -> u8 {
        self.info().usb_code
    }
    pub fn is_modifier(self) -> bool {
        self.info().modifier
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_csv_row_maps() {
        let csv = include_str!("keymap.csv");
        let mut n = 0;
        for line in csv.lines().skip(1).filter(|l| !l.trim().is_empty()) {
            let name = line.split(',').next().unwrap();
            let k = Key::from_web_name(name).unwrap_or_else(|| panic!("{name} missing"));
            assert_eq!(k.web_name(), name);
            assert!(k.mcu_code() != 0, "{name}: mcu code 0");
            assert!(k.usb_code() != 0, "{name}: usb code 0");
            n += 1;
        }
        assert_eq!(n, KEYS.len());
        assert_eq!(Key::all().count(), n);
    }

    #[test]
    fn known_values() {
        let a = Key::from_web_name("KeyA").unwrap();
        assert_eq!(
            (a.mcu_code(), a.usb_code(), a.is_modifier()),
            (1, 0x04, false)
        );
        let c = Key::from_web_name("ControlLeft").unwrap();
        assert_eq!(
            (c.mcu_code(), c.usb_code(), c.is_modifier()),
            (77, 0x01, true)
        );
        assert!(Key::from_web_name("Nope").is_none());
    }

    #[test]
    fn mcu_codes_unique() {
        let mut seen = std::collections::HashSet::new();
        for k in Key::all() {
            assert!(seen.insert(k.mcu_code()), "dup mcu code {}", k.web_name());
        }
    }
}
