// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! UVC class requests on the gadget's two interfaces (docs/camera.md "UVC requests").
//!
//! `f_uvc` hands every class request on its interfaces to userspace as a `UVC_EVENT_SETUP` and
//! the data stage of a `SET_CUR` as a `UVC_EVENT_DATA`; the answer goes back with
//! `UVCIOC_SEND_RESPONSE` (data for an IN request, the length to receive for an OUT request, or
//! a negative length to stall). This module is that conversation without the device: probe and
//! commit on the streaming interface (the host proposes a format, frame and interval; the
//! answer is the nearest one offered), the request error code on the control interface, and a
//! stall for everything else (the camera has no controls). The kernel has already rewritten
//! `wIndex`: low byte 0 is the control interface, 1 the streaming interface.

/// bRequest values (UVC 1.5, table A-8).
pub const SET_CUR: u8 = 0x01;
pub const GET_CUR: u8 = 0x81;
pub const GET_MIN: u8 = 0x82;
pub const GET_MAX: u8 = 0x83;
pub const GET_RES: u8 = 0x84;
pub const GET_LEN: u8 = 0x85;
pub const GET_INFO: u8 = 0x86;
pub const GET_DEF: u8 = 0x87;
/// VideoStreaming interface control selectors.
pub const VS_PROBE_CONTROL: u8 = 0x01;
pub const VS_COMMIT_CONTROL: u8 = 0x02;
/// VideoControl interface control selector.
pub const VC_REQUEST_ERROR_CODE_CONTROL: u8 = 0x02;
/// `wIndex` low byte as `f_uvc` passes it on.
pub const INTF_CONTROL: u8 = 0;
pub const INTF_STREAMING: u8 = 1;

/// bRequestErrorCode values (UVC 1.5, 4.2.1.2).
pub const ERR_NONE: u8 = 0x00;
pub const ERR_INVALID_CONTROL: u8 = 0x06;
pub const ERR_INVALID_REQUEST: u8 = 0x07;

/// `struct uvc_streaming_control` of UVC 1.1 (the `bcdUVC` 0x0110 `f_uvc` declares).
pub const STREAMING_CONTROL_LEN: usize = 34;
/// Largest response `UVCIOC_SEND_RESPONSE` carries.
pub const MAX_RESPONSE: usize = 60;
/// `dwClockFrequency` (the value `f_uvc`'s control header declares).
pub const CLOCK_HZ: u32 = 48_000_000;

/// A USB control request (`struct usb_ctrlrequest`, little endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CtrlRequest {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl CtrlRequest {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let b: &[u8; 8] = b.get(..8)?.try_into().ok()?;
        Some(Self {
            request_type: b[0],
            request: b[1],
            value: u16::from_le_bytes([b[2], b[3]]),
            index: u16::from_le_bytes([b[4], b[5]]),
            length: u16::from_le_bytes([b[6], b[7]]),
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn bytes(&self) -> [u8; 8] {
        let v = self.value.to_le_bytes();
        let i = self.index.to_le_bytes();
        let l = self.length.to_le_bytes();
        [
            self.request_type,
            self.request,
            v[0],
            v[1],
            i[0],
            i[1],
            l[0],
            l[1],
        ]
    }

    /// A class request to the streaming interface (as the kernel passes it on).
    pub fn streaming(request: u8, selector: u8, length: u16) -> Self {
        Self {
            request_type: if request & 0x80 != 0 { 0xA1 } else { 0x21 },
            request,
            value: u16::from(selector) << 8,
            index: u16::from(INTF_STREAMING),
            length,
        }
    }
}

/// The probe and commit control's fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamingControl {
    pub hint: u16,
    pub format_index: u8,
    pub frame_index: u8,
    /// 100 ns units.
    pub frame_interval: u32,
    pub key_frame_rate: u16,
    pub p_frame_rate: u16,
    pub comp_quality: u16,
    pub comp_window_size: u16,
    pub delay: u16,
    pub max_video_frame_size: u32,
    pub max_payload_transfer_size: u32,
    pub clock_frequency: u32,
    pub framing_info: u8,
    pub preferred_version: u8,
    pub min_version: u8,
    pub max_version: u8,
}

impl StreamingControl {
    pub fn encode(&self) -> [u8; STREAMING_CONTROL_LEN] {
        let mut b = [0u8; STREAMING_CONTROL_LEN];
        b[0..2].copy_from_slice(&self.hint.to_le_bytes());
        b[2] = self.format_index;
        b[3] = self.frame_index;
        b[4..8].copy_from_slice(&self.frame_interval.to_le_bytes());
        b[8..10].copy_from_slice(&self.key_frame_rate.to_le_bytes());
        b[10..12].copy_from_slice(&self.p_frame_rate.to_le_bytes());
        b[12..14].copy_from_slice(&self.comp_quality.to_le_bytes());
        b[14..16].copy_from_slice(&self.comp_window_size.to_le_bytes());
        b[16..18].copy_from_slice(&self.delay.to_le_bytes());
        b[18..22].copy_from_slice(&self.max_video_frame_size.to_le_bytes());
        b[22..26].copy_from_slice(&self.max_payload_transfer_size.to_le_bytes());
        b[26..30].copy_from_slice(&self.clock_frequency.to_le_bytes());
        b[30] = self.framing_info;
        b[31] = self.preferred_version;
        b[32] = self.min_version;
        b[33] = self.max_version;
        b
    }

    /// The UVC 1.0 part (26 bytes) is required; the 1.1 fields are read when present.
    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < 26 {
            return None;
        }
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let at = |i: usize| b.get(i).copied().unwrap_or(0);
        Some(Self {
            hint: u16_at(0),
            format_index: b[2],
            frame_index: b[3],
            frame_interval: u32_at(4),
            key_frame_rate: u16_at(8),
            p_frame_rate: u16_at(10),
            comp_quality: u16_at(12),
            comp_window_size: u16_at(14),
            delay: u16_at(16),
            max_video_frame_size: u32_at(18),
            max_payload_transfer_size: u32_at(22),
            clock_frequency: if b.len() >= 30 { u32_at(26) } else { 0 },
            framing_info: at(30),
            preferred_version: at(31),
            min_version: at(32),
            max_version: at(33),
        })
    }
}

/// One frame size of the MJPEG format, as the gadget declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameSpec {
    pub width: u16,
    pub height: u16,
    /// Frame intervals in 100 ns units, the default first.
    pub intervals: Vec<u32>,
    /// `dwMaxVideoFrameBufferSize`: the largest JPEG of this size.
    pub max_bytes: u32,
}

/// What the host committed: the stream to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Committed {
    pub frame_index: u8,
    pub width: u16,
    pub height: u16,
    /// 100 ns units.
    pub interval: u32,
    pub max_bytes: u32,
}

impl Committed {
    pub fn fps(&self) -> f32 {
        if self.interval == 0 {
            0.0
        } else {
            10_000_000.0 / self.interval as f32
        }
    }
}

/// The answer to a SETUP event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The data stage of an IN request.
    Data(Vec<u8>),
    /// An OUT request: receive this many bytes (they come as a DATA event).
    Accept(u16),
    /// Stall the control endpoint: not supported.
    Stall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Probe,
    Commit,
}

/// The two interfaces' request state.
#[derive(Debug, Clone)]
pub struct Controls {
    frames: Vec<FrameSpec>,
    maxpacket: u32,
    probe: StreamingControl,
    commit: Option<StreamingControl>,
    pending: Option<Pending>,
    error: u8,
}

impl Controls {
    /// `frames` in `bFrameIndex` order (index 1 first, the format's default).
    pub fn new(frames: Vec<FrameSpec>, maxpacket: u32) -> Self {
        assert!(!frames.is_empty(), "a camera needs a frame size");
        let mut c = Self {
            frames,
            maxpacket,
            probe: StreamingControl::default(),
            commit: None,
            pending: None,
            error: ERR_NONE,
        };
        c.probe = c.fixed(1, 0);
        c
    }

    /// A complete control for frame `index` (1-based, clamped) and the offered interval nearest
    /// to `interval` (0: the frame's default).
    fn fixed(&self, index: u8, interval: u32) -> StreamingControl {
        let i = usize::from(index.max(1)).min(self.frames.len());
        let f = &self.frames[i - 1];
        let iv = if interval == 0 {
            f.intervals.first().copied().unwrap_or(666_666)
        } else {
            f.intervals
                .iter()
                .copied()
                .min_by_key(|&x| x.abs_diff(interval))
                .unwrap_or(interval)
        };
        StreamingControl {
            hint: 0,
            format_index: 1,
            frame_index: i as u8,
            frame_interval: iv,
            max_video_frame_size: f.max_bytes,
            max_payload_transfer_size: self.maxpacket,
            clock_frequency: CLOCK_HZ,
            // Frame ID and end-of-frame bits in the payload headers (f_uvc sets both).
            framing_info: 3,
            preferred_version: 1,
            min_version: 1,
            max_version: 1,
            ..Default::default()
        }
    }

    /// What the host proposed, made into what this camera does.
    fn negotiate(&self, want: &StreamingControl) -> StreamingControl {
        let mut c = self.fixed(want.frame_index, want.frame_interval);
        c.hint = want.hint;
        c
    }

    fn committed_of(&self, c: &StreamingControl) -> Committed {
        let f = &self.frames[usize::from(c.frame_index.max(1)) - 1];
        Committed {
            frame_index: c.frame_index,
            width: f.width,
            height: f.height,
            interval: c.frame_interval,
            max_bytes: f.max_bytes,
        }
    }

    /// The committed stream, or the current probe when the host never committed (some hosts
    /// select the alternate setting straight after probing).
    pub fn stream(&self) -> Committed {
        self.committed_of(self.commit.as_ref().unwrap_or(&self.probe))
    }

    /// The host committed a stream (since the last [`Controls::reset`]).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn committed(&self) -> Option<Committed> {
        self.commit.as_ref().map(|c| self.committed_of(c))
    }

    /// The host went away: start again from the defaults.
    pub fn reset(&mut self) {
        self.probe = self.fixed(1, 0);
        self.commit = None;
        self.pending = None;
        self.error = ERR_NONE;
    }

    fn stall(&mut self, code: u8) -> Reply {
        self.error = code;
        Reply::Stall
    }

    fn data(&mut self, r: &CtrlRequest, b: &[u8]) -> Reply {
        self.error = ERR_NONE;
        let n = usize::from(r.length).min(MAX_RESPONSE);
        let mut v = b.to_vec();
        v.resize(n, 0);
        Reply::Data(v)
    }

    /// A SETUP event.
    pub fn setup(&mut self, r: &CtrlRequest) -> Reply {
        let intf = (r.index & 0xff) as u8;
        let entity = (r.index >> 8) as u8;
        let cs = (r.value >> 8) as u8;
        self.pending = None;
        match intf {
            INTF_STREAMING if cs == VS_PROBE_CONTROL || cs == VS_COMMIT_CONTROL => {
                let probe = cs == VS_PROBE_CONTROL;
                match r.request {
                    SET_CUR => {
                        self.error = ERR_NONE;
                        self.pending = Some(if probe {
                            Pending::Probe
                        } else {
                            Pending::Commit
                        });
                        Reply::Accept(r.length.min(MAX_RESPONSE as u16))
                    }
                    GET_CUR => {
                        let c = if probe {
                            self.probe
                        } else {
                            self.commit.unwrap_or(self.probe)
                        };
                        self.data(r, &c.encode())
                    }
                    GET_MIN | GET_DEF => {
                        let c = self.fixed(1, 0);
                        self.data(r, &c.encode())
                    }
                    GET_MAX => {
                        // The largest frame at its fastest interval.
                        let n = self.frames.len() as u8;
                        let fastest = self.frames[usize::from(n) - 1]
                            .intervals
                            .iter()
                            .copied()
                            .min()
                            .unwrap_or(0);
                        let c = self.fixed(n, fastest);
                        self.data(r, &c.encode())
                    }
                    GET_RES => {
                        // Every field is a choice from a list: steps of one.
                        self.data(r, &[0u8; STREAMING_CONTROL_LEN])
                    }
                    GET_LEN => self.data(r, &(STREAMING_CONTROL_LEN as u16).to_le_bytes()),
                    // GET and SET supported.
                    GET_INFO => self.data(r, &[0x03]),
                    _ => self.stall(ERR_INVALID_REQUEST),
                }
            }
            INTF_CONTROL if entity == 0 && cs == VC_REQUEST_ERROR_CODE_CONTROL => {
                match r.request {
                    GET_CUR => {
                        let e = self.error;
                        let rep = self.data(r, &[e]);
                        self.error = e; // reading it does not clear it
                        rep
                    }
                    GET_INFO => {
                        let e = self.error;
                        let rep = self.data(r, &[0x01]);
                        self.error = e;
                        rep
                    }
                    _ => self.stall(ERR_INVALID_REQUEST),
                }
            }
            // No camera terminal or processing unit controls, no other selectors.
            _ => self.stall(ERR_INVALID_CONTROL),
        }
    }

    /// A DATA event (the data stage of the last SET_CUR). Returns the stream when the host
    /// committed one.
    pub fn data_stage(&mut self, b: &[u8]) -> Option<Committed> {
        let p = self.pending.take()?;
        let Some(want) = StreamingControl::decode(b) else {
            self.error = ERR_INVALID_REQUEST;
            return None;
        };
        let c = self.negotiate(&want);
        match p {
            Pending::Probe => {
                self.probe = c;
                None
            }
            Pending::Commit => {
                self.commit = Some(c);
                Some(self.committed_of(&c))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames() -> Vec<FrameSpec> {
        vec![
            FrameSpec {
                width: 1280,
                height: 720,
                intervals: vec![666_666, 333_333, 1_000_000],
                max_bytes: 460_800,
            },
            FrameSpec {
                width: 640,
                height: 480,
                intervals: vec![666_666, 333_333, 1_000_000],
                max_bytes: 153_600,
            },
        ]
    }

    fn get(c: &mut Controls, req: u8, cs: u8, len: u16) -> Vec<u8> {
        match c.setup(&CtrlRequest::streaming(req, cs, len)) {
            Reply::Data(d) => d,
            r => panic!("{r:?}"),
        }
    }

    fn set(c: &mut Controls, cs: u8, s: &StreamingControl, len: u16) -> Option<Committed> {
        assert_eq!(
            c.setup(&CtrlRequest::streaming(SET_CUR, cs, len)),
            Reply::Accept(len)
        );
        c.data_stage(&s.encode()[..usize::from(len).min(STREAMING_CONTROL_LEN)])
    }

    #[test]
    fn request_bytes_round_trip() {
        let r = CtrlRequest::streaming(GET_CUR, VS_PROBE_CONTROL, 34);
        assert_eq!(r.bytes(), [0xA1, 0x81, 0x00, 0x01, 0x01, 0x00, 0x22, 0x00]);
        assert_eq!(CtrlRequest::parse(&r.bytes()), Some(r));
        assert_eq!(CtrlRequest::parse(&[0; 7]), None);
    }

    #[test]
    fn streaming_control_layout() {
        let s = StreamingControl {
            hint: 1,
            format_index: 1,
            frame_index: 2,
            frame_interval: 333_333,
            max_video_frame_size: 153_600,
            max_payload_transfer_size: 1024,
            clock_frequency: CLOCK_HZ,
            framing_info: 3,
            preferred_version: 1,
            min_version: 1,
            max_version: 1,
            ..Default::default()
        };
        let b = s.encode();
        assert_eq!(&b[0..8], &[1, 0, 1, 2, 0x15, 0x16, 0x05, 0x00]);
        assert_eq!(
            &b[18..26],
            &[0x00, 0x58, 0x02, 0x00, 0x00, 0x04, 0x00, 0x00]
        );
        assert_eq!(&b[30..34], &[3, 1, 1, 1]);
        assert_eq!(StreamingControl::decode(&b), Some(s));
        // UVC 1.0 hosts send 26 bytes.
        let short = StreamingControl::decode(&b[..26]).unwrap();
        assert_eq!(short.frame_interval, 333_333);
        assert_eq!(short.clock_frequency, 0);
        assert_eq!(StreamingControl::decode(&b[..25]), None);
    }

    #[test]
    fn probe_defaults_and_limits() {
        let mut c = Controls::new(frames(), 1024);
        assert_eq!(get(&mut c, GET_INFO, VS_PROBE_CONTROL, 1), vec![3]);
        assert_eq!(get(&mut c, GET_LEN, VS_PROBE_CONTROL, 2), vec![34, 0]);
        let def = StreamingControl::decode(&get(&mut c, GET_DEF, VS_PROBE_CONTROL, 34)).unwrap();
        assert_eq!((def.format_index, def.frame_index), (1, 1));
        assert_eq!(def.frame_interval, 666_666);
        assert_eq!(def.max_video_frame_size, 460_800);
        assert_eq!(def.max_payload_transfer_size, 1024);
        let min = get(&mut c, GET_MIN, VS_PROBE_CONTROL, 34);
        assert_eq!(min, def.encode().to_vec());
        let max = StreamingControl::decode(&get(&mut c, GET_MAX, VS_PROBE_CONTROL, 34)).unwrap();
        assert_eq!((max.frame_index, max.frame_interval), (2, 333_333));
        // The current probe before any SET_CUR is the default; a 26-byte read is truncated, a
        // 48-byte one (UVC 1.5 hosts) padded.
        assert_eq!(
            get(&mut c, GET_CUR, VS_PROBE_CONTROL, 26),
            def.encode()[..26].to_vec()
        );
        let long = get(&mut c, GET_CUR, VS_PROBE_CONTROL, 48);
        assert_eq!(long.len(), 48);
        assert_eq!(&long[34..], &[0; 14]);
        assert_eq!(c.committed(), None);
        assert_eq!(c.stream().width, 1280);
    }

    #[test]
    fn probe_then_commit_negotiates_the_nearest_offer() {
        let mut c = Controls::new(frames(), 1024);
        // The host asks for frame 2 at 29.97 fps, with its own (wrong) limits.
        let want = StreamingControl {
            hint: 1,
            format_index: 1,
            frame_index: 2,
            frame_interval: 333_667,
            max_video_frame_size: 1,
            max_payload_transfer_size: 3072,
            ..Default::default()
        };
        assert_eq!(set(&mut c, VS_PROBE_CONTROL, &want, 34), None);
        let got = StreamingControl::decode(&get(&mut c, GET_CUR, VS_PROBE_CONTROL, 34)).unwrap();
        assert_eq!((got.format_index, got.frame_index), (1, 2));
        assert_eq!(got.frame_interval, 333_333, "nearest offered interval");
        assert_eq!(got.max_video_frame_size, 153_600);
        assert_eq!(got.max_payload_transfer_size, 1024);
        assert_eq!(got.hint, 1);
        // Commit what the probe said (26 bytes, as UVC 1.0 hosts do).
        let done = set(&mut c, VS_COMMIT_CONTROL, &got, 26).unwrap();
        assert_eq!(
            done,
            Committed {
                frame_index: 2,
                width: 640,
                height: 480,
                interval: 333_333,
                max_bytes: 153_600
            }
        );
        assert!((done.fps() - 30.0).abs() < 0.01);
        assert_eq!(c.committed(), Some(done));
        let cur = StreamingControl::decode(&get(&mut c, GET_CUR, VS_COMMIT_CONTROL, 34)).unwrap();
        assert_eq!(cur.frame_index, 2);
        // A host that comes back starts from the defaults.
        c.reset();
        assert_eq!(c.committed(), None);
        assert_eq!(c.stream().frame_index, 1);
    }

    #[test]
    fn out_of_range_choices_are_clamped() {
        let mut c = Controls::new(frames(), 1024);
        let want = StreamingControl {
            format_index: 7,
            frame_index: 9,
            frame_interval: 0,
            ..Default::default()
        };
        set(&mut c, VS_PROBE_CONTROL, &want, 34);
        let got = StreamingControl::decode(&get(&mut c, GET_CUR, VS_PROBE_CONTROL, 34)).unwrap();
        assert_eq!((got.format_index, got.frame_index), (1, 2));
        assert_eq!(got.frame_interval, 666_666, "0 asks for the default");
        let zero = StreamingControl {
            frame_index: 0,
            frame_interval: 10_000_000,
            ..Default::default()
        };
        set(&mut c, VS_PROBE_CONTROL, &zero, 34);
        let got = StreamingControl::decode(&get(&mut c, GET_CUR, VS_PROBE_CONTROL, 34)).unwrap();
        assert_eq!((got.frame_index, got.frame_interval), (1, 1_000_000));
    }

    #[test]
    fn a_data_stage_without_set_cur_or_too_short_changes_nothing() {
        let mut c = Controls::new(frames(), 1024);
        let before = c.stream();
        assert_eq!(c.data_stage(&[0; 34]), None);
        assert_eq!(c.stream(), before);
        c.setup(&CtrlRequest::streaming(SET_CUR, VS_COMMIT_CONTROL, 34));
        assert_eq!(c.data_stage(&[1, 2, 3]), None);
        assert_eq!(c.committed(), None);
        // A GET in between cancels the pending SET.
        c.setup(&CtrlRequest::streaming(SET_CUR, VS_COMMIT_CONTROL, 34));
        get(&mut c, GET_CUR, VS_PROBE_CONTROL, 34);
        assert_eq!(c.data_stage(&StreamingControl::default().encode()), None);
    }

    #[test]
    fn unsupported_requests_stall_and_set_the_error_code() {
        let mut c = Controls::new(frames(), 1024);
        // Brightness on the processing unit (entity 2): no controls here.
        let pu = CtrlRequest {
            request_type: 0xA1,
            request: GET_INFO,
            value: 0x02 << 8,
            index: (2 << 8) | u16::from(INTF_CONTROL),
            length: 1,
        };
        assert_eq!(c.setup(&pu), Reply::Stall);
        let err = CtrlRequest {
            request_type: 0xA1,
            request: GET_CUR,
            value: u16::from(VC_REQUEST_ERROR_CODE_CONTROL) << 8,
            index: u16::from(INTF_CONTROL),
            length: 1,
        };
        assert_eq!(c.setup(&err), Reply::Data(vec![ERR_INVALID_CONTROL]));
        // Reading the code again keeps it.
        assert_eq!(c.setup(&err), Reply::Data(vec![ERR_INVALID_CONTROL]));
        // An unknown request on probe.
        assert_eq!(
            c.setup(&CtrlRequest::streaming(0x04, VS_PROBE_CONTROL, 34)),
            Reply::Stall
        );
        assert_eq!(c.setup(&err), Reply::Data(vec![ERR_INVALID_REQUEST]));
        // A good request clears it.
        get(&mut c, GET_CUR, VS_PROBE_CONTROL, 34);
        assert_eq!(c.setup(&err), Reply::Data(vec![ERR_NONE]));
        // Other streaming selectors (still image, sync delay): stall.
        assert_eq!(
            c.setup(&CtrlRequest::streaming(GET_CUR, 0x05, 4)),
            Reply::Stall
        );
    }
}
