// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Where PCM comes from: the capture device (`alsa.rs`) or a generated test
//! signal. The capture loop in `mod.rs` only sees [`PcmSource`].

use std::time::Duration;

/// What an open source delivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    pub rate: u32,
    pub channels: u32,
    pub period_frames: u32,
    pub buffer_frames: u32,
}

/// One read: `frames` frames (interleaved, `channels` samples each) were
/// put in the caller's buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    pub frames: u32,
    /// When the first frame was captured, on [`crate::video::now_us`]'s clock.
    pub captured_us: u64,
    /// Frames captured and still waiting in the device's buffer after this read.
    pub pending_frames: u64,
}

#[derive(Debug)]
pub enum CaptureError {
    /// Cannot open or configure the device (busy, wrong format, missing).
    Open(String),
    /// Overrun: samples were lost because the reader was late. The source
    /// restarts itself on the next read.
    Xrun,
    /// No samples for a second although the device is running.
    Stalled,
    /// The device is gone (unplugged) or broke; open it again.
    Gone(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureError::Open(m) => write!(f, "{m}"),
            CaptureError::Xrun => f.write_str("capture overrun"),
            CaptureError::Stalled => f.write_str("the device delivers no samples"),
            CaptureError::Gone(m) => write!(f, "device gone: {m}"),
        }
    }
}

pub trait PcmSource: Send {
    fn format(&self) -> PcmFormat;
    /// Device path or description, for logs and stats.
    fn describe(&self) -> String;
    /// Read the next period into `out` (cleared first), waiting at most
    /// `wait`. `Ok(None)`: nothing yet (the caller checks its stop flag).
    fn read(&mut self, out: &mut Vec<i16>, wait: Duration) -> Result<Option<Chunk>, CaptureError>;
}

/// `device = "test"`: a 48 kHz stereo test signal in real time, paced by
/// the clock: a 440 Hz tone on the left, 660 Hz on the right, -12 dBFS,
/// with a short 1 kHz beep on both at the start of every second (something
/// to line up with the moving test pattern when checking sync by ear).
pub struct TestTone {
    rate: u32,
    period: u32,
    /// Frames produced so far.
    n: u64,
    start_us: u64,
}

impl TestTone {
    pub fn new(rate: u32) -> Self {
        Self {
            rate,
            period: rate / 100,
            n: 0,
            start_us: crate::video::now_us(),
        }
    }

    /// Sample `i` (frame index) of channel `ch`.
    pub fn sample(rate: u32, i: u64, ch: u32) -> i16 {
        use std::f64::consts::TAU;
        let t = i as f64 / f64::from(rate);
        let in_second = i % u64::from(rate);
        let beep = in_second < u64::from(rate) / 20;
        let f = if beep {
            1000.0
        } else if ch == 0 {
            440.0
        } else {
            660.0
        };
        // -12 dBFS
        (0.25 * (TAU * f * t).sin() * 32767.0).round() as i16
    }
}

impl PcmSource for TestTone {
    fn format(&self) -> PcmFormat {
        PcmFormat {
            rate: self.rate,
            channels: 2,
            period_frames: self.period,
            buffer_frames: self.period * 4,
        }
    }

    fn describe(&self) -> String {
        "test tone".into()
    }

    fn read(&mut self, out: &mut Vec<i16>, wait: Duration) -> Result<Option<Chunk>, CaptureError> {
        let rate = u64::from(self.rate);
        // When the period being produced is complete.
        let first_us = self.start_us + self.n * 1_000_000 / rate;
        let due_us = self.start_us + (self.n + u64::from(self.period)) * 1_000_000 / rate;
        let now = crate::video::now_us();
        if due_us > now {
            let left = Duration::from_micros(due_us - now);
            if left > wait {
                std::thread::sleep(wait);
                return Ok(None);
            }
            std::thread::sleep(left);
        }
        out.clear();
        for k in 0..u64::from(self.period) {
            for ch in 0..2 {
                out.push(Self::sample(self.rate, self.n + k, ch));
            }
        }
        self.n += u64::from(self.period);
        Ok(Some(Chunk {
            frames: self.period,
            captured_us: first_us,
            pending_frames: 0,
        }))
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A scripted source for the capture loop's tests.
    use super::*;
    use std::collections::VecDeque;

    pub enum Step {
        /// A period of this constant sample value, captured at this time.
        Data {
            value: i16,
            captured_us: u64,
        },
        Xrun,
        Gone,
    }

    pub struct Scripted {
        pub steps: VecDeque<Step>,
        pub period: u32,
        pub channels: u32,
    }

    impl PcmSource for Scripted {
        fn format(&self) -> PcmFormat {
            PcmFormat {
                rate: 48_000,
                channels: self.channels,
                period_frames: self.period,
                buffer_frames: self.period * 4,
            }
        }
        fn describe(&self) -> String {
            "scripted".into()
        }
        fn read(&mut self, out: &mut Vec<i16>, _: Duration) -> Result<Option<Chunk>, CaptureError> {
            match self.steps.pop_front() {
                None => Err(CaptureError::Gone("script ended".into())),
                Some(Step::Xrun) => Err(CaptureError::Xrun),
                Some(Step::Gone) => Err(CaptureError::Gone("unplugged".into())),
                Some(Step::Data { value, captured_us }) => {
                    out.clear();
                    out.resize((self.period * self.channels) as usize, value);
                    Ok(Some(Chunk {
                        frames: self.period,
                        captured_us,
                        pending_frames: 0,
                    }))
                }
            }
        }
    }
}
