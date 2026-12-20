// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! V4L2 layer shared by every capture and codec path.
//!
//! - [`sys`]: raw ABI (structs, ioctl numbers), with per-target size checks.
//! - [`device`]: a device node: capabilities and classification, format /
//!   frame-size / frame-interval enumeration, formats, frame rate, controls,
//!   events, DV timings, EDID, `poll`.
//! - [`stream`]: MMAP buffer queues (capture or output, single- or
//!   multi-planar) with bounded dequeue.
//! - [`source`]: [`V4l2Source`], the HDMI-CSI bridge (TC358743) source.
//! - [`uvc`]: [`UvcSource`], USB HDMI dongles (MJPEG or YUYV).
//! - [`detect`]: finding the capture device (`video.device = "auto"`).
//! - [`edid`]: the built-in EDID and the hex file format.
//!
//! Direct ioctls through `libc` were chosen over the `v4l2r` crate.

pub mod detect;
pub mod device;
pub mod dmabuf;
pub mod edid;
pub mod source;
pub mod stream;
pub mod sys;
pub mod uvc;

pub use device::{
    BufType, Capability, Device, DeviceKind, DvQueryError, DvTimings, Event, FormatDesc, FourCc,
    Fract, FrameIntervals, FrameSizes, PixFormat, PollFor, Ready, Vec2,
};
pub use source::{CaptureDevice, Opener, RealDevice, Timing, V4l2Config, V4l2Source, Wait};
pub use stream::{copy_packed, BufInfo, Dequeued, MmapQueue};
pub use uvc::{UvcConfig, UvcSource};
