// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Control-channel wire format. No transport types: the same bytes can travel
//! over a WebSocket or, later, a data channel.

use crate::hid::digitizer::{Contact, PEN_FLAGS};
use crate::hid::{HidEvent, HidState, HidStats, Key, MouseButton, PenSample, TouchFrame};
use serde::Serialize;

pub const T_KEY: u8 = 1;
pub const T_BUTTON: u8 = 2;
pub const T_ABS: u8 = 3;
pub const T_REL: u8 = 4;
pub const T_WHEEL: u8 = 5;
pub const T_RELEASE_ALL: u8 = 6;
pub const T_PING: u8 = 7;
/// Pen samples (docs/digitizer.md).
pub const T_PEN: u8 = 8;
/// One touch frame (docs/digitizer.md).
pub const T_TOUCH: u8 = 9;

/// Most pen samples in one message.
pub const MAX_PEN_SAMPLES: usize = 32;
/// Bytes of one pen sample: flags, x, y, pressure, tilt x, tilt y.
const PEN_SAMPLE_LEN: usize = 9;
/// Bytes of one touch contact: id, flags, x, y.
const CONTACT_LEN: usize = 6;

/// Most (dx, dy) pairs in one relative-move message.
pub const MAX_REL_PAIRS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientMsg {
    Key {
        key: Key,
        down: bool,
    },
    Button {
        button: MouseButton,
        down: bool,
    },
    Abs {
        x: i16,
        y: i16,
    },
    /// Moves in order; the server sums or sends them one by one.
    Rel(Vec<(i8, i8)>),
    Wheel(i8),
    ReleaseAll,
    Ping(u64),
    /// Pen samples in order.
    Pen(Vec<PenSample>),
    Touch(TouchFrame),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    Empty,
    UnknownType(u8),
    BadLength,
    BadKey(u8),
    BadButton(u8),
    BadBool(u8),
    /// Pen or touch flags with bits the contract does not define.
    BadFlags(u8),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "empty message"),
            Self::UnknownType(t) => write!(f, "unknown message type {t}"),
            Self::BadLength => write!(f, "wrong message length"),
            Self::BadKey(k) => write!(f, "unknown key id {k}"),
            Self::BadButton(b) => write!(f, "unknown button {b}"),
            Self::BadBool(b) => write!(f, "bad down flag {b}"),
            Self::BadFlags(b) => write!(f, "bad pen or touch flags {b:#04x}"),
        }
    }
}

fn button_from(b: u8) -> Result<MouseButton, DecodeError> {
    Ok(match b {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        3 => MouseButton::Back,
        4 => MouseButton::Forward,
        _ => return Err(DecodeError::BadButton(b)),
    })
}

fn button_to(b: MouseButton) -> u8 {
    match b {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
    }
}

fn flag(b: u8) -> Result<bool, DecodeError> {
    match b {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(DecodeError::BadBool(b)),
    }
}

pub fn decode(buf: &[u8]) -> Result<ClientMsg, DecodeError> {
    let (&t, body) = buf.split_first().ok_or(DecodeError::Empty)?;
    let want = |n: usize| {
        if body.len() == n {
            Ok(())
        } else {
            Err(DecodeError::BadLength)
        }
    };
    match t {
        T_KEY => {
            want(2)?;
            let key = Key::from_id(body[0]).ok_or(DecodeError::BadKey(body[0]))?;
            Ok(ClientMsg::Key {
                key,
                down: flag(body[1])?,
            })
        }
        T_BUTTON => {
            want(2)?;
            Ok(ClientMsg::Button {
                button: button_from(body[0])?,
                down: flag(body[1])?,
            })
        }
        T_ABS => {
            want(4)?;
            Ok(ClientMsg::Abs {
                x: i16::from_be_bytes([body[0], body[1]]),
                y: i16::from_be_bytes([body[2], body[3]]),
            })
        }
        T_REL => {
            if body.is_empty() || body.len() % 2 != 0 || body.len() / 2 > MAX_REL_PAIRS {
                return Err(DecodeError::BadLength);
            }
            Ok(ClientMsg::Rel(
                (0..body.len() / 2)
                    .map(|i| (body[2 * i] as i8, body[2 * i + 1] as i8))
                    .collect(),
            ))
        }
        T_WHEEL => {
            want(1)?;
            Ok(ClientMsg::Wheel(body[0] as i8))
        }
        T_RELEASE_ALL => {
            want(0)?;
            Ok(ClientMsg::ReleaseAll)
        }
        T_PING => {
            want(8)?;
            Ok(ClientMsg::Ping(u64::from_be_bytes(
                body.try_into().unwrap(),
            )))
        }
        T_PEN => {
            if body.is_empty()
                || body.len() % PEN_SAMPLE_LEN != 0
                || body.len() / PEN_SAMPLE_LEN > MAX_PEN_SAMPLES
            {
                return Err(DecodeError::BadLength);
            }
            body.as_chunks::<PEN_SAMPLE_LEN>()
                .0
                .iter()
                .map(|b| {
                    if b[0] & !PEN_FLAGS != 0 {
                        return Err(DecodeError::BadFlags(b[0]));
                    }
                    Ok(PenSample {
                        flags: b[0],
                        x: i16::from_be_bytes([b[1], b[2]]),
                        y: i16::from_be_bytes([b[3], b[4]]),
                        pressure: u16::from_be_bytes([b[5], b[6]]),
                        tilt_x: (b[7] as i8).clamp(-90, 90),
                        tilt_y: (b[8] as i8).clamp(-90, 90),
                    })
                })
                .collect::<Result<Vec<_>, _>>()
                .map(ClientMsg::Pen)
        }
        T_TOUCH => {
            let (&n, rest) = body.split_first().ok_or(DecodeError::BadLength)?;
            let n = usize::from(n);
            if n > crate::hid::digitizer::MAX_CONTACTS || rest.len() != n * CONTACT_LEN {
                return Err(DecodeError::BadLength);
            }
            let mut f = TouchFrame::default();
            for (i, b) in rest.as_chunks::<CONTACT_LEN>().0.iter().enumerate() {
                if b[1] & !1 != 0 {
                    return Err(DecodeError::BadFlags(b[1]));
                }
                f.c[i] = Contact {
                    id: b[0],
                    tip: b[1] & 1 != 0,
                    x: i16::from_be_bytes([b[2], b[3]]),
                    y: i16::from_be_bytes([b[4], b[5]]),
                };
            }
            f.n = n as u8;
            Ok(ClientMsg::Touch(f))
        }
        t => Err(DecodeError::UnknownType(t)),
    }
}

/// The inverse of [`decode`] (used by tests and Rust clients).
pub fn encode(m: &ClientMsg) -> Vec<u8> {
    match m {
        ClientMsg::Key { key, down } => vec![T_KEY, key.id(), *down as u8],
        ClientMsg::Button { button, down } => vec![T_BUTTON, button_to(*button), *down as u8],
        ClientMsg::Abs { x, y } => {
            let mut v = vec![T_ABS];
            v.extend_from_slice(&x.to_be_bytes());
            v.extend_from_slice(&y.to_be_bytes());
            v
        }
        ClientMsg::Rel(p) => {
            let mut v = vec![T_REL];
            v.extend(p.iter().flat_map(|&(dx, dy)| [dx as u8, dy as u8]));
            v
        }
        ClientMsg::Wheel(d) => vec![T_WHEEL, *d as u8],
        ClientMsg::ReleaseAll => vec![T_RELEASE_ALL],
        ClientMsg::Ping(t) => {
            let mut v = vec![T_PING];
            v.extend_from_slice(&t.to_be_bytes());
            v
        }
        ClientMsg::Pen(ss) => {
            let mut v = vec![T_PEN];
            for s in ss {
                v.push(s.flags);
                v.extend_from_slice(&s.x.to_be_bytes());
                v.extend_from_slice(&s.y.to_be_bytes());
                v.extend_from_slice(&s.pressure.to_be_bytes());
                v.push(s.tilt_x as u8);
                v.push(s.tilt_y as u8);
            }
            v
        }
        ClientMsg::Touch(f) => {
            let mut v = vec![T_TOUCH, f.n];
            for c in f.contacts() {
                v.push(c.id);
                v.push(c.tip as u8);
                v.extend_from_slice(&c.x.to_be_bytes());
                v.extend_from_slice(&c.y.to_be_bytes());
            }
            v
        }
    }
}

impl ClientMsg {
    /// The HID events a message stands for (ping and release-all have none).
    pub fn hid_events(&self) -> Vec<HidEvent> {
        match self {
            ClientMsg::Key { key, down } => vec![HidEvent::Key {
                key: *key,
                down: *down,
            }],
            ClientMsg::Button { button, down } => vec![HidEvent::MouseButton {
                button: *button,
                down: *down,
            }],
            ClientMsg::Abs { x, y } => vec![HidEvent::MouseAbs { x: *x, y: *y }],
            ClientMsg::Rel(p) => p
                .iter()
                .map(|&(dx, dy)| HidEvent::MouseRel { dx, dy })
                .collect(),
            ClientMsg::Wheel(d) => vec![HidEvent::Wheel { dy: *d }],
            ClientMsg::Pen(ss) => ss.iter().map(|&s| HidEvent::Pen(s)).collect(),
            ClientMsg::Touch(f) => vec![HidEvent::Touch(*f)],
            ClientMsg::ReleaseAll | ClientMsg::Ping(_) => vec![],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoSignal {
    /// Capture is not running (no viewer yet); nothing is known about the target's signal.
    Idle,
    Ok,
    Lost,
    Unstable,
    NoCable,
    NoDevice,
}

impl From<crate::video::Signal> for VideoSignal {
    fn from(s: crate::video::Signal) -> Self {
        match s {
            crate::video::Signal::Ok => Self::Ok,
            crate::video::Signal::Lost => Self::Lost,
            crate::video::Signal::Unstable => Self::Unstable,
            crate::video::Signal::NoCable => Self::NoCable,
            crate::video::Signal::NoDevice => Self::NoDevice,
        }
    }
}

/// What the "input_stats" server message carries: what the server received from this one
/// control socket (this browser) since it opened, and passed on to the HID backend.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct InputStats {
    /// Key events (presses and releases).
    pub keys: u64,
    /// Of these, key presses.
    pub key_presses: u64,
    /// Pointer moves (absolute, or relative steps).
    pub moves: u64,
    /// Mouse button events (presses and releases).
    pub buttons: u64,
    /// Wheel steps.
    pub wheel: u64,
    /// Milliseconds since the last key event arrived, `null` if none did.
    pub last_key_age_ms: Option<u64>,
    /// Milliseconds since the last input event of any kind arrived, `null` if none did.
    pub last_input_age_ms: Option<u64>,
}

/// What the "video" server message carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VideoState {
    /// Kind of capture source: "none", "test", "csi", "usb"...
    pub source: String,
    pub signal: VideoSignal,
    pub width: u32,
    pub height: u32,
    /// Seconds the captured picture has not changed, once that is at least
    /// [`STILL_AFTER_S`]; 0 before that, while it changes, or when unknown.
    pub still_s: u32,
    /// Why the H.264 encoder produces nothing (it failed to start and is
    /// retried with back-off); absent while it works.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder_error: Option<String>,
}

/// `still_s` stays 0 below this many seconds.
pub const STILL_AFTER_S: u32 = 10;

/// `still_s` from the milliseconds the picture has not changed.
pub fn still_secs(unchanged_ms: Option<u64>) -> u32 {
    match unchanged_ms {
        Some(ms) if ms >= u64::from(STILL_AFTER_S) * 1000 => {
            u32::try_from(ms / 1000).unwrap_or(u32::MAX)
        }
        _ => 0,
    }
}

impl VideoState {
    /// Used until the device reports: source unknown, capture idle.
    pub fn placeholder() -> Self {
        Self {
            source: "none".into(),
            signal: VideoSignal::Idle,
            width: 0,
            height: 0,
            still_s: 0,
            encoder_error: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Hid {
        #[serde(flatten)]
        state: HidState,
    },
    /// Link counters; sent on connect and every 2 s while they change.
    HidStats {
        #[serde(flatten)]
        stats: HidStats,
    },
    /// What the server received from this socket; sent on connect and within 0.5 s of a change.
    InputStats {
        #[serde(flatten)]
        stats: InputStats,
    },
    Video {
        #[serde(flatten)]
        state: VideoState,
    },
    Pong {
        t: u64,
    },
    Clients {
        count: usize,
    },
    /// Pointer settings (`/api/hid/pointer`); on connect and on change.
    Pointer {
        #[serde(flatten)]
        state: super::pointer::PointerInfo,
    },
    /// The helper that keyboard or pointer come from (docs/link.md); on connect and on change.
    Helper {
        #[serde(flatten)]
        state: crate::link::proto::HelperStatus,
    },
    /// Keep-awake settings and status (`/api/hid/keep_awake`); on connect and on change.
    KeepAwake {
        #[serde(flatten)]
        state: super::keep_awake::KeepAwakeInfo,
    },
}

impl ServerMsg {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("server message serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a() -> Key {
        Key::from_web_name("KeyA").unwrap()
    }

    #[test]
    fn roundtrip_all() {
        let msgs = [
            ClientMsg::Key {
                key: a(),
                down: true,
            },
            ClientMsg::Key {
                key: a(),
                down: false,
            },
            ClientMsg::Button {
                button: MouseButton::Forward,
                down: true,
            },
            ClientMsg::Abs {
                x: i16::MIN,
                y: i16::MAX,
            },
            ClientMsg::Rel(vec![(-128, 127), (0, 1)]),
            ClientMsg::Wheel(-3),
            ClientMsg::ReleaseAll,
            ClientMsg::Ping(1 << 52),
            ClientMsg::Pen(vec![
                PenSample {
                    flags: 0x1b,
                    x: -5,
                    y: 300,
                    pressure: 65535,
                    tilt_x: -90,
                    tilt_y: 45,
                },
                PenSample::default(),
            ]),
            ClientMsg::Touch(TouchFrame::empty()),
            ClientMsg::Touch(
                TouchFrame::from_contacts(&[Contact {
                    id: 254,
                    tip: true,
                    x: 1,
                    y: -1,
                }])
                .unwrap(),
            ),
        ];
        for m in msgs {
            assert_eq!(decode(&encode(&m)), Ok(m.clone()), "{m:?}");
        }
    }

    #[test]
    fn exact_bytes() {
        assert_eq!(
            decode(&[3, 0xff, 0xfe, 0x01, 0x02]),
            Ok(ClientMsg::Abs { x: -2, y: 0x0102 })
        );
        assert_eq!(
            decode(&[7, 0, 0, 0, 0, 0, 0, 1, 0]),
            Ok(ClientMsg::Ping(256))
        );
        assert_eq!(decode(&[4, 0xff, 5]), Ok(ClientMsg::Rel(vec![(-1, 5)])));
    }

    #[test]
    fn rejects_malformed() {
        assert_eq!(decode(&[]), Err(DecodeError::Empty));
        assert_eq!(decode(&[0]), Err(DecodeError::UnknownType(0)));
        assert_eq!(decode(&[99, 1]), Err(DecodeError::UnknownType(99)));
        assert_eq!(decode(&[T_KEY, 0]), Err(DecodeError::BadLength));
        assert_eq!(decode(&[T_KEY, 0, 1, 0]), Err(DecodeError::BadLength));
        assert_eq!(decode(&[T_KEY, 0, 2]), Err(DecodeError::BadBool(2)));
        assert_eq!(decode(&[T_KEY, 255, 1]), Err(DecodeError::BadKey(255)));
        assert_eq!(decode(&[T_BUTTON, 5, 1]), Err(DecodeError::BadButton(5)));
        assert_eq!(decode(&[T_ABS, 0, 0, 0]), Err(DecodeError::BadLength));
        assert_eq!(decode(&[T_REL]), Err(DecodeError::BadLength));
        assert_eq!(decode(&[T_REL, 1, 2, 3]), Err(DecodeError::BadLength));
        let mut big = vec![T_REL];
        big.resize(1 + 2 * (MAX_REL_PAIRS + 1), 0);
        assert_eq!(decode(&big), Err(DecodeError::BadLength));
        assert_eq!(decode(&[T_WHEEL]), Err(DecodeError::BadLength));
        assert_eq!(decode(&[T_RELEASE_ALL, 0]), Err(DecodeError::BadLength));
        assert_eq!(decode(&[T_PING, 1, 2]), Err(DecodeError::BadLength));
        assert_eq!(decode(&[T_PEN]), Err(DecodeError::BadLength));
        assert_eq!(
            decode(&[T_PEN, 0x20, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(DecodeError::BadFlags(0x20))
        );
        assert_eq!(decode(&[T_TOUCH]), Err(DecodeError::BadLength));
        assert_eq!(
            decode(&[T_TOUCH, 1, 0, 1, 0, 0]),
            Err(DecodeError::BadLength)
        );
        assert_eq!(decode(&[T_TOUCH, 11]), Err(DecodeError::BadLength));
    }

    #[test]
    fn hid_events_expand() {
        let m = ClientMsg::Rel(vec![(1, 2), (3, 4)]);
        assert_eq!(
            m.hid_events(),
            vec![
                HidEvent::MouseRel { dx: 1, dy: 2 },
                HidEvent::MouseRel { dx: 3, dy: 4 }
            ]
        );
        assert!(ClientMsg::Ping(1).hid_events().is_empty());
    }

    #[test]
    fn server_json() {
        assert_eq!(
            ServerMsg::Pong { t: 42 }.to_json(),
            r#"{"type":"pong","t":42}"#
        );
        assert_eq!(
            ServerMsg::Clients { count: 2 }.to_json(),
            r#"{"type":"clients","count":2}"#
        );
        let v = ServerMsg::Video {
            state: VideoState::placeholder(),
        }
        .to_json();
        assert_eq!(
            v,
            r#"{"type":"video","source":"none","signal":"idle","width":0,"height":0,"still_s":0}"#
        );
        assert_eq!(
            (
                still_secs(None),
                still_secs(Some(9_999)),
                still_secs(Some(10_000)),
                still_secs(Some(25_700))
            ),
            (0, 0, 10, 25)
        );
        assert_eq!(
            ServerMsg::InputStats {
                stats: InputStats {
                    keys: 4,
                    key_presses: 2,
                    moves: 838,
                    buttons: 90,
                    wheel: 0,
                    last_key_age_ms: Some(3000),
                    last_input_age_ms: None,
                }
            }
            .to_json(),
            r#"{"type":"input_stats","keys":4,"key_presses":2,"moves":838,"buttons":90,"wheel":0,"last_key_age_ms":3000,"last_input_age_ms":null}"#
        );
        let h: serde_json::Value = serde_json::from_str(
            &ServerMsg::Hid {
                state: HidState::offline(),
            }
            .to_json(),
        )
        .unwrap();
        assert_eq!(h["type"], "hid");
        assert_eq!(h["online"], false);
        assert_eq!(h["leds"]["caps"], false);
        assert_eq!(h["mouse_absolute"], true);
    }

    #[test]
    fn key_ids_are_table_indices() {
        for (i, k) in Key::all().enumerate() {
            assert_eq!(k.id() as usize, i);
            assert_eq!(Key::from_id(k.id()), Some(k));
        }
    }
}
