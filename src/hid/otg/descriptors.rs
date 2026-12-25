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

/// The digitizer function (`[hid.otg] digitizer`, docs/digitizer.md): one HID function whose
/// descriptor holds the pen ([`PEN`], report ID [`PEN_REPORT_ID`]) and/or the touchscreen
/// ([`touch`], report ID [`TOUCH_REPORT_ID`], feature report [`CONTACT_MAX_REPORT_ID`]) as
/// top-level collections of their own. One function, not two: `usb_f_hid` has 4 minors and the
/// keyboard and the two pointers take 3. Adapted from Microsoft's sample pen and touchscreen
/// descriptors; physical size 20.90 x 11.75 in (a 24" 16:9 screen; hosts map an integrated
/// digitizer onto their display whatever its size).
pub const PEN_REPORT_ID: u8 = 1;
pub const TOUCH_REPORT_ID: u8 = 2;
pub const CONTACT_MAX_REPORT_ID: u8 = 3;

/// Pen report (12 bytes): ID 1, flags (bit 0 tip, 1 barrel, 2 invert, 3 eraser, 5 in range),
/// x, y (u16 LE, 0..=32767), pressure (u16 LE, 0..=4095), tilt x, tilt y (i16 LE, 0.01 degree,
/// -9000..=9000).
pub const PEN: &[u8] = &[
    0x05,
    0x0D, // USAGE_PAGE (Digitizers)
    0x09,
    0x02, // USAGE (Pen)
    0xA1,
    0x01, // COLLECTION (Application)
    0x85,
    PEN_REPORT_ID, // REPORT_ID (1)
    0x09,
    0x20, //   USAGE (Stylus)
    0xA1,
    0x00, //   COLLECTION (Physical)
    0x09,
    0x42, //     USAGE (Tip Switch)
    0x09,
    0x44, //     USAGE (Barrel Switch)
    0x09,
    0x3C, //     USAGE (Invert)
    0x09,
    0x45, //     USAGE (Eraser)
    0x15,
    0x00, //     LOGICAL_MINIMUM (0)
    0x25,
    0x01, //     LOGICAL_MAXIMUM (1)
    0x75,
    0x01, //     REPORT_SIZE (1)
    0x95,
    0x04, //     REPORT_COUNT (4)
    0x81,
    0x02, //     INPUT (Data,Var,Abs)
    0x95,
    0x01, //     REPORT_COUNT (1)
    0x81,
    0x03, //     INPUT (Cnst,Var,Abs)
    0x09,
    0x32, //     USAGE (In Range)
    0x81,
    0x02, //     INPUT (Data,Var,Abs)
    0x95,
    0x02, //     REPORT_COUNT (2)
    0x81,
    0x03, //     INPUT (Cnst,Var,Abs)
    0x05,
    0x01, //     USAGE_PAGE (Generic Desktop)
    0x09,
    0x30, //     USAGE (X)
    0x75,
    0x10, //     REPORT_SIZE (16)
    0x95,
    0x01, //     REPORT_COUNT (1)
    0xA4, //           PUSH
    0x55,
    0x0E, //     UNIT_EXPONENT (-2)
    0x65,
    0x13, //     UNIT (Inch, English Linear)
    0x35,
    0x00, //     PHYSICAL_MINIMUM (0)
    0x46,
    0x2A,
    0x08, // PHYSICAL_MAXIMUM (2090)
    0x26,
    0xFF,
    0x7F, // LOGICAL_MAXIMUM (32767)
    0x81,
    0x02, //     INPUT (Data,Var,Abs)
    0x09,
    0x31, //     USAGE (Y)
    0x46,
    0x97,
    0x04, // PHYSICAL_MAXIMUM (1175)
    0x26,
    0xFF,
    0x7F, // LOGICAL_MAXIMUM (32767)
    0x81,
    0x02, //     INPUT (Data,Var,Abs)
    0xB4, //           POP
    0x05,
    0x0D, //     USAGE_PAGE (Digitizers)
    0x09,
    0x30, //     USAGE (Tip Pressure)
    0x26,
    0xFF,
    0x0F, // LOGICAL_MAXIMUM (4095)
    0x81,
    0x02, //     INPUT (Data,Var,Abs)
    0x09,
    0x3D, //     USAGE (X Tilt)
    0x09,
    0x3E, //     USAGE (Y Tilt)
    0x16,
    0xD8,
    0xDC, // LOGICAL_MINIMUM (-9000)
    0x26,
    0x28,
    0x23, // LOGICAL_MAXIMUM (9000)
    0x36,
    0xD8,
    0xDC, // PHYSICAL_MINIMUM (-9000)
    0x46,
    0x28,
    0x23, // PHYSICAL_MAXIMUM (9000)
    0x55,
    0x0E, //     UNIT_EXPONENT (-2)
    0x65,
    0x14, //     UNIT (Degrees, English Rotation)
    0x95,
    0x02, //     REPORT_COUNT (2)
    0x81,
    0x02, //     INPUT (Data,Var,Abs)
    0xC0, //         END_COLLECTION
    0xC0, //       END_COLLECTION
];
pub const PEN_REPORT_LEN: usize = 12;
/// Pen flag bits in the report.
pub const PEN_BIT_TIP: u8 = 0x01;
pub const PEN_BIT_BARREL: u8 = 0x02;
pub const PEN_BIT_INVERT: u8 = 0x04;
pub const PEN_BIT_ERASER: u8 = 0x08;
pub const PEN_BIT_IN_RANGE: u8 = 0x20;
pub const PEN_PRESSURE_MAX: u16 = 4095;

/// Touch contacts per report (parallel mode: every contact in one report).
pub const TOUCH_CONTACTS: usize = crate::hid::digitizer::MAX_CONTACTS;
/// Bytes of one contact: flags (bit 0 tip, bit 1 confidence), contact ID, x, y (u16 LE).
pub const CONTACT_LEN: usize = 6;
/// Touch report: ID 2, [`TOUCH_CONTACTS`] contacts, scan time (u16 LE, 100 us), contact count.
pub const TOUCH_REPORT_LEN: usize = 1 + TOUCH_CONTACTS * CONTACT_LEN + 2 + 1;
/// The Contact Count Maximum feature report as the host reads it: ID 3, the count.
pub const CONTACT_MAX_REPORT: [u8; 2] = [CONTACT_MAX_REPORT_ID, TOUCH_CONTACTS as u8];

const TOUCH_HEAD: &[u8] = &[
    0x05,
    0x0D, // USAGE_PAGE (Digitizers)
    0x09,
    0x04, // USAGE (Touch Screen)
    0xA1,
    0x01, // COLLECTION (Application)
    0x85,
    TOUCH_REPORT_ID, // REPORT_ID (2)
];

const FINGER: &[u8] = &[
    0x05, 0x0D, //   USAGE_PAGE (Digitizers)
    0x09, 0x22, //   USAGE (Finger)
    0xA1, 0x02, //   COLLECTION (Logical)
    0x09, 0x42, //     USAGE (Tip Switch)
    0x09, 0x47, //     USAGE (Confidence)
    0x15, 0x00, //     LOGICAL_MINIMUM (0)
    0x25, 0x01, //     LOGICAL_MAXIMUM (1)
    0x75, 0x01, //     REPORT_SIZE (1)
    0x95, 0x02, //     REPORT_COUNT (2)
    0x81, 0x02, //     INPUT (Data,Var,Abs)
    0x95, 0x06, //     REPORT_COUNT (6)
    0x81, 0x03, //     INPUT (Cnst,Var,Abs)
    0x09, 0x51, //     USAGE (Contact Identifier)
    0x75, 0x08, //     REPORT_SIZE (8)
    0x95, 0x01, //     REPORT_COUNT (1)
    0x25, 0x7F, //     LOGICAL_MAXIMUM (127)
    0x81, 0x02, //     INPUT (Data,Var,Abs)
    0x05, 0x01, //     USAGE_PAGE (Generic Desktop)
    0xA4, //           PUSH
    0x26, 0xFF, 0x7F, // LOGICAL_MAXIMUM (32767)
    0x75, 0x10, //     REPORT_SIZE (16)
    0x55, 0x0E, //     UNIT_EXPONENT (-2)
    0x65, 0x13, //     UNIT (Inch, English Linear)
    0x35, 0x00, //     PHYSICAL_MINIMUM (0)
    0x46, 0x2A, 0x08, // PHYSICAL_MAXIMUM (2090)
    0x09, 0x30, //     USAGE (X)
    0x81, 0x02, //     INPUT (Data,Var,Abs)
    0x46, 0x97, 0x04, // PHYSICAL_MAXIMUM (1175)
    0x09, 0x31, //     USAGE (Y)
    0x81, 0x02, //     INPUT (Data,Var,Abs)
    0xB4, //           POP
    0xC0, //         END_COLLECTION
];

const TOUCH_TAIL: &[u8] = &[
    0x05,
    0x0D, //   USAGE_PAGE (Digitizers)
    0xA4, //         PUSH
    0x55,
    0x0C, //   UNIT_EXPONENT (-4)
    0x66,
    0x01,
    0x10, // UNIT (Seconds, SI Linear)
    0x47,
    0xFF,
    0xFF,
    0x00,
    0x00, // PHYSICAL_MAXIMUM (65535)
    0x27,
    0xFF,
    0xFF,
    0x00,
    0x00, // LOGICAL_MAXIMUM (65535)
    0x75,
    0x10, //   REPORT_SIZE (16)
    0x95,
    0x01, //   REPORT_COUNT (1)
    0x09,
    0x56, //   USAGE (Scan Time)
    0x81,
    0x02, //   INPUT (Data,Var,Abs)
    0xB4, //         POP
    0x09,
    0x54, //   USAGE (Contact Count)
    0x25,
    0x7F, //   LOGICAL_MAXIMUM (127)
    0x75,
    0x08, //   REPORT_SIZE (8)
    0x95,
    0x01, //   REPORT_COUNT (1)
    0x81,
    0x02, //   INPUT (Data,Var,Abs)
    0x85,
    CONTACT_MAX_REPORT_ID, // REPORT_ID (3)
    0x09,
    0x55, //   USAGE (Contact Count Maximum)
    // The maximum also as the logical maximum: Linux hid-multitouch takes that when the
    // feature report cannot be read (a kernel without f_hid's GET_REPORT ioctl).
    0x25,
    TOUCH_CONTACTS as u8, // LOGICAL_MAXIMUM (10)
    0xB1,
    0x02, //   FEATURE (Data,Var,Abs)
    0xC0, //       END_COLLECTION
];

/// The touchscreen's descriptor: [`TOUCH_CONTACTS`] finger collections.
pub fn touch() -> Vec<u8> {
    let mut v = TOUCH_HEAD.to_vec();
    for _ in 0..TOUCH_CONTACTS {
        v.extend_from_slice(FINGER);
    }
    v.extend_from_slice(TOUCH_TAIL);
    v
}

/// The digitizer function's descriptor and its longest input report for `pen` and `touch`.
pub fn digitizer(pen: bool, touch_screen: bool) -> (Vec<u8>, usize) {
    let mut v = Vec::new();
    let mut len = 0;
    if pen {
        v.extend_from_slice(PEN);
        len = PEN_REPORT_LEN;
    }
    if touch_screen {
        v.extend(touch());
        len = len.max(TOUCH_REPORT_LEN);
    }
    (v, len)
}
pub const DIGITIZER_PROTOCOL: u8 = 0;
pub const DIGITIZER_SUBCLASS: u8 = 0;
