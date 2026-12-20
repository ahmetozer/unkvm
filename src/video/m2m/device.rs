// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! [`M2mDevice`] on a real V4L2 memory-to-memory node, through the shared
//! V4L2 layer. Multi-planar queues (one plane) when the node offers them, as
//! the Pi's `bcm2835-codec` does; single-planar otherwise.
//!
//! Buffers: the driver's own (MMAP) when it has them, as the Pi's codec
//! does. MediaTek's vendor `mtk-vcodec-enc` refuses MMAP (`REQBUFS` gives
//! `EINVAL`: its memops have no `alloc`/`mmap`) and only imports DMA-BUFs;
//! then both queues get buffers from [`Allocator::for_devices`] (on those
//! phones the ION multimedia heap). See [`crate::video::v4l2::dmabuf`].

use super::{InputLayout, M2mDevice, OutBuf};
use crate::video::v4l2::device::{poll, BufType, Capability, Device, FourCc, PollFor};
use crate::video::v4l2::dmabuf::{Allocator, DmabufQueue};
use crate::video::v4l2::stream::{BufInfo, MmapQueue};
use crate::video::v4l2::sys::{self, *};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const V4L2_COLORSPACE_JPEG: u32 = 7;

pub struct RealM2m {
    dev: Arc<Device>,
    cap: Capability,
    /// Raw frames go in here (V4L2 "OUTPUT").
    in_t: BufType,
    /// H.264 comes out here (V4L2 "CAPTURE").
    out_t: BufType,
    coded: (u32, u32, u32),
    /// `sizeimage` of the input format the driver set.
    input_size: u32,
    // Field order matters: queues drop (STREAMOFF, munmap, REQBUFS 0)
    // before `dev` closes.
    input: Option<Queue>,
    output: Option<Queue>,
}

/// A queue with the driver's buffers or with imported DMA-BUFs.
enum Queue {
    Mmap(MmapQueue),
    Dmabuf(DmabufQueue),
}

impl Queue {
    fn start(&mut self) -> io::Result<()> {
        match self {
            Queue::Mmap(q) => q.start(),
            Queue::Dmabuf(q) => q.start(),
        }
    }

    fn first_free(&self) -> Option<u32> {
        match self {
            Queue::Mmap(q) => q.free_buffers().next(),
            Queue::Dmabuf(q) => q.free_buffers().next(),
        }
    }

    fn try_dequeue(&mut self) -> io::Result<Option<BufInfo>> {
        match self {
            Queue::Mmap(q) => q.try_dequeue(),
            Queue::Dmabuf(q) => q.try_dequeue(),
        }
    }

    fn queue_at(&mut self, index: u32, bytesused: u32, ts: u64) -> io::Result<()> {
        match self {
            Queue::Mmap(q) => q.queue_at(index, bytesused, ts),
            Queue::Dmabuf(q) => q.queue_at(index, bytesused, ts),
        }
    }

    fn requeue(&mut self, b: BufInfo) -> io::Result<()> {
        match self {
            Queue::Mmap(q) => q.requeue(b),
            Queue::Dmabuf(q) => q.requeue(b),
        }
    }

    fn write(
        &mut self,
        index: u32,
        f: &mut dyn FnMut(&mut [u8]) -> io::Result<usize>,
    ) -> io::Result<usize> {
        match self {
            Queue::Mmap(q) => f(q.data_mut(index)),
            Queue::Dmabuf(q) => q.write(index, f)?,
        }
    }

    fn read(&self, index: u32, len: usize, out: &mut Vec<u8>) -> io::Result<()> {
        match self {
            Queue::Mmap(q) => {
                out.extend_from_slice(&q.data(index)[..len]);
                Ok(())
            }
            Queue::Dmabuf(q) => q.read(index, len, &mut |d| out.extend_from_slice(d)),
        }
    }
}

/// Queue types for an M2M node, or `None` if it is not one.
pub fn queue_types(cap: &Capability) -> Option<(BufType, BufType)> {
    if cap.has(V4L2_CAP_VIDEO_M2M_MPLANE) {
        Some((BufType::VideoOutputMplane, BufType::VideoCaptureMplane))
    } else if cap.has(V4L2_CAP_VIDEO_M2M) {
        Some((BufType::VideoOutput, BufType::VideoCapture))
    } else {
        None
    }
}

impl RealM2m {
    pub fn open(path: &Path) -> io::Result<Self> {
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
            coded: (0, 0, 0),
            input_size: 0,
            input: None,
            output: None,
        })
    }

    pub fn capability(&self) -> &Capability {
        &self.cap
    }

    /// Coded formats the node can produce (its CAPTURE queue).
    pub fn coded_formats(&self) -> io::Result<Vec<FourCc>> {
        Ok(self
            .dev
            .enum_formats(self.out_t)?
            .into_iter()
            .map(|d| d.fourcc)
            .collect())
    }

    /// `VIDIOC_S_FMT` on the input queue with the JPEG colorspace (full-range
    /// BT.601, what ustreamer sets and what a JPEG decoder produces).
    fn s_fmt_input(&self, fourcc: FourCc, width: u32, height: u32) -> io::Result<InputLayout> {
        let mut f = v4l2_format {
            type_: self.in_t.raw(),
            ..Default::default()
        };
        if self.in_t.is_mplane() {
            f.fmt.pix_mp = v4l2_pix_format_mplane {
                width,
                height,
                pixelformat: fourcc.0,
                field: V4L2_FIELD_ANY,
                colorspace: V4L2_COLORSPACE_JPEG,
                num_planes: 1,
                ..Default::default()
            };
        } else {
            f.fmt.pix = v4l2_pix_format {
                width,
                height,
                pixelformat: fourcc.0,
                field: V4L2_FIELD_ANY,
                colorspace: V4L2_COLORSPACE_JPEG,
                ..Default::default()
            };
        }
        // SAFETY: matching struct.
        unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_S_FMT, &mut f) }?;
        // SAFETY: plain-old-data union, member chosen by the queue type.
        let (got, w, h, bpl, size, planes) = unsafe {
            if self.in_t.is_mplane() {
                let p = f.fmt.pix_mp;
                (
                    p.pixelformat,
                    p.width,
                    p.height,
                    p.plane_fmt[0].bytesperline,
                    p.plane_fmt[0].sizeimage,
                    p.num_planes,
                )
            } else {
                let p = f.fmt.pix;
                (
                    p.pixelformat,
                    p.width,
                    p.height,
                    p.bytesperline,
                    p.sizeimage,
                    1,
                )
            }
        };
        if got != fourcc.0 {
            return Err(io::Error::other(format!(
                "driver chose input format {} instead of {fourcc}",
                FourCc(got)
            )));
        }
        if planes != 1 {
            return Err(io::Error::other(format!(
                "driver wants {planes} planes for {fourcc}; only 1 is supported"
            )));
        }
        Ok(InputLayout {
            width: w,
            height: h,
            bytesperline: bpl,
            sizeimage: size,
        })
    }

    /// `VIDIOC_S_PARM` on the input queue. `v4l2_outputparm` has the same
    /// layout as `v4l2_captureparm` (both 40 bytes, `timeperframe` at 8).
    fn s_parm_input(&self, fps: u32) -> io::Result<()> {
        let mut p = v4l2_streamparm {
            type_: self.in_t.raw(),
            ..Default::default()
        };
        p.parm.capture = v4l2_captureparm {
            timeperframe: v4l2_fract {
                numerator: 1,
                denominator: fps,
            },
            ..Default::default()
        };
        // SAFETY: matching struct.
        unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_S_PARM, &mut p) }
    }
}

impl M2mDevice for RealM2m {
    fn set_control(&mut self, id: u32, value: i32) -> io::Result<()> {
        self.dev.set_control(id, value)
    }

    fn has_control(&mut self, id: u32) -> bool {
        // A driver that cannot answer QUERYCTRL is asked to set it anyway.
        self.dev.query_control(id).map_or(true, |c| c.is_some())
    }

    fn set_coded_format(&mut self, width: u32, height: u32, sizeimage: u32) -> io::Result<()> {
        let f = self
            .dev
            .set_format(self.out_t, FourCc::H264, width, height, sizeimage)?;
        if f.fourcc != FourCc::H264 {
            // ustreamer's hint for this failure on a Pi.
            return Err(io::Error::other(format!(
                "driver chose {} instead of H264 (on a Raspberry Pi try start_x=1 in config.txt)",
                f.fourcc
            )));
        }
        self.coded = (width, height, sizeimage);
        Ok(())
    }

    fn input_formats(&mut self) -> io::Result<Vec<FourCc>> {
        Ok(self
            .dev
            .enum_formats(self.in_t)?
            .into_iter()
            .map(|d| d.fourcc)
            .collect())
    }

    fn set_input_format(
        &mut self,
        fourcc: FourCc,
        width: u32,
        height: u32,
        fps: u32,
    ) -> io::Result<InputLayout> {
        let l = self.s_fmt_input(fourcc, width, height)?;
        self.input_size = l.sizeimage;
        // Setting the raw format may reset the coded one; set it again
        // (ustreamer sets OUTPUT before CAPTURE).
        let (w, h, s) = self.coded;
        self.set_coded_format(w, h, s)?;
        if let Err(e) = self.s_parm_input(fps) {
            tracing::warn!(
                "H.264 encoder {}: cannot set input frame interval 1/{fps}: {e}",
                self.dev.path().display()
            );
        }
        Ok(l)
    }

    fn start_streaming(&mut self, input_buffers: u32, capture_buffers: u32) -> io::Result<()> {
        let step = |what: &'static str| {
            move |e: io::Error| io::Error::new(e.kind(), format!("{what}: {e}"))
        };
        let (mut input, mut output) =
            match MmapQueue::new(self.dev.clone(), self.in_t, input_buffers) {
                Ok(input) => (
                    Queue::Mmap(input),
                    Queue::Mmap(
                        MmapQueue::new(self.dev.clone(), self.out_t, capture_buffers)
                            .map_err(step("coded buffers (REQBUFS, QUERYBUF, mmap)"))?,
                    ),
                ),
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) && self.in_t.is_mplane() => {
                    let alloc = Allocator::for_devices().map_err(|a| {
                        io::Error::other(format!(
                            "the driver has no MMAP buffers (REQBUFS: {e}) and {a}"
                        ))
                    })?;
                    tracing::info!(
                        "H.264 encoder {}: the driver has no MMAP buffers (REQBUFS: {e}); \
                         importing DMA-BUFs from {}",
                        self.dev.path().display(),
                        alloc.describe()
                    );
                    let coded = self.dev.get_format(self.out_t)?.sizeimage.max(self.coded.2);
                    (
                        Queue::Dmabuf(
                            DmabufQueue::new(
                                self.dev.clone(),
                                self.in_t,
                                input_buffers,
                                self.input_size,
                                &alloc,
                            )
                            .map_err(step("input DMA-BUFs"))?,
                        ),
                        Queue::Dmabuf(
                            DmabufQueue::new(
                                self.dev.clone(),
                                self.out_t,
                                capture_buffers,
                                coded,
                                &alloc,
                            )
                            .map_err(step("coded DMA-BUFs"))?,
                        ),
                    )
                }
                Err(e) => return Err(step("input buffers (REQBUFS, QUERYBUF, mmap)")(e)),
            };
        // Output queues stream with no buffer queued; capture `start` queues all.
        input.start().map_err(step("STREAMON on the input queue"))?;
        output
            .start()
            .map_err(step("QBUF and STREAMON on the coded queue"))?;
        self.input = Some(input);
        self.output = Some(output);
        Ok(())
    }

    fn free_input(&mut self, timeout: Duration) -> io::Result<Option<u32>> {
        let q = self.input.as_mut().ok_or_else(not_streaming)?;
        if let Some(i) = q.first_free() {
            return Ok(Some(i));
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(b) = q.try_dequeue()? {
                return Ok(Some(b.index));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let r = poll(self.dev.as_raw_fd(), left, PollFor::Output)?;
            if r.error && !r.buffer {
                return Err(io::Error::other("encoder poll reported an error"));
            }
        }
    }

    fn write_input(
        &mut self,
        index: u32,
        f: &mut dyn FnMut(&mut [u8]) -> io::Result<usize>,
    ) -> io::Result<usize> {
        self.input
            .as_mut()
            .ok_or_else(not_streaming)?
            .write(index, f)
    }

    fn queue_input(&mut self, index: u32, bytesused: u32, token: u64) -> io::Result<()> {
        let q = self.input.as_mut().ok_or_else(not_streaming)?;
        q.queue_at(index, bytesused, token)
    }

    fn dequeue_output(
        &mut self,
        timeout: Duration,
        out: &mut Vec<u8>,
    ) -> io::Result<Option<OutBuf>> {
        let q = self.output.as_mut().ok_or_else(not_streaming)?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(b) = q.try_dequeue()? {
                q.read(b.index, b.bytesused as usize, out)?;
                q.requeue(b)?;
                return Ok(Some(OutBuf {
                    token: b.timestamp_us,
                    error: b.error,
                }));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let r = poll(self.dev.as_raw_fd(), left, PollFor::Capture)?;
            if r.error && !r.buffer {
                return Err(io::Error::other("encoder poll reported an error"));
            }
        }
    }
}

fn not_streaming() -> io::Error {
    io::Error::other("encoder is not streaming")
}

/// What an M2M encoder node offers, one line each: queues, raw input
/// formats with the layout `VIDIOC_TRY_FMT` gives for 720p and 1080p, coded
/// formats with their frame sizes (and the two reserved words, where vendor
/// drivers put a profile bitmask and highest level), and every control with
/// its range and menu. Read-only apart from `TRY_FMT`; nothing is started.
pub fn describe(path: &Path) -> io::Result<Vec<String>> {
    let m = RealM2m::open(path)?;
    let mut out = vec![format!(
        "  m2m: {} ({}), {} queues",
        m.cap.card,
        m.cap.driver,
        if m.in_t.is_mplane() {
            "multi-planar"
        } else {
            "single-planar"
        }
    )];
    for (t, what) in [(m.in_t, "input (OUTPUT)"), (m.out_t, "coded (CAPTURE)")] {
        for f in m.dev.enum_formats(t).unwrap_or_default() {
            out.push(format!("  {what}: {} {:?}", f.fourcc, f.description));
            if t == m.in_t {
                for (w, h) in [(1280, 720), (1920, 1080)] {
                    out.push(format!("    try {w}x{h}: {}", m.try_input(f.fourcc, w, h)));
                }
            } else {
                for s in m.dev.enum_frame_sizes(f.fourcc).unwrap_or_default() {
                    out.push(format!("    sizes {s:?}"));
                }
                if let Ok(r) = m.dev.frame_size_reserved(f.fourcc) {
                    out.push(format!(
                        "    frame-size reserved words: {:#x} {:#x}",
                        r[0], r[1]
                    ));
                }
            }
        }
    }
    if let Ok(ion) = std::fs::File::open("/dev/ion") {
        match crate::video::v4l2::dmabuf::ion_heaps(&ion) {
            Ok(heaps) => heaps.iter().for_each(|h| {
                out.push(format!(
                    "  /dev/ion heap {} type {} id {}",
                    h.name, h.type_, h.id
                ))
            }),
            Err(e) => out.push(format!("  /dev/ion: heap query: {e}")),
        }
    }
    for c in m.dev.controls()? {
        let menu: Vec<String> = m
            .dev
            .menu(&c)
            .into_iter()
            .map(|(v, n)| format!("{v}={n}"))
            .collect();
        out.push(format!(
            "  control {:#010x} {:?} type {} {}..{} step {} default {} flags {:#x}{}",
            c.id,
            c.name,
            c.type_,
            c.minimum,
            c.maximum,
            c.step,
            c.default_value,
            c.flags,
            if menu.is_empty() {
                String::new()
            } else {
                format!(" [{}]", menu.join(", "))
            }
        ));
    }
    Ok(out)
}

impl RealM2m {
    /// `VIDIOC_TRY_FMT` on the input queue, as a one-line summary.
    fn try_input(&self, fourcc: FourCc, width: u32, height: u32) -> String {
        let mut f = v4l2_format {
            type_: self.in_t.raw(),
            ..Default::default()
        };
        if self.in_t.is_mplane() {
            f.fmt.pix_mp = v4l2_pix_format_mplane {
                width,
                height,
                pixelformat: fourcc.0,
                field: V4L2_FIELD_ANY,
                ..Default::default()
            };
        } else {
            f.fmt.pix = v4l2_pix_format {
                width,
                height,
                pixelformat: fourcc.0,
                field: V4L2_FIELD_ANY,
                ..Default::default()
            };
        }
        // SAFETY: matching struct.
        if let Err(e) = unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_TRY_FMT, &mut f) } {
            return format!("refused ({e})");
        }
        // SAFETY: plain-old-data union, member chosen by the queue type.
        unsafe {
            if self.in_t.is_mplane() {
                let p = f.fmt.pix_mp;
                let planes: Vec<String> = p.plane_fmt
                    [..(p.num_planes as usize).min(VIDEO_MAX_PLANES)]
                    .iter()
                    .map(|q| format!("{}/{}", q.bytesperline, q.sizeimage))
                    .collect();
                format!(
                    "{} {}x{}, {} plane(s) bytesperline/sizeimage {}",
                    FourCc(p.pixelformat),
                    p.width,
                    p.height,
                    p.num_planes,
                    planes.join(" ")
                )
            } else {
                let p = f.fmt.pix;
                format!(
                    "{} {}x{}, bytesperline {} sizeimage {}",
                    FourCc(p.pixelformat),
                    p.width,
                    p.height,
                    p.bytesperline,
                    p.sizeimage
                )
            }
        }
    }
}
