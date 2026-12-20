// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

use super::*;
use crate::video::jpeg::MjpegDecoder;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub(crate) const P720_420: &[u8] = include_bytes!("../fixtures/720p_420.jpg");
pub(crate) const P720_422: &[u8] = include_bytes!("../fixtures/720p_422.jpg");

/// How a fake decoder behaves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Mode {
    /// Decodes every frame (with the software decoder, into a padded YU12
    /// buffer like the Pi's).
    Works,
    /// `start` fails (component creation, e.g. too little GPU memory).
    StartFails,
    /// Takes input, never gives a picture.
    NeverOutputs,
    /// Works for this many frames, then gives nothing more.
    StallsAfter(u32),
    /// Works for this many frames, then every ioctl fails.
    ErrorsAfter(u32),
    /// Every picture carries the error flag.
    Flags,
    /// Sends a source change before the first picture.
    SourceChangeFirst,
    /// Gives no picture until this many JPEGs were queued (the Pi's
    /// decoder needs three at the start).
    NeedsQueued(u32),
}

#[derive(Default, Debug)]
pub(crate) struct Log {
    pub opens: u32,
    pub starts: u32,
    pub stops: u32,
    pub restarts: u32,
    pub queued: u32,
}

pub(crate) struct Fake {
    mode: Mode,
    log: Arc<Mutex<Log>>,
    layout: CaptureLayout,
    pending: VecDeque<(u64, Vec<u8>)>,
    source_change_sent: bool,
    decoded: u32,
    queued: u32,
    sw: MjpegDecoder,
}

pub(crate) fn layout_for(w: u32, h: u32) -> CaptureLayout {
    let stride = w.div_ceil(32) * 32;
    let height = h.div_ceil(16) * 16;
    CaptureLayout {
        fourcc: FourCc::YUV420,
        width: w,
        height,
        bytesperline: stride,
        sizeimage: stride * height * 3 / 2,
    }
}

/// `w`x`h` I420 into a YU12 buffer with the layout's stride and height.
fn pad(l: &CaptureLayout, i420: &[u8], w: usize, h: usize) -> Vec<u8> {
    let s = l.bytesperline as usize;
    let rows = l.height as usize;
    let mut b = vec![0u8; s * rows + 2 * (s / 2) * (rows / 2)];
    for r in 0..h {
        b[r * s..][..w].copy_from_slice(&i420[r * w..][..w]);
    }
    let (cw, ch) = (w / 2, h / 2);
    let ub = s * rows;
    let vb = ub + (s / 2) * (rows / 2);
    for r in 0..ch {
        b[ub + r * s / 2..][..cw].copy_from_slice(&i420[w * h + r * cw..][..cw]);
        b[vb + r * s / 2..][..cw].copy_from_slice(&i420[w * h + cw * ch + r * cw..][..cw]);
    }
    b
}

impl Fake {
    fn failing(&self) -> bool {
        matches!(self.mode, Mode::ErrorsAfter(n) if self.decoded >= n)
    }

    fn silent(&self) -> bool {
        match self.mode {
            Mode::NeverOutputs => true,
            Mode::StallsAfter(n) => self.decoded >= n,
            Mode::NeedsQueued(n) => self.queued < n,
            _ => false,
        }
    }
}

impl JpegM2m for Fake {
    fn start(&mut self, width: u32, height: u32, _max: u32) -> io::Result<CaptureLayout> {
        self.log.lock().unwrap().starts += 1;
        if self.mode == Mode::StartFails {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        self.layout = layout_for(width, height);
        Ok(self.layout)
    }

    fn queue_jpeg(&mut self, jpeg: &[u8], token: u64, _t: Duration) -> io::Result<bool> {
        if self.failing() {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        self.log.lock().unwrap().queued += 1;
        self.queued += 1;
        self.pending.push_back((token, jpeg.to_vec()));
        Ok(true)
    }

    fn wait_frame(&mut self, timeout: Duration, sink: &mut dyn FnMut(&[u8])) -> io::Result<Wait> {
        if self.failing() {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let silent = self.silent();
        if silent {
            std::thread::sleep(timeout.min(Duration::from_millis(20)));
            return Ok(Wait::Timeout);
        }
        if self.mode == Mode::SourceChangeFirst && !self.source_change_sent {
            self.source_change_sent = true;
            return Ok(Wait::SourceChange);
        }
        let Some((token, jpeg)) = self.pending.pop_front() else {
            return Ok(Wait::Timeout);
        };
        self.decoded += 1;
        let mut i420 = Vec::new();
        let d = self
            .sw
            .decode_i420(&jpeg, &mut i420)
            .expect("fixture decodes");
        let buf = pad(&self.layout, &i420, d.width as usize, d.height as usize);
        sink(&buf);
        Ok(Wait::Frame {
            token,
            error: self.mode == Mode::Flags,
        })
    }

    fn wait_ready_or(&mut self, timeout: Duration) -> io::Result<bool> {
        if self.failing() {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let ready = !self.silent()
            && (!self.pending.is_empty()
                || (self.mode == Mode::SourceChangeFirst && !self.source_change_sent));
        if !ready {
            std::thread::sleep(timeout.min(Duration::from_millis(20)));
        }
        Ok(ready)
    }

    fn restart_capture(&mut self) -> io::Result<CaptureLayout> {
        self.log.lock().unwrap().restarts += 1;
        Ok(self.layout)
    }

    fn stop(&mut self) {
        self.log.lock().unwrap().stops += 1;
    }
}

pub(crate) fn fake_opener(mode: Mode) -> (Opener, Arc<Mutex<Log>>) {
    let log = Arc::new(Mutex::new(Log::default()));
    let l = log.clone();
    let opener: Opener = Box::new(move || {
        l.lock().unwrap().opens += 1;
        Ok(Box::new(Fake {
            mode,
            log: l.clone(),
            layout: layout_for(32, 32),
            pending: VecDeque::new(),
            source_change_sent: false,
            decoded: 0,
            queued: 0,
            sw: MjpegDecoder::new(),
        }) as Box<dyn JpegM2m>)
    });
    (opener, log)
}

pub(crate) fn quick() -> HwConfig {
    HwConfig {
        first_timeout: Duration::from_millis(200),
        timeout: Duration::from_millis(100),
        max_flagged: 3,
        trace: false,
    }
}

fn software(jpeg: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    MjpegDecoder::new().decode_i420(jpeg, &mut v).unwrap();
    v
}

#[test]
fn decodes_through_a_padded_layout() {
    let (op, log) = fake_opener(Mode::Works);
    let mut d = HwJpegDecoder::new(quick(), op);
    let mut out = Vec::new();
    for jpeg in [P720_422, P720_420, P720_422] {
        match d.decode_i420(jpeg, &mut out) {
            HwResult::Ok(i) => assert_eq!((i.width, i.height), (1280, 720)),
            r => panic!("{r:?}"),
        }
        assert_eq!(out, software(jpeg));
    }
    // One configuration for one size.
    let l = log.lock().unwrap();
    assert_eq!((l.opens, l.starts, l.queued), (1, 1, 3));
    drop(l);
    drop(d);
    assert_eq!(log.lock().unwrap().stops, 1, "released on drop");
}

#[test]
fn odd_height_is_padded_to_16() {
    // 1080 rows: the Pi's buffer has 1088.
    let l = layout_for(1920, 1080);
    assert_eq!((l.height, l.bytesperline), (1088, 1920));
    let jpeg: &[u8] = include_bytes!("../fixtures/1080p_420.jpg");
    let (op, _) = fake_opener(Mode::Works);
    let mut d = HwJpegDecoder::new(quick(), op);
    let mut out = Vec::new();
    assert!(matches!(d.decode_i420(jpeg, &mut out), HwResult::Ok(_)));
    assert_eq!(out, software(jpeg));
}

#[test]
fn nv12_layout_is_converted() {
    let l = CaptureLayout {
        fourcc: FourCc::NV12,
        width: 4,
        height: 4,
        bytesperline: 8,
        sizeimage: 48,
    };
    let mut buf = vec![0u8; 8 * 4 + 8 * 2];
    for r in 0..4 {
        for x in 0..4 {
            buf[r * 8 + x] = (r * 4 + x) as u8;
        }
    }
    // UV rows: (100,200),(101,201) / (102,202),(103,203)
    for r in 0..2 {
        for x in 0..2 {
            buf[32 + r * 8 + 2 * x] = (100 + r * 2 + x) as u8;
            buf[32 + r * 8 + 2 * x + 1] = (200 + r * 2 + x) as u8;
        }
    }
    let mut out = Vec::new();
    copy_i420(&l, &buf, 4, 4, &mut out).unwrap();
    assert_eq!(&out[..16], &(0..16).collect::<Vec<u8>>()[..]);
    assert_eq!(&out[16..20], &[100, 101, 102, 103]);
    assert_eq!(&out[20..24], &[200, 201, 202, 203]);
    // A short buffer is refused, not read past.
    assert!(copy_i420(&l, &buf[..40], 4, 4, &mut out).is_err());
}

#[test]
fn broken_frames_are_the_frames_fault() {
    let (op, log) = fake_opener(Mode::Works);
    let mut d = HwJpegDecoder::new(quick(), op);
    let mut out = Vec::new();
    let cut = &P720_420[..P720_420.len() / 2];
    assert!(matches!(
        d.decode_i420(cut, &mut out),
        HwResult::Bad(JpegError::Incomplete)
    ));
    // Nothing was opened for it; the next good frame decodes.
    assert_eq!(log.lock().unwrap().opens, 0);
    assert!(matches!(d.decode_i420(P720_420, &mut out), HwResult::Ok(_)));
}

#[test]
fn start_failure_is_a_failure() {
    let (op, log) = fake_opener(Mode::StartFails);
    let mut d = HwJpegDecoder::new(quick(), op);
    let mut out = Vec::new();
    match d.decode_i420(P720_422, &mut out) {
        HwResult::Failed(HwError::Setup(_)) => {}
        r => panic!("{r:?}"),
    }
    assert_eq!(
        log.lock().unwrap().stops,
        1,
        "stopped after the failed start"
    );
}

#[test]
fn no_output_times_out_and_closes() {
    let (op, log) = fake_opener(Mode::NeverOutputs);
    let mut d = HwJpegDecoder::new(quick(), op);
    let mut out = Vec::new();
    let t = Instant::now();
    match d.decode_i420(P720_422, &mut out) {
        HwResult::Failed(HwError::Timeout(_)) => {}
        r => panic!("{r:?}"),
    }
    let e = t.elapsed();
    assert!(
        e >= Duration::from_millis(200) && e < Duration::from_secs(2),
        "{e:?}"
    );
    assert_eq!(log.lock().unwrap().stops, 1);
}

#[test]
fn stall_mid_stream_times_out_with_the_short_timeout() {
    let (op, _) = fake_opener(Mode::StallsAfter(3));
    let mut d = HwJpegDecoder::new(quick(), op);
    let mut out = Vec::new();
    for _ in 0..3 {
        assert!(matches!(d.decode_i420(P720_420, &mut out), HwResult::Ok(_)));
    }
    let t = Instant::now();
    assert!(matches!(
        d.decode_i420(P720_420, &mut out),
        HwResult::Failed(HwError::Timeout(_))
    ));
    let e = t.elapsed();
    assert!(
        e >= Duration::from_millis(100) && e < Duration::from_millis(1000),
        "{e:?}"
    );
}

#[test]
fn io_error_mid_stream_fails() {
    let (op, _) = fake_opener(Mode::ErrorsAfter(2));
    let mut d = HwJpegDecoder::new(quick(), op);
    let mut out = Vec::new();
    for _ in 0..2 {
        assert!(matches!(d.decode_i420(P720_420, &mut out), HwResult::Ok(_)));
    }
    assert!(matches!(
        d.decode_i420(P720_420, &mut out),
        HwResult::Failed(HwError::Io(_))
    ));
}

#[test]
fn flagged_pictures_fail_after_three_in_a_row() {
    let (op, _) = fake_opener(Mode::Flags);
    let mut d = HwJpegDecoder::new(quick(), op);
    let mut out = Vec::new();
    assert!(matches!(
        d.decode_i420(P720_420, &mut out),
        HwResult::Flagged
    ));
    assert!(matches!(
        d.decode_i420(P720_420, &mut out),
        HwResult::Flagged
    ));
    assert!(matches!(
        d.decode_i420(P720_420, &mut out),
        HwResult::Failed(HwError::Errors(3))
    ));
}

#[test]
fn source_change_restarts_capture() {
    let (op, log) = fake_opener(Mode::SourceChangeFirst);
    let mut d = HwJpegDecoder::new(quick(), op);
    let mut out = Vec::new();
    assert!(matches!(d.decode_i420(P720_422, &mut out), HwResult::Ok(_)));
    assert_eq!(out, software(P720_422));
    assert_eq!(log.lock().unwrap().restarts, 1);
}

#[test]
fn size_change_reconfigures() {
    let (op, log) = fake_opener(Mode::Works);
    let mut d = HwJpegDecoder::new(quick(), op);
    let mut out = Vec::new();
    let small: &[u8] = include_bytes!("../fixtures/small_444.jpg");
    assert!(matches!(d.decode_i420(P720_420, &mut out), HwResult::Ok(_)));
    let r = d.decode_i420(small, &mut out);
    assert!(matches!(r, HwResult::Ok(_) | HwResult::Bad(_)), "{r:?}");
    let l = log.lock().unwrap();
    if matches!(r, HwResult::Ok(_)) {
        assert_eq!((l.opens, l.stops), (2, 1));
    }
}

#[test]
fn missing_huffman_tables_are_inserted() {
    // Cut the DHT segments out, as some dongles send frames.
    let dht = crate::video::jpeg::STD_DHT;
    let at = P720_420
        .windows(dht.len())
        .position(|w| w == dht)
        .expect("fixture has the standard tables");
    let mut bare = P720_420.to_vec();
    bare.drain(at..at + dht.len());
    let (op, _) = fake_opener(Mode::Works);
    let mut d = HwJpegDecoder::new(quick(), op);
    let mut out = Vec::new();
    assert!(matches!(d.decode_i420(&bare, &mut out), HwResult::Ok(_)));
    assert_eq!(out, software(P720_420));
}

#[test]
fn input_buffer_size() {
    assert_eq!(input_size(20_000), 512 << 10);
    assert_eq!(input_size(722_146), 1_507_328); // 2x, rounded up to 64 KiB
    assert_eq!(input_size(100 << 20), 16 << 20);
}

#[test]
fn gpu_mem_from_revision_and_device_tree() {
    // Zero 2 W: 902120 (512 MB, new-style).
    assert_eq!(ram_mb_from_revision(0x902120), Some(512));
    assert_eq!(ram_mb_from_revision(0xa02082), Some(1024));
    assert_eq!(ram_mb_from_revision(0xc03111), Some(4096));
    assert_eq!(ram_mb_from_revision(0x000e), None, "old style");
    // memory@0 reg = <0 0x18000000>: 384 MB of ARM memory (gpu_mem=128).
    let reg = [0u8, 0, 0, 0, 0x18, 0, 0, 0];
    assert_eq!(arm_mem_from_reg(&reg, 1, 1), Some(384 << 20));
    // Two address cells, one size cell.
    let reg = [0u8, 0, 0, 0, 0, 0, 0, 0, 0x1d, 0, 0, 0];
    assert_eq!(arm_mem_from_reg(&reg, 2, 1), Some(464 << 20));
    assert_eq!(arm_mem_from_reg(&[0, 0], 1, 1), None);
}

#[test]
fn first_picture_is_primed_with_repeats() {
    let (op, log) = fake_opener(Mode::NeedsQueued(3));
    // The fake decodes the skipped pictures too (slow in a debug build).
    let cfg = HwConfig {
        first_timeout: Duration::from_secs(5),
        timeout: Duration::from_secs(5),
        ..quick()
    };
    let mut d = HwJpegDecoder::new(cfg, op);
    let mut out = Vec::new();
    // Frame 1 is queued three times; its first picture is returned.
    assert!(matches!(d.decode_i420(P720_422, &mut out), HwResult::Ok(_)));
    assert_eq!(out, software(P720_422));
    assert_eq!(log.lock().unwrap().queued, 3);
    // The two extra pictures are skipped; later frames go one at a time.
    for jpeg in [P720_420, P720_422, P720_420] {
        assert!(matches!(d.decode_i420(jpeg, &mut out), HwResult::Ok(_)));
        assert_eq!(out, software(jpeg));
    }
    assert_eq!(log.lock().unwrap().queued, 6);
}

#[test]
fn a_failure_is_remembered_for_the_process() {
    let e = select(DecoderChoice::Software, std::path::Path::new("/dev/null"))
        .err()
        .unwrap();
    assert!(e.contains("software"), "{e}");
    set_failed("timed out waiting for the decoded picture".into());
    // Not even opened again (the path does not exist).
    let e = select(
        DecoderChoice::Hardware,
        std::path::Path::new("/dev/unkvm-no-such-decoder"),
    )
    .err()
    .unwrap();
    assert!(e.contains("hardware decoder failed: timed out"), "{e}");
    let st = status();
    assert!(st.hw_failed);
    assert_eq!(
        st.decoder.as_deref(),
        Some("software (the hardware decoder failed)")
    );
}

#[test]
fn choosing_auto_or_hardware_again_forgets_a_failure() {
    // Other tests also record failures in the process-wide status: retry if one of them raced.
    let sw = DecoderSwitch::new(DecoderChoice::Software);
    assert_eq!(sw.get(), (DecoderChoice::Software, 0));
    let mut cleared = false;
    for _ in 0..50 {
        set_failed("timeout".into());
        sw.set(DecoderChoice::Auto);
        if !hw_failed() && status().note.is_none() {
            cleared = true;
            break;
        }
    }
    assert!(cleared);
    assert!(sw.get().1 >= 1);
    let g = sw.get().1;
    sw.set(DecoderChoice::Software);
    assert_eq!(sw.get(), (DecoderChoice::Software, g + 1));
    assert_eq!(DecoderChoice::Hardware.name(), "hardware");
}

#[test]
fn choice_parses() {
    assert_eq!(DecoderChoice::parse("auto").unwrap(), DecoderChoice::Auto);
    assert_eq!(
        DecoderChoice::parse("hardware").unwrap(),
        DecoderChoice::Hardware
    );
    assert_eq!(
        DecoderChoice::parse("software").unwrap(),
        DecoderChoice::Software
    );
    assert!(DecoderChoice::parse("gpu").is_err());
}

#[test]
fn decode_activity_is_recent_decodes_only() {
    use std::time::{Duration, Instant};
    let t0 = Instant::now();
    assert_eq!(decode_activity(None, t0), (false, None));
    assert_eq!(
        decode_activity(Some(t0), t0 + Duration::from_secs(1)),
        (true, Some(1000))
    );
    // MJPEG passthrough: nothing is decoded any more, the decoder is idle after the window
    // and the last figures keep their age.
    assert_eq!(
        decode_activity(Some(t0), t0 + Duration::from_secs(4)),
        (false, Some(4000))
    );
    assert_eq!(
        decode_activity(Some(t0), t0 + Duration::from_secs(180)),
        (false, Some(180_000))
    );
}
