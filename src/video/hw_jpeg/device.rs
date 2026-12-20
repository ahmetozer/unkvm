// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! [`JpegM2m`] on a real V4L2 memory-to-memory decoder (`bcm2835-codec` at
//! `/dev/video10`), through the shared V4L2 layer. The order of the calls
//! is explained in the parent module.

use super::{CaptureLayout, JpegM2m, Wait};
use crate::video::m2m::device::queue_types;
use crate::video::v4l2::device::{poll, BufType, Capability, Device, Event, FourCc, PollFor};
use crate::video::v4l2::dmabuf::{Allocator, DmabufQueue};
use crate::video::v4l2::stream::{BufInfo, MmapQueue};
use crate::video::v4l2::sys::V4L2_EVENT_SOURCE_CHANGE;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const INPUT_BUFFERS: u32 = 2;
const CAPTURE_BUFFERS: u32 = 3;

/// The CMA heap: physically contiguous (the VPU needs that), mapped cached.
pub const CMA_HEAP: &str = "/dev/dma_heap/linux,cma";

/// Where the decoded pictures live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureMem {
    /// The driver's MMAP buffers (uncached on the Pi: slow to read).
    Mmap,
    /// Buffers from this DMA-BUF heap; MMAP if that fails.
    Heap(PathBuf),
}

impl CaptureMem {
    /// The CMA heap if the system has one, else MMAP.
    pub fn best() -> Self {
        if Path::new(CMA_HEAP).exists() {
            CaptureMem::Heap(CMA_HEAP.into())
        } else {
            CaptureMem::Mmap
        }
    }
}

enum CaptureQ {
    Mmap(MmapQueue),
    Heap(DmabufQueue),
}

impl CaptureQ {
    fn try_dequeue(&mut self) -> io::Result<Option<BufInfo>> {
        match self {
            CaptureQ::Mmap(q) => q.try_dequeue(),
            CaptureQ::Heap(q) => q.try_dequeue(),
        }
    }

    fn requeue(&mut self, b: BufInfo) -> io::Result<()> {
        match self {
            CaptureQ::Mmap(q) => q.requeue(b),
            CaptureQ::Heap(q) => q.requeue(b),
        }
    }

    fn read(&self, b: &BufInfo, f: &mut dyn FnMut(&[u8])) -> io::Result<()> {
        match self {
            CaptureQ::Mmap(q) => {
                f(&q.data(b.index)[..b.bytesused as usize]);
                Ok(())
            }
            CaptureQ::Heap(q) => q.read(b.index, b.bytesused as usize, f),
        }
    }
}

pub struct RealJpegM2m {
    dev: Arc<Device>,
    cap: Capability,
    /// JPEG goes in here (V4L2 "OUTPUT").
    in_t: BufType,
    /// Pictures come out here (V4L2 "CAPTURE").
    out_t: BufType,
    // Field order: queues drop (STREAMOFF, munmap, REQBUFS 0) before `dev`.
    capture: Option<CaptureQ>,
    input: Option<MmapQueue>,
    mem: CaptureMem,
    /// The heap was tried and failed: MMAP from then on.
    heap_failed: bool,
    /// Tell the driver the JPEG's size (else the firmware reports it with
    /// a source change; same pictures on the Zero 2 W).
    announce_size: bool,
    /// Capture format to ask for (YU12; NV12 if refused).
    capture_fourcc: FourCc,
    /// Input buffers the driver gave back, events seen (for reports).
    inputs_returned: u64,
    events: u64,
}

impl RealJpegM2m {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with(path, CaptureMem::best())
    }

    pub fn open_with(path: &Path, mem: CaptureMem) -> io::Result<Self> {
        let dev = Device::open(path)?;
        let cap = dev.query_cap()?;
        let (in_t, out_t) = queue_types(&cap).ok_or_else(|| {
            io::Error::other(format!(
                "{} ({}) is not a memory-to-memory device",
                path.display(),
                cap.driver
            ))
        })?;
        Ok(Self {
            dev: Arc::new(dev),
            cap,
            in_t,
            out_t,
            capture: None,
            input: None,
            mem,
            heap_failed: false,
            announce_size: true,
            capture_fourcc: FourCc::YUV420,
            inputs_returned: 0,
            events: 0,
        })
    }

    pub fn capability(&self) -> &Capability {
        &self.cap
    }

    /// Formats the node takes (OUTPUT) and gives (CAPTURE).
    pub fn formats(&self) -> io::Result<(Vec<FourCc>, Vec<FourCc>)> {
        let f = |t| -> io::Result<Vec<FourCc>> {
            Ok(self
                .dev
                .enum_formats(t)?
                .into_iter()
                .map(|d| d.fourcc)
                .collect())
        };
        Ok((f(self.in_t)?, f(self.out_t)?))
    }

    fn capture_layout(&self) -> io::Result<CaptureLayout> {
        let f = self.dev.get_format(self.out_t)?;
        Ok(CaptureLayout {
            fourcc: f.fourcc,
            width: f.width,
            height: f.height,
            bytesperline: f.bytesperline,
            sizeimage: f.sizeimage,
        })
    }

    /// For experiments (`hw-jpeg-test`): leave the size to the firmware,
    /// ask for another capture format (e.g. NC12).
    pub fn set_experiment(&mut self, announce_size: bool, capture_fourcc: FourCc) {
        self.announce_size = announce_size;
        self.capture_fourcc = capture_fourcc;
    }

    /// Which memory the capture queue uses now.
    pub fn capture_mem_name(&self) -> &'static str {
        match self.capture {
            Some(CaptureQ::Heap(_)) => "DMA-BUF from the CMA heap",
            Some(CaptureQ::Mmap(_)) => "driver MMAP",
            None => "none",
        }
    }

    fn start_capture(&mut self) -> io::Result<()> {
        if let (CaptureMem::Heap(heap), false) = (&self.mem, self.heap_failed) {
            let size = self.dev.get_format(self.out_t)?.sizeimage;
            let r = Allocator::heap(heap)
                .and_then(|a| {
                    DmabufQueue::new(self.dev.clone(), self.out_t, CAPTURE_BUFFERS, size, &a)
                })
                .and_then(|mut q| q.start().map(|()| q));
            match r {
                Ok(q) => {
                    self.capture = Some(CaptureQ::Heap(q));
                    return Ok(());
                }
                Err(e) => {
                    tracing::info!(
                        "hardware MJPEG decoder: no capture buffers from {} ({e}); using the \
                         driver's (slower to read)",
                        heap.display()
                    );
                    self.heap_failed = true;
                }
            }
        }
        let mut q = MmapQueue::new(self.dev.clone(), self.out_t, CAPTURE_BUFFERS)?;
        q.start()?;
        self.capture = Some(CaptureQ::Mmap(q));
        Ok(())
    }
}

impl JpegM2m for RealJpegM2m {
    fn start(&mut self, width: u32, height: u32, max_jpeg: u32) -> io::Result<CaptureLayout> {
        // Not fatal: the event is only needed if the firmware changes the size.
        let _ = self.dev.subscribe_event(V4L2_EVENT_SOURCE_CHANGE, 0);
        let (width, height) = if self.announce_size {
            (width, height)
        } else {
            (0, 0)
        };
        let want = self.capture_fourcc;
        let f = self
            .dev
            .set_format(self.in_t, FourCc::MJPEG, width, height, max_jpeg)?;
        if f.fourcc != FourCc::MJPEG {
            return Err(io::Error::other(format!(
                "decoder chose input format {} instead of MJPG",
                f.fourcc
            )));
        }
        let mut c = self.dev.set_format(self.out_t, want, width, height, 0)?;
        if c.fourcc != want {
            c = self
                .dev
                .set_format(self.out_t, FourCc::NV12, width, height, 0)?;
        }
        let _ = c;
        // REQBUFS on OUTPUT creates the firmware component.
        let mut input = MmapQueue::new(self.dev.clone(), self.in_t, INPUT_BUFFERS)?;
        input.start()?;
        self.input = Some(input);
        self.start_capture()?;
        self.capture_layout()
    }

    fn queue_jpeg(&mut self, jpeg: &[u8], token: u64, timeout: Duration) -> io::Result<bool> {
        let fd = self.dev.as_raw_fd();
        let returned = &mut self.inputs_returned;
        let q = self.input.as_mut().ok_or_else(not_streaming)?;
        let deadline = Instant::now() + timeout;
        let index = loop {
            while q.try_dequeue()?.is_some() {
                *returned += 1;
            }
            if let Some(i) = q.free_buffers().next() {
                break i;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            let r = poll(fd, left, PollFor::Output)?;
            if r.error && !r.buffer {
                return Err(io::Error::other("decoder poll reported an error (input)"));
            }
        };
        let dst = q.data_mut(index);
        if jpeg.len() > dst.len() {
            return Err(io::Error::other(format!(
                "JPEG of {} bytes does not fit the {} byte input buffer",
                jpeg.len(),
                dst.len()
            )));
        }
        dst[..jpeg.len()].copy_from_slice(jpeg);
        q.queue_at(index, jpeg.len() as u32, token)?;
        Ok(true)
    }

    fn wait_frame(&mut self, timeout: Duration, sink: &mut dyn FnMut(&[u8])) -> io::Result<Wait> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(Wait::Timeout);
            }
            let r = poll(self.dev.as_raw_fd(), left, PollFor::Capture)?;
            if r.event {
                self.events += 1;
                if let Event::SourceChange { .. } = self.dev.dequeue_event()? {
                    return Ok(Wait::SourceChange);
                }
                continue;
            }
            if !r.buffer && !r.error {
                continue;
            }
            let q = self.capture.as_mut().ok_or_else(not_streaming)?;
            let b = match q.try_dequeue() {
                Ok(Some(b)) => b,
                Ok(None) if r.error => {
                    return Err(io::Error::other("decoder poll reported an error (capture)"))
                }
                Ok(None) => continue,
                // The last buffer before a format change was dequeued.
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => return Ok(Wait::SourceChange),
                Err(e) => return Err(e),
            };
            if b.bytesused == 0 && !b.error {
                q.requeue(b)?;
                continue;
            }
            let r = q.read(&b, sink);
            q.requeue(b)?;
            r?;
            return Ok(Wait::Frame {
                token: b.timestamp_us,
                error: b.error,
            });
        }
    }

    fn wait_ready_or(&mut self, timeout: Duration) -> io::Result<bool> {
        let r = poll(self.dev.as_raw_fd(), timeout, PollFor::Capture)?;
        Ok(r.buffer || r.event || r.error)
    }

    fn restart_capture(&mut self) -> io::Result<CaptureLayout> {
        // Drop: STREAMOFF, munmap, REQBUFS 0.
        self.capture = None;
        let l = self.capture_layout()?;
        self.start_capture()?;
        Ok(l)
    }

    fn stop(&mut self) {
        self.capture = None;
        self.input = None;
    }

    fn capture_mem(&self) -> &'static str {
        self.capture_mem_name()
    }

    fn debug_state(&mut self) -> String {
        let mut back = 0;
        if let Some(q) = self.input.as_mut() {
            while let Ok(Some(_)) = q.try_dequeue() {
                back += 1;
            }
        }
        self.inputs_returned += back;
        let pending = crate::video::v4l2::device::poll(
            self.dev.as_raw_fd(),
            Duration::ZERO,
            PollFor::EventsOnly,
        )
        .map(|r| r.event)
        .unwrap_or(false);
        format!(
            "input buffers returned {}, events {}, event pending {pending}, capture {:?}",
            self.inputs_returned,
            self.events,
            self.capture_layout().ok()
        )
    }
}

fn not_streaming() -> io::Error {
    io::Error::other("decoder is not streaming")
}
