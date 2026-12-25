// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2018-2024 Maxim Devaev <mdevaev@gmail.com>
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Parts derived from PiKVM kvmd (https://github.com/pikvm/kvmd),
// Copyright (C) 2018-2024 Maxim Devaev <mdevaev@gmail.com>, GPL-3.0-or-later
// (the wire protocol and CRC16; kvmd plugins/hid/_mcu/proto.py). See THIRD-PARTY-NOTICES.

//! PiKVM MCU HID wire protocol: framing, CRC16, command encoding, response decoding.
//! Pure functions; no I/O. Reference: kvmd `plugins/hid/_mcu/proto.py`.

use crate::hid::{HidEvent, KeyboardOutput, MouseButton, MouseOutput};

pub const REQUEST_MAGIC: u8 = 0x33;
pub const RESPONSE_MAGIC: u8 = 0x34;

pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= u16::from(b);
        for _ in 0..8 {
            let lsb = crc & 1 != 0;
            crc >>= 1;
            if lsb {
                crc ^= 0xA001;
            }
        }
    }
    crc
}

/// A request to the MCU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Ping,
    /// Ask the MCU to repeat its last response.
    Repeat,
    SetKeyboardOutput(KeyboardOutput),
    SetMouseOutput(MouseOutput),
    SetConnected(bool),
    Clear,
    Key {
        mcu_code: u8,
        down: bool,
    },
    MouseAbs {
        x: i16,
        y: i16,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    MouseRel {
        dx: i8,
        dy: i8,
    },
    Wheel {
        dy: i8,
    },
}

impl From<HidEvent> for Command {
    fn from(e: HidEvent) -> Self {
        match e {
            HidEvent::Key { key, down } => Command::Key {
                mcu_code: key.mcu_code(),
                down,
            },
            HidEvent::MouseButton { button, down } => Command::MouseButton { button, down },
            HidEvent::MouseAbs { x, y } => Command::MouseAbs { x, y },
            HidEvent::MouseRel { dx, dy } => Command::MouseRel { dx, dy },
            HidEvent::Wheel { dy } => Command::Wheel { dy },
            HidEvent::Clear => Command::Clear,
            // The MCU backend keeps the trait's no-op `pen` and `touch`: never built from these.
            HidEvent::Pen(_) | HidEvent::Touch(_) => unreachable!("the MCU HID has no digitizer"),
        }
    }
}

fn kbd_code(o: KeyboardOutput) -> u8 {
    match o {
        KeyboardOutput::Disabled => 0b0000_0000,
        KeyboardOutput::Usb => 0b0000_0001,
        KeyboardOutput::Ps2 => 0b0000_0011,
    }
}

fn mouse_code(o: MouseOutput) -> u8 {
    match o {
        MouseOutput::Disabled => 0b0000_0000,
        MouseOutput::Usb => 0b0000_1000,
        MouseOutput::UsbRel => 0b0001_0000,
        MouseOutput::Ps2 => 0b0001_1000,
        MouseOutput::UsbWin98 => 0b0010_0000,
    }
}

pub fn active_keyboard(outputs: u8) -> KeyboardOutput {
    match outputs & 0b0000_0111 {
        0b001 => KeyboardOutput::Usb,
        0b011 => KeyboardOutput::Ps2,
        _ => KeyboardOutput::Disabled,
    }
}

pub fn active_mouse(outputs: u8) -> MouseOutput {
    match outputs & 0b0011_1000 {
        0b0000_1000 => MouseOutput::Usb,
        0b0001_0000 => MouseOutput::UsbRel,
        0b0001_1000 => MouseOutput::Ps2,
        0b0010_0000 => MouseOutput::UsbWin98,
        _ => MouseOutput::Disabled,
    }
}

impl Command {
    /// The 8-byte request frame.
    pub fn encode(self) -> [u8; 8] {
        let mut a = [0u8; 5];
        match self {
            Command::Ping => a[0] = 0x01,
            Command::Repeat => a[0] = 0x02,
            Command::SetKeyboardOutput(o) => (a[0], a[1]) = (0x03, kbd_code(o)),
            Command::SetMouseOutput(o) => (a[0], a[1]) = (0x04, mouse_code(o)),
            Command::SetConnected(c) => (a[0], a[1]) = (0x05, u8::from(c)),
            Command::Clear => a[0] = 0x10,
            Command::Key { mcu_code, down } => {
                (a[0], a[1], a[2]) = (0x11, mcu_code, u8::from(down))
            }
            Command::MouseAbs { x, y } => {
                a[0] = 0x12;
                a[1..3].copy_from_slice(&x.to_be_bytes());
                a[3..5].copy_from_slice(&y.to_be_bytes());
            }
            Command::MouseButton { button, down } => {
                // (select bit, pressed bit, is main button group)
                let (code, pressed, main) = match button {
                    MouseButton::Left => (0b1000_0000u8, 0b0000_1000u8, true),
                    MouseButton::Right => (0b0100_0000, 0b0000_0100, true),
                    MouseButton::Middle => (0b0010_0000, 0b0000_0010, true),
                    MouseButton::Back => (0b1000_0000, 0b0000_1000, false),
                    MouseButton::Forward => (0b0100_0000, 0b0000_0100, false),
                };
                let v = if down { code | pressed } else { code };
                a[0] = 0x13;
                if main {
                    a[1] = v;
                } else {
                    a[2] = v;
                }
            }
            Command::Wheel { dy } => (a[0], a[2]) = (0x14, clamp(dy) as u8),
            Command::MouseRel { dx, dy } => {
                (a[0], a[1], a[2]) = (0x15, clamp(dx) as u8, clamp(dy) as u8)
            }
        }
        let mut r = [0u8; 8];
        r[0] = REQUEST_MAGIC;
        r[1..6].copy_from_slice(&a);
        let crc = crc16(&r[..6]).to_be_bytes();
        r[6..8].copy_from_slice(&crc);
        r
    }
}

/// kvmd limits deltas to -127..=127.
pub fn clamp(v: i8) -> i8 {
    v.max(-127)
}

pub const REQUEST_PING: [u8; 8] = [0x33, 0x01, 0, 0, 0, 0, 0x18, 0x38];
pub const REQUEST_REPEAT: [u8; 8] = [0x33, 0x02, 0, 0, 0, 0, 0x18, 0x7c];

/// Is `resp` (4 or 8 bytes) intact?
pub fn check_response(resp: &[u8]) -> bool {
    let n = resp.len();
    (n == 4 || n == 8) && crc16(&resp[..n - 2]).to_be_bytes() == resp[n - 2..]
}

/// A validated response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Response {
    /// Request timed out inside the MCU (0x48).
    Timeout,
    /// MCU saw a CRC error in our request (0x40).
    CrcError,
    /// Unknown command (0x45).
    Unknown,
    /// MCU has no previous response to repeat, probably rebooted (0x24).
    Rebooted,
    /// Legacy firmware "done" (0x20), no state.
    LegacyOk,
    /// Pong or done with state.
    State(McuStatus),
    Invalid(u8),
}

/// Decoded status of a `0x80`-flag response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McuStatus {
    /// Response byte 1 (pong).
    pub pong: u8,
    /// Response byte 2, outputs1; 0 for 4-byte responses.
    pub outputs1: u8,
    pub outputs2: u8,
    /// 8-byte response (new protocol).
    pub extended: bool,
}

impl McuStatus {
    pub fn caps(&self) -> bool {
        self.pong & 0b0000_0001 != 0
    }
    pub fn scroll(&self) -> bool {
        self.pong & 0b0000_0010 != 0
    }
    pub fn num(&self) -> bool {
        self.pong & 0b0000_0100 != 0
    }
    pub fn keyboard_offline(&self) -> bool {
        self.pong & 0b0000_1000 != 0
    }
    pub fn mouse_offline(&self) -> bool {
        self.pong & 0b0001_0000 != 0
    }
    pub fn reset_required(&self) -> bool {
        self.pong & 0b0100_0000 != 0
    }
}

/// Classify a response that already passed [`check_response`].
pub fn parse_response(resp: &[u8]) -> Response {
    let code = resp[1];
    match code {
        0x48 => Response::Timeout,
        0x40 => Response::CrcError,
        0x45 => Response::Unknown,
        0x24 => Response::Rebooted,
        0x20 => Response::LegacyOk,
        c if c & 0x80 != 0 => {
            let ext = resp.len() > 4;
            Response::State(McuStatus {
                pong: c,
                outputs1: if ext { resp[2] } else { 0 },
                outputs2: if ext { resp[3] } else { 0 },
                extended: ext,
            })
        }
        c => Response::Invalid(c),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::Key;

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    fn enc(c: Command) -> Vec<u8> {
        c.encode().to_vec()
    }

    /// Vectors computed from kvmd `proto.py` struct formats and `bitbang.make_crc16`.
    #[test]
    fn golden_vectors() {
        let key1 = Key::all().find(|k| k.mcu_code() == 1).unwrap();
        let cases: Vec<(Command, &str)> = vec![
            (Command::Ping, "33 01 00 00 00 00 18 38"),
            (Command::Repeat, "33 02 00 00 00 00 18 7c"),
            (
                Command::SetKeyboardOutput(KeyboardOutput::Usb),
                "33 03 01 00 00 00 24 40",
            ),
            (
                Command::SetKeyboardOutput(KeyboardOutput::Ps2),
                "33 03 03 00 00 00 9c 41",
            ),
            (
                Command::SetKeyboardOutput(KeyboardOutput::Disabled),
                "33 03 00 00 00 00 d8 41",
            ),
            (
                Command::SetMouseOutput(MouseOutput::UsbRel),
                "33 04 10 00 00 00 d8 f0",
            ),
            (
                Command::SetMouseOutput(MouseOutput::Usb),
                "33 04 08 00 00 00 78 f6",
            ),
            (Command::SetConnected(true), "33 05 01 00 00 00 24 c8"),
            (Command::Clear, "33 10 00 00 00 00 1b c4"),
            (
                HidEvent::Key {
                    key: key1,
                    down: true,
                }
                .into(),
                "33 11 01 01 00 00 e7 a9",
            ),
            (
                HidEvent::Key {
                    key: key1,
                    down: false,
                }
                .into(),
                "33 11 01 00 00 00 27 f8",
            ),
            (
                Command::MouseAbs {
                    x: -32768,
                    y: 32767,
                },
                "33 12 80 00 7f ff 6b f4",
            ),
            (
                Command::MouseAbs { x: 0x0102, y: -2 },
                "33 12 01 02 ff fe 97 dd",
            ),
            (
                Command::MouseButton {
                    button: MouseButton::Left,
                    down: true,
                },
                "33 13 88 00 00 00 bb ab",
            ),
            (
                Command::MouseButton {
                    button: MouseButton::Right,
                    down: false,
                },
                "33 13 40 00 00 00 db 95",
            ),
            (
                Command::MouseButton {
                    button: MouseButton::Back,
                    down: true,
                },
                "33 13 00 88 00 00 31 00",
            ),
            (Command::Wheel { dy: -3 }, "33 14 00 fd 00 00 2b a4"),
            (
                Command::MouseRel { dx: -5, dy: 127 },
                "33 15 fb 7f 00 00 e7 08",
            ),
        ];
        for (c, h) in cases {
            assert_eq!(enc(c), hex(h), "{c:?}");
        }
    }

    #[test]
    fn constants_match_encoder() {
        assert_eq!(REQUEST_PING, Command::Ping.encode());
        assert_eq!(REQUEST_REPEAT, Command::Repeat.encode());
    }

    #[test]
    fn rel_clamps_minus_128() {
        assert_eq!(
            Command::Wheel { dy: -128 }.encode(),
            Command::Wheel { dy: -127 }.encode()
        );
    }

    #[test]
    fn response_checks() {
        assert!(check_response(&hex("33 20 98 14")));
        assert!(check_response(&hex("34 81 00 00 00 00 71 38")));
        assert!(!check_response(&hex("33 20 98 15")));
        assert!(!check_response(&hex("33 20 98")));
    }

    #[test]
    fn response_parsing() {
        assert_eq!(parse_response(&hex("33 20 98 14")), Response::LegacyOk);
        let r = parse_response(&[0x34, 0x85, 0x88, 0x01, 0, 0, 0, 0]);
        let Response::State(s) = r else { panic!() };
        assert!(s.caps() && s.num() && !s.scroll() && !s.keyboard_offline());
        assert_eq!(active_mouse(s.outputs1), MouseOutput::Usb);
        assert_eq!(
            parse_response(&[0x34, 0x48, 0, 0, 0, 0, 0, 0]),
            Response::Timeout
        );
        assert_eq!(
            parse_response(&[0x34, 0x40, 0, 0, 0, 0, 0, 0]),
            Response::CrcError
        );
        assert_eq!(
            parse_response(&[0x34, 0x45, 0, 0, 0, 0, 0, 0]),
            Response::Unknown
        );
        assert_eq!(
            parse_response(&[0x34, 0x24, 0, 0, 0, 0, 0, 0]),
            Response::Rebooted
        );
    }
}
