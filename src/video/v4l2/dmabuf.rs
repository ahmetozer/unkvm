// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Multi-planar (one plane) V4L2 queues whose buffers are DMA-BUFs allocated
//! by userspace (`V4L2_MEMORY_DMABUF`), and the allocators for them.
//!
//! Two reasons to use them instead of the driver's MMAP buffers:
//!
//! - Speed. The Pi's `vb2-dma-contig` MMAP buffers are mapped uncached, so
//!   reading a decoded 720p picture out of one takes the CPU about as long as
//!   decoding it in software. CMA heap buffers are mapped cached;
//!   `DMA_BUF_IOCTL_SYNC` around each access makes the CPU and the device see
//!   each other's writes.
//! - Necessity. MediaTek's vendor `mtk-vcodec-enc` (kernel 4.14, built with
//!   `CONFIG_VB2_MEDIATEK_DMA_CONTIG`) gives its queues `mtk_dma_contig_memops`,
//!   which has no `alloc`/`mmap`: `VIDIOC_REQBUFS` with MMAP fails with
//!   `EINVAL` and only imported DMA-BUFs work. Those kernels have no DMA-BUF
//!   heaps but the legacy ION interface, whose multimedia heap maps a buffer
//!   for the importing device through the M4U IOMMU when the codec attaches it
//!   (`ion_mm_heap_dma_buf_config`, then `m4u_alloc_mva_sg`).
//!
//! ION buffers are allocated uncached (write-combined in userspace) and
//! never synced: MediaTek's ION logs a line for every cache sync, which at
//! 30 frames a second would flood the kernel log, and an uncached mapping
//! needs no sync. Writing a raw frame into write-combined memory is a plain
//! sequential copy; reading the small coded output from it is cheap enough.
//!
//! The ION heap must be one that maps for the device: the multimedia heap
//! (`ION_HEAP_TYPE_MULTIMEDIA`, MediaTek) or a DMA (CMA) heap. MediaTek's ION
//! hands a *system* heap buffer to a device without mapping it, so the
//! device would get no valid address; that heap is never used.

use super::device::{BufType, Device};
use super::stream::BufInfo;
use super::sys::{self, *};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const V4L2_MEMORY_DMABUF: u32 = 4;

// ---- DMA-BUF heaps (linux/dma-heap.h) ----

#[repr(C)]
#[derive(Default)]
struct DmaHeapAllocationData {
    len: u64,
    fd: u32,
    fd_flags: u32,
    heap_flags: u64,
}

/// `_IOWR('H', 0, struct dma_heap_allocation_data)`.
const DMA_HEAP_IOCTL_ALLOC: u32 = (3 << 30) | (24 << 16) | ((b'H' as u32) << 8);
/// `_IOW('b', 0, struct dma_buf_sync)`.
const DMA_BUF_IOCTL_SYNC: u32 = (1 << 30) | (8 << 16) | ((b'b' as u32) << 8);
const DMA_BUF_SYNC_READ: u64 = 1;
const DMA_BUF_SYNC_WRITE: u64 = 2;
const DMA_BUF_SYNC_START: u64 = 0;
const DMA_BUF_SYNC_END: u64 = 4;

// ---- legacy ION (drivers/staging/android/uapi/ion.h before 4.12, and
// vendor kernels that kept it) ----

#[repr(C)]
#[derive(Default)]
struct IonAllocationData {
    len: usize,
    align: usize,
    heap_id_mask: u32,
    flags: u32,
    handle: i32,
}

#[repr(C)]
#[derive(Default)]
struct IonFdData {
    handle: i32,
    fd: i32,
}

#[repr(C)]
#[derive(Default)]
struct IonHandleData {
    handle: i32,
}

#[repr(C)]
#[derive(Default)]
struct IonHeapQuery {
    cnt: u32,
    reserved0: u32,
    heaps: u64,
    reserved1: u32,
    reserved2: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IonHeapData {
    name: [u8; 32],
    type_: u32,
    heap_id: u32,
    reserved: [u32; 3],
}

const fn ion_iowr(nr: u32, size: usize) -> u32 {
    (3 << 30) | ((size as u32) << 16) | ((b'I' as u32) << 8) | nr
}
const ION_IOC_ALLOC: u32 = ion_iowr(0, std::mem::size_of::<IonAllocationData>());
const ION_IOC_FREE: u32 = ion_iowr(1, std::mem::size_of::<IonHandleData>());
const ION_IOC_SHARE: u32 = ion_iowr(4, std::mem::size_of::<IonFdData>());
const ION_IOC_HEAP_QUERY: u32 = ion_iowr(8, std::mem::size_of::<IonHeapQuery>());

/// `ION_HEAP_TYPE_DMA` (CMA, physically contiguous).
pub const ION_HEAP_TYPE_DMA: u32 = 4;
/// MediaTek's `ION_HEAP_TYPE_MULTIMEDIA` (M4U-mapped for the attaching device).
pub const ION_HEAP_TYPE_MULTIMEDIA: u32 = 10;

/// One ION heap as `ION_IOC_HEAP_QUERY` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IonHeap {
    pub name: String,
    pub type_: u32,
    pub id: u32,
}

/// Every heap `/dev/ion` offers.
pub fn ion_heaps(ion: &std::fs::File) -> io::Result<Vec<IonHeap>> {
    let mut q = IonHeapQuery::default();
    // SAFETY: matching struct; `heaps` 0 asks for the count only.
    unsafe { sys::xioctl(ion.as_raw_fd(), ION_IOC_HEAP_QUERY, &mut q) }?;
    let n = q.cnt.min(64) as usize;
    let mut data = vec![
        IonHeapData {
            name: [0; 32],
            type_: 0,
            heap_id: 0,
            reserved: [0; 3],
        };
        n
    ];
    q.heaps = data.as_mut_ptr() as u64;
    q.cnt = n as u32;
    // SAFETY: `heaps` points at `cnt` entries that outlive the call.
    let r = unsafe { sys::xioctl(ion.as_raw_fd(), ION_IOC_HEAP_QUERY, &mut q) };
    // MediaTek's 4.14 `ion_query_heaps` fills the entries and `cnt` but
    // never sets its result to 0 on that path, so it returns EINVAL after
    // success (the struct is still copied back). Accept that when entries
    // came back.
    let filled = data.iter().take_while(|h| h.name[0] != 0).count();
    match r {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) && filled > 0 => {
            q.cnt = filled as u32;
        }
        Err(e) => return Err(e),
    }
    Ok(data[..(q.cnt as usize).min(n)]
        .iter()
        .map(|h| IonHeap {
            name: sys::cstr(&h.name),
            type_: h.type_,
            id: h.heap_id,
        })
        .collect())
}

/// The ION heap to give a device: the multimedia heap if there is one,
/// else a DMA (CMA) heap. Never the system heap (see the module docs).
/// Of several of a type, the lowest id: MediaTek lists `ion_mm_heap` (10)
/// and purpose-bound ones such as `ion_mm_heap_for_camera` (12).
pub fn ion_device_heap(heaps: &[IonHeap]) -> Option<&IonHeap> {
    let of = |t| {
        heaps
            .iter()
            .filter(move |h| h.type_ == t)
            .min_by_key(|h| h.id)
    };
    of(ION_HEAP_TYPE_MULTIMEDIA).or_else(|| of(ION_HEAP_TYPE_DMA))
}

/// Where DMA-BUFs come from.
pub enum Allocator {
    /// A DMA-BUF heap (`/dev/dma_heap/<name>`); buffers mapped cached and
    /// synced around CPU access.
    Heap { file: std::fs::File, path: PathBuf },
    /// Legacy ION with this heap; buffers uncached, never synced.
    Ion { file: std::fs::File, heap: IonHeap },
}

impl Allocator {
    pub fn heap(path: &Path) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        Ok(Self::Heap {
            file,
            path: path.to_owned(),
        })
    }

    /// `/dev/ion` with [`ion_device_heap`].
    pub fn ion(path: &Path) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        let heaps = ion_heaps(&file)?;
        let heap = ion_device_heap(&heaps).cloned().ok_or_else(|| {
            let names: Vec<String> = heaps
                .iter()
                .map(|h| format!("{} (type {})", h.name, h.type_))
                .collect();
            io::Error::other(format!(
                "{} has no multimedia or DMA heap (it has: {})",
                path.display(),
                names.join(", ")
            ))
        })?;
        Ok(Self::Ion { file, heap })
    }

    /// The first allocator this machine offers for buffers a device imports:
    /// a DMA-BUF heap (CMA), then legacy ION.
    pub fn for_devices() -> io::Result<Self> {
        let cma = Path::new("/dev/dma_heap/linux,cma");
        if cma.exists() {
            return Self::heap(cma);
        }
        let ion = Path::new("/dev/ion");
        if ion.exists() {
            return Self::ion(ion);
        }
        Err(io::Error::other(
            "no DMA-BUF allocator (neither /dev/dma_heap/linux,cma nor /dev/ion)",
        ))
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Heap { path, .. } => path.display().to_string(),
            Self::Ion { heap, .. } => format!("/dev/ion heap {} (id {})", heap.name, heap.id),
        }
    }

    fn synced(&self) -> bool {
        matches!(self, Self::Heap { .. })
    }

    /// One buffer of `len` bytes (a multiple of the page size).
    fn alloc(&self, len: usize) -> io::Result<OwnedFd> {
        match self {
            Self::Heap { file, .. } => {
                let mut a = DmaHeapAllocationData {
                    len: len as u64,
                    fd_flags: (libc::O_RDWR | libc::O_CLOEXEC) as u32,
                    ..Default::default()
                };
                // SAFETY: matching struct.
                unsafe { sys::xioctl(file.as_raw_fd(), DMA_HEAP_IOCTL_ALLOC, &mut a) }?;
                // SAFETY: the kernel just handed us this fd.
                Ok(unsafe { OwnedFd::from_raw_fd(a.fd as i32) })
            }
            Self::Ion { file, heap } => {
                let mut a = IonAllocationData {
                    len,
                    align: 4096,
                    heap_id_mask: 1 << heap.id,
                    flags: 0, // uncached
                    handle: 0,
                };
                // SAFETY: matching struct.
                unsafe { sys::xioctl(file.as_raw_fd(), ION_IOC_ALLOC, &mut a) }?;
                let mut s = IonFdData {
                    handle: a.handle,
                    fd: -1,
                };
                // SAFETY: matching struct.
                let shared = unsafe { sys::xioctl(file.as_raw_fd(), ION_IOC_SHARE, &mut s) };
                // The DMA-BUF holds its own reference; the handle is not needed.
                let mut h = IonHandleData { handle: a.handle };
                // SAFETY: matching struct.
                let _ = unsafe { sys::xioctl(file.as_raw_fd(), ION_IOC_FREE, &mut h) };
                shared?;
                // SAFETY: the kernel just handed us this fd.
                Ok(unsafe { OwnedFd::from_raw_fd(s.fd) })
            }
        }
    }
}

// ---- the queue ----

struct Buf {
    fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
}

pub struct DmabufQueue {
    dev: Arc<Device>,
    t: BufType,
    bufs: Vec<Buf>,
    queued: Vec<bool>,
    streaming: bool,
    synced: bool,
}

// The mappings are plain memory owned by this value.
unsafe impl Send for DmabufQueue {}

fn sync(fd: &OwnedFd, flags: u64) -> io::Result<()> {
    let mut f = flags;
    // SAFETY: the ioctl takes a u64.
    unsafe { sys::xioctl(fd.as_raw_fd(), DMA_BUF_IOCTL_SYNC, &mut f) }
}

impl DmabufQueue {
    /// Allocate `count` buffers of `size` bytes, map them, and
    /// `VIDIOC_REQBUFS` with `V4L2_MEMORY_DMABUF`. Only multi-planar queues.
    pub fn new(
        dev: Arc<Device>,
        t: BufType,
        count: u32,
        size: u32,
        alloc: &Allocator,
    ) -> io::Result<Self> {
        if !t.is_mplane() {
            return Err(io::Error::other("DMA-BUF queues need a multi-planar queue"));
        }
        let mut q = Self {
            dev,
            t,
            bufs: Vec::new(),
            queued: Vec::new(),
            streaming: false,
            synced: alloc.synced(),
        };
        let len = (size as usize).div_ceil(4096) * 4096;
        let prot = if q.is_capture() {
            libc::PROT_READ
        } else {
            libc::PROT_READ | libc::PROT_WRITE
        };
        for _ in 0..count {
            let fd = alloc.alloc(len)?;
            // SAFETY: mapping the whole buffer we allocated.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    prot,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            q.bufs.push(Buf {
                fd,
                ptr: ptr.cast(),
                len,
            });
        }
        let mut req = v4l2_requestbuffers {
            count,
            type_: t.raw(),
            memory: V4L2_MEMORY_DMABUF,
            ..Default::default()
        };
        // SAFETY: matching struct.
        unsafe { sys::xioctl(q.dev.as_raw_fd(), VIDIOC_REQBUFS, &mut req) }?;
        if (req.count as usize) < q.bufs.len() {
            q.bufs.truncate(req.count as usize);
        }
        if q.bufs.is_empty() {
            return Err(io::Error::other("driver granted no buffers"));
        }
        q.queued = vec![false; q.bufs.len()];
        Ok(q)
    }

    fn is_capture(&self) -> bool {
        matches!(self.t, BufType::VideoCapture | BufType::VideoCaptureMplane)
    }

    pub fn len(&self) -> usize {
        self.bufs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bufs.is_empty()
    }

    fn blank(&self, index: u32, planes: &mut [v4l2_plane; VIDEO_MAX_PLANES]) -> v4l2_buffer {
        let mut b = v4l2_buffer {
            index,
            type_: self.t.raw(),
            memory: V4L2_MEMORY_DMABUF,
            ..Default::default()
        };
        b.m.planes = planes.as_mut_ptr();
        b.length = VIDEO_MAX_PLANES as u32;
        b
    }

    /// `VIDIOC_QBUF` of buffer `index` with `bytesused` and a timestamp
    /// (both ignored by capture queues).
    pub fn queue_at(&mut self, index: u32, bytesused: u32, timestamp_us: u64) -> io::Result<()> {
        let hb = &self.bufs[index as usize];
        let mut planes = [v4l2_plane::default(); VIDEO_MAX_PLANES];
        planes[0].m.fd = hb.fd.as_raw_fd();
        planes[0].length = hb.len as u32;
        planes[0].bytesused = bytesused;
        let mut b = self.blank(index, &mut planes);
        b.length = 1;
        b.timestamp = kernel_timeval {
            tv_sec: (timestamp_us / 1_000_000) as i64,
            tv_usec: (timestamp_us % 1_000_000) as i64,
        };
        // SAFETY: matching struct; `planes` outlives the call.
        unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_QBUF, &mut b) }?;
        self.queued[index as usize] = true;
        Ok(())
    }

    pub fn queue(&mut self, index: u32) -> io::Result<()> {
        self.queue_at(index, 0, 0)
    }

    /// Buffers userspace owns.
    pub fn free_buffers(&self) -> impl Iterator<Item = u32> + '_ {
        self.queued
            .iter()
            .enumerate()
            .filter(|(_, q)| !**q)
            .map(|(i, _)| i as u32)
    }

    /// Capture queues: queue every buffer first. Then `VIDIOC_STREAMON`.
    pub fn start(&mut self) -> io::Result<()> {
        if self.is_capture() {
            for i in 0..self.bufs.len() as u32 {
                if !self.queued[i as usize] {
                    self.queue(i)?;
                }
            }
        }
        let mut t = self.t.raw() as i32;
        // SAFETY: STREAMON takes an int.
        unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_STREAMON, &mut t) }?;
        self.streaming = true;
        Ok(())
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
        let i = b.index as usize;
        if i >= self.bufs.len() {
            return Err(io::Error::other(format!(
                "driver returned buffer {i} of {}",
                self.bufs.len()
            )));
        }
        self.queued[i] = false;
        let ts = b.timestamp;
        Ok(Some(BufInfo {
            index: b.index,
            bytesused: planes[0].bytesused.min(self.bufs[i].len as u32),
            sequence: b.sequence,
            timestamp_us: (ts.tv_sec.max(0) as u64) * 1_000_000 + ts.tv_usec.max(0) as u64,
            error: b.flags & V4L2_BUF_FLAG_ERROR != 0,
        }))
    }

    /// Let `f` read the first `len` bytes of buffer `index`, with the CPU
    /// caches synchronised around it when the allocator needs that.
    pub fn read(&self, index: u32, len: usize, f: &mut dyn FnMut(&[u8])) -> io::Result<()> {
        let hb = &self.bufs[index as usize];
        if self.synced {
            sync(&hb.fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ)?;
        }
        // SAFETY: live mapping of `hb.len` bytes, unmapped only in Drop.
        let data = unsafe { std::slice::from_raw_parts(hb.ptr, hb.len) };
        f(&data[..len.min(hb.len)]);
        if self.synced {
            sync(&hb.fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ)?;
        }
        Ok(())
    }

    /// Let `f` fill buffer `index` (output queues), synchronised likewise.
    pub fn write<R>(&mut self, index: u32, f: impl FnOnce(&mut [u8]) -> R) -> io::Result<R> {
        let hb = &self.bufs[index as usize];
        if self.synced {
            sync(&hb.fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE)?;
        }
        // SAFETY: live, writable mapping of `hb.len` bytes, unmapped only
        // in Drop; `&mut self` makes it exclusive.
        let data = unsafe { std::slice::from_raw_parts_mut(hb.ptr, hb.len) };
        let r = f(data);
        if self.synced {
            sync(&hb.fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE)?;
        }
        Ok(r)
    }

    pub fn requeue(&mut self, b: BufInfo) -> io::Result<()> {
        self.queue(b.index)
    }
}

impl Drop for DmabufQueue {
    fn drop(&mut self) {
        if self.streaming {
            let mut t = self.t.raw() as i32;
            // SAFETY: STREAMOFF takes an int.
            let _ = unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_STREAMOFF, &mut t) };
        }
        let mut req = v4l2_requestbuffers {
            count: 0,
            type_: self.t.raw(),
            memory: V4L2_MEMORY_DMABUF,
            ..Default::default()
        };
        // SAFETY: matching struct.
        let _ = unsafe { sys::xioctl(self.dev.as_raw_fd(), VIDIOC_REQBUFS, &mut req) };
        for b in self.bufs.drain(..) {
            // SAFETY: mapping created in `new`; the fd closes when `b` drops.
            unsafe { libc::munmap(b.ptr.cast(), b.len) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers() {
        assert_eq!(DMA_HEAP_IOCTL_ALLOC, 0xc018_4800);
        assert_eq!(DMA_BUF_IOCTL_SYNC, 0x4008_6200);
        assert_eq!(std::mem::size_of::<DmaHeapAllocationData>(), 24);
        assert_eq!(std::mem::size_of::<IonHeapData>(), 52);
        assert_eq!(ION_IOC_HEAP_QUERY, 0xc018_4908);
        assert_eq!(ION_IOC_SHARE, 0xc008_4904);
        assert_eq!(ION_IOC_FREE, 0xc004_4901);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn ion_alloc_number_64() {
        // struct ion_allocation_data with 64-bit size_t: 32 bytes.
        assert_eq!(ION_IOC_ALLOC, 0xc020_4900);
    }

    #[cfg(target_pointer_width = "32")]
    #[test]
    fn ion_alloc_number_32() {
        assert_eq!(ION_IOC_ALLOC, 0xc014_4900);
    }

    #[test]
    fn heap_choice_never_takes_the_system_heap() {
        let h = |name: &str, type_, id| IonHeap {
            name: name.into(),
            type_,
            id,
        };
        let sys_only = [h("ion_system_heap", 0, 0)];
        assert_eq!(ion_device_heap(&sys_only), None);
        // As a MediaTek ION lists them (descending ids).
        let mtk = [
            h("ion_mm_heap_for_camera", ION_HEAP_TYPE_MULTIMEDIA, 12),
            h("ion_mm_heap", ION_HEAP_TYPE_MULTIMEDIA, 10),
            h("cma", ION_HEAP_TYPE_DMA, 4),
            h("ion_carveout_heap", 2, 2),
            h("ion_system_heap", 0, 0),
        ];
        assert_eq!(ion_device_heap(&mtk).unwrap().name, "ion_mm_heap");
        assert_eq!(ion_device_heap(&mtk[2..]).unwrap().name, "cma");
    }
}
