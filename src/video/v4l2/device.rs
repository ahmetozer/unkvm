// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! A V4L2 device node: open, capabilities, format and frame-size enumeration,
//! formats, frame rate, controls, events, DV timings and EDID. Nothing here
//! assumes a particular driver.

use super::sys::{self, *};
use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Owned file descriptor of an opened `/dev/videoN` (non-blocking).
pub struct Device {
    fd: OwnedFd,
    path: PathBuf,
}

/// Result of `VIDIOC_QUERYCAP`. `caps` are the capabilities of this node
/// (`device_caps` when the driver reports them, else `capabilities`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capability {
    pub driver: String,
    pub card: String,
    pub bus_info: String,
    pub caps: u32,
}

/// What kind of video node this is, judged from `VIDIOC_QUERYCAP` alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    /// HDMI-to-CSI bridge behind the Pi's CSI receiver (`unicam`, `rp1-cfe`).
    CsiBridge,
    /// USB Video Class device, such as a USB HDMI dongle.
    Uvc,
    /// Memory-to-memory node (hardware codec, ISP); never a capture source.
    MemToMem,
    /// Some other capture-capable node.
    OtherCapture,
    /// Not usable for capture (metadata, output-only, ...).
    NotCapture,
}

impl Capability {
    pub fn has(&self, cap: u32) -> bool {
        self.caps & cap != 0
    }
    pub fn is_capture(&self) -> bool {
        self.has(V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_VIDEO_CAPTURE_MPLANE)
    }
    pub fn is_m2m(&self) -> bool {
        self.has(V4L2_CAP_VIDEO_M2M | V4L2_CAP_VIDEO_M2M_MPLANE)
    }
    /// Buffer type for capturing: single-planar preferred, like ustreamer.
    pub fn capture_buf_type(&self) -> Option<BufType> {
        if self.has(V4L2_CAP_VIDEO_CAPTURE) {
            Some(BufType::VideoCapture)
        } else if self.has(V4L2_CAP_VIDEO_CAPTURE_MPLANE) {
            Some(BufType::VideoCaptureMplane)
        } else {
            None
        }
    }

    /// Classify by driver name and capabilities. The Pi's codec and ISP nodes
    /// (`bcm2835-codec`, `bcm2835-isp`, `rpi-hevc-dec`, `pispbe`) are M2M or
    /// metadata nodes and never come out as capture sources.
    pub fn kind(&self) -> DeviceKind {
        if self.is_m2m() {
            return DeviceKind::MemToMem;
        }
        if !self.is_capture() {
            return DeviceKind::NotCapture;
        }
        match self.driver.as_str() {
            "uvcvideo" => DeviceKind::Uvc,
            "unicam" | "rp1-cfe" => DeviceKind::CsiBridge,
            d if d.starts_with("bcm2835-isp") || d == "pispbe" => DeviceKind::MemToMem,
            _ => DeviceKind::OtherCapture,
        }
    }
}

/// `enum v4l2_buf_type` values this code uses (names follow V4L2).
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufType {
    VideoCapture,
    VideoOutput,
    VideoCaptureMplane,
    VideoOutputMplane,
}

impl BufType {
    pub fn raw(self) -> u32 {
        match self {
            BufType::VideoCapture => V4L2_BUF_TYPE_VIDEO_CAPTURE,
            BufType::VideoOutput => V4L2_BUF_TYPE_VIDEO_OUTPUT,
            BufType::VideoCaptureMplane => V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE,
            BufType::VideoOutputMplane => V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE,
        }
    }
    pub fn is_mplane(self) -> bool {
        matches!(
            self,
            BufType::VideoCaptureMplane | BufType::VideoOutputMplane
        )
    }
}

/// Four-character code, displayed as text (`UYVY`, `MJPG`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FourCc(pub u32);

impl FourCc {
    pub const UYVY: FourCc = FourCc(V4L2_PIX_FMT_UYVY);
    pub const YUYV: FourCc = FourCc(V4L2_PIX_FMT_YUYV);
    pub const YUV420: FourCc = FourCc(V4L2_PIX_FMT_YUV420);
    pub const NV12: FourCc = FourCc(V4L2_PIX_FMT_NV12);
    pub const MJPEG: FourCc = FourCc(V4L2_PIX_FMT_MJPEG);
    pub const JPEG: FourCc = FourCc(V4L2_PIX_FMT_JPEG);
    pub const H264: FourCc = FourCc(V4L2_PIX_FMT_H264);
}

impl std::fmt::Display for FourCc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for b in self.0.to_le_bytes() {
            let c = if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '?'
            };
            write!(f, "{c}")?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for FourCc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FourCc({self})")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatDesc {
    pub fourcc: FourCc,
    pub description: String,
    pub compressed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameSizes {
    Discrete(Vec2),
    /// Continuous ranges are reported as stepwise with step 1.
    Stepwise {
        min: Vec2,
        max: Vec2,
        step: Vec2,
    },
}

/// One control as `VIDIOC_QUERYCTRL` describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlInfo {
    pub id: u32,
    pub type_: u32,
    pub name: String,
    pub minimum: i32,
    pub maximum: i32,
    pub step: i32,
    pub default_value: i32,
    pub flags: u32,
}

impl ControlInfo {
    pub fn is_menu(&self) -> bool {
        self.type_ == V4L2_CTRL_TYPE_MENU || self.type_ == V4L2_CTRL_TYPE_INTEGER_MENU
    }
}

impl From<&v4l2_queryctrl> for ControlInfo {
    fn from(q: &v4l2_queryctrl) -> Self {
        Self {
            id: q.id,
            type_: q.type_,
            name: sys::cstr(&q.name),
            minimum: q.minimum,
            maximum: q.maximum,
            step: q.step,
            default_value: q.default_value,
            flags: q.flags,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vec2 {
    pub width: u32,
    pub height: u32,
}

/// A frame interval as a fraction of seconds (1/30 = 30 fps).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fract {
    pub num: u32,
    pub den: u32,
}

impl Fract {
    pub fn fps(self) -> f64 {
        if self.num == 0 {
            0.0
        } else {
            f64::from(self.den) / f64::from(self.num)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameIntervals {
    Discrete(Fract),
    Stepwise { min: Fract, max: Fract, step: Fract },
}

/// The negotiated image format (plane 0 for multi-planar queues).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixFormat {
    pub fourcc: FourCc,
    pub width: u32,
    pub height: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
}

/// BT.656/1120 digital video timings, the subset we act on. `raw` keeps the
/// full struct so it can be handed back to `VIDIOC_S_DV_TIMINGS` unchanged.
#[derive(Clone, Copy)]
pub struct DvTimings {
    pub width: u32,
    pub height: u32,
    pub interlaced: bool,
    pub pixelclock: u64,
    raw: v4l2_dv_timings,
}

impl DvTimings {
    /// Build timings from total frame size, for tests and fakes.
    pub fn new(width: u32, height: u32, pixelclock: u64, htotal: u32, vtotal: u32) -> Self {
        let mut raw = v4l2_dv_timings {
            type_: V4L2_DV_BT_656_1120,
            ..Default::default()
        };
        // SAFETY: plain-old-data union.
        let bt = unsafe { &mut raw.u.bt };
        bt.width = width;
        bt.height = height;
        bt.set_pixelclock(pixelclock);
        bt.hsync = htotal.saturating_sub(width);
        bt.vsync = vtotal.saturating_sub(height);
        Self::from_raw(raw)
    }

    fn from_raw(raw: v4l2_dv_timings) -> Self {
        // SAFETY: plain-old-data union; `bt` is the only member with meaning.
        let bt = unsafe { raw.u.bt };
        Self {
            width: bt.width,
            height: bt.height,
            interlaced: bt.interlaced != 0,
            pixelclock: bt.pixelclock(),
            raw,
        }
    }

    /// Frame rate in Hz, as the kernel's `v4l2_print_dv_timings` computes it.
    pub fn fps(&self) -> f64 {
        // SAFETY: plain-old-data union.
        let bt = unsafe { self.raw.u.bt };
        let htot = u64::from(bt.width + bt.hfrontporch + bt.hsync + bt.hbackporch);
        let mut vtot = u64::from(
            bt.height
                + bt.vfrontporch
                + bt.vsync
                + bt.vbackporch
                + bt.il_vfrontporch
                + bt.il_vsync
                + bt.il_vbackporch,
        );
        if bt.interlaced != 0 {
            vtot /= 2;
        }
        if htot * vtot == 0 {
            return 0.0;
        }
        let centi = 100 * self.pixelclock / (htot * vtot);
        centi as f64 / 100.0
    }
}

impl std::fmt::Debug for DvTimings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}x{}{}{:.2} (pixclk {})",
            self.width,
            self.height,
            if self.interlaced { "i" } else { "p" },
            self.fps(),
            self.pixelclock
        )
    }
}

impl PartialEq for DvTimings {
    fn eq(&self, o: &Self) -> bool {
        self.width == o.width
            && self.height == o.height
            && self.interlaced == o.interlaced
            && self.pixelclock == o.pixelclock
    }
}

/// Why `VIDIOC_QUERY_DV_TIMINGS` gave no timings.
#[derive(Debug)]
pub enum DvQueryError {
    /// `ENOLINK`: no signal (TC358743: no TMDS).
    NoSignal,
    /// `ENOLCK`: signal but no sync, or timings out of range (`ERANGE`).
    NoSync,
    /// `ENOTTY`/`ENODATA`/`EINVAL`: this input has no DV timings (UVC, sensors).
    Unsupported,
    Io(io::Error),
}

impl std::fmt::Display for DvQueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DvQueryError::NoSignal => write!(f, "no signal"),
            DvQueryError::NoSync => write!(f, "no sync"),
            DvQueryError::Unsupported => write!(f, "DV timings not supported"),
            DvQueryError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// A dequeued event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// `V4L2_EVENT_SOURCE_CHANGE`; `changes` has `V4L2_EVENT_SRC_CH_RESOLUTION`.
    SourceChange {
        changes: u32,
    },
    Eos,
    Other(u32),
}

/// True for errors that mean the device node went away or is not there.
pub fn is_gone(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENODEV) | Some(libc::ENOENT) | Some(libc::ENXIO) | Some(libc::EIO)
    )
}

/// True for errors that mean "this ioctl or control does not exist here".
pub fn is_unsupported(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOTTY) | Some(libc::EINVAL) | Some(libc::ENODATA) | Some(libc::EOPNOTSUPP)
    )
}

impl Device {
    /// Open read-write and non-blocking (as ustreamer does).
    pub fn open(path: &Path) -> io::Result<Self> {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        Ok(Self {
            fd: f.into(),
            path: path.to_owned(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn ioctl<T>(&self, req: u32, arg: &mut T) -> io::Result<()> {
        // SAFETY: every caller passes the struct type `req` was built from.
        unsafe { sys::xioctl(self.fd.as_raw_fd(), req, arg as *mut T) }
    }

    pub fn query_cap(&self) -> io::Result<Capability> {
        let mut c = v4l2_capability::default();
        self.ioctl(VIDIOC_QUERYCAP, &mut c)?;
        let caps = if c.capabilities & V4L2_CAP_DEVICE_CAPS != 0 {
            c.device_caps
        } else {
            c.capabilities
        };
        Ok(Capability {
            driver: cstr(&c.driver),
            card: cstr(&c.card),
            bus_info: cstr(&c.bus_info),
            caps,
        })
    }

    pub fn set_input(&self, index: i32) -> io::Result<()> {
        let mut i = index;
        self.ioctl(VIDIOC_S_INPUT, &mut i)
    }

    pub fn enum_formats(&self, t: BufType) -> io::Result<Vec<FormatDesc>> {
        let mut out = Vec::new();
        for index in 0..256 {
            let mut d = v4l2_fmtdesc {
                index,
                type_: t.raw(),
                ..Default::default()
            };
            match self.ioctl(VIDIOC_ENUM_FMT, &mut d) {
                Ok(()) => out.push(FormatDesc {
                    fourcc: FourCc(d.pixelformat),
                    description: cstr(&d.description),
                    compressed: d.flags & V4L2_FMT_FLAG_COMPRESSED != 0,
                }),
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    pub fn enum_frame_sizes(&self, fourcc: FourCc) -> io::Result<Vec<FrameSizes>> {
        let mut out = Vec::new();
        for index in 0..1024 {
            let mut s = v4l2_frmsizeenum {
                index,
                pixel_format: fourcc.0,
                ..Default::default()
            };
            match self.ioctl(VIDIOC_ENUM_FRAMESIZES, &mut s) {
                Ok(()) => {
                    let u = s.u;
                    match s.type_ {
                        V4L2_FRMSIZE_TYPE_DISCRETE => out.push(FrameSizes::Discrete(Vec2 {
                            width: u[0],
                            height: u[1],
                        })),
                        V4L2_FRMSIZE_TYPE_CONTINUOUS | V4L2_FRMSIZE_TYPE_STEPWISE => {
                            let cont = s.type_ == V4L2_FRMSIZE_TYPE_CONTINUOUS;
                            out.push(FrameSizes::Stepwise {
                                min: Vec2 {
                                    width: u[0],
                                    height: u[3],
                                },
                                max: Vec2 {
                                    width: u[1],
                                    height: u[4],
                                },
                                step: Vec2 {
                                    width: if cont { 1 } else { u[2] },
                                    height: if cont { 1 } else { u[5] },
                                },
                            });
                            break; // only index 0 is valid for these types
                        }
                        _ => {}
                    }
                }
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    pub fn enum_frame_intervals(
        &self,
        fourcc: FourCc,
        width: u32,
        height: u32,
    ) -> io::Result<Vec<FrameIntervals>> {
        let mut out = Vec::new();
        let f = |x: v4l2_fract| Fract {
            num: x.numerator,
            den: x.denominator,
        };
        for index in 0..1024 {
            let mut s = v4l2_frmivalenum {
                index,
                pixel_format: fourcc.0,
                width,
                height,
                ..Default::default()
            };
            match self.ioctl(VIDIOC_ENUM_FRAMEINTERVALS, &mut s) {
                Ok(()) => match s.type_ {
                    V4L2_FRMIVAL_TYPE_DISCRETE => out.push(FrameIntervals::Discrete(f(s.u[0]))),
                    V4L2_FRMIVAL_TYPE_CONTINUOUS | V4L2_FRMIVAL_TYPE_STEPWISE => {
                        out.push(FrameIntervals::Stepwise {
                            min: f(s.u[0]),
                            max: f(s.u[1]),
                            step: f(s.u[2]),
                        });
                        break;
                    }
                    _ => {}
                },
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    fn pix_from(t: BufType, f: &v4l2_format) -> PixFormat {
        // SAFETY: plain-old-data union, member chosen by the queue type.
        unsafe {
            if t.is_mplane() {
                let p = f.fmt.pix_mp;
                PixFormat {
                    fourcc: FourCc(p.pixelformat),
                    width: p.width,
                    height: p.height,
                    bytesperline: p.plane_fmt[0].bytesperline,
                    sizeimage: p.plane_fmt[0].sizeimage,
                }
            } else {
                let p = f.fmt.pix;
                PixFormat {
                    fourcc: FourCc(p.pixelformat),
                    width: p.width,
                    height: p.height,
                    bytesperline: p.bytesperline,
                    sizeimage: p.sizeimage,
                }
            }
        }
    }

    pub fn get_format(&self, t: BufType) -> io::Result<PixFormat> {
        let mut f = v4l2_format {
            type_: t.raw(),
            ..Default::default()
        };
        self.ioctl(VIDIOC_G_FMT, &mut f)?;
        Ok(Self::pix_from(t, &f))
    }

    /// `VIDIOC_S_FMT` with progressive field order and one plane. Returns what
    /// the driver chose, which may differ from the request. `sizeimage` is
    /// only a hint (used by encoders on their compressed queue); 0 lets the
    /// driver decide.
    pub fn set_format(
        &self,
        t: BufType,
        fourcc: FourCc,
        width: u32,
        height: u32,
        sizeimage: u32,
    ) -> io::Result<PixFormat> {
        let mut f = v4l2_format {
            type_: t.raw(),
            ..Default::default()
        };
        if t.is_mplane() {
            let mut p = v4l2_pix_format_mplane {
                width,
                height,
                pixelformat: fourcc.0,
                field: V4L2_FIELD_ANY,
                num_planes: 1,
                ..Default::default()
            };
            p.plane_fmt[0].sizeimage = sizeimage;
            f.fmt.pix_mp = p;
        } else {
            f.fmt.pix = v4l2_pix_format {
                width,
                height,
                pixelformat: fourcc.0,
                field: V4L2_FIELD_ANY,
                sizeimage,
                ..Default::default()
            };
        }
        self.ioctl(VIDIOC_S_FMT, &mut f)?;
        Ok(Self::pix_from(t, &f))
    }

    /// Current frame interval, if the driver supports `VIDIOC_G_PARM`.
    pub fn get_frame_interval(&self, t: BufType) -> io::Result<Option<Fract>> {
        let mut p = v4l2_streamparm {
            type_: t.raw(),
            ..Default::default()
        };
        self.ioctl(VIDIOC_G_PARM, &mut p)?;
        // SAFETY: plain-old-data union.
        let c = unsafe { p.parm.capture };
        if c.capability & V4L2_CAP_TIMEPERFRAME == 0 {
            return Ok(None);
        }
        Ok(Some(Fract {
            num: c.timeperframe.numerator,
            den: c.timeperframe.denominator,
        }))
    }

    /// Ask for a frame interval; returns what the driver chose. `Ok(None)` if
    /// the device cannot change it.
    pub fn set_frame_interval(&self, t: BufType, iv: Fract) -> io::Result<Option<Fract>> {
        if self.get_frame_interval(t)?.is_none() {
            return Ok(None);
        }
        let mut p = v4l2_streamparm {
            type_: t.raw(),
            ..Default::default()
        };
        p.parm.capture = v4l2_captureparm {
            timeperframe: v4l2_fract {
                numerator: iv.num,
                denominator: iv.den,
            },
            ..Default::default()
        };
        self.ioctl(VIDIOC_S_PARM, &mut p)?;
        // SAFETY: plain-old-data union.
        let c = unsafe { p.parm.capture };
        Ok(Some(Fract {
            num: c.timeperframe.numerator,
            den: c.timeperframe.denominator,
        }))
    }

    pub fn get_control(&self, id: u32) -> io::Result<i32> {
        let mut c = v4l2_control { id, value: 0 };
        self.ioctl(VIDIOC_G_CTRL, &mut c)?;
        Ok(c.value)
    }

    pub fn set_control(&self, id: u32, value: i32) -> io::Result<()> {
        let mut c = v4l2_control { id, value };
        self.ioctl(VIDIOC_S_CTRL, &mut c)
    }

    /// `VIDIOC_QUERYCTRL` for one control; `Ok(None)` if the driver has no
    /// such control (`EINVAL`) or reports it disabled.
    pub fn query_control(&self, id: u32) -> io::Result<Option<ControlInfo>> {
        let mut q = v4l2_queryctrl {
            id,
            ..Default::default()
        };
        match self.ioctl(VIDIOC_QUERYCTRL, &mut q) {
            Ok(()) if q.flags & V4L2_CTRL_FLAG_DISABLED == 0 => Ok(Some(ControlInfo::from(&q))),
            Ok(()) => Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Every control the driver lists (`V4L2_CTRL_FLAG_NEXT_CTRL`), class
    /// headings left out.
    pub fn controls(&self) -> io::Result<Vec<ControlInfo>> {
        let mut out = Vec::new();
        let mut id = 0;
        for _ in 0..1024 {
            let mut q = v4l2_queryctrl {
                id: id | V4L2_CTRL_FLAG_NEXT_CTRL,
                ..Default::default()
            };
            match self.ioctl(VIDIOC_QUERYCTRL, &mut q) {
                Ok(()) => {
                    id = q.id;
                    if q.type_ != V4L2_CTRL_TYPE_CTRL_CLASS {
                        out.push(ControlInfo::from(&q));
                    }
                }
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// The menu entries of a menu control the driver accepts, as
    /// `(value, name)`; values it skips (`EINVAL`) are left out.
    pub fn menu(&self, c: &ControlInfo) -> Vec<(i32, String)> {
        if !c.is_menu() {
            return Vec::new();
        }
        (c.minimum.max(0)..=c.maximum.min(255))
            .filter_map(|i| {
                let mut m = v4l2_querymenu {
                    id: c.id,
                    index: i as u32,
                    ..Default::default()
                };
                self.ioctl(VIDIOC_QUERYMENU, &mut m).ok()?;
                let name = if c.type_ == V4L2_CTRL_TYPE_INTEGER_MENU {
                    let mut b = [0u8; 8];
                    b.copy_from_slice(&m.name[..8]);
                    i64::from_ne_bytes(b).to_string()
                } else {
                    sys::cstr(&m.name)
                };
                Some((i, name))
            })
            .collect()
    }

    /// The two `reserved` words of `VIDIOC_ENUM_FRAMESIZES` index 0. Some
    /// vendor encoders (MediaTek's `mtk-vcodec-enc`) put the supported
    /// profile bitmask and highest level there.
    pub fn frame_size_reserved(&self, fourcc: FourCc) -> io::Result<[u32; 2]> {
        let mut s = v4l2_frmsizeenum {
            index: 0,
            pixel_format: fourcc.0,
            ..Default::default()
        };
        self.ioctl(VIDIOC_ENUM_FRAMESIZES, &mut s)?;
        Ok(s.reserved)
    }

    pub fn subscribe_event(&self, type_: u32, id: u32) -> io::Result<()> {
        let mut s = v4l2_event_subscription {
            type_,
            id,
            ..Default::default()
        };
        self.ioctl(VIDIOC_SUBSCRIBE_EVENT, &mut s)
    }

    /// Dequeue one pending event (call when `poll` reports `POLLPRI`).
    pub fn dequeue_event(&self) -> io::Result<Event> {
        let mut ev = v4l2_event::default();
        self.ioctl(VIDIOC_DQEVENT, &mut ev)?;
        Ok(match ev.type_ {
            V4L2_EVENT_SOURCE_CHANGE => Event::SourceChange {
                // `struct v4l2_event_src_change { __u32 changes; }` at the start of `u`.
                changes: ev.u[0] as u32,
            },
            V4L2_EVENT_EOS => Event::Eos,
            t => Event::Other(t),
        })
    }

    pub fn query_dv_timings(&self) -> Result<DvTimings, DvQueryError> {
        let mut t = v4l2_dv_timings::default();
        match self.ioctl(VIDIOC_QUERY_DV_TIMINGS, &mut t) {
            Ok(()) => Ok(DvTimings::from_raw(t)),
            Err(e) => Err(match e.raw_os_error() {
                Some(libc::ENOLINK) => DvQueryError::NoSignal,
                Some(libc::ENOLCK) | Some(libc::ERANGE) => DvQueryError::NoSync,
                Some(libc::ENOTTY) | Some(libc::ENODATA) | Some(libc::EINVAL) => {
                    DvQueryError::Unsupported
                }
                _ => DvQueryError::Io(e),
            }),
        }
    }

    pub fn set_dv_timings(&self, t: &DvTimings) -> io::Result<()> {
        let mut raw = t.raw;
        self.ioctl(VIDIOC_S_DV_TIMINGS, &mut raw)
    }

    /// Read the EDID of pad 0 (up to 4 blocks of 128 bytes).
    pub fn get_edid(&self) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; 4 * 128];
        let mut e = v4l2_edid {
            pad: 0,
            start_block: 0,
            blocks: 4,
            reserved: [0; 5],
            edid: buf.as_mut_ptr(),
        };
        self.ioctl(VIDIOC_G_EDID, &mut e)?;
        buf.truncate(e.blocks.min(4) as usize * 128);
        Ok(buf)
    }

    /// Load an EDID into pad 0 (what `v4l2-ctl --set-edid` does). The length
    /// must be a multiple of 128.
    pub fn set_edid(&self, edid: &[u8]) -> io::Result<()> {
        if edid.is_empty() || !edid.len().is_multiple_of(128) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "EDID length must be a non-zero multiple of 128",
            ));
        }
        let mut buf = edid.to_vec();
        let mut e = v4l2_edid {
            pad: 0,
            start_block: 0,
            blocks: (edid.len() / 128) as u32,
            reserved: [0; 5],
            edid: buf.as_mut_ptr(),
        };
        self.ioctl(VIDIOC_S_EDID, &mut e)
    }
}

impl AsRawFd for Device {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// What `poll` saw on a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ready {
    /// A buffer can be dequeued (`POLLIN` or `POLLOUT`).
    pub buffer: bool,
    /// An event is pending (`POLLPRI`).
    pub event: bool,
    /// `POLLERR`/`POLLHUP`: the device is gone or the queue is not streaming.
    pub error: bool,
}

/// Which readiness [`poll`] waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollFor {
    /// A filled capture buffer, or an event.
    Capture,
    /// A free output buffer, or an event.
    Output,
    /// Events only. Use this while not streaming: vb2 reports `POLLERR` at
    /// once for `POLLIN`/`POLLOUT` on a queue that is not streaming.
    EventsOnly,
}

/// Wait up to `timeout` for buffers and/or events.
pub fn poll(fd: RawFd, timeout: std::time::Duration, what: PollFor) -> io::Result<Ready> {
    let want = match what {
        PollFor::Capture => libc::POLLIN | libc::POLLPRI,
        PollFor::Output => libc::POLLOUT | libc::POLLPRI,
        PollFor::EventsOnly => libc::POLLPRI,
    };
    let mut p = libc::pollfd {
        fd,
        events: want,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: one valid pollfd.
    let r = unsafe { libc::poll(&mut p, 1, ms) };
    if r < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok(Ready::default());
        }
        return Err(e);
    }
    Ok(Ready {
        buffer: p.revents & (libc::POLLIN | libc::POLLOUT) != 0,
        event: p.revents & libc::POLLPRI != 0,
        error: p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(driver: &str, caps: u32) -> Capability {
        Capability {
            driver: driver.into(),
            card: String::new(),
            bus_info: String::new(),
            caps,
        }
    }

    #[test]
    fn classify() {
        let c = V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING;
        assert_eq!(cap("unicam", c).kind(), DeviceKind::CsiBridge);
        assert_eq!(cap("rp1-cfe", c).kind(), DeviceKind::CsiBridge);
        assert_eq!(cap("uvcvideo", c).kind(), DeviceKind::Uvc);
        assert_eq!(
            cap(
                "bcm2835-codec",
                V4L2_CAP_VIDEO_M2M_MPLANE | V4L2_CAP_STREAMING
            )
            .kind(),
            DeviceKind::MemToMem
        );
        assert_eq!(cap("bcm2835-isp", c).kind(), DeviceKind::MemToMem);
        assert_eq!(
            cap("uvcvideo", V4L2_CAP_META_CAPTURE | V4L2_CAP_STREAMING).kind(),
            DeviceKind::NotCapture
        );
        assert_eq!(cap("vivid", c).kind(), DeviceKind::OtherCapture);
        assert_eq!(
            cap("x", V4L2_CAP_VIDEO_CAPTURE_MPLANE).capture_buf_type(),
            Some(BufType::VideoCaptureMplane)
        );
    }

    #[test]
    fn fourcc_display() {
        assert_eq!(FourCc::UYVY.to_string(), "UYVY");
        assert_eq!(FourCc::MJPEG.to_string(), "MJPG");
    }

    #[test]
    fn dv_fps_1080p60_and_50() {
        // CEA-861 1080p60: 2200x1125 total at 148.5 MHz.
        let t = DvTimings::new(1920, 1080, 148_500_000, 2200, 1125);
        assert!((t.fps() - 60.0).abs() < 0.01, "{t:?}");
        // 1080p50: 2640x1125 total at 148.5 MHz.
        let t = DvTimings::new(1920, 1080, 148_500_000, 2640, 1125);
        assert!((t.fps() - 50.0).abs() < 0.01, "{t:?}");
    }

    #[test]
    fn missing_device_is_not_found() {
        let e = Device::open(Path::new("/dev/unkvm-no-such-video"))
            .err()
            .unwrap();
        assert!(is_gone(&e), "{e:?}");
    }

    #[test]
    fn non_v4l2_file_gives_enotty() {
        // /dev/null accepts open(O_RDWR) but no V4L2 ioctls.
        let d = Device::open(Path::new("/dev/null")).unwrap();
        let e = d.query_cap().unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOTTY));
        assert!(matches!(
            d.query_dv_timings(),
            Err(DvQueryError::Unsupported)
        ));
    }
}
