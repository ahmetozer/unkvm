// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! MJPEG decode on the Raspberry Pi's video decoder: `bcm2835-codec`, a
//! stateful V4L2 memory-to-memory decoder at `/dev/video10` (MJPG in, YU12
//! out), the VideoCore `ril.video_decode` component behind it.
//!
//! # The ioctl sequence and why
//!
//! From the driver source (raspberrypi/linux rpi-6.6.y,
//! `drivers/staging/vc04_services/bcm2835-codec/bcm2835-v4l2-codec.c`):
//!
//! - `VIDIOC_S_FMT` on the OUTPUT (compressed) queue with a width and height
//!   copies that size to the CAPTURE queue (height aligned to 16); the
//!   comment there says GStreamer neither handles `V4L2_EVENT_SOURCE_CHANGE`
//!   nor sets a capture size, so the decoder must work without the event.
//! - A `V4L2_EVENT_SOURCE_CHANGE` is queued only when the firmware sends an
//!   MMAL `FORMAT_CHANGED` event. With the size already right it may never
//!   come. `v4l2-ctl`'s stateful decode loop waits for that event before it
//!   sets up the CAPTURE queue, so with a known size it decodes nothing
//!   (seen on the Zero 2 W: input consumed, no event, no frame).
//! - The component is created at the first `VIDIOC_REQBUFS` (`queue_setup`);
//!   this is where too little GPU memory shows ("failed to create component
//!   ril.video_decode (Not enough GPU mem?)", `REQBUFS` fails with `EINVAL`).
//! - `STREAMON` on OUTPUT also enables the MMAL output port; `STREAMON` on
//!   CAPTURE later re-enables it with buffers. Both queues are "buffered"
//!   (`v4l2_m2m_set_src/dst_buffered`), so input and output are sent to the
//!   VPU independently.
//!
//! So this follows ffmpeg's `v4l2_m2m_dec.c` (`v4l2_try_start`): set both
//! formats, request and map both queues, `STREAMON` OUTPUT, queue every
//! CAPTURE buffer and `STREAMON` CAPTURE at once; a source change, if one
//! comes, is handled when it comes (`STREAMOFF` CAPTURE, `G_FMT`, buffers
//! again). Every wait is a `poll` with a timeout.
//!
//! [`HwJpegDecoder`] keeps the queues in lock step like the H.264 encoder
//! does: one JPEG in, wait (bounded) for the picture with the same
//! timestamp, copy it out as tightly packed I420. The device is reached
//! through [`JpegM2m`] so tests can use a fake.
//!
//! # GPU memory
//!
//! With `gpu_mem=48` on a Zero 2 W the component could not be created and
//! the failure left the firmware's media service hung: the H.264 encoder
//! failed too until a reboot. [`gpu_mem_mb`] reads the GPU's share of the
//! RAM without talking to the firmware, and `video.jpeg_decoder = "auto"`
//! does not open the decoder below [`AUTO_MIN_GPU_MEM_MB`].

pub mod device;
pub mod probe;
#[cfg(test)]
pub(crate) mod tests;

use super::jpeg::{self, Decoded, JpegError};
use super::v4l2::FourCc;
use std::io;
use std::time::{Duration, Instant};

/// `video.jpeg_decoder = "auto"` uses the hardware decoder only with at
/// least this much GPU memory (`gpu_mem` in config.txt). 128 is the value
/// it was seen to work with on a Zero 2 W; 48 broke it (and the encoder).
pub const AUTO_MIN_GPU_MEM_MB: u32 = 128;

/// How the decoder laid out a picture on its CAPTURE queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureLayout {
    pub fourcc: FourCc,
    /// Buffer size in pixels (the height is aligned, to 16 on the Pi).
    pub width: u32,
    pub height: u32,
    /// Luma line stride in bytes.
    pub bytesperline: u32,
    pub sizeimage: u32,
}

/// What a bounded wait for a decoded picture produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// A picture; its bytes went to the sink. `token` is the timestamp of
    /// the JPEG it came from; `error` is `V4L2_BUF_FLAG_ERROR`.
    Frame {
        token: u64,
        error: bool,
    },
    /// `V4L2_EVENT_SOURCE_CHANGE`, or the end of the capture queue
    /// (`EPIPE`): the capture queue must be set up again.
    SourceChange,
    Timeout,
}

/// The device operations the decoder needs. [`device::RealJpegM2m`]
/// implements them with V4L2 ioctls.
pub trait JpegM2m: Send {
    /// Set both formats for a `width`x`height` JPEG with up to `max_jpeg`
    /// bytes, request buffers (the firmware component is created here),
    /// start both queues. Returns the capture layout.
    fn start(&mut self, width: u32, height: u32, max_jpeg: u32) -> io::Result<CaptureLayout>;
    /// Queue one JPEG with `token` as its timestamp. `Ok(false)`: no input
    /// buffer came free within `timeout`.
    fn queue_jpeg(&mut self, jpeg: &[u8], token: u64, timeout: Duration) -> io::Result<bool>;
    /// Wait up to `timeout` for a decoded picture; its bytes (the whole
    /// used part of the buffer) are passed to `sink` before the buffer goes
    /// back to the driver.
    fn wait_frame(&mut self, timeout: Duration, sink: &mut dyn FnMut(&[u8])) -> io::Result<Wait>;
    /// After [`Wait::SourceChange`]: stop the capture queue, read its new
    /// format, map buffers again and restart it.
    fn restart_capture(&mut self) -> io::Result<CaptureLayout>;
    /// Stop both queues and free the buffers (the device stays open).
    fn stop(&mut self);
    /// Wait up to `timeout` until a picture or an event can be taken;
    /// takes nothing.
    fn wait_ready_or(&mut self, timeout: Duration) -> io::Result<bool>;
    /// Where the pictures live, for logs.
    fn capture_mem(&self) -> &'static str {
        ""
    }
    /// Counters for a failure report (input buffers returned, events).
    fn debug_state(&mut self) -> String {
        String::new()
    }
}

/// Queue the first JPEG again after this long without a picture...
const PRIME_INTERVAL: Duration = Duration::from_millis(60);
/// ... at most this many times.
const MAX_PRIMES: u32 = 4;

/// Opens the device; called again after a size change.
pub type Opener = Box<dyn FnMut() -> io::Result<Box<dyn JpegM2m>> + Send>;

/// Why the hardware decoder could not decode a frame. Unlike a
/// [`JpegError`] this is the decoder's fault, not the frame's, and the
/// caller falls back to software.
#[derive(Debug)]
pub enum HwError {
    /// Opening or configuring the device failed.
    Setup(io::Error),
    /// An ioctl failed while streaming.
    Io(io::Error),
    /// No picture within the timeout.
    Timeout(&'static str),
    /// The picture came in a layout this code does not handle.
    Layout(String),
    /// The decoder flagged pictures as broken several times in a row.
    Errors(u32),
}

impl std::fmt::Display for HwError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HwError::Setup(e) => write!(f, "setup failed: {e}"),
            HwError::Io(e) => write!(f, "{e}"),
            HwError::Timeout(what) => write!(f, "timed out waiting for {what}"),
            HwError::Layout(s) => write!(f, "{s}"),
            HwError::Errors(n) => write!(f, "{n} pictures in a row flagged as broken"),
        }
    }
}

/// One frame's outcome.
#[derive(Debug)]
pub enum HwResult {
    Ok(Decoded),
    /// The frame itself is broken (same as the software decoder's verdict);
    /// the decoder is fine.
    Bad(JpegError),
    /// The decoder flagged this picture; decode it in software.
    Flagged,
    /// The decoder failed; do not use it again.
    Failed(HwError),
}

#[derive(Debug, Clone, Copy)]
pub struct HwConfig {
    /// Longest wait for the first picture after (re)configuring; the
    /// firmware sets itself up then.
    pub first_timeout: Duration,
    /// Longest wait for a picture while streaming (a stall).
    pub timeout: Duration,
    /// Flagged pictures in a row before the decoder counts as failed.
    pub max_flagged: u32,
    /// Print each step to stderr (the `hw-jpeg-test` command).
    pub trace: bool,
}

impl Default for HwConfig {
    fn default() -> Self {
        Self {
            first_timeout: Duration::from_millis(1500),
            timeout: Duration::from_millis(300),
            max_flagged: 3,
            trace: false,
        }
    }
}

struct Active {
    dev: Box<dyn JpegM2m>,
    /// JPEG size this configuration is for.
    size: (u32, u32),
    max_jpeg: u32,
    layout: CaptureLayout,
    /// No picture yet since configuring.
    fresh: bool,
}

pub struct HwJpegDecoder {
    cfg: HwConfig,
    opener: Opener,
    active: Option<Active>,
    next_token: u64,
    flagged_in_row: u32,
    /// Device configurations so far.
    pub configures: u32,
    /// Last capture layout (for the test command's report).
    pub last_layout: Option<CaptureLayout>,
}

/// Input buffer size for a JPEG of `len` bytes: room for frames that grow
/// when the picture gets busy, and at least the driver's 512 KiB.
pub(crate) fn input_size(len: usize) -> u32 {
    let want = (len as u64 * 2).max(512 << 10);
    (want.div_ceil(64 << 10) * (64 << 10)).min(16 << 20) as u32
}

impl HwJpegDecoder {
    pub fn new(cfg: HwConfig, opener: Opener) -> Self {
        Self {
            cfg,
            opener,
            active: None,
            next_token: 1,
            flagged_in_row: 0,
            configures: 0,
            last_layout: None,
        }
    }

    /// Where the decoded pictures live ("" before the first frame).
    pub fn capture_mem(&self) -> &'static str {
        self.active.as_ref().map_or("", |a| a.dev.capture_mem())
    }

    pub fn set_trace(&mut self, on: bool) {
        self.cfg.trace = on;
    }

    fn trace(&self, msg: impl FnOnce() -> String) {
        if self.cfg.trace {
            eprintln!("hw-jpeg: {}", msg());
        }
    }

    /// Close the device (stop both queues first).
    pub fn close(&mut self) {
        if let Some(mut a) = self.active.take() {
            self.trace(|| "STREAMOFF both queues, free buffers, close".into());
            a.dev.stop();
        }
    }

    fn ensure(&mut self, w: u32, h: u32, len: usize) -> Result<(), HwError> {
        if let Some(a) = &self.active {
            if a.size == (w, h) && len as u64 <= u64::from(a.max_jpeg) {
                return Ok(());
            }
            self.trace(|| format!("reconfigure for {w}x{h}, {len} bytes"));
            self.close();
        }
        let max_jpeg = input_size(len);
        self.trace(|| "open device".into());
        let mut dev = (self.opener)().map_err(HwError::Setup)?;
        self.trace(|| {
            format!(
                "S_FMT OUTPUT MJPG {w}x{h} sizeimage {max_jpeg}, S_FMT CAPTURE YU12, \
                 REQBUFS (creates the firmware component), STREAMON OUTPUT, QBUF all CAPTURE, \
                 STREAMON CAPTURE"
            )
        });
        let layout = match dev.start(w, h, max_jpeg) {
            Ok(l) => l,
            Err(e) => {
                dev.stop();
                return Err(HwError::Setup(e));
            }
        };
        self.trace(|| format!("capture format {layout:?}"));
        // A layout too small for the picture is fine until the first
        // picture: the firmware may announce the size with a source change.
        self.configures += 1;
        self.last_layout = Some(layout);
        self.active = Some(Active {
            dev,
            size: (w, h),
            max_jpeg,
            layout,
            fresh: true,
        });
        Ok(())
    }

    /// Decode `jpeg` into `out` as tightly packed I420 of the picture's size
    /// rounded down to even. On [`HwResult::Failed`] the device is closed.
    pub fn decode_i420(&mut self, jpeg: &[u8], out: &mut Vec<u8>) -> HwResult {
        let t0 = Instant::now();
        if !jpeg::is_complete(jpeg) {
            return HwResult::Bad(JpegError::Incomplete);
        }
        let Some((w, h)) = jpeg::dimensions(jpeg) else {
            return HwResult::Bad(JpegError::Corrupt("no frame header".into()));
        };
        if w < 32 || h < 32 || w > 1920 || h > 1920 {
            // The codec's limits (MIN_W/H 32, MAX_W/H_CODEC 1920).
            return HwResult::Bad(JpegError::Unsupported(format!(
                "picture size {w}x{h} (the hardware decoder takes 32 to 1920)"
            )));
        }
        // Some dongles leave the Huffman tables out; the firmware needs them.
        let data = jpeg::with_tables(jpeg);
        match self.run(&data, w, h, out, t0) {
            Ok(r) => r,
            Err(e) => {
                self.close();
                HwResult::Failed(e)
            }
        }
    }

    fn run(
        &mut self,
        data: &[u8],
        w: u32,
        h: u32,
        out: &mut Vec<u8>,
        t0: Instant,
    ) -> Result<HwResult, HwError> {
        self.ensure(w, h, data.len())?;
        let first_token = self.next_token;
        let mut token = first_token;
        self.next_token += 1;
        let cfg = self.cfg;
        let a = self.active.as_mut().expect("ensured");
        let timeout = if a.fresh {
            cfg.first_timeout
        } else {
            cfg.timeout
        };
        let deadline = Instant::now() + timeout;
        if cfg.trace {
            eprintln!("hw-jpeg: QBUF OUTPUT {} bytes, token {token}", data.len());
        }
        if !a
            .dev
            .queue_jpeg(data, token, timeout)
            .map_err(HwError::Io)?
        {
            return Err(HwError::Timeout("a free input buffer"));
        }
        let (ew, eh) = (w & !1, h & !1);
        let mut primes = 0;
        loop {
            // A fresh decoder gives its first picture only once more JPEGs
            // are queued (seen on the Zero 2 W: never with one, at once
            // with three). Queue the same JPEG again until a picture comes;
            // the extra pictures are dropped as older ones later.
            let left = if a.fresh && primes < MAX_PRIMES {
                if a.dev.wait_ready_or(PRIME_INTERVAL).map_err(HwError::Io)? {
                    deadline.saturating_duration_since(Instant::now())
                } else {
                    primes += 1;
                    token = self.next_token;
                    self.next_token += 1;
                    if cfg.trace {
                        eprintln!(
                            "hw-jpeg: no picture yet: QBUF the same JPEG again, token {token}"
                        );
                    }
                    if !a
                        .dev
                        .queue_jpeg(data, token, timeout)
                        .map_err(HwError::Io)?
                    {
                        return Err(HwError::Timeout("a free input buffer"));
                    }
                    continue;
                }
            } else {
                deadline.saturating_duration_since(Instant::now())
            };
            if left.is_zero() {
                if cfg.trace {
                    eprintln!("hw-jpeg: timeout; device state: {}", a.dev.debug_state());
                }
                return Err(HwError::Timeout("the decoded picture"));
            }
            let layout = a.layout;
            let mut copied: Option<Result<(), String>> = None;
            // (picture ready, copy) durations.
            let mut copy_time = None;
            let r = a
                .dev
                .wait_frame(left, &mut |buf| {
                    let c0 = Instant::now();
                    copied = Some(copy_i420(&layout, buf, ew, eh, out));
                    copy_time = Some((c0 - t0, c0.elapsed()));
                })
                .map_err(HwError::Io)?;
            match r {
                Wait::Timeout => {}
                Wait::SourceChange => {
                    if cfg.trace {
                        eprintln!("hw-jpeg: SOURCE_CHANGE: restart the capture queue");
                    }
                    let l = a.dev.restart_capture().map_err(HwError::Io)?;
                    if cfg.trace {
                        eprintln!("hw-jpeg: capture format now {l:?}");
                    }
                    check_layout(&l, w, h)?;
                    a.layout = l;
                    self.last_layout = Some(l);
                }
                Wait::Frame { token: t, error } => {
                    if cfg.trace {
                        eprintln!(
                            "hw-jpeg: DQBUF CAPTURE token {t}{} after {:.2} ms",
                            if error { " (error flag)" } else { "" },
                            t0.elapsed().as_secs_f64() * 1000.0
                        );
                    }
                    if t < first_token || t > token {
                        continue; // an older frame's picture
                    }
                    a.fresh = false;
                    if error {
                        self.flagged_in_row += 1;
                        if self.flagged_in_row >= cfg.max_flagged {
                            return Err(HwError::Errors(self.flagged_in_row));
                        }
                        return Ok(HwResult::Flagged);
                    }
                    check_layout(&a.layout, w, h)?;
                    match copied {
                        Some(Ok(())) => {}
                        Some(Err(e)) => return Err(HwError::Layout(e)),
                        None => return Err(HwError::Layout("empty picture".into())),
                    }
                    self.flagged_in_row = 0;
                    return Ok(HwResult::Ok(Decoded {
                        width: ew,
                        height: eh,
                        // Until the picture was there, and the copy out of
                        // the driver's buffer.
                        decode_us: copy_time.map_or(0, |(d, _)| d.as_micros() as u32),
                        convert_us: copy_time.map_or(0, |(_, c)| c.as_micros() as u32),
                    }));
                }
            }
        }
    }
}

impl Drop for HwJpegDecoder {
    fn drop(&mut self) {
        self.close();
    }
}

fn check_layout(l: &CaptureLayout, w: u32, h: u32) -> Result<(), HwError> {
    let ok_fmt = l.fourcc == FourCc::YUV420 || l.fourcc == FourCc::NV12 || l.fourcc == NC12;
    // NC12's bytesperline is a column height in lines.
    let stride_ok = if l.fourcc == NC12 {
        l.bytesperline >= l.height + l.height / 2
    } else {
        l.bytesperline >= (w & !1)
    };
    if !ok_fmt || l.width < (w & !1) || l.height < (h & !1) || !stride_ok {
        return Err(HwError::Layout(format!(
            "decoder gives {} {}x{} (stride {}) for a {w}x{h} JPEG",
            l.fourcc, l.width, l.height, l.bytesperline
        )));
    }
    Ok(())
}

/// Copy the visible `w`x`h` (even) part of a YU12 or NV12 picture laid out
/// as `l` into tightly packed I420.
pub fn copy_i420(
    l: &CaptureLayout,
    buf: &[u8],
    w: u32,
    h: u32,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let (w, h) = (w as usize, h as usize);
    let stride = l.bytesperline as usize;
    let rows = l.height as usize;
    let (cw, ch) = (w / 2, h / 2);
    out.resize(w * h + 2 * cw * ch, 0);
    let (y, rest) = out.split_at_mut(w * h);
    let (u, v) = rest.split_at_mut(cw * ch);
    if l.fourcc == NC12 {
        return copy_nc12(l, buf, w, h, y, u, v);
    }
    let need = if l.fourcc == FourCc::NV12 {
        stride * rows + stride * (rows / 2)
    } else {
        stride * rows + 2 * (stride / 2) * (rows / 2)
    };
    if buf.len() < need {
        return Err(format!(
            "picture buffer has {} bytes, {} {}x{} stride {stride} needs {need}",
            buf.len(),
            l.fourcc,
            l.width,
            l.height
        ));
    }
    for r in 0..h {
        y[r * w..][..w].copy_from_slice(&buf[r * stride..][..w]);
    }
    let cbase = stride * rows;
    if l.fourcc == FourCc::NV12 {
        for r in 0..ch {
            let src = &buf[cbase + r * stride..][..2 * cw];
            for x in 0..cw {
                u[r * cw + x] = src[2 * x];
                v[r * cw + x] = src[2 * x + 1];
            }
        }
    } else {
        let cs = stride / 2;
        let vbase = cbase + cs * (rows / 2);
        for r in 0..ch {
            u[r * cw..][..cw].copy_from_slice(&buf[cbase + r * cs..][..cw]);
            v[r * cw..][..cw].copy_from_slice(&buf[vbase + r * cs..][..cw]);
        }
    }
    Ok(())
}

/// `V4L2_PIX_FMT_NV12_COL128`: NV12 in 128-byte wide columns; within a
/// column, `height` luma lines then the interleaved chroma lines;
/// `bytesperline` is the column stride in lines.
pub const NC12: FourCc = FourCc(u32::from_le_bytes(*b"NC12"));

fn copy_nc12(
    l: &CaptureLayout,
    buf: &[u8],
    w: usize,
    h: usize,
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
) -> Result<(), String> {
    let rows = l.height as usize;
    let cols = w.div_ceil(128);
    // The driver's format can say more lines per column than the firmware
    // fills (1088 against 1080 at 720p); the used bytes tell.
    let lines = (l.bytesperline as usize).min(buf.len() / (cols * 128));
    let col = 128 * lines;
    if lines < rows + rows / 2 || buf.len() < cols * col {
        return Err(format!(
            "NC12 buffer of {} bytes, column stride {lines} lines, {rows} rows: too small",
            buf.len()
        ));
    }
    let cw = w / 2;
    for c in 0..cols {
        let base = c * col;
        let x0 = c * 128;
        let n = (w - x0).min(128);
        for r in 0..h {
            y[r * w + x0..][..n].copy_from_slice(&buf[base + r * 128..][..n]);
        }
        for r in 0..h / 2 {
            let src = &buf[base + (rows + r) * 128..][..n];
            for i in 0..n / 2 {
                u[r * cw + x0 / 2 + i] = src[2 * i];
                v[r * cw + x0 / 2 + i] = src[2 * i + 1];
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------- GPU memory

/// RAM size in MB from a Pi's revision code (new-style codes, bits 20-22).
pub fn ram_mb_from_revision(rev: u32) -> Option<u32> {
    if rev & (1 << 23) == 0 {
        return None; // old-style code
    }
    match (rev >> 20) & 7 {
        0 => Some(256),
        1 => Some(512),
        2 => Some(1024),
        3 => Some(2048),
        4 => Some(4096),
        5 => Some(8192),
        6 => Some(16384),
        _ => None,
    }
}

/// End of the first memory range (ARM memory starting at 0) from a
/// device-tree `reg` property with the given cell counts.
pub fn arm_mem_from_reg(reg: &[u8], addr_cells: usize, size_cells: usize) -> Option<u64> {
    let cell = |i: usize| -> Option<u64> {
        let b = reg.get(i * 4..i * 4 + 4)?;
        Some(u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])))
    };
    let mut addr = 0u64;
    for i in 0..addr_cells {
        addr = (addr << 32) | cell(i)?;
    }
    let mut size = 0u64;
    for i in 0..size_cells {
        size = (size << 32) | cell(addr_cells + i)?;
    }
    (addr == 0 && size > 0).then_some(size)
}

/// The GPU's share of the RAM in MB (`gpu_mem`), from files only: the RAM
/// size in the board revision (`/proc/cpuinfo`) minus the ARM's first
/// memory range in the device tree, which the firmware writes. Only for
/// boards with at most 1 GB, where the GPU memory sits right after the ARM
/// memory; `None` when it cannot tell.
pub fn gpu_mem_mb() -> Option<u32> {
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    let rev = cpuinfo.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.trim() == "Revision").then(|| u32::from_str_radix(v.trim(), 16).ok())?
    })?;
    let ram = ram_mb_from_revision(rev)?;
    if ram > 1024 {
        return None;
    }
    let base = std::path::Path::new("/proc/device-tree");
    let cells = |p: &str, d: usize| {
        std::fs::read(base.join(p))
            .ok()
            .and_then(|b| {
                b.get(..4)
                    .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
            })
            .unwrap_or(d)
    };
    let (ac, sc) = (cells("#address-cells", 1), cells("#size-cells", 1));
    let reg = std::fs::read(base.join("memory@0/reg")).ok()?;
    let arm = arm_mem_from_reg(&reg, ac, sc)? >> 20;
    u32::try_from(u64::from(ram).checked_sub(arm)?).ok()
}

// ------------------------------------------------------ choice and status

/// `video.jpeg_decoder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderChoice {
    /// The hardware decoder if the device is a `bcm2835-codec` decoder that
    /// takes MJPEG and the GPU has at least [`AUTO_MIN_GPU_MEM_MB`].
    Auto,
    Software,
    /// The hardware decoder whenever the device takes MJPEG, whatever the
    /// GPU memory looks like.
    Hardware,
}

impl DecoderChoice {
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        match s {
            "auto" => Ok(Self::Auto),
            "software" => Ok(Self::Software),
            "hardware" => Ok(Self::Hardware),
            o => anyhow::bail!(
                "video.jpeg_decoder = {o:?}: expected \"auto\", \"software\" or \"hardware\""
            ),
        }
    }
}

impl DecoderChoice {
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Software => "software",
            Self::Hardware => "hardware",
        }
    }
}

/// The live `video.jpeg_decoder`: the web API sets it, the capture thread looks at it at every
/// frame and, when its generation changed, rebuilds its decoder (pool) with the new choice. A new
/// choice of `auto` or `hardware` forgets an earlier hardware failure, so the user can try again.
#[derive(Debug)]
pub struct DecoderSwitch {
    state: std::sync::Mutex<(DecoderChoice, u64)>,
}

impl Default for DecoderSwitch {
    fn default() -> Self {
        Self::new(DecoderChoice::Auto)
    }
}

impl DecoderSwitch {
    pub fn new(choice: DecoderChoice) -> Self {
        Self {
            state: std::sync::Mutex::new((choice, 0)),
        }
    }

    /// The choice in force and its generation (changes at every [`DecoderSwitch::set`]).
    pub fn get(&self) -> (DecoderChoice, u64) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn choice(&self) -> DecoderChoice {
        self.get().0
    }

    /// Choose a decoder; it is used from the next frame the capture decodes. Setting the same
    /// value again is a request to try again (after a failure).
    pub fn set(&self, choice: DecoderChoice) {
        if choice != DecoderChoice::Software {
            clear_failed();
        }
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *g = (choice, g.1 + 1);
    }
}

/// The server's one switch, shared by the capture source and the web API. The first call fixes
/// the starting choice (from the config).
pub fn process_switch(initial: DecoderChoice) -> std::sync::Arc<DecoderSwitch> {
    static SWITCH: std::sync::OnceLock<std::sync::Arc<DecoderSwitch>> = std::sync::OnceLock::new();
    SWITCH
        .get_or_init(|| std::sync::Arc::new(DecoderSwitch::new(initial)))
        .clone()
}

/// What the pool needs to run the hardware decoder.
pub struct HwSetup {
    pub opener: Opener,
    pub cfg: HwConfig,
    /// For logs: the device node.
    pub label: String,
}

/// The MJPEG decoder in use, for `GET /api/video/stats`. Process-wide: a
/// hardware failure is remembered until the process exits.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    /// "hardware (/dev/video10)", "software, 3 threads", ...
    pub decoder: Option<String>,
    /// Why the hardware decoder is not used (failed, or not chosen).
    pub note: Option<String>,
    /// Mean decode time per decoded frame over the last 10 s window.
    pub decode_ms: Option<f32>,
    /// The hardware decoder failed in this process.
    pub hw_failed: bool,
    /// A JPEG was decoded within [`DECODE_ACTIVE_WITHIN`]. False in MJPEG passthrough:
    /// then the JPEGs go to the browser as they are and nothing is decoded.
    pub decoder_active: bool,
    /// Milliseconds since the last decoded JPEG, `None` if none was in this process. The
    /// `decoder` and `decode_ms` figures are the ones of that time.
    pub last_decode_age_ms: Option<u64>,
}

/// A decoder that decoded a JPEG this recently is "active".
pub const DECODE_ACTIVE_WITHIN: std::time::Duration = std::time::Duration::from_secs(3);

static LAST_DECODE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// A JPEG was decoded just now (per frame; cheap).
pub fn note_decoded() {
    *LAST_DECODE.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
}

/// Activity figures at `now`, for a decode at `last` (pure, for tests).
pub fn decode_activity(
    last: Option<std::time::Instant>,
    now: std::time::Instant,
) -> (bool, Option<u64>) {
    let since = last.map(|t| now.saturating_duration_since(t));
    (
        since.is_some_and(|d| d <= DECODE_ACTIVE_WITHIN),
        since.map(|d| d.as_millis() as u64),
    )
}

static STATUS: std::sync::Mutex<Status> = std::sync::Mutex::new(Status {
    decoder: None,
    note: None,
    decode_ms: None,
    hw_failed: false,
    decoder_active: false,
    last_decode_age_ms: None,
});

fn status_lock() -> std::sync::MutexGuard<'static, Status> {
    STATUS.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn status() -> Status {
    let last = *LAST_DECODE.lock().unwrap_or_else(|e| e.into_inner());
    let mut s = status_lock().clone();
    (s.decoder_active, s.last_decode_age_ms) = decode_activity(last, std::time::Instant::now());
    s
}

pub fn set_decoder(decoder: String, note: Option<String>) {
    let mut s = status_lock();
    s.decoder = Some(decoder);
    if !s.hw_failed {
        s.note = note;
    }
}

pub fn set_decode_ms(ms: Option<f32>) {
    status_lock().decode_ms = ms;
}

/// Remember a hardware failure for the rest of the process.
pub fn set_failed(reason: String) {
    let mut s = status_lock();
    s.hw_failed = true;
    s.decoder = Some("software (the hardware decoder failed)".into());
    s.note = Some(format!("hardware decoder failed: {reason}"));
}

/// Forget a hardware failure: the next decoder selection may use the hardware again.
pub fn clear_failed() {
    let mut s = status_lock();
    if s.hw_failed {
        s.hw_failed = false;
        s.note = None;
    }
}

pub fn hw_failed() -> bool {
    status_lock().hw_failed
}

/// Decide whether to use the hardware decoder at `device`. Opens the node
/// only for `VIDIOC_QUERYCAP` and `VIDIOC_ENUM_FMT`, which create no
/// firmware component. `Err` carries why not (for the log and the status).
pub fn select(choice: DecoderChoice, device: &std::path::Path) -> Result<HwSetup, String> {
    if choice == DecoderChoice::Software {
        return Err("video.jpeg_decoder = \"software\"".into());
    }
    if hw_failed() {
        return Err(status().note.unwrap_or_default());
    }
    let gpu = gpu_mem_mb();
    if choice == DecoderChoice::Auto {
        match gpu {
            Some(m) if m >= AUTO_MIN_GPU_MEM_MB => {}
            Some(m) => {
                return Err(format!(
                    "GPU memory is {m} MB, the hardware decoder needs gpu_mem={AUTO_MIN_GPU_MEM_MB} or more \
                     in config.txt (video.jpeg_decoder = \"hardware\" tries it anyway)"
                ))
            }
            None => return Err("cannot tell the GPU memory size (not a Raspberry Pi with at most 1 GB?)".into()),
        }
    }
    let d = device::RealJpegM2m::open(device).map_err(|e| format!("{}: {e}", device.display()))?;
    let driver = d.capability().driver.clone();
    if choice == DecoderChoice::Auto && driver != "bcm2835-codec" {
        return Err(format!(
            "{} is {driver}, not the Pi's bcm2835-codec",
            device.display()
        ));
    }
    let (ins, outs) = d
        .formats()
        .map_err(|e| format!("{}: {e}", device.display()))?;
    drop(d);
    if !ins.contains(&FourCc::MJPEG) {
        return Err(format!(
            "{} ({driver}) does not take MJPEG",
            device.display()
        ));
    }
    if !outs.contains(&FourCc::YUV420) && !outs.contains(&FourCc::NV12) {
        return Err(format!(
            "{} ({driver}) gives neither YU12 nor NV12",
            device.display()
        ));
    }
    if let Some(m) = gpu.filter(|&m| m < AUTO_MIN_GPU_MEM_MB) {
        tracing::warn!(
            "video: GPU memory is {m} MB; the hardware MJPEG decoder failed with gpu_mem=48 on a Zero 2 W \
             and took the H.264 encoder down with it until a reboot"
        );
    }
    let path = device.to_path_buf();
    Ok(HwSetup {
        opener: Box::new(move || {
            device::RealJpegM2m::open(&path).map(|d| Box::new(d) as Box<dyn JpegM2m>)
        }),
        cfg: HwConfig::default(),
        label: device.display().to_string(),
    })
}
