// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! ALSA PCM capture through the kernel's PCM ioctls on `/dev/snd/pcmC*D*c`
//! (and the microphone's playback on `pcmC*D*p`, [`AlsaPlayback`]),
//! without alsa-lib: the binary is static musl, and Android has no
//! `/usr/share/alsa` config for alsa-lib to read. Only what a USB capture
//! dongle needs: interleaved S16_LE, 48 kHz, 1 or 2 channels, `read()`.
//!
//! The structs mirror `include/uapi/sound/asound.h`. `snd_pcm_hw_params`
//! holds one `unsigned long`, so its size differs between 32-bit (604 bytes)
//! and 64-bit (608) processes; the ioctl number carries the size, and a
//! 64-bit kernel accepts the 32-bit layout from a 32-bit process
//! (`snd_pcm_hw_params32` in `sound/core/pcm_compat.c`). The same holds for
//! `SNDRV_PCM_IOCTL_DELAY` (a `long`).

#![allow(non_camel_case_types)]

use super::source::{CaptureError, Chunk, PcmFormat, PcmSource};
use std::fs::File;
use std::io::{self, Read};
use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
    assert!(size < (1 << 14));
    (dir << 30) | ((size as u32) << 16) | ((b'A' as u32) << 8) | nr
}

const SNDRV_PCM_IOCTL_PVERSION: u32 = ioc(IOC_READ, 0x00, size_of::<i32>());
const SNDRV_PCM_IOCTL_HW_PARAMS: u32 = ioc(IOC_READ | IOC_WRITE, 0x11, size_of::<HwParams>());
const SNDRV_PCM_IOCTL_HW_FREE: u32 = ioc(0, 0x12, 0);
const SNDRV_PCM_IOCTL_DELAY: u32 = ioc(IOC_READ, 0x21, size_of::<libc::c_long>());
const SNDRV_PCM_IOCTL_PREPARE: u32 = ioc(0, 0x40, 0);
const SNDRV_PCM_IOCTL_START: u32 = ioc(0, 0x42, 0);
const SNDRV_PCM_IOCTL_DROP: u32 = ioc(0, 0x43, 0);

// Parameter indices (`SNDRV_PCM_HW_PARAM_*`).
const PARAM_ACCESS: usize = 0;
const PARAM_FORMAT: usize = 1;
const PARAM_SUBFORMAT: usize = 2;
const FIRST_INTERVAL: usize = 8;
const PARAM_CHANNELS: usize = 10;
const PARAM_RATE: usize = 11;
const PARAM_PERIOD_SIZE: usize = 13;
const PARAM_BUFFER_SIZE: usize = 17;

const ACCESS_RW_INTERLEAVED: u32 = 3;
const FORMAT_S16_LE: u32 = 2;
const SUBFORMAT_STD: u32 = 0;
const INTERVAL_INTEGER: u32 = 1 << 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Mask {
    bits: [u32; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Interval {
    min: u32,
    max: u32,
    /// openmin:1, openmax:1, integer:1, empty:1 (LSB first).
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HwParams {
    flags: u32,
    masks: [Mask; 3],
    mres: [Mask; 5],
    intervals: [Interval; 12],
    ires: [Interval; 9],
    rmask: u32,
    cmask: u32,
    info: u32,
    msbits: u32,
    rate_num: u32,
    rate_den: u32,
    fifo_size: libc::c_ulong,
    reserved: [u8; 64],
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<HwParams>() == 608);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(size_of::<HwParams>() == 604);

impl HwParams {
    /// Everything allowed (alsa-lib's `snd_pcm_hw_params_any` before refining).
    fn any() -> Self {
        let full = Mask { bits: [!0; 8] };
        let open = Interval {
            min: 0,
            max: u32::MAX,
            flags: 0,
        };
        Self {
            flags: 0,
            masks: [full; 3],
            mres: [Mask::default(); 5],
            intervals: [open; 12],
            ires: [Interval::default(); 9],
            rmask: !0,
            cmask: 0,
            info: !0,
            msbits: 0,
            rate_num: 0,
            rate_den: 0,
            fifo_size: 0,
            reserved: [0; 64],
        }
    }

    fn set_mask(&mut self, p: usize, bit: u32) {
        let m = &mut self.masks[p];
        m.bits = [0; 8];
        m.bits[(bit / 32) as usize] = 1 << (bit % 32);
    }

    fn set_range(&mut self, p: usize, min: u32, max: u32) {
        let i = &mut self.intervals[p - FIRST_INTERVAL];
        i.min = min;
        i.max = max;
        i.flags = INTERVAL_INTEGER;
    }

    fn get(&self, p: usize) -> u32 {
        self.intervals[p - FIRST_INTERVAL].min
    }
}

/// What to ask the driver for, tried in order until one is accepted: a
/// 10 ms period first (what the encoder wants), then whatever period the
/// driver offers between 5 and 20 ms.
fn attempts(rate: u32) -> [(u32, u32); 2] {
    [(rate / 100, rate / 100), (rate / 200, rate / 50)]
}

/// Largest ring buffer asked for, ms. Capture is read as soon as a period is
/// complete, so the buffer adds no delay; it only absorbs a stalled reader
/// before an overrun (a busy Pi Zero 2 W decoding MJPEG on every core).
const MAX_BUFFER_MS: u32 = 200;

/// Read this long without a period: the device stopped delivering.
const STALL: Duration = Duration::from_secs(1);

/// An open capture PCM.
pub struct AlsaCapture {
    file: File,
    path: PathBuf,
    fmt: PcmFormat,
    /// Bytes per frame.
    frame_bytes: usize,
    buf: Vec<u8>,
    started: bool,
}

impl AlsaCapture {
    /// Open `path` and configure it: S16_LE, 48 kHz, 2 channels (1 is
    /// accepted and widened later), period about 10 ms.
    pub fn open(path: &Path, rate: u32) -> Result<Self, CaptureError> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| CaptureError::Open(format!("{}: {e}", path.display())))?;
        let fd = file.as_raw_fd();
        let mut ver: i32 = 0;
        // SAFETY: the request takes a pointer to an int.
        if unsafe { libc::ioctl(fd, SNDRV_PCM_IOCTL_PVERSION as _, &mut ver) } < 0 {
            return Err(CaptureError::Open(format!(
                "{}: not an ALSA PCM: {}",
                path.display(),
                io::Error::last_os_error()
            )));
        }
        let mut last = String::new();
        for channels in [2u32, 1] {
            for (pmin, pmax) in attempts(rate) {
                let mut p = HwParams::any();
                p.set_mask(PARAM_ACCESS, ACCESS_RW_INTERLEAVED);
                p.set_mask(PARAM_FORMAT, FORMAT_S16_LE);
                p.set_mask(PARAM_SUBFORMAT, SUBFORMAT_STD);
                p.set_range(PARAM_CHANNELS, channels, channels);
                p.set_range(PARAM_RATE, rate, rate);
                p.set_range(PARAM_PERIOD_SIZE, pmin, pmax);
                p.set_range(PARAM_BUFFER_SIZE, pmin * 2, rate * MAX_BUFFER_MS / 1000);
                // SAFETY: `p` is a valid snd_pcm_hw_params for this process's ABI.
                if unsafe { libc::ioctl(fd, SNDRV_PCM_IOCTL_HW_PARAMS as _, &mut p) } < 0 {
                    last = io::Error::last_os_error().to_string();
                    continue;
                }
                let fmt = PcmFormat {
                    rate: p.get(PARAM_RATE),
                    channels: p.get(PARAM_CHANNELS),
                    period_frames: p.get(PARAM_PERIOD_SIZE),
                    buffer_frames: p.get(PARAM_BUFFER_SIZE),
                };
                let frame_bytes = 2 * fmt.channels as usize;
                let mut c = Self {
                    file,
                    path: path.to_owned(),
                    fmt,
                    frame_bytes,
                    buf: vec![0; fmt.period_frames as usize * frame_bytes],
                    started: false,
                };
                c.start()?;
                return Ok(c);
            }
        }
        Err(CaptureError::Open(format!(
            "{}: the device does not capture 16-bit {rate} Hz stereo or mono ({last})",
            path.display()
        )))
    }

    fn ctl(&self, req: u32) -> io::Result<()> {
        // SAFETY: requests without an argument.
        if unsafe { libc::ioctl(self.file.as_raw_fd(), req as _) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn start(&mut self) -> Result<(), CaptureError> {
        self.ctl(SNDRV_PCM_IOCTL_PREPARE)
            .and_then(|_| self.ctl(SNDRV_PCM_IOCTL_START))
            .map_err(|e| gone_or(e, |e| CaptureError::Open(format!("start: {e}"))))?;
        self.started = true;
        Ok(())
    }

    /// Frames captured but not read yet (plus the driver's own delay).
    fn delay(&self) -> Option<u64> {
        let mut d: libc::c_long = 0;
        // SAFETY: the request takes a pointer to a long.
        let r = unsafe { libc::ioctl(self.file.as_raw_fd(), SNDRV_PCM_IOCTL_DELAY as _, &mut d) };
        (r >= 0).then_some(d.max(0) as u64)
    }

    /// Wait up to `timeout` for the fd to be readable; false on timeout.
    fn wait(&self, timeout: Duration) -> Result<bool, CaptureError> {
        let mut p = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let r = unsafe { libc::poll(&mut p, 1, timeout.as_millis() as libc::c_int) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(CaptureError::Gone(format!("poll: {e}")));
        }
        // POLLERR comes with an overrun or a disconnect; read() tells which.
        Ok(r > 0)
    }
}

/// ENODEV / EBADFD / EIO / ENXIO: the device went away (unplugged).
fn gone_or(e: io::Error, other: impl FnOnce(io::Error) -> CaptureError) -> CaptureError {
    match e.raw_os_error() {
        Some(libc::ENODEV | libc::EBADFD | libc::EIO | libc::ENXIO | libc::ENOENT) => {
            CaptureError::Gone(e.to_string())
        }
        _ => other(e),
    }
}

impl PcmSource for AlsaCapture {
    fn format(&self) -> PcmFormat {
        self.fmt
    }

    fn describe(&self) -> String {
        self.path.display().to_string()
    }

    fn read(&mut self, out: &mut Vec<i16>, wait: Duration) -> Result<Option<Chunk>, CaptureError> {
        if !self.started {
            self.start()?;
        }
        let mut waited = Duration::ZERO;
        let step = wait.min(STALL);
        loop {
            match self.file.read(&mut self.buf) {
                Ok(0) => return Err(CaptureError::Gone("end of file".into())),
                Ok(n) => {
                    let now = crate::video::now_us();
                    let frames = n / self.frame_bytes;
                    let pending = self.delay().unwrap_or(0);
                    let rate = u64::from(self.fmt.rate);
                    let back = (pending + frames as u64) * 1_000_000 / rate;
                    out.clear();
                    out.extend(
                        self.buf[..frames * self.frame_bytes]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|b| i16::from_le_bytes(*b)),
                    );
                    return Ok(Some(Chunk {
                        frames: frames as u32,
                        captured_us: now.saturating_sub(back),
                        pending_frames: pending,
                    }));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if waited >= wait {
                        return Ok(None);
                    }
                    if !self.wait(step)? {
                        waited += step;
                        if waited >= STALL {
                            return Err(CaptureError::Stalled);
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => {
                    // Overrun: the reader was too slow. Restart and report.
                    self.started = false;
                    return Err(CaptureError::Xrun);
                }
                Err(e) if e.raw_os_error() == Some(libc::ESTRPIPE) => {
                    self.started = false;
                    return Err(CaptureError::Xrun);
                }
                Err(e) => return Err(gone_or(e, |e| CaptureError::Gone(e.to_string()))),
            }
        }
    }
}

impl Drop for AlsaCapture {
    fn drop(&mut self) {
        let _ = self.ctl(SNDRV_PCM_IOCTL_DROP);
        let _ = self.ctl(SNDRV_PCM_IOCTL_HW_FREE);
    }
}

/// An open playback PCM (the viewer's microphone into a USB gadget's sound card, `crate::mic`):
/// S16_LE, 48 kHz, mono if the device takes it, else stereo (the same sample on both), 10 ms
/// periods. Non-blocking `write()`; the kernel's default software parameters apply (the stream
/// starts with the first write and stops on an underrun, which [`AlsaPlayback::write`] reports
/// and recovers from).
pub struct AlsaPlayback {
    file: File,
    path: PathBuf,
    fmt: PcmFormat,
    bytes: Vec<u8>,
}

/// Why a playback write failed.
#[derive(Debug)]
pub enum PlaybackError {
    /// Underrun: the device ran dry. It is prepared again; the next write restarts it.
    Xrun,
    /// The device went away or broke.
    Gone(String),
}

impl std::fmt::Display for PlaybackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlaybackError::Xrun => f.write_str("playback underrun"),
            PlaybackError::Gone(m) => write!(f, "device gone: {m}"),
        }
    }
}

/// Largest playback ring buffer asked for, ms. The player keeps only about two periods in it.
const MAX_PLAYBACK_BUFFER_MS: u32 = 100;

impl AlsaPlayback {
    /// Open `path` (a `pcmC*D*p` node) and configure it.
    pub fn open(path: &Path, rate: u32) -> Result<Self, String> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let fd = file.as_raw_fd();
        let mut ver: i32 = 0;
        // SAFETY: the request takes a pointer to an int.
        if unsafe { libc::ioctl(fd, SNDRV_PCM_IOCTL_PVERSION as _, &mut ver) } < 0 {
            return Err(format!(
                "{}: not an ALSA PCM: {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }
        let mut last = String::new();
        for channels in [1u32, 2] {
            for (pmin, pmax) in attempts(rate) {
                let mut p = HwParams::any();
                p.set_mask(PARAM_ACCESS, ACCESS_RW_INTERLEAVED);
                p.set_mask(PARAM_FORMAT, FORMAT_S16_LE);
                p.set_mask(PARAM_SUBFORMAT, SUBFORMAT_STD);
                p.set_range(PARAM_CHANNELS, channels, channels);
                p.set_range(PARAM_RATE, rate, rate);
                p.set_range(PARAM_PERIOD_SIZE, pmin, pmax);
                p.set_range(
                    PARAM_BUFFER_SIZE,
                    pmin * 4,
                    rate * MAX_PLAYBACK_BUFFER_MS / 1000,
                );
                // SAFETY: `p` is a valid snd_pcm_hw_params for this process's ABI.
                if unsafe { libc::ioctl(fd, SNDRV_PCM_IOCTL_HW_PARAMS as _, &mut p) } < 0 {
                    last = io::Error::last_os_error().to_string();
                    continue;
                }
                let fmt = PcmFormat {
                    rate: p.get(PARAM_RATE),
                    channels: p.get(PARAM_CHANNELS),
                    period_frames: p.get(PARAM_PERIOD_SIZE),
                    buffer_frames: p.get(PARAM_BUFFER_SIZE),
                };
                let me = Self {
                    file,
                    path: path.to_owned(),
                    fmt,
                    bytes: Vec::new(),
                };
                me.ctl(SNDRV_PCM_IOCTL_PREPARE)
                    .map_err(|e| format!("{}: prepare: {e}", path.display()))?;
                return Ok(me);
            }
        }
        Err(format!(
            "{}: the device does not play 16-bit {rate} Hz mono or stereo ({last})",
            path.display()
        ))
    }

    fn ctl(&self, req: u32) -> io::Result<()> {
        // SAFETY: requests without an argument.
        if unsafe { libc::ioctl(self.file.as_raw_fd(), req as _) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn format(&self) -> PcmFormat {
        self.fmt
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Frames written but not played yet (0 before the stream started).
    pub fn delay(&self) -> Result<u32, PlaybackError> {
        let mut d: libc::c_long = 0;
        // SAFETY: the request takes a pointer to a long.
        let r = unsafe { libc::ioctl(self.file.as_raw_fd(), SNDRV_PCM_IOCTL_DELAY as _, &mut d) };
        if r < 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                // Underrun (the stream stopped): nothing is queued.
                Some(libc::EPIPE) | Some(libc::ESTRPIPE) => {
                    self.ctl(SNDRV_PCM_IOCTL_PREPARE)
                        .map_err(|e| PlaybackError::Gone(e.to_string()))?;
                    Err(PlaybackError::Xrun)
                }
                Some(libc::EBADFD) => Ok(0), // prepared, not running
                _ => Err(PlaybackError::Gone(e.to_string())),
            };
        }
        Ok(d.max(0) as u32)
    }

    /// Write mono samples (duplicated on every channel). The frames taken: fewer when the
    /// buffer is full.
    pub fn write(&mut self, mono: &[i16]) -> Result<usize, PlaybackError> {
        let ch = self.fmt.channels as usize;
        self.bytes.clear();
        for s in mono {
            for _ in 0..ch {
                self.bytes.extend_from_slice(&s.to_le_bytes());
            }
        }
        use std::io::Write;
        loop {
            match self.file.write(&self.bytes) {
                Ok(n) => return Ok(n / (2 * ch)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(0),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if matches!(e.raw_os_error(), Some(libc::EPIPE | libc::ESTRPIPE)) => {
                    self.ctl(SNDRV_PCM_IOCTL_PREPARE).map_err(gone_play)?;
                    return Err(PlaybackError::Xrun);
                }
                Err(e) => return Err(gone_play(e)),
            }
        }
    }
}

fn gone_play(e: io::Error) -> PlaybackError {
    PlaybackError::Gone(e.to_string())
}

impl Drop for AlsaPlayback {
    fn drop(&mut self) {
        let _ = self.ctl(SNDRV_PCM_IOCTL_DROP);
        let _ = self.ctl(SNDRV_PCM_IOCTL_HW_FREE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_the_kernel_headers() {
        // From <sound/asound.h> compiled for this pointer width.
        assert_eq!(SNDRV_PCM_IOCTL_PVERSION, 0x8004_4100);
        assert_eq!(SNDRV_PCM_IOCTL_PREPARE, 0x0000_4140);
        assert_eq!(SNDRV_PCM_IOCTL_START, 0x0000_4142);
        assert_eq!(SNDRV_PCM_IOCTL_DROP, 0x0000_4143);
        assert_eq!(SNDRV_PCM_IOCTL_HW_FREE, 0x0000_4112);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(SNDRV_PCM_IOCTL_HW_PARAMS, 0xc260_4111);
            assert_eq!(SNDRV_PCM_IOCTL_DELAY, 0x8008_4121);
        }
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(SNDRV_PCM_IOCTL_HW_PARAMS, 0xc25c_4111);
            assert_eq!(SNDRV_PCM_IOCTL_DELAY, 0x8004_4121);
        }
    }

    #[test]
    fn hw_params_constraints_are_encoded() {
        let mut p = HwParams::any();
        p.set_mask(PARAM_FORMAT, FORMAT_S16_LE);
        p.set_mask(PARAM_ACCESS, ACCESS_RW_INTERLEAVED);
        p.set_range(PARAM_RATE, 48_000, 48_000);
        assert_eq!(p.masks[PARAM_FORMAT].bits[0], 1 << 2);
        assert_eq!(p.masks[PARAM_FORMAT].bits[1..], [0; 7]);
        assert_eq!(p.masks[PARAM_ACCESS].bits[0], 1 << 3);
        assert_eq!(p.masks[PARAM_SUBFORMAT].bits, [!0; 8]);
        assert_eq!(p.get(PARAM_RATE), 48_000);
        assert_eq!(
            p.intervals[PARAM_RATE - FIRST_INTERVAL].flags,
            INTERVAL_INTEGER
        );
        assert_eq!(p.intervals[PARAM_CHANNELS - FIRST_INTERVAL].max, u32::MAX);
        assert_eq!(attempts(48_000), [(480, 480), (240, 960)]);
    }

    #[test]
    fn opening_a_non_pcm_fails_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("pcmC9D0c");
        std::fs::write(&f, b"").unwrap();
        match AlsaCapture::open(&f, 48_000) {
            Err(CaptureError::Open(m)) => assert!(m.contains("not an ALSA PCM"), "{m}"),
            Err(e) => panic!("unexpected error {e}"),
            Ok(_) => panic!("opened a plain file"),
        }
        assert!(matches!(
            AlsaCapture::open(&dir.path().join("missing"), 48_000),
            Err(CaptureError::Open(_))
        ));
        let p = dir.path().join("pcmC9D0p");
        std::fs::write(&p, b"").unwrap();
        let e = AlsaPlayback::open(&p, 48_000).err().unwrap();
        assert!(e.contains("not an ALSA PCM"), "{e}");
        assert!(AlsaPlayback::open(&dir.path().join("missing"), 48_000).is_err());
    }
}
