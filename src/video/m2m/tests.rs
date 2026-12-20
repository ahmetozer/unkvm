// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The encoder's state machine against a fake M2M device that behaves like
//! the Pi's codec as far as the encoder can tell: controls, formats, two
//! queues, timestamps copied from input to output, IDR on start and on
//! FORCE_KEY_FRAME, SPS/PPS before IDRs while REPEAT_SEQ_HEADER is set.

use super::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const SPS: &[u8] = &[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f];
const PPS: &[u8] = &[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80];
const IDR: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84];
const P: &[u8] = &[0, 0, 0, 1, 0x41, 0x9a];

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Open,
    Ctrl(u32, i32),
    Coded(u32, u32, u32),
    EnumInput,
    Input(FourCc, u32, u32, u32),
    Stream(u32, u32),
    Queue(u32, u64),
    Drop,
}

/// Knobs and observations shared between the test and every fake device
/// the encoder opens.
struct World {
    calls: Vec<Call>,
    accepted: Vec<FourCc>,
    /// Controls that fail with EBUSY while streaming.
    busy_while_streaming: Vec<u32>,
    /// Padding the fake driver adds to lines and luma rows.
    pad_bpl: u32,
    pad_rows: u32,
    /// Put SPS/PPS in a buffer of their own before the IDR.
    separate_headers: bool,
    /// Ignore REPEAT_SEQ_HEADER on forced keyframes (no SPS/PPS).
    no_repeat_headers: bool,
    /// Emit a zero-timestamp garbage buffer before the first picture.
    garbage_first: bool,
    /// Produce no output for the next n frames.
    swallow: u32,
    /// The input queue never gives buffers back.
    stuck_input: bool,
    open_fails: bool,
    /// Every input frame as the device saw it (bytesused bytes).
    inputs: Vec<Vec<u8>>,
    /// Write a complete SPS for the coded size instead of the short [`SPS`].
    real_sps: Option<FirmwareLevel>,
    /// `V4L2_CID_MPEG_VIDEO_H264_LEVEL` fails with EINVAL.
    refuse_level: bool,
    /// STREAMON fails with ESRCH (what bcm2835-codec returns for the
    /// firmware's MMAL_MSG_STATUS_EINVAL) when the level control asked for
    /// less than this, like the Pi Zero 2 W did for 3.1 at 720p.
    streamon_fails_below: Option<u8>,
    /// STREAMON always fails with ESRCH.
    streamon_fails: bool,
    /// Controls the driver does not list (QUERYCTRL). The default is what
    /// the Pi's codec lacks among those the encoder sets.
    absent: Vec<u32>,
    /// Profile values the profile control refuses with EINVAL.
    refuse_profiles: Vec<i32>,
    /// Rows and columns the driver adds to the input size (alignment).
    align_pad: (u32, u32),
}

/// The level the fake firmware writes into its SPS.
#[derive(Debug, Clone, Copy)]
enum FirmwareLevel {
    /// The one set with the level control (4.0, the driver's default, if none).
    Honour,
    /// This one, whatever the control says.
    Always(u8),
}

impl Default for World {
    fn default() -> Self {
        Self {
            calls: Vec::new(),
            accepted: vec![FourCc::YUV420, FourCc::UYVY, FourCc::YUYV, FourCc::NV12],
            busy_while_streaming: Vec::new(),
            pad_bpl: 0,
            pad_rows: 0,
            separate_headers: false,
            no_repeat_headers: false,
            garbage_first: false,
            swallow: 0,
            stuck_input: false,
            open_fails: false,
            inputs: Vec::new(),
            real_sps: None,
            refuse_level: false,
            streamon_fails_below: None,
            streamon_fails: false,
            absent: vec![CID_GOP_SIZE, CID_PREPEND_SPSPPS_TO_IDR, CID_B_FRAMES],
            refuse_profiles: Vec::new(),
            align_pad: (0, 0),
        }
    }
}

type Shared = Arc<Mutex<World>>;

struct Fake {
    w: Shared,
    streaming: bool,
    layout: Option<InputLayout>,
    inbufs: Vec<Vec<u8>>,
    in_free: Vec<bool>,
    out: VecDeque<(u64, Vec<u8>)>,
    started: bool,
    force: bool,
    repeat: bool,
    gop: i32,
    since_key: i32,
    /// `level_idc` from the level control.
    level: Option<u8>,
    coded: (u32, u32),
}

impl Fake {
    fn w(&self) -> std::sync::MutexGuard<'_, World> {
        self.w.lock().unwrap()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.w().calls.push(Call::Drop);
    }
}

impl M2mDevice for Fake {
    fn set_control(&mut self, id: u32, value: i32) -> io::Result<()> {
        if self.streaming && self.w().busy_while_streaming.contains(&id) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        if id == CID_H264_LEVEL && self.w().refuse_level {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        if self.w().absent.contains(&id)
            || (id == CID_H264_PROFILE && self.w().refuse_profiles.contains(&value))
        {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        self.w().calls.push(Call::Ctrl(id, value));
        match id {
            CID_H264_LEVEL => {
                self.level = crate::video::h264::LEVELS
                    .iter()
                    .map(|l| l.level_idc)
                    .find(|&idc| crate::video::h264::v4l2_level(idc) == Some(value))
            }
            CID_FORCE_KEY_FRAME => self.force = true,
            CID_REPEAT_SEQ_HEADER => self.repeat = value != 0,
            CID_H264_I_PERIOD | CID_GOP_SIZE => self.gop = value,
            CID_PREPEND_SPSPPS_TO_IDR => self.repeat = value != 0,
            _ => {}
        }
        Ok(())
    }

    fn has_control(&mut self, id: u32) -> bool {
        !self.w().absent.contains(&id)
    }

    fn set_coded_format(&mut self, w: u32, h: u32, s: u32) -> io::Result<()> {
        self.coded = (w, h);
        self.w().calls.push(Call::Coded(w, h, s));
        Ok(())
    }

    fn input_formats(&mut self) -> io::Result<Vec<FourCc>> {
        let mut g = self.w();
        g.calls.push(Call::EnumInput);
        Ok(g.accepted.clone())
    }

    fn set_input_format(
        &mut self,
        fourcc: FourCc,
        width: u32,
        height: u32,
        fps: u32,
    ) -> io::Result<InputLayout> {
        let mut g = self.w.lock().unwrap();
        g.calls.push(Call::Input(fourcc, width, height, fps));
        let (width, height) = (width + g.align_pad.0, height + g.align_pad.1);
        let row = if fourcc == FourCc::YUV420 {
            width
        } else {
            width * 2
        };
        let bpl = row + g.pad_bpl;
        let rows = height + g.pad_rows;
        let sizeimage = if fourcc == FourCc::YUV420 {
            bpl * rows * 3 / 2
        } else {
            bpl * rows
        };
        let l = InputLayout {
            width,
            height,
            bytesperline: bpl,
            sizeimage,
        };
        self.layout = Some(l);
        Ok(l)
    }

    fn start_streaming(&mut self, i: u32, c: u32) -> io::Result<()> {
        self.w().calls.push(Call::Stream(i, c));
        let below = self.w().streamon_fails_below;
        if self.w().streamon_fails || below.is_some_and(|b| self.level.unwrap_or(40) < b) {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        let l = self.layout.expect("format set");
        self.inbufs = vec![vec![0; l.sizeimage as usize]; i as usize];
        self.in_free = vec![true; i as usize];
        self.streaming = true;
        Ok(())
    }

    fn free_input(&mut self, _: Duration) -> io::Result<Option<u32>> {
        assert!(self.streaming);
        if self.w().stuck_input {
            return Ok(None); // as if the full timeout elapsed
        }
        // The fake "encodes" at once, so queued buffers come back at once.
        self.in_free.iter_mut().for_each(|f| *f = true);
        Ok(self.in_free.iter().position(|f| *f).map(|i| i as u32))
    }

    fn write_input(
        &mut self,
        index: u32,
        f: &mut dyn FnMut(&mut [u8]) -> io::Result<usize>,
    ) -> io::Result<usize> {
        f(&mut self.inbufs[index as usize])
    }

    fn queue_input(&mut self, index: u32, bytesused: u32, token: u64) -> io::Result<()> {
        assert!(
            self.in_free[index as usize],
            "queued a buffer the driver owns"
        );
        self.in_free[index as usize] = false;
        let data = self.inbufs[index as usize][..bytesused as usize].to_vec();
        let mut g = self.w.lock().unwrap();
        g.calls.push(Call::Queue(index, token));
        g.inputs.push(data);
        if g.garbage_first && !self.started {
            self.out.push_back((0, vec![0xde, 0xad]));
        }
        if g.swallow > 0 {
            g.swallow -= 1;
            return Ok(());
        }
        let key = !self.started || self.force || (self.gop > 0 && self.since_key + 1 >= self.gop);
        let headers = key && (!self.started || (self.repeat && !g.no_repeat_headers));
        let mut hdr = Vec::new();
        if headers {
            match g.real_sps {
                None => hdr.extend_from_slice(SPS),
                Some(fw) => {
                    let level = match fw {
                        FirmwareLevel::Honour => self.level.unwrap_or(40),
                        FirmwareLevel::Always(l) => l,
                    };
                    let (w, h) = self.coded;
                    hdr.extend(crate::video::h264::tests::sps(
                        level,
                        u64::from(w.div_ceil(16)),
                        u64::from(h.div_ceil(16)),
                        1,
                        None,
                    ));
                }
            }
            hdr.extend_from_slice(PPS);
        }
        let pic = if key { IDR } else { P };
        if g.separate_headers && !hdr.is_empty() {
            self.out.push_back((token, hdr));
            self.out.push_back((token, pic.to_vec()));
        } else {
            hdr.extend_from_slice(pic);
            self.out.push_back((token, hdr));
        }
        self.started = true;
        self.force = false;
        self.since_key = if key { 0 } else { self.since_key + 1 };
        Ok(())
    }

    fn dequeue_output(&mut self, _: Duration, out: &mut Vec<u8>) -> io::Result<Option<OutBuf>> {
        Ok(self.out.pop_front().map(|(token, d)| {
            out.extend_from_slice(&d);
            OutBuf {
                token,
                error: false,
            }
        }))
    }
}

fn encoder(gop: u32) -> (M2mEncoder, Shared) {
    let w: Shared = Arc::new(Mutex::new(World::default()));
    let w2 = w.clone();
    let opener: Opener = Box::new(move |p: &Path| {
        assert_eq!(p, Path::new("/dev/video11"));
        let mut g = w2.lock().unwrap();
        if g.open_fails {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        g.calls.push(Call::Open);
        drop(g);
        Ok(Box::new(Fake {
            w: w2.clone(),
            streaming: false,
            layout: None,
            inbufs: Vec::new(),
            in_free: Vec::new(),
            out: VecDeque::new(),
            started: false,
            force: false,
            repeat: false,
            gop: 0,
            since_key: 0,
            level: None,
            coded: (0, 0),
        }) as Box<dyn M2mDevice>)
    });
    let e = M2mEncoder::with_opener(M2mConfig::new("/dev/video11", 4000, gop), opener);
    (e, w)
}

fn frame(format: PixelFormat, w: u32, h: u32, seed: u8) -> RawFrame {
    let len = format.frame_len(w, h).unwrap();
    RawFrame {
        format,
        width: w,
        height: h,
        captured_us: 1000 + u64::from(seed),
        data: Bytes::from(
            (0..len)
                .map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed))
                .collect::<Vec<_>>(),
        ),
    }
}

fn i420(seed: u8) -> RawFrame {
    frame(PixelFormat::I420, 64, 48, seed)
}

fn types(f: &EncodedFrame) -> Vec<u8> {
    nal_units(&f.data).iter().map(|n| n.kind).collect()
}

fn calls(w: &Shared) -> Vec<Call> {
    std::mem::take(&mut w.lock().unwrap().calls)
}

fn ctrls(c: &[Call]) -> Vec<(u32, i32)> {
    c.iter()
        .filter_map(|c| match c {
            Call::Ctrl(i, v) => Some((*i, *v)),
            _ => None,
        })
        .collect()
}

#[test]
fn control_ids_match_kernel_headers() {
    // Printed by a C program built against /usr/include/linux/videodev2.h.
    assert_eq!(CID_BITRATE, 0x0099_09cf);
    assert_eq!(CID_H264_I_PERIOD, 0x0099_0a66);
    assert_eq!(CID_H264_PROFILE, 0x0099_0a6b);
    assert_eq!(CID_H264_LEVEL, 0x0099_0a67);
    assert_eq!(CID_REPEAT_SEQ_HEADER, 0x0099_09e2);
    assert_eq!(CID_H264_MIN_QP, 0x0099_0a61);
    assert_eq!(CID_H264_MAX_QP, 0x0099_0a62);
    assert_eq!(CID_FORCE_KEY_FRAME, 0x0099_09e5);
    assert_eq!(H264_PROFILE_CONSTRAINED_BASELINE, 1);
    assert_eq!(H264_PROFILE_BASELINE, 0);
    // As listed by mtk-vcodec-enc's VIDIOC_QUERYCTRL.
    assert_eq!(CID_B_FRAMES, 0x0099_09ca);
    assert_eq!(CID_GOP_SIZE, 0x0099_09cb);
    assert_eq!(CID_PREPEND_SPSPPS_TO_IDR, 0x0099_0b84);
}

#[test]
fn configures_like_ustreamer_in_kernel_order() {
    let (mut e, w) = encoder(60);
    let out = e
        .encode(&frame(PixelFormat::Uyvy, 1280, 720, 1))
        .unwrap()
        .unwrap();
    let c = calls(&w);
    assert_eq!(c[0], Call::Open);
    assert_eq!(
        ctrls(&c),
        vec![
            (CID_BITRATE, 4_000_000),
            (CID_H264_PROFILE, 1),
            (CID_H264_I_PERIOD, 60),
            (CID_REPEAT_SEQ_HEADER, 1),
            (CID_H264_MIN_QP, 16),
            (CID_H264_MAX_QP, 32),
            // "auto": ustreamer's 4.0 is asked for; the SPS is relabelled.
            (CID_H264_LEVEL, 11),
        ]
    );
    let rest: Vec<_> = c.iter().filter(|c| !matches!(c, Call::Ctrl(..))).collect();
    assert_eq!(
        rest,
        vec![
            &Call::Open,
            &Call::Coded(1280, 720, CODED_SIZEIMAGE),
            &Call::EnumInput,
            &Call::Input(FourCc::UYVY, 1280, 720, 60),
            &Call::Stream(2, 2),
            &Call::Queue(0, 1),
        ]
    );
    assert!(out.key);
    assert_eq!(types(&out), vec![7, 8, 5]);
    assert_eq!((out.width, out.height, out.captured_us), (1280, 720, 1001));
    assert_eq!(out.codec, Codec::H264);

    // 1080p30: 4.0; 1440p: 5.0; 720p60: 3.2; above 5.1 asked as 5.1 (the driver's maximum).
    let a = LevelChoice::Auto;
    assert_eq!(h264_level(a, 1920, 1080, 30, 4000), Some((40, 11)));
    assert_eq!(h264_level(a, 2560, 1440, 30, 4000), Some((50, 14)));
    assert_eq!(h264_level(a, 1280, 720, 60, 4000), Some((32, 10)));
    assert_eq!(h264_level(a, 7680, 4320, 60, 4000), Some((51, 15)));
    assert_eq!(h264_level(LevelChoice::Encoder, 1280, 720, 30, 4000), None);
    assert_eq!(
        h264_level(LevelChoice::Fixed(40), 1280, 720, 30, 4000),
        Some((40, 11))
    );
    // Above 720p: 30 fps limit.
    assert_eq!((fps_limit(1280, 720), fps_limit(1920, 1080)), (60, 30));
}

/// What `mtk-vcodec-enc` (MediaTek SoC, Android 11 vendor kernel 4.14) lists and
/// refuses, from `unkvm video-formats /dev/video1` on the device.
fn mediatek(w: &Shared) {
    let mut g = w.lock().unwrap();
    g.refuse_profiles = vec![H264_PROFILE_CONSTRAINED_BASELINE];
    g.absent = vec![CID_REPEAT_SEQ_HEADER, CID_H264_MIN_QP];
    g.accepted = vec![FourCc::NV12, FourCc::YUV420];
    g.separate_headers = true;
}

#[test]
fn mediatek_gets_baseline_and_only_the_controls_it_lists() {
    let (mut e, w) = encoder(60);
    mediatek(&w);
    let out = e
        .encode(&frame(PixelFormat::I420, 1280, 720, 1))
        .unwrap()
        .unwrap();
    assert!(out.key);
    assert_eq!(types(&out), vec![7, 8, 5], "separate header buffer joined");
    assert_eq!(
        ctrls(&calls(&w)),
        vec![
            (CID_BITRATE, 4_000_000),
            // Constrained Baseline refused (not recorded), then Baseline.
            (CID_H264_PROFILE, 0),
            (CID_H264_I_PERIOD, 60),
            (CID_GOP_SIZE, 60),
            (CID_PREPEND_SPSPPS_TO_IDR, 1),
            (CID_B_FRAMES, 0),
            (CID_H264_MAX_QP, 32),
            (CID_H264_LEVEL, 11),
        ]
    );
    // Forced keyframes carry SPS/PPS through PREPEND_SPSPPS_TO_IDR.
    w.lock().unwrap().separate_headers = false;
    assert!(
        !e.encode(&frame(PixelFormat::I420, 1280, 720, 2))
            .unwrap()
            .unwrap()
            .key
    );
    e.force_keyframe();
    let k = e
        .encode(&frame(PixelFormat::I420, 1280, 720, 3))
        .unwrap()
        .unwrap();
    assert_eq!(types(&k), vec![7, 8, 5]);
    // A live GOP change goes to both controls, without a restart.
    calls(&w);
    e.set_gop(30);
    assert_eq!(
        ctrls(&calls(&w)),
        vec![(CID_H264_I_PERIOD, 30), (CID_GOP_SIZE, 30)]
    );
    assert_eq!(e.stats().configures, 1);
}

#[test]
fn no_baseline_profile_is_a_clear_error_and_no_profile_control_is_fine() {
    let (mut e, w) = encoder(0);
    w.lock().unwrap().refuse_profiles = vec![0, 1];
    let err = format!("{:#}", e.encode(&i420(0)).unwrap_err());
    assert!(
        err.contains("neither Constrained Baseline nor Baseline"),
        "{err}"
    );
    let (mut e, w) = encoder(0);
    w.lock().unwrap().absent.push(CID_H264_PROFILE);
    assert!(e.encode(&i420(0)).unwrap().unwrap().key);
    assert!(!ctrls(&calls(&w))
        .iter()
        .any(|(i, _)| *i == CID_H264_PROFILE));
}

#[test]
fn input_padded_to_alignment_is_accepted_and_copied_with_padding_rows() {
    let (mut e, w) = encoder(0);
    w.lock().unwrap().align_pad = (0, 8); // 1080 -> 1088, as MediaTek does
    let f = frame(PixelFormat::I420, 1920, 1080, 5);
    let out = e.encode(&f).unwrap().unwrap();
    assert_eq!((out.width, out.height), (1920, 1080));
    let g = w.lock().unwrap();
    let got = &g.inputs[0];
    assert_eq!(got.len(), 1920 * 1088 * 3 / 2);
    let (y, u) = (1920 * 1080, 960 * 540);
    assert_eq!(&got[..y], &f.data[..y]);
    // Cb after 1088 luma rows, Cr after 544 chroma rows.
    assert_eq!(&got[1920 * 1088..1920 * 1088 + u], &f.data[y..y + u]);
    let v = 1920 * 1088 + 960 * 544;
    assert_eq!(&got[v..v + u], &f.data[y + u..]);
    drop(g);
    // More than 15 rows of padding is a different size, not alignment.
    let (mut e, w) = encoder(0);
    w.lock().unwrap().align_pad = (0, 16);
    assert!(e.encode(&f).is_err());
}

#[test]
fn keyframe_then_deltas_and_gop() {
    let (mut e, _w) = encoder(3);
    let k: Vec<bool> = (0..7)
        .map(|i| e.encode(&i420(i)).unwrap().unwrap().key)
        .collect();
    assert_eq!(k, [true, false, false, true, false, false, true]);
    assert_eq!(e.stats().configures, 1);
}

#[test]
fn live_bitrate_and_gop_change_without_restart() {
    let (mut e, w) = encoder(0);
    e.encode(&i420(0)).unwrap();
    calls(&w);
    e.set_bitrate_kbps(500);
    e.set_bitrate_kbps(500); // unchanged: no second call
    e.set_gop(30);
    let f = e.encode(&i420(1)).unwrap().unwrap();
    assert!(!f.key, "a live change must not cost a keyframe");
    let c = calls(&w);
    assert_eq!(
        ctrls(&c),
        vec![(CID_BITRATE, 500_000), (CID_H264_I_PERIOD, 30)]
    );
    assert!(!c.contains(&Call::Open) && !c.contains(&Call::Drop));
    let s = e.stats();
    assert_eq!((s.live_changes, s.refused_changes, s.configures), (2, 0, 1));
    // Before the first frame nothing is open: values are applied at configure.
    let (mut e, w) = encoder(0);
    e.set_bitrate_kbps(8000);
    e.encode(&i420(0)).unwrap();
    assert!(ctrls(&calls(&w)).contains(&(CID_BITRATE, 8_000_000)));
    assert_eq!(e.stats().live_changes, 0);
}

#[test]
fn refused_live_change_restarts_with_keyframe() {
    let (mut e, w) = encoder(0);
    w.lock().unwrap().busy_while_streaming = vec![CID_BITRATE];
    e.encode(&i420(0)).unwrap();
    assert!(!e.encode(&i420(1)).unwrap().unwrap().key);
    calls(&w);
    e.set_bitrate_kbps(8000);
    let f = e.encode(&i420(2)).unwrap().unwrap();
    assert!(f.key, "first frame after the restart is a keyframe");
    assert_eq!(types(&f), vec![7, 8, 5]);
    let c = calls(&w);
    assert_eq!(&c[..2], &[Call::Drop, Call::Open]);
    assert!(ctrls(&c).contains(&(CID_BITRATE, 8_000_000)));
    let s = e.stats();
    assert_eq!((s.refused_changes, s.configures, s.live_changes), (1, 2, 0));
    // Same for GOP.
    w.lock().unwrap().busy_while_streaming = vec![CID_H264_I_PERIOD];
    e.set_gop(10);
    assert!(e.encode(&i420(3)).unwrap().unwrap().key);
    assert!(ctrls(&calls(&w)).contains(&(CID_H264_I_PERIOD, 10)));
    assert_eq!(e.stats().configures, 3);
}

#[test]
fn forced_keyframe_uses_the_control() {
    let (mut e, w) = encoder(0);
    e.encode(&i420(0)).unwrap();
    assert!(!e.encode(&i420(1)).unwrap().unwrap().key);
    calls(&w);
    e.force_keyframe();
    let f = e.encode(&i420(2)).unwrap().unwrap();
    assert!(f.key);
    assert_eq!(types(&f), vec![7, 8, 5]);
    let c = calls(&w);
    let ctl = c
        .iter()
        .position(|c| *c == Call::Ctrl(CID_FORCE_KEY_FRAME, 1))
        .expect("FORCE_KEY_FRAME set");
    let q = c.iter().position(|c| matches!(c, Call::Queue(..))).unwrap();
    assert!(ctl < q, "control must precede the frame: {c:?}");
    assert!(!e.encode(&i420(3)).unwrap().unwrap().key);
    // A keyframe requested before the first frame costs no control call.
    let (mut e, w) = encoder(0);
    e.force_keyframe();
    assert!(e.encode(&i420(0)).unwrap().unwrap().key);
    assert!(!ctrls(&calls(&w))
        .iter()
        .any(|(i, _)| *i == CID_FORCE_KEY_FRAME));
}

#[test]
fn refused_forced_keyframe_restarts() {
    let (mut e, w) = encoder(0);
    e.encode(&i420(0)).unwrap();
    w.lock().unwrap().busy_while_streaming = vec![CID_FORCE_KEY_FRAME];
    e.force_keyframe();
    assert!(
        e.encode(&i420(1)).unwrap().is_none(),
        "skipped while reopening"
    );
    w.lock().unwrap().busy_while_streaming.clear();
    assert!(e.encode(&i420(2)).unwrap().unwrap().key);
    assert_eq!(e.stats().configures, 2);
}

#[test]
fn sps_pps_added_when_the_driver_omits_them() {
    let (mut e, w) = encoder(0);
    w.lock().unwrap().no_repeat_headers = true;
    e.encode(&i420(0)).unwrap();
    e.encode(&i420(1)).unwrap();
    e.force_keyframe();
    let f = e.encode(&i420(2)).unwrap().unwrap();
    assert!(f.key);
    assert_eq!(types(&f), vec![7, 8, 5]);
    let mut want = SPS.to_vec();
    want.extend_from_slice(PPS);
    want.extend_from_slice(IDR);
    assert_eq!(&f.data[..], &want[..]);
}

#[test]
fn header_buffer_is_joined_to_its_picture() {
    let (mut e, w) = encoder(0);
    w.lock().unwrap().separate_headers = true;
    let f = e.encode(&i420(0)).unwrap().unwrap();
    assert!(f.key);
    assert_eq!(types(&f), vec![7, 8, 5]);
    assert_eq!(types(&e.encode(&i420(1)).unwrap().unwrap()), vec![1]);
}

#[test]
fn stale_and_garbage_buffers_are_dropped() {
    let (mut e, w) = encoder(0);
    w.lock().unwrap().garbage_first = true;
    let f = e.encode(&i420(0)).unwrap().unwrap();
    assert_eq!(types(&f), vec![7, 8, 5]);
    assert_eq!(e.stats().stale_buffers, 1);
}

#[test]
fn resolution_and_format_changes_reconfigure() {
    let (mut e, w) = encoder(0);
    e.encode(&frame(PixelFormat::Uyvy, 64, 48, 0)).unwrap();
    e.encode(&frame(PixelFormat::Uyvy, 64, 48, 1)).unwrap();
    calls(&w);
    // Placeholder (I420) between real frames, then a new size.
    let f = e
        .encode(&frame(PixelFormat::I420, 64, 48, 2))
        .unwrap()
        .unwrap();
    assert!(f.key);
    let c = calls(&w);
    assert_eq!(&c[..2], &[Call::Drop, Call::Open]);
    assert!(c.contains(&Call::Input(FourCc::YUV420, 64, 48, 60)));
    let f = e
        .encode(&frame(PixelFormat::Yuyv, 128, 96, 3))
        .unwrap()
        .unwrap();
    assert!(f.key && f.width == 128 && f.height == 96);
    assert!(calls(&w).contains(&Call::Input(FourCc::YUYV, 128, 96, 60)));
    assert_eq!(e.stats().configures, 3);
}

#[test]
fn unsupported_input_format_is_a_clear_error() {
    let (mut e, w) = encoder(0);
    w.lock().unwrap().accepted = vec![FourCc::NV12, FourCc::YUV420];
    let err = e
        .encode(&frame(PixelFormat::Uyvy, 64, 48, 0))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("does not accept UYVY") && err.contains("NV12, YU12"),
        "{err}"
    );
}

#[test]
fn missing_device_is_an_error() {
    let (mut e, w) = encoder(0);
    w.lock().unwrap().open_fails = true;
    let err = e.encode(&i420(0)).unwrap_err().to_string();
    assert!(
        err.contains("/dev/video11") && err.contains("open"),
        "{err}"
    );
}

#[test]
fn timeouts_skip_frames_then_fail() {
    let (mut e, w) = encoder(0);
    e.encode(&i420(0)).unwrap();
    // One lost picture: frame skipped, device reopened, next one is a keyframe.
    w.lock().unwrap().swallow = 1;
    assert!(e.encode(&i420(1)).unwrap().is_none());
    let f = e.encode(&i420(2)).unwrap().unwrap();
    assert!(f.key);
    let s = e.stats();
    assert_eq!((s.transient_failures, s.configures), (1, 2));
    // The output of the swallowed frame never shows up later as a wrong frame:
    // every input gets its own token.
    // An encoder that never answers: an error after three attempts.
    w.lock().unwrap().swallow = 100;
    assert!(e.encode(&i420(3)).unwrap().is_none());
    assert!(e.encode(&i420(4)).unwrap().is_none());
    let err = e.encode(&i420(5)).unwrap_err().to_string();
    assert!(err.contains("3 failures in a row"), "{err}");
}

#[test]
fn no_free_input_buffer_is_transient() {
    let (mut e, w) = encoder(0);
    e.encode(&i420(0)).unwrap();
    w.lock().unwrap().stuck_input = true;
    assert!(e.encode(&i420(1)).unwrap().is_none());
    w.lock().unwrap().stuck_input = false;
    assert!(e.encode(&i420(2)).unwrap().unwrap().key);
}

#[test]
fn input_copy_honours_stride_and_padded_luma_rows() {
    // 1080 -> 1088 rows and 32 bytes of line padding, as the Pi pads I420.
    for (fmt, pad_bpl, pad_rows) in [
        (PixelFormat::I420, 32, 8),
        (PixelFormat::I420, 0, 0),
        (PixelFormat::Uyvy, 64, 0),
        (PixelFormat::Yuyv, 0, 0),
    ] {
        let (mut e, w) = encoder(0);
        {
            let mut g = w.lock().unwrap();
            g.pad_bpl = pad_bpl;
            g.pad_rows = pad_rows;
        }
        let f = frame(fmt, 64, 40, 9);
        e.encode(&f).unwrap().unwrap();
        let got = w.lock().unwrap().inputs.pop().unwrap();
        let (wd, h) = (64usize, 40usize);
        match fmt {
            PixelFormat::I420 => {
                let s = wd + pad_bpl as usize;
                let rows = h + pad_rows as usize;
                assert_eq!(got.len(), s * rows * 3 / 2);
                for r in 0..h {
                    assert_eq!(&got[r * s..r * s + wd], &f.data[r * wd..(r + 1) * wd]);
                }
                let (cw, cs) = (wd / 2, s / 2);
                let u_src = wd * h;
                let v_src = u_src + cw * h / 2;
                let u_dst = s * rows;
                let v_dst = u_dst + cs * rows / 2;
                for r in 0..h / 2 {
                    assert_eq!(
                        &got[u_dst + r * cs..u_dst + r * cs + cw],
                        &f.data[u_src + r * cw..u_src + (r + 1) * cw],
                        "U row {r}"
                    );
                    assert_eq!(
                        &got[v_dst + r * cs..v_dst + r * cs + cw],
                        &f.data[v_src + r * cw..v_src + (r + 1) * cw],
                        "V row {r}"
                    );
                }
            }
            _ => {
                let s = wd * 2 + pad_bpl as usize;
                for r in 0..h {
                    assert_eq!(
                        &got[r * s..r * s + wd * 2],
                        &f.data[r * wd * 2..(r + 1) * wd * 2]
                    );
                }
            }
        }
    }
}

#[test]
fn input_copy_rejects_short_buffers() {
    let f = i420(0);
    let l = InputLayout {
        width: 64,
        height: 48,
        bytesperline: 64,
        sizeimage: 64 * 48 * 3 / 2,
    };
    let mut ok = vec![0u8; 64 * 48 * 3 / 2];
    assert_eq!(fill_input(&f, &l, &mut ok).unwrap(), ok.len());
    assert_eq!(&ok[..], &f.data[..]);
    let mut short = vec![0u8; 64 * 48 * 3 / 2 - 1];
    assert!(fill_input(&f, &l, &mut short).is_err());
}

#[test]
fn wrong_frame_length_is_rejected() {
    let (mut e, _) = encoder(0);
    let mut f = i420(0);
    f.data = f.data.slice(1..);
    assert!(e.encode(&f).is_err());
}

#[test]
fn nal_parser() {
    let mut d = vec![0, 0, 1, 0x67, 1, 2];
    d.extend_from_slice(&[0, 0, 0, 1, 0x68, 3]);
    d.extend_from_slice(&[0, 0, 0, 1, 0x65, 4, 0, 0, 3, 1]);
    let n = nal_units(&d);
    assert_eq!(n.iter().map(|n| n.kind).collect::<Vec<_>>(), vec![7, 8, 5]);
    assert_eq!(&d[n[0].start..n[0].end], &[0x67, 1, 2]);
    assert_eq!(&d[n[1].start..n[1].end], &[0x68, 3]);
    assert!(has_picture(&d));
    assert!(!has_picture(&d[..12]));
    assert!(nal_units(&[]).is_empty());
}

/// The real device layer against nodes that are not encoders.
#[test]
fn real_device_open_errors() {
    let e = device::RealM2m::open(Path::new("/dev/unkvm-no-such-encoder"))
        .err()
        .unwrap();
    assert_eq!(e.raw_os_error(), Some(libc::ENOENT));
    let e = device::RealM2m::open(Path::new("/dev/null")).err().unwrap();
    assert_eq!(e.raw_os_error(), Some(libc::ENOTTY));
    // The real encoder reports the open failure on the first frame.
    let mut enc = M2mEncoder::new(M2mConfig::new("/dev/unkvm-no-such-encoder", 1000, 0));
    let err = enc.encode(&i420(0)).unwrap_err().to_string();
    assert!(err.contains("open"), "{err}");
}

fn sps_level(out: &EncodedFrame) -> u8 {
    crate::video::h264::find_sps(&out.data).unwrap().level_idc
}

#[test]
fn level_control_is_honoured_for_720p_and_1080p() {
    let (mut e, w) = encoder(60);
    w.lock().unwrap().real_sps = Some(FirmwareLevel::Honour);
    let out = e
        .encode(&frame(PixelFormat::Yuyv, 1280, 720, 1))
        .unwrap()
        .unwrap();
    assert_eq!(sps_level(&out), 31);
    let out = e
        .encode(&frame(PixelFormat::Yuyv, 1920, 1080, 2))
        .unwrap()
        .unwrap();
    assert!(out.key);
    assert_eq!(sps_level(&out), 40);
    assert!(ctrls(&calls(&w)).contains(&(CID_H264_LEVEL, 11)));
}

#[test]
fn firmware_that_writes_4_0_at_720p_is_rewritten_to_3_1() {
    let (mut e, w) = encoder(2);
    w.lock().unwrap().real_sps = Some(FirmwareLevel::Always(40));
    for i in 0..4 {
        let out = e
            .encode(&frame(PixelFormat::Yuyv, 1280, 720, i))
            .unwrap()
            .unwrap();
        if out.key {
            assert_eq!(sps_level(&out), 31, "frame {i}");
        }
    }
    assert_eq!(e.guard.rewritten, 2);
    // 1080p at 4.0 is what is wanted there: untouched.
    let out = e
        .encode(&frame(PixelFormat::Yuyv, 1920, 1080, 9))
        .unwrap()
        .unwrap();
    assert_eq!(sps_level(&out), 40);
    assert_eq!(e.guard.rewritten, 2);
}

#[test]
fn refused_level_control_still_gives_a_3_1_stream_when_it_fits() {
    let (mut e, w) = encoder(60);
    {
        let mut g = w.lock().unwrap();
        g.refuse_level = true;
        g.real_sps = Some(FirmwareLevel::Honour);
    }
    let out = e
        .encode(&frame(PixelFormat::Yuyv, 1280, 720, 1))
        .unwrap()
        .unwrap();
    assert!(!ctrls(&calls(&w)).iter().any(|(i, _)| *i == CID_H264_LEVEL));
    assert_eq!(sps_level(&out), 31);
}

#[test]
fn level_left_to_the_driver_when_configured() {
    let (mut e, w) = encoder(60);
    e.cfg.level = LevelChoice::Encoder;
    w.lock().unwrap().real_sps = Some(FirmwareLevel::Honour);
    let out = e
        .encode(&frame(PixelFormat::Yuyv, 1280, 720, 1))
        .unwrap()
        .unwrap();
    assert!(!ctrls(&calls(&w)).iter().any(|(i, _)| *i == CID_H264_LEVEL));
    assert_eq!(sps_level(&out), 40);
}

fn level_ctrls(w: &Shared) -> Vec<i32> {
    ctrls(&calls(w))
        .into_iter()
        .filter(|(i, _)| *i == CID_H264_LEVEL)
        .map(|(_, v)| v)
        .collect()
}

#[test]
fn level_plan_per_choice() {
    use crate::video::h264::{fits, limits};
    let auto = level_plan(LevelChoice::Auto, 1280, 720, 30, 4000, false);
    assert_eq!(auto.request, Some((40, 11)));
    assert_eq!(auto.label, Some(31));
    assert!(!auto.is_unusual(1280, 720));
    // Above 1080p ustreamer asks for 5.1.
    let big = level_plan(LevelChoice::Auto, 2560, 1440, 30, 4000, false);
    assert_eq!((big.request, big.label), (Some((51, 15)), Some(50)));
    // "lowest" asks for the level of the rate the encoder is told: 1/60 up to 720p.
    let low = level_plan(LevelChoice::Lowest, 1280, 720, 30, 4000, false);
    assert_eq!((low.request, low.label), (Some((32, 10)), Some(31)));
    assert!(low.is_unusual(1280, 720));
    let low = level_plan(LevelChoice::Lowest, 1920, 1080, 30, 4000, false);
    assert_eq!(low.request, Some((40, 11)));
    assert!(!low.is_unusual(1920, 1080));
    // A fixed level is asked for as is; the fallback asks ustreamer's.
    let fixed = level_plan(LevelChoice::Fixed(31), 1280, 720, 30, 4000, false);
    assert_eq!((fixed.request, fixed.label), (Some((31, 9)), Some(31)));
    let fb = level_plan(LevelChoice::Fixed(31), 1280, 720, 30, 4000, true);
    assert_eq!((fb.request, fb.label), (Some((40, 11)), Some(31)));
    let fb = level_plan(LevelChoice::Lowest, 1280, 720, 30, 4000, true);
    assert_eq!(fb.request, Some((40, 11)));
    // "encoder": nothing asked, nothing relabelled, no fallback.
    let enc = level_plan(LevelChoice::Encoder, 1280, 720, 30, 4000, true);
    assert_eq!((enc.request, enc.label), (None, None));
    // Consistency: a computed request covers the frame interval the
    // hardware is given (the rate the firmware checks), for every size.
    // ("auto" asks ustreamer's level, as before f9fc39e, whatever the rate.)
    for (w, h) in [
        (640, 480),
        (1024, 768),
        (1280, 720),
        (1920, 1080),
        (2560, 1440),
    ] {
        for fps in [5, 30, 60] {
            let a = level_plan(LevelChoice::Auto, w, h, fps, 4000, false);
            assert_eq!(a.request, Some(ustreamer_level(w, h)));
            {
                let choice = LevelChoice::Lowest;
                let p = level_plan(choice, w, h, fps, 4000, false);
                let (idc, _) = p.request.unwrap();
                let told = fps.max(fps_limit(w, h));
                let ok = fits(
                    limits(idc).unwrap(),
                    u64::from(w.div_ceil(16)),
                    u64::from(h.div_ceil(16)),
                    told,
                    4000,
                    1,
                );
                // 5.1 is the driver's ceiling; nothing above can be asked.
                assert!(
                    ok || idc == 51,
                    "{choice:?} {w}x{h}@{fps}: {idc} at {told} fps"
                );
            }
        }
    }
}

#[test]
fn auto_asks_4_0_and_labels_720p30_as_3_1() {
    let (mut e, w) = encoder(60);
    w.lock().unwrap().real_sps = Some(FirmwareLevel::Honour);
    // The device's frame interval: 1/60 at 720p, as ustreamer.
    let out = e
        .encode(&frame(PixelFormat::Yuyv, 1280, 720, 1))
        .unwrap()
        .unwrap();
    let c = calls(&w);
    assert!(c.contains(&Call::Input(FourCc::YUYV, 1280, 720, 60)));
    assert!(ctrls(&c).contains(&(CID_H264_LEVEL, 11)));
    assert_eq!(sps_level(&out), 31);
    assert_eq!(e.guard.rewritten, 1);
    assert!(!e.stats().level_fallback);
    assert_eq!(e.note(), None);
}

#[test]
fn level_refused_at_streamon_falls_back_to_4_0_once_and_for_good() {
    let (mut e, w) = encoder(60);
    e.cfg.level = LevelChoice::Fixed(31);
    {
        let mut g = w.lock().unwrap();
        g.streamon_fails_below = Some(40);
        g.real_sps = Some(FirmwareLevel::Honour);
    }
    let out = e
        .encode(&frame(PixelFormat::Yuyv, 1280, 720, 1))
        .unwrap()
        .expect("a picture after the fallback");
    let c = calls(&w);
    // Asked 3.1, STREAMON refused, device torn down, reopened with 4.0.
    let seq: Vec<&Call> = c
        .iter()
        .filter(|c| {
            matches!(c, Call::Open | Call::Stream(..) | Call::Drop)
                || matches!(c, Call::Ctrl(id, _) if *id == CID_H264_LEVEL)
        })
        .collect();
    assert_eq!(
        seq,
        vec![
            &Call::Open,
            &Call::Ctrl(CID_H264_LEVEL, 9),
            &Call::Stream(2, 2),
            &Call::Drop,
            &Call::Open,
            &Call::Ctrl(CID_H264_LEVEL, 11),
            &Call::Stream(2, 2),
        ]
    );
    assert!(out.key);
    // The firmware wrote 4.0; the SPS is still relabelled to the 3.1 asked for.
    assert_eq!(sps_level(&out), 31);
    assert!(e.stats().level_fallback);
    assert!(e.note().unwrap().contains("refused to start"));
    // Later configurations (a new size, a restart) go straight to 4.0.
    e.encode(&frame(PixelFormat::Yuyv, 1920, 1080, 2)).unwrap();
    let out = e
        .encode(&frame(PixelFormat::Yuyv, 1280, 720, 3))
        .unwrap()
        .unwrap();
    assert_eq!(level_ctrls(&w), vec![11, 11]);
    assert_eq!(sps_level(&out), 31);
    assert_eq!(e.stats().configures, 3);
}

#[test]
fn lowest_asks_3_2_for_720p_and_falls_back_too() {
    let (mut e, w) = encoder(60);
    e.cfg.level = LevelChoice::Lowest;
    w.lock().unwrap().real_sps = Some(FirmwareLevel::Honour);
    let out = e
        .encode(&frame(PixelFormat::Yuyv, 1280, 720, 1))
        .unwrap()
        .unwrap();
    assert_eq!(level_ctrls(&w), vec![10]);
    // The firmware wrote 3.2; it fits 3.1 at 30 fps, so labelled 3.1.
    assert_eq!(sps_level(&out), 31);
    // A firmware that wants 4.0: fallback.
    let (mut e, w) = encoder(60);
    e.cfg.level = LevelChoice::Lowest;
    w.lock().unwrap().streamon_fails_below = Some(40);
    assert!(e
        .encode(&frame(PixelFormat::Yuyv, 1280, 720, 1))
        .unwrap()
        .is_some());
    assert_eq!(level_ctrls(&w), vec![10, 11]);
    assert!(e.stats().level_fallback);
}

#[test]
fn an_encoder_that_never_starts_is_an_error_each_time() {
    // Auto asks ustreamer's level already: no second attempt.
    let (mut e, w) = encoder(60);
    w.lock().unwrap().streamon_fails = true;
    let err = format!(
        "{:#}",
        e.encode(&frame(PixelFormat::Yuyv, 1280, 720, 1))
            .unwrap_err()
    );
    assert!(
        err.contains("start streaming") && err.contains("os error 3"),
        "{err}"
    );
    assert_eq!(level_ctrls(&w), vec![11]);
    assert!(!e.stats().level_fallback);
    // The next frame tries again (the pipeline decides when).
    assert!(e.encode(&frame(PixelFormat::Yuyv, 1280, 720, 2)).is_err());
    assert_eq!(level_ctrls(&w), vec![11]);
    // A fixed level: one fallback attempt, then the error.
    let (mut e, w) = encoder(60);
    e.cfg.level = LevelChoice::Fixed(31);
    w.lock().unwrap().streamon_fails = true;
    assert!(e.encode(&frame(PixelFormat::Yuyv, 1280, 720, 1)).is_err());
    assert_eq!(level_ctrls(&w), vec![9, 11]);
    assert!(e.stats().level_fallback);
    assert!(e.encode(&frame(PixelFormat::Yuyv, 1280, 720, 2)).is_err());
    assert_eq!(level_ctrls(&w), vec![11]);
}

#[test]
fn a_source_faster_than_video_fps_is_not_labelled_below_its_rate() {
    let (mut e, w) = encoder(30);
    w.lock().unwrap().real_sps = Some(FirmwareLevel::Always(40));
    // video.fps = 30 but frames arrive at 60 fps: 720p60 does not fit 3.1.
    let mut last = None;
    for i in 0..121u64 {
        let mut f = frame(PixelFormat::Yuyv, 1280, 720, 0);
        f.captured_us = 1_000_000 + i * 16_667;
        let out = e.encode(&f).unwrap().unwrap();
        if out.key {
            last = Some(sps_level(&out));
        }
    }
    assert_eq!(e.stream_fps(), 60);
    assert_eq!(last, Some(40), "keyframes after the measurement keep 4.0");
}

#[test]
fn a_level_that_starts_but_never_produces_a_picture_falls_back_too() {
    let (mut e, w) = encoder(60);
    e.cfg.level = LevelChoice::Fixed(31);
    w.lock().unwrap().swallow = 3;
    for i in 0..3 {
        assert!(e.encode(&i420(i)).unwrap().is_none(), "frame {i}");
    }
    assert!(e.stats().level_fallback);
    let out = e.encode(&i420(3)).unwrap().unwrap();
    assert!(out.key);
    assert_eq!(level_ctrls(&w), vec![9, 9, 9, 11]);
    // Once a picture came, later timeouts are ordinary transient failures.
    let (mut e, w) = encoder(60);
    e.cfg.level = LevelChoice::Fixed(31);
    e.encode(&i420(0)).unwrap().unwrap();
    w.lock().unwrap().swallow = 3;
    assert!(e.encode(&i420(1)).unwrap().is_none());
    assert!(e.encode(&i420(2)).unwrap().is_none());
    assert!(e.encode(&i420(3)).is_err());
    assert!(!e.stats().level_fallback);
}
