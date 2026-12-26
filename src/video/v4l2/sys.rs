// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Raw V4L2 ABI: `#[repr(C)]` mirrors of the kernel structs, constants and
//! ioctl request numbers, written by hand from `linux/videodev2.h` and
//! `linux/v4l2-controls.h`.
//!
//! 32-bit and 64-bit ARM differ in pointer size and in alignment of unions
//! that contain pointers, so every struct has a size assertion per pointer
//! width (checked at compile time). The 64-bit values were printed by a C
//! program compiled against this machine's kernel headers (aarch64); the
//! 32-bit values are derived from the same headers and from the kernel's
//! compat structs (`drivers/media/v4l2-core/v4l2-compat-ioctl32.c`).
//!
//! Time fields: `v4l2_buffer` and `v4l2_event` carry a timestamp whose C type
//! depends on the libc's `time_t`. We always use the kernel's time64 layout
//! (two `i64`), which is the native layout of every 64-bit kernel and of
//! 32-bit kernels since 5.6, and which 64-bit kernels accept from 32-bit
//! processes (`VIDIOC_QBUF32` etc. in the compat layer). It does not depend on
//! whether musl or glibc is used.

#![allow(non_camel_case_types, dead_code)]

use std::mem::size_of;
use std::os::fd::RawFd;

// ---- ioctl request encoding (asm-generic, used by arm and arm64) ----

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
    assert!(size < (1 << 14));
    (dir << 30) | ((size as u32) << 16) | ((b'V' as u32) << 8) | nr
}
const fn ior<T>(nr: u32) -> u32 {
    ioc(IOC_READ, nr, size_of::<T>())
}
const fn iow<T>(nr: u32) -> u32 {
    ioc(IOC_WRITE, nr, size_of::<T>())
}
const fn iowr<T>(nr: u32) -> u32 {
    ioc(IOC_READ | IOC_WRITE, nr, size_of::<T>())
}

pub const VIDIOC_QUERYCAP: u32 = ior::<v4l2_capability>(0);
pub const VIDIOC_ENUM_FMT: u32 = iowr::<v4l2_fmtdesc>(2);
pub const VIDIOC_G_FMT: u32 = iowr::<v4l2_format>(4);
pub const VIDIOC_S_FMT: u32 = iowr::<v4l2_format>(5);
pub const VIDIOC_REQBUFS: u32 = iowr::<v4l2_requestbuffers>(8);
pub const VIDIOC_QUERYBUF: u32 = iowr::<v4l2_buffer>(9);
pub const VIDIOC_QBUF: u32 = iowr::<v4l2_buffer>(15);
pub const VIDIOC_EXPBUF: u32 = iowr::<v4l2_exportbuffer>(16);
pub const VIDIOC_DQBUF: u32 = iowr::<v4l2_buffer>(17);
pub const VIDIOC_STREAMON: u32 = iow::<i32>(18);
pub const VIDIOC_STREAMOFF: u32 = iow::<i32>(19);
pub const VIDIOC_G_PARM: u32 = iowr::<v4l2_streamparm>(21);
pub const VIDIOC_S_PARM: u32 = iowr::<v4l2_streamparm>(22);
pub const VIDIOC_G_CTRL: u32 = iowr::<v4l2_control>(27);
pub const VIDIOC_S_CTRL: u32 = iowr::<v4l2_control>(28);
pub const VIDIOC_QUERYCTRL: u32 = iowr::<v4l2_queryctrl>(36);
pub const VIDIOC_QUERYMENU: u32 = iowr::<v4l2_querymenu>(37);
pub const VIDIOC_S_INPUT: u32 = iowr::<i32>(39);
pub const VIDIOC_G_EDID: u32 = iowr::<v4l2_edid>(40);
pub const VIDIOC_S_EDID: u32 = iowr::<v4l2_edid>(41);
pub const VIDIOC_TRY_FMT: u32 = iowr::<v4l2_format>(64);
pub const VIDIOC_ENUM_FRAMESIZES: u32 = iowr::<v4l2_frmsizeenum>(74);
pub const VIDIOC_ENUM_FRAMEINTERVALS: u32 = iowr::<v4l2_frmivalenum>(75);
pub const VIDIOC_S_DV_TIMINGS: u32 = iowr::<v4l2_dv_timings>(87);
pub const VIDIOC_G_DV_TIMINGS: u32 = iowr::<v4l2_dv_timings>(88);
pub const VIDIOC_DQEVENT: u32 = ior::<v4l2_event>(89);
pub const VIDIOC_SUBSCRIBE_EVENT: u32 = iow::<v4l2_event_subscription>(90);
pub const VIDIOC_UNSUBSCRIBE_EVENT: u32 = iow::<v4l2_event_subscription>(91);
pub const VIDIOC_QUERY_DV_TIMINGS: u32 = ior::<v4l2_dv_timings>(99);

// ---- constants ----

pub const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
pub const V4L2_CAP_VIDEO_OUTPUT: u32 = 0x0000_0002;
pub const V4L2_CAP_VIDEO_CAPTURE_MPLANE: u32 = 0x0000_1000;
pub const V4L2_CAP_VIDEO_OUTPUT_MPLANE: u32 = 0x0000_2000;
pub const V4L2_CAP_VIDEO_M2M_MPLANE: u32 = 0x0000_4000;
pub const V4L2_CAP_VIDEO_M2M: u32 = 0x0000_8000;
pub const V4L2_CAP_META_CAPTURE: u32 = 0x0080_0000;
pub const V4L2_CAP_STREAMING: u32 = 0x0400_0000;
pub const V4L2_CAP_IO_MC: u32 = 0x2000_0000;
pub const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

pub const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
pub const V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE: u32 = 9;
pub const V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE: u32 = 10;

pub const V4L2_MEMORY_MMAP: u32 = 1;
pub const V4L2_FIELD_ANY: u32 = 0;
pub const V4L2_FIELD_NONE: u32 = 1;
pub const V4L2_BUF_FLAG_ERROR: u32 = 0x0000_0040;
pub const V4L2_FMT_FLAG_COMPRESSED: u32 = 0x0001;

pub const V4L2_FRMSIZE_TYPE_DISCRETE: u32 = 1;
pub const V4L2_FRMSIZE_TYPE_CONTINUOUS: u32 = 2;
pub const V4L2_FRMSIZE_TYPE_STEPWISE: u32 = 3;
pub const V4L2_FRMIVAL_TYPE_DISCRETE: u32 = 1;
pub const V4L2_FRMIVAL_TYPE_CONTINUOUS: u32 = 2;
pub const V4L2_FRMIVAL_TYPE_STEPWISE: u32 = 3;
pub const V4L2_CAP_TIMEPERFRAME: u32 = 0x1000;

pub const V4L2_EVENT_EOS: u32 = 2;
pub const V4L2_EVENT_SOURCE_CHANGE: u32 = 5;
pub const V4L2_EVENT_SRC_CH_RESOLUTION: u32 = 1;

pub const V4L2_DV_BT_656_1120: u32 = 0;

pub const V4L2_CID_USER_BASE: u32 = 0x0098_0900;
pub const V4L2_CID_DV_CLASS_BASE: u32 = 0x00a0_0900;
/// `V4L2_CID_JPEG_CLASS_BASE + 3`.
pub const V4L2_CID_JPEG_COMPRESSION_QUALITY: u32 = 0x009d_0903;
pub const V4L2_CID_DV_RX_POWER_PRESENT: u32 = V4L2_CID_DV_CLASS_BASE + 100;
/// TC358743 private controls (`drivers/media/i2c/tc358743.c`, ustreamer `chip.c`).
pub const V4L2_CID_USER_TC358743_BASE: u32 = V4L2_CID_USER_BASE + 0x1080;
pub const TC358743_CID_AUDIO_SAMPLING_RATE: u32 = V4L2_CID_USER_TC358743_BASE;
pub const TC358743_CID_AUDIO_PRESENT: u32 = V4L2_CID_USER_TC358743_BASE + 1;
pub const TC358743_CID_LANES_ENOUGH: u32 = V4L2_CID_USER_TC358743_BASE + 2;

pub const VIDEO_MAX_PLANES: usize = 8;

pub const fn fourcc(s: &[u8; 4]) -> u32 {
    (s[0] as u32) | ((s[1] as u32) << 8) | ((s[2] as u32) << 16) | ((s[3] as u32) << 24)
}
pub const V4L2_PIX_FMT_UYVY: u32 = fourcc(b"UYVY");
pub const V4L2_PIX_FMT_YUYV: u32 = fourcc(b"YUYV");
pub const V4L2_PIX_FMT_YUV420: u32 = fourcc(b"YU12");
pub const V4L2_PIX_FMT_NV12: u32 = fourcc(b"NV12");
pub const V4L2_PIX_FMT_MJPEG: u32 = fourcc(b"MJPG");
pub const V4L2_PIX_FMT_JPEG: u32 = fourcc(b"JPEG");
pub const V4L2_PIX_FMT_H264: u32 = fourcc(b"H264");
pub const V4L2_PIX_FMT_RGB24: u32 = fourcc(b"RGB3");
pub const V4L2_PIX_FMT_BGR24: u32 = fourcc(b"BGR3");

// ---- structs ----

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_capability {
    pub driver: [u8; 16],
    pub card: [u8; 32],
    pub bus_info: [u8; 32],
    pub version: u32,
    pub capabilities: u32,
    pub device_caps: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_fmtdesc {
    pub index: u32,
    pub type_: u32,
    pub flags: u32,
    pub description: [u8; 32],
    pub pixelformat: u32,
    pub mbus_code: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_fract {
    pub numerator: u32,
    pub denominator: u32,
}

/// `v4l2_frmsizeenum`; the union is `discrete {w, h}` or
/// `stepwise {min_w, max_w, step_w, min_h, max_h, step_h}`, both plain u32s.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_frmsizeenum {
    pub index: u32,
    pub pixel_format: u32,
    pub type_: u32,
    pub u: [u32; 6],
    pub reserved: [u32; 2],
}

/// `v4l2_frmivalenum`; the union is `discrete` (a fract) or
/// `stepwise {min, max, step}` (three fracts).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_frmivalenum {
    pub index: u32,
    pub pixel_format: u32,
    pub width: u32,
    pub height: u32,
    pub type_: u32,
    pub u: [v4l2_fract; 3],
    pub reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_pix_format {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub priv_: u32,
    pub flags: u32,
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

/// Packed in C, but every field sits at its natural alignment, so `repr(C)`
/// gives the same layout (asserted below).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_plane_pix_format {
    pub sizeimage: u32,
    pub bytesperline: u32,
    pub reserved: [u16; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_pix_format_mplane {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub colorspace: u32,
    pub plane_fmt: [v4l2_plane_pix_format; VIDEO_MAX_PLANES],
    pub num_planes: u8,
    pub flags: u8,
    pub ycbcr_enc: u8,
    pub quantization: u8,
    pub xfer_func: u8,
    pub reserved: [u8; 7],
}

/// The C union also holds `v4l2_window`, which contains pointers; the
/// zero-length `c_ulong` array gives the union pointer alignment.
#[repr(C)]
#[derive(Clone, Copy)]
pub union v4l2_format_fmt {
    pub pix: v4l2_pix_format,
    pub pix_mp: v4l2_pix_format_mplane,
    pub raw_data: [u8; 200],
    _align: [libc::c_ulong; 0],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_format {
    pub type_: u32,
    pub fmt: v4l2_format_fmt,
}

impl Default for v4l2_format {
    fn default() -> Self {
        Self {
            type_: 0,
            fmt: v4l2_format_fmt { raw_data: [0; 200] },
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_requestbuffers {
    pub count: u32,
    pub type_: u32,
    pub memory: u32,
    pub capabilities: u32,
    pub flags: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_timecode {
    pub type_: u32,
    pub flags: u32,
    pub frames: u8,
    pub seconds: u8,
    pub minutes: u8,
    pub hours: u8,
    pub userbits: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union v4l2_plane_m {
    pub mem_offset: u32,
    pub userptr: libc::c_ulong,
    pub fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_plane {
    pub bytesused: u32,
    pub length: u32,
    pub m: v4l2_plane_m,
    pub data_offset: u32,
    pub reserved: [u32; 11],
}

impl Default for v4l2_plane {
    fn default() -> Self {
        Self {
            bytesused: 0,
            length: 0,
            m: v4l2_plane_m { userptr: 0 },
            data_offset: 0,
            reserved: [0; 11],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union v4l2_buffer_m {
    pub offset: u32,
    pub userptr: libc::c_ulong,
    pub planes: *mut v4l2_plane,
    pub fd: i32,
}

/// Kernel time64 layout (see the module docs).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct kernel_timeval {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_buffer {
    pub index: u32,
    pub type_: u32,
    pub bytesused: u32,
    pub flags: u32,
    pub field: u32,
    pub timestamp: kernel_timeval,
    pub timecode: v4l2_timecode,
    pub sequence: u32,
    pub memory: u32,
    pub m: v4l2_buffer_m,
    pub length: u32,
    pub reserved2: u32,
    pub request_fd: i32,
}

impl Default for v4l2_buffer {
    fn default() -> Self {
        Self {
            index: 0,
            type_: 0,
            bytesused: 0,
            flags: 0,
            field: 0,
            timestamp: kernel_timeval::default(),
            timecode: v4l2_timecode::default(),
            sequence: 0,
            memory: 0,
            m: v4l2_buffer_m { userptr: 0 },
            length: 0,
            reserved2: 0,
            request_fd: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_exportbuffer {
    pub type_: u32,
    pub index: u32,
    pub plane: u32,
    pub flags: u32,
    pub fd: i32,
    pub reserved: [u32; 11],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_captureparm {
    pub capability: u32,
    pub capturemode: u32,
    pub timeperframe: v4l2_fract,
    pub extendedmode: u32,
    pub readbuffers: u32,
    pub reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union v4l2_streamparm_parm {
    pub capture: v4l2_captureparm,
    pub raw_data: [u8; 200],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_streamparm {
    pub type_: u32,
    pub parm: v4l2_streamparm_parm,
}

impl Default for v4l2_streamparm {
    fn default() -> Self {
        Self {
            type_: 0,
            parm: v4l2_streamparm_parm { raw_data: [0; 200] },
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_control {
    pub id: u32,
    pub value: i32,
}

/// `v4l2_queryctrl` (68 bytes on every architecture).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_queryctrl {
    pub id: u32,
    pub type_: u32,
    pub name: [u8; 32],
    pub minimum: i32,
    pub maximum: i32,
    pub step: i32,
    pub default_value: i32,
    pub flags: u32,
    pub reserved: [u32; 2],
}

/// `v4l2_querymenu`: packed in C, so the union with an `__s64` adds no
/// alignment (44 bytes everywhere); only the name member is used here.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_querymenu {
    pub id: u32,
    pub index: u32,
    pub name: [u8; 32],
    pub reserved: u32,
}

pub const V4L2_CTRL_FLAG_DISABLED: u32 = 0x0001;
pub const V4L2_CTRL_FLAG_NEXT_CTRL: u32 = 0x8000_0000;
pub const V4L2_CTRL_TYPE_MENU: u32 = 3;
pub const V4L2_CTRL_TYPE_CTRL_CLASS: u32 = 6;
pub const V4L2_CTRL_TYPE_INTEGER_MENU: u32 = 9;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_event_subscription {
    pub type_: u32,
    pub id: u32,
    pub flags: u32,
    pub reserved: [u32; 5],
}

/// Kernel time64 layout (see the module docs).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct kernel_timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

/// The C union holds an `s64` member, hence `u64` alignment for `u`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct v4l2_event {
    pub type_: u32,
    pub u: [u64; 8],
    pub pending: u32,
    pub sequence: u32,
    pub timestamp: kernel_timespec,
    pub id: u32,
    pub reserved: [u32; 8],
}

/// `v4l2_bt_timings`, packed in C. `pixelclock` is a u64 at offset 16, so the
/// natural layout already matches; it is split into two u32 here so the
/// struct has 4-byte alignment like the packed C struct.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_bt_timings {
    pub width: u32,
    pub height: u32,
    pub interlaced: u32,
    pub polarities: u32,
    pub pixelclock: [u32; 2],
    pub hfrontporch: u32,
    pub hsync: u32,
    pub hbackporch: u32,
    pub vfrontporch: u32,
    pub vsync: u32,
    pub vbackporch: u32,
    pub il_vfrontporch: u32,
    pub il_vsync: u32,
    pub il_vbackporch: u32,
    pub standards: u32,
    pub flags: u32,
    pub picture_aspect: v4l2_fract,
    pub cea861_vic: u8,
    pub hdmi_vic: u8,
    pub reserved: [u8; 46],
}

impl v4l2_bt_timings {
    pub fn pixelclock(&self) -> u64 {
        // Host byte order; arm and arm64 Linux are little-endian.
        u64::from(self.pixelclock[0]) | (u64::from(self.pixelclock[1]) << 32)
    }
    pub fn set_pixelclock(&mut self, v: u64) {
        self.pixelclock = [v as u32, (v >> 32) as u32];
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union v4l2_dv_timings_u {
    pub bt: v4l2_bt_timings,
    pub reserved: [u32; 32],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_dv_timings {
    pub type_: u32,
    pub u: v4l2_dv_timings_u,
}

impl Default for v4l2_dv_timings {
    fn default() -> Self {
        Self {
            type_: 0,
            u: v4l2_dv_timings_u { reserved: [0; 32] },
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct v4l2_edid {
    pub pad: u32,
    pub start_block: u32,
    pub blocks: u32,
    pub reserved: [u32; 5],
    pub edid: *mut u8,
}

// ---- layout assertions, per pointer width ----

macro_rules! sizes {
    ($($t:ty => $s64:expr, $s32:expr;)*) => {
        $(
            #[cfg(target_pointer_width = "64")]
            const _: () = assert!(size_of::<$t>() == $s64);
            #[cfg(target_pointer_width = "32")]
            const _: () = assert!(size_of::<$t>() == $s32);
        )*
    };
}

sizes! {
    v4l2_capability => 104, 104;
    v4l2_fmtdesc => 64, 64;
    v4l2_frmsizeenum => 44, 44;
    v4l2_frmivalenum => 52, 52;
    v4l2_pix_format => 48, 48;
    v4l2_plane_pix_format => 20, 20;
    v4l2_pix_format_mplane => 192, 192;
    v4l2_format => 208, 204;
    v4l2_requestbuffers => 20, 20;
    v4l2_timecode => 16, 16;
    v4l2_plane => 64, 60;
    v4l2_buffer => 88, 80;
    v4l2_exportbuffer => 64, 64;
    v4l2_streamparm => 204, 204;
    v4l2_control => 8, 8;
    v4l2_queryctrl => 68, 68;
    v4l2_querymenu => 44, 44;
    v4l2_event_subscription => 32, 32;
    v4l2_event => 136, 136;
    v4l2_bt_timings => 124, 124;
    v4l2_dv_timings => 132, 132;
    v4l2_edid => 40, 36;
}

// Offsets that differ between 32 and 64 bit, or that are easy to get wrong.
macro_rules! offsets {
    ($($t:ident . $f:ident => $o64:expr, $o32:expr;)*) => {
        $(
            #[cfg(target_pointer_width = "64")]
            const _: () = assert!(std::mem::offset_of!($t, $f) == $o64);
            #[cfg(target_pointer_width = "32")]
            const _: () = assert!(std::mem::offset_of!($t, $f) == $o32);
        )*
    };
}

offsets! {
    v4l2_buffer.timestamp => 24, 24;
    v4l2_buffer.timecode => 40, 40;
    v4l2_buffer.sequence => 56, 56;
    v4l2_buffer.memory => 60, 60;
    v4l2_buffer.m => 64, 64;
    v4l2_buffer.length => 72, 68;
    v4l2_buffer.request_fd => 80, 76;
    v4l2_event.u => 8, 8;
    v4l2_event.pending => 72, 72;
    v4l2_event.timestamp => 80, 80;
    v4l2_event.id => 96, 96;
    v4l2_format.fmt => 8, 4;
    v4l2_plane.m => 8, 8;
    v4l2_plane.data_offset => 16, 12;
    v4l2_edid.edid => 32, 32;
    v4l2_pix_format_mplane.plane_fmt => 20, 20;
    v4l2_pix_format_mplane.num_planes => 180, 180;
    v4l2_bt_timings.pixelclock => 16, 16;
    v4l2_bt_timings.standards => 60, 60;
    v4l2_bt_timings.cea861_vic => 76, 76;
}

// Request numbers that embed a pointer-width-dependent size.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(
    VIDIOC_QBUF == 0xc058_560f && VIDIOC_G_FMT == 0xc0d0_5604 && VIDIOC_S_EDID == 0xc028_5629
);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(
    VIDIOC_QBUF == 0xc050_560f && VIDIOC_G_FMT == 0xc0cc_5604 && VIDIOC_S_EDID == 0xc024_5629
);

// ---- calling ----

/// `ioctl` retried on `EINTR`. The request is a `u32`; libc's parameter type
/// differs between glibc (`c_ulong`) and musl (`c_int`), hence the `as _`.
///
/// # Safety
/// `arg` must point to the struct type that `req` encodes.
pub unsafe fn xioctl<T>(fd: RawFd, req: u32, arg: *mut T) -> std::io::Result<()> {
    loop {
        // SAFETY: forwarded to the caller.
        let r = unsafe { libc::ioctl(fd, req as _, arg) };
        if r >= 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// NUL-terminated C string field to `String`.
pub fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values printed by a C program built against `/usr/include/linux/videodev2.h`
    /// on this aarch64 machine.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn request_numbers_match_kernel_headers_64() {
        let want: &[(u32, u32)] = &[
            (VIDIOC_QUERYCAP, 0x8068_5600),
            (VIDIOC_ENUM_FMT, 0xc040_5602),
            (VIDIOC_G_FMT, 0xc0d0_5604),
            (VIDIOC_S_FMT, 0xc0d0_5605),
            (VIDIOC_REQBUFS, 0xc014_5608),
            (VIDIOC_QUERYBUF, 0xc058_5609),
            (VIDIOC_QBUF, 0xc058_560f),
            (VIDIOC_DQBUF, 0xc058_5611),
            (VIDIOC_EXPBUF, 0xc040_5610),
            (VIDIOC_STREAMON, 0x4004_5612),
            (VIDIOC_STREAMOFF, 0x4004_5613),
            (VIDIOC_G_PARM, 0xc0cc_5615),
            (VIDIOC_S_PARM, 0xc0cc_5616),
            (VIDIOC_G_CTRL, 0xc008_561b),
            (VIDIOC_S_CTRL, 0xc008_561c),
            (VIDIOC_QUERYCTRL, 0xc044_5624),
            (VIDIOC_QUERYMENU, 0xc02c_5625),
            (VIDIOC_S_INPUT, 0xc004_5627),
            (VIDIOC_G_EDID, 0xc028_5628),
            (VIDIOC_S_EDID, 0xc028_5629),
            (VIDIOC_TRY_FMT, 0xc0d0_5640),
            (VIDIOC_ENUM_FRAMESIZES, 0xc02c_564a),
            (VIDIOC_ENUM_FRAMEINTERVALS, 0xc034_564b),
            (VIDIOC_S_DV_TIMINGS, 0xc084_5657),
            (VIDIOC_G_DV_TIMINGS, 0xc084_5658),
            (VIDIOC_QUERY_DV_TIMINGS, 0x8084_5663),
            (VIDIOC_DQEVENT, 0x8088_5659),
            (VIDIOC_SUBSCRIBE_EVENT, 0x4020_565a),
            (VIDIOC_UNSUBSCRIBE_EVENT, 0x4020_565b),
        ];
        for (i, (got, exp)) in want.iter().enumerate() {
            assert_eq!(got, exp, "entry {i}: {got:#x} != {exp:#x}");
        }
    }

    #[test]
    fn constants_match_kernel_headers() {
        assert_eq!(V4L2_PIX_FMT_UYVY, 0x5956_5955);
        assert_eq!(V4L2_PIX_FMT_YUYV, 0x5659_5559);
        assert_eq!(V4L2_PIX_FMT_MJPEG, 0x4750_4a4d);
        assert_eq!(V4L2_PIX_FMT_JPEG, 0x4745_504a);
        assert_eq!(V4L2_PIX_FMT_YUV420, 0x3231_5559);
        assert_eq!(V4L2_PIX_FMT_NV12, 0x3231_564e);
        assert_eq!(V4L2_PIX_FMT_H264, 0x3436_3248);
        assert_eq!(V4L2_CID_DV_RX_POWER_PRESENT, 0x00a0_0964);
    }

    #[test]
    fn bt_pixelclock_roundtrip() {
        let mut dv = v4l2_dv_timings::default();
        // SAFETY: plain-old-data union.
        let bt = unsafe { &mut dv.u.bt };
        bt.set_pixelclock(148_500_000);
        assert_eq!(bt.pixelclock(), 148_500_000);
        let raw: [u8; 132] = unsafe { std::mem::transmute(dv) };
        assert_eq!(&raw[20..28], &148_500_000u64.to_le_bytes());
    }
}
