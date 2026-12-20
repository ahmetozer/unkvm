// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! MMAP buffer streaming on one V4L2 queue (capture or output, single- or
//! multi-planar with one plane).
//!
//! Lifecycle: [`MmapQueue::new`] requests and maps the buffers,
//! [`MmapQueue::start`] queues every capture buffer and turns streaming on,
//! [`MmapQueue::dequeue`] waits (bounded) for a buffer, [`MmapQueue::requeue`]
//! hands it back. Dropping the queue turns streaming off, unmaps and frees the
//! buffers. Capture sources usually want [`MmapQueue::dequeue_latest`], which
//! drains the queue and keeps only the newest frame, as ustreamer does.

use super::device::{poll, BufType, Device, Event, PollFor};
use super::sys::{self, *};
use std::io;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::Duration;

struct Mapping {
    ptr: *mut u8,
    len: usize,
}

/// A dequeued buffer. Must be given back with [`MmapQueue::requeue`] (or
/// dropped together with the queue).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufInfo {
    pub index: u32,
    pub bytesused: u32,
    pub sequence: u32,
    /// Driver timestamp in microseconds (`CLOCK_MONOTONIC` for most drivers).
    pub timestamp_us: u64,
    /// `V4L2_BUF_FLAG_ERROR`: the driver says the data may be corrupt.
    pub error: bool,
}

/// What a bounded wait produced.
#[derive(Debug)]
pub enum Dequeued {
    Buffer(BufInfo),
    Event(Event),
    Timeout,
}

pub struct MmapQueue {
    dev: Arc<Device>,
    t: BufType,
    maps: Vec<Mapping>,
    queued: Vec<bool>,
    streaming: bool,
}

// The mappings are plain memory owned by this value.
unsafe impl Send for MmapQueue {}

impl MmapQueue {
    /// `VIDIOC_REQBUFS` + `VIDIOC_QUERYBUF` + `mmap` for `count` buffers. The
    /// driver may grant a different number; see [`MmapQueue::len`].
    pub fn new(dev: Arc<Device>, t: BufType, count: u32) -> io::Result<Self> {
        let mut req = v4l2_requestbuffers {
            count,
            type_: t.raw(),
            memory: V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        // SAFETY: matching struct.
        unsafe { sys::xioctl(dev.as_raw_fd(), VIDIOC_REQBUFS, &mut req) }?;
        if req.count == 0 {
            return Err(io::Error::other("driver granted no buffers"));
        }
        let mut q = Self {
            dev: dev.clone(),
            t,
            maps: Vec::with_capacity(req.count as usize),
            queued: vec![false; req.count as usize],
            streaming: false,
        };
        for index in 0..req.count {
            let mut planes = [v4l2_plane::default(); VIDEO_MAX_PLANES];
            let mut b = q.blank(index, &mut planes);
            // SAFETY: matching struct; `planes` outlives the call.
            unsafe { sys::xioctl(dev.as_raw_fd(), VIDIOC_QUERYBUF, &mut b) }?;
            let (len, offset) = if t.is_mplane() {
                // SAFETY: union member chosen by queue type.
                (planes[0].length, unsafe { planes[0].m.mem_offset })
            } else {
                // SAFETY: union member chosen by memory type.
                (b.length, unsafe { b.m.offset })
            };
            // off_t is 32-bit on armv7 glibc, so this can fail there.
            #[allow(clippy::unnecessary_fallible_conversions)]
            let offset = libc::off_t::try_from(offset)
                .map_err(|_| io::Error::other("mmap offset out of range"))?;
            // SAFETY: mapping a driver buffer of the size it reported.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    dev.as_raw_fd(),
                    offset,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            q.maps.push(Mapping {
                ptr: ptr.cast(),
                len: len as usize,
            });
        }
        Ok(q)
    }

    /// A zeroed `v4l2_buffer` for `index`; for multi-planar queues it points
    /// at `planes`.
    fn blank(&self, index: u32, planes: &mut [v4l2_plane; VIDEO_MAX_PLANES]) -> v4l2_buffer {
        let mut b = v4l2_buffer {
            index,
            type_: self.t.raw(),
            memory: V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        if self.t.is_mplane() {
            b.m.planes = planes.as_mut_ptr();
            b.length = VIDEO_MAX_PLANES as u32;
        }
        b
    }

    pub fn len(&self) -> usize {
        self.maps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.maps.is_empty()
    }

    pub fn device(&self) -> &Arc<Device> {
        &self.dev
    }

    pub fn buf_type(&self) -> BufType {
        self.t
    }

    /// Mapped memory of buffer `index` (its full length).
    pub fn data(&self, index: u32) -> &[u8] {
        let m = &self.maps[index as usize];
        // SAFETY: live mapping of `len` bytes, unmapped only in Drop.
        unsafe { std::slice::from_raw_parts(m.ptr, m.len) }
    }

    /// Writable memory of buffer `index`, for filling output buffers.
    pub fn data_mut(&mut self, index: u32) -> &mut [u8] {
        let m = &self.maps[index as usize];
        // SAFETY: as in `data`; `&mut self` makes it exclusive on our side.
        unsafe { std::slice::from_raw_parts_mut(m.ptr, m.len) }
    }

    /// Queue buffer `index`. `bytesused` matters for output queues only.
    pub fn queue(&mut self, index: u32, bytesused: u32) -> io::Result<()> {
        self.queue_at(index, bytesused, 0)
    }

    /// Like [`MmapQueue::queue`], with a timestamp in microseconds. On an
    /// output queue of a memory-to-memory codec the driver copies it to the
    /// capture buffers made from this one, so it identifies the frame.
    pub fn queue_at(&mut self, index: u32, bytesused: u32, timestamp_us: u64) -> io::Result<()> {
        let mut planes = [v4l2_plane::default(); VIDEO_MAX_PLANES];
        // Fill the plane before `blank` takes the pointer the kernel reads.
        planes[0].bytesused = bytesused;
        planes[0].length = self.maps[index as usize].len as u32;
        let mut b = self.blank(index, &mut planes);
        b.timestamp = kernel_timeval {
            tv_sec: (timestamp_us / 1_000_000) as i64,
            tv_usec: (timestamp_us % 1_000_000) as i64,
        };
        if self.t.is_mplane() {
            b.length = 1;
        } else {
            b.bytesused = bytesused;
        }
        // SAFETY: matching struct; `planes` outlives the call.
        unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_QBUF, &mut b) }?;
        self.queued[index as usize] = true;
        Ok(())
    }

    /// Give a dequeued capture buffer back to the driver.
    pub fn requeue(&mut self, b: BufInfo) -> io::Result<()> {
        self.queue(b.index, 0)
    }

    /// Indexes not currently owned by the driver (free output buffers).
    pub fn free_buffers(&self) -> impl Iterator<Item = u32> + '_ {
        self.queued
            .iter()
            .enumerate()
            .filter(|(_, q)| !**q)
            .map(|(i, _)| i as u32)
    }

    /// For capture queues, queue all buffers; then `VIDIOC_STREAMON`.
    pub fn start(&mut self) -> io::Result<()> {
        if self.is_capture() {
            for i in 0..self.maps.len() as u32 {
                if !self.queued[i as usize] {
                    self.queue(i, 0)?;
                }
            }
        }
        let mut t = self.t.raw() as i32;
        // SAFETY: STREAMON takes an int.
        unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_STREAMON, &mut t) }?;
        self.streaming = true;
        Ok(())
    }

    /// `VIDIOC_STREAMOFF`; all buffers return to userspace.
    pub fn stop(&mut self) -> io::Result<()> {
        if !self.streaming {
            return Ok(());
        }
        self.streaming = false;
        self.queued.iter_mut().for_each(|q| *q = false);
        let mut t = self.t.raw() as i32;
        // SAFETY: STREAMOFF takes an int.
        unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_STREAMOFF, &mut t) }
    }

    fn is_capture(&self) -> bool {
        matches!(self.t, BufType::VideoCapture | BufType::VideoCaptureMplane)
    }

    /// Non-blocking `VIDIOC_DQBUF`. `Ok(None)` on `EAGAIN`.
    pub fn try_dequeue(&mut self) -> io::Result<Option<BufInfo>> {
        let mut planes = [v4l2_plane::default(); VIDEO_MAX_PLANES];
        let mut b = self.blank(0, &mut planes);
        // SAFETY: matching struct; `planes` outlives the call.
        match unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_DQBUF, &mut b) } {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(e),
        }
        if b.index as usize >= self.maps.len() {
            return Err(io::Error::other(format!(
                "driver returned buffer {} of {}",
                b.index,
                self.maps.len()
            )));
        }
        self.queued[b.index as usize] = false;
        let bytesused = if self.t.is_mplane() {
            planes[0].bytesused
        } else {
            b.bytesused
        };
        let ts = b.timestamp;
        Ok(Some(BufInfo {
            index: b.index,
            bytesused: bytesused.min(self.maps[b.index as usize].len as u32),
            sequence: b.sequence,
            timestamp_us: (ts.tv_sec.max(0) as u64) * 1_000_000 + ts.tv_usec.max(0) as u64,
            error: b.flags & V4L2_BUF_FLAG_ERROR != 0,
        }))
    }

    /// Wait up to `timeout` for a buffer or an event. Events come first: a
    /// source change makes queued frames stale.
    pub fn dequeue(&mut self, timeout: Duration) -> io::Result<Dequeued> {
        let what = if self.is_capture() {
            PollFor::Capture
        } else {
            PollFor::Output
        };
        let r = poll(self.dev.as_raw_fd(), timeout, what)?;
        if r.event {
            return Ok(Dequeued::Event(self.dev.dequeue_event()?));
        }
        if r.buffer || r.error {
            // On POLLERR the DQBUF below reports the actual error.
            if let Some(b) = self.try_dequeue()? {
                return Ok(Dequeued::Buffer(b));
            }
        }
        Ok(Dequeued::Timeout)
    }

    /// Like [`MmapQueue::dequeue`], then drain every further ready buffer and
    /// keep only the newest valid one; older ones are requeued at once.
    /// Buffers flagged `V4L2_BUF_FLAG_ERROR` or failing `valid` are requeued
    /// and not returned. The second value counts skipped (stale or invalid)
    /// buffers.
    pub fn dequeue_latest(
        &mut self,
        timeout: Duration,
        valid: &dyn Fn(&BufInfo, &[u8]) -> bool,
    ) -> io::Result<(Dequeued, u32)> {
        let first = match self.dequeue(timeout)? {
            Dequeued::Buffer(b) => b,
            other => return Ok((other, 0)),
        };
        let mut skipped = 0;
        let mut best: Option<BufInfo> = None;
        let mut next = Some(first);
        while let Some(b) = next {
            let ok = !b.error && valid(&b, &self.data(b.index)[..b.bytesused as usize]);
            if ok {
                if let Some(old) = best.replace(b) {
                    self.requeue(old)?;
                    skipped += 1;
                }
            } else {
                self.requeue(b)?;
                skipped += 1;
            }
            next = self.try_dequeue()?;
        }
        Ok((best.map_or(Dequeued::Timeout, Dequeued::Buffer), skipped))
    }
}

impl Drop for MmapQueue {
    fn drop(&mut self) {
        let _ = self.stop();
        for m in self.maps.drain(..) {
            // SAFETY: mapping created in `new`.
            unsafe { libc::munmap(m.ptr.cast(), m.len) };
        }
        // Free the driver's buffers so the format can change on next open.
        let mut req = v4l2_requestbuffers {
            count: 0,
            type_: self.t.raw(),
            memory: V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        // SAFETY: matching struct.
        let _ = unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_REQBUFS, &mut req) };
    }
}

/// Copy `height` rows of `row_bytes` from a buffer with `stride` bytes per
/// row into `out`, tightly packed. Fails if the buffer is too short.
pub fn copy_packed(
    src: &[u8],
    stride: usize,
    row_bytes: usize,
    height: usize,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    let stride = stride.max(row_bytes);
    let need = stride * height.saturating_sub(1) + row_bytes;
    if height == 0 || src.len() < need {
        return Err(io::Error::other(format!(
            "short frame: {} bytes, need {need}",
            src.len()
        )));
    }
    out.clear();
    if stride == row_bytes {
        out.extend_from_slice(&src[..row_bytes * height]);
    } else {
        out.reserve(row_bytes * height);
        for row in src.chunks(stride).take(height) {
            out.extend_from_slice(&row[..row_bytes]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_packed_strips_stride() {
        let src: Vec<u8> = (0..30).collect(); // 3 rows of 10, 8 used
        let mut out = Vec::new();
        copy_packed(&src, 10, 8, 3, &mut out).unwrap();
        assert_eq!(out.len(), 24);
        assert_eq!(&out[8..16], &src[10..18]);
        // Last row may be short of a full stride.
        copy_packed(&src[..28], 10, 8, 3, &mut out).unwrap();
        assert!(copy_packed(&src[..27], 10, 8, 3, &mut out).is_err());
        // Packed input is a plain copy.
        copy_packed(&src[..24], 8, 8, 3, &mut out).unwrap();
        assert_eq!(out, &src[..24]);
    }
}
