// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! HID report descriptors and report layouts of the USB gadget.
//!
//! The keyboard is copied byte for byte from kvmd (GPL-3.0, Copyright (C) 2018-2024 Maxim
//! Devaev), `kvmd/apps/otg/hid/keyboard.py`. It has no report ID, so the same 8-byte report is
//! right in boot protocol (BIOS, EFI, FileVault) and report protocol.
//!
//! The pointer is two HID functions, each one top-level collection without a report ID,
//! exactly as kvmd builds them (`kvmd/apps/otg/hid/mouse.py`) and as the PiKVM Pico HID
//! presents its absolute mouse (`hid/pico/src/ph_usb_mouse.c`): [`POINTER_ABS`] (absolute) and
//! [`POINTER_REL`] (relative, boot mouse). The host sees both at once, so switching between
//! absolute and relative needs no re-plug (kvmd's `mouse` + `mouse_alt`).
//!
//! Why not one function with two report IDs: Apple's `IOHIDEventDriver` (iPadOS, macOS) puts
//! every Button element of an interface that also has relative X/Y into its relative pointer,
//! and computes the button state over all of them, so a press in the absolute report is
//! overwritten by the relative report's released buttons. The absolute X/Y become a digitizer
//! transducer without buttons: the pointer moves, clicks are lost. One interface per pointer
//! keeps the buttons with their own axes on every host. No horizontal wheel: the `HidBackend`
//! trait has no such event.

/// Logitech-style boot keyboard. Report (8 bytes): modifiers, 0, six key codes.
/// Output report (1 byte): LED bits (num 1, caps 2, scroll 4).
pub const KEYBOARD: &[u8] = &[
    0x05, 0x01, // USAGE_PAGE (Generic Desktop)
    0x09, 0x06, // USAGE (Keyboard)
    0xA1, 0x01, // COLLECTION (Application)
    0x05, 0x07, // USAGE_PAGE (Keyboard)
    0x19, 0xE0, // USAGE_MINIMUM (Keyboard LeftControl)
    0x29, 0xE7, // USAGE_MAXIMUM (Keyboard Right GUI)
    0x15, 0x00, // LOGICAL_MINIMUM (0)
    0x25, 0x01, // LOGICAL_MAXIMUM (1)
    0x75, 0x01, // REPORT_SIZE (1)
    0x95, 0x08, // REPORT_COUNT (8)
    0x81, 0x02, // INPUT (Data,Var,Abs)
    0x95, 0x01, // REPORT_COUNT (1)
    0x75, 0x08, // REPORT_SIZE (8)
    0x81, 0x01, // INPUT (Const,Array,Abs)
    0x95, 0x05, // REPORT_COUNT (5)
    0x75, 0x01, // REPORT_SIZE (1)
    0x05, 0x08, // USAGE_PAGE (LEDs)
    0x19, 0x01, // USAGE_MINIMUM (Num Lock)
    0x29, 0x05, // USAGE_MAXIMUM (Kana)
    0x91, 0x02, // OUTPUT (Data,Var,Abs)
    0x95, 0x01, // REPORT_COUNT (1)
    0x75, 0x03, // REPORT_SIZE (3)
    0x91, 0x01, // OUTPUT (Const,Array,Abs)
    0x95, 0x06, // REPORT_COUNT (6)
    0x75, 0x08, // REPORT_SIZE (8)
    0x15, 0x00, // LOGICAL_MINIMUM (0)
    0x26, 0xFF, 0x00, // LOGICAL_MAXIMUM (0xFF)
    0x05, 0x07, // USAGE_PAGE (Keyboard)
    0x19, 0x00, // USAGE_MINIMUM (Reserved)
    0x2A, 0xFF, 0x00, // USAGE_MAXIMUM (0xFF)
    0x81, 0x00, // INPUT (Data,Array,Abs)
    0xC0, // END_COLLECTION
];
pub const KEYBOARD_REPORT_LEN: usize = 8;
pub const KEYBOARD_PROTOCOL: u8 = 1;
pub const KEYBOARD_SUBCLASS: u8 = 1;

/// Absolute pointer (6 bytes): buttons, x (u16 LE, 0..=32767), y (u16 LE), wheel (i8).
/// kvmd's absolute mouse byte for byte (Pointer and Physical are needed by Apple Recovery).
pub const POINTER_ABS: &[u8] = &[
    0x05, 0x01, // USAGE_PAGE (Generic Desktop)
    0x09, 0x02, // USAGE (Mouse)
    0xA1, 0x01, // COLLECTION (Application)
    0x09, 0x01, // USAGE (Pointer)
    0xA1, 0x00, // COLLECTION (Physical)
    0x05, 0x09, // USAGE_PAGE (Button)
    0x19, 0x01, // USAGE_MINIMUM (Button 1)
    0x29, 0x08, // USAGE_MAXIMUM (Button 8)
    0x15, 0x00, // LOGICAL_MINIMUM (0)
    0x25, 0x01, // LOGICAL_MAXIMUM (1)
    0x95, 0x08, // REPORT_COUNT (8)
    0x75, 0x01, // REPORT_SIZE (1)
    0x81, 0x02, // INPUT (Data,Var,Abs)
    0x05, 0x01, // USAGE_PAGE (Generic Desktop)
    0x09, 0x30, // USAGE (X)
    0x09, 0x31, // USAGE (Y)
    0x16, 0x00, 0x00, // LOGICAL_MINIMUM (0)
    0x26, 0xFF, 0x7F, // LOGICAL_MAXIMUM (32767)
    0x75, 0x10, // REPORT_SIZE (16)
    0x95, 0x02, // REPORT_COUNT (2)
    0x81, 0x02, // INPUT (Data,Var,Abs)
    0x09, 0x38, // USAGE (Wheel)
    0x15, 0x81, // LOGICAL_MINIMUM (-127)
    0x25, 0x7F, // LOGICAL_MAXIMUM (127)
    0x75, 0x08, // REPORT_SIZE (8)
    0x95, 0x01, // REPORT_COUNT (1)
    0x81, 0x06, // INPUT (Data,Var,Rel)
    0xC0, // END_COLLECTION (Physical)
    0xC0, // END_COLLECTION
];
pub const POINTER_ABS_REPORT_LEN: usize = 6;
/// Not a boot device: the boot mouse protocol is relative.
pub const POINTER_ABS_PROTOCOL: u8 = 0;
pub const POINTER_ABS_SUBCLASS: u8 = 0;

/// Relative pointer, boot mouse (4 bytes): buttons, dx, dy, wheel (each i8, -127..=127).
/// kvmd's relative mouse byte for byte; the report is the boot report, so BIOS/EFI work too.
pub const POINTER_REL: &[u8] = &[
    0x05, 0x01, // USAGE_PAGE (Generic Desktop)
    0x09, 0x02, // USAGE (Mouse)
    0xA1, 0x01, // COLLECTION (Application)
    0x09, 0x01, // USAGE (Pointer)
    0xA1, 0x00, // COLLECTION (Physical)
    0x05, 0x09, // USAGE_PAGE (Button)
    0x19, 0x01, // USAGE_MINIMUM (Button 1)
    0x29, 0x08, // USAGE_MAXIMUM (Button 8)
    0x15, 0x00, // LOGICAL_MINIMUM (0)
    0x25, 0x01, // LOGICAL_MAXIMUM (1)
    0x95, 0x08, // REPORT_COUNT (8)
    0x75, 0x01, // REPORT_SIZE (1)
    0x81, 0x02, // INPUT (Data,Var,Abs)
    0x05, 0x01, // USAGE_PAGE (Generic Desktop)
    0x09, 0x30, // USAGE (X)
    0x09, 0x31, // USAGE (Y)
    0x09, 0x38, // USAGE (Wheel)
    0x15, 0x81, // LOGICAL_MINIMUM (-127)
    0x25, 0x7F, // LOGICAL_MAXIMUM (127)
    0x75, 0x08, // REPORT_SIZE (8)
    0x95, 0x03, // REPORT_COUNT (3)
    0x81, 0x06, // INPUT (Data,Var,Rel)
    0xC0, // END_COLLECTION (Physical)
    0xC0, // END_COLLECTION
];
pub const POINTER_REL_REPORT_LEN: usize = 4;
pub const POINTER_REL_PROTOCOL: u8 = 2;
pub const POINTER_REL_SUBCLASS: u8 = 1;
