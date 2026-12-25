// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Bounded report queues between the input calls and the `/dev/hidgN` writer threads.
//!
//! Every report carries the full state (held keys, held buttons), so dropping a report never
//! leaves a key or button held: the newest report is never dropped or changed, and it holds the
//! final state, releases included. Under back-pressure (the host reads slowly, is suspended, or
//! a request is stuck) pointer moves are merged, and when a queue is full the oldest report
//! that is not a state change is dropped first.

use super::descriptors as d;
use std::collections::VecDeque;

/// Reports a queue holds at most.
pub const QUEUE_CAP: usize = 64;
/// Pointer moves are merged into the newest queued report once this many are waiting.
pub const MERGE_AT: usize = 4;

/// One queued report.
pub trait Report: Copy + PartialEq + std::fmt::Debug + Send + 'static {
    /// The bytes written to the device.
    fn encode(&self, out: &mut Vec<u8>);
    /// Which of the lane's devices it goes to (index into the writer's devices).
    fn device(&self) -> usize {
        0
    }
    /// Fold `new` into `self` (which is the newest queued report). `false` = keep both.
    fn merge(&mut self, _new: &Self) -> bool {
        false
    }
    /// `self` may be dropped when `next` follows it: `next` carries the same held state.
    /// What `self` moved is folded into `next` where possible.
    fn drop_into(&self, _next: &mut Self) -> bool {
        true
    }
    /// Must reach the host as it is: never merged, never dropped while another report can go.
    fn keep(&self) -> bool {
        false
    }
}

/// Boot keyboard report: modifiers, 0, six key codes.
pub type KeyboardReport = [u8; 8];

impl Report for KeyboardReport {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self);
    }
}

/// One pointer report, for the absolute pointer (device [`PTR_ABS`]) or the relative one
/// ([`PTR_REL`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerReport {
    pub absolute: bool,
    pub buttons: u8,
    /// Absolute position, 0..=32767 (absolute reports only).
    pub x: u16,
    pub y: u16,
    /// Relative movement, -127..=127 (relative reports only).
    pub dx: i8,
    pub dy: i8,
    pub wheel: i8,
    /// Never merged into another report or dropped while another can go: the release of a
    /// pointer that is left, its last report (nothing after it would release that device).
    pub keep: bool,
}

/// Device index of the absolute pointer in the pointer lane.
pub const PTR_ABS: usize = 0;
/// Device index of the relative pointer in the pointer lane.
pub const PTR_REL: usize = 1;

fn add_i8(a: i8, b: i8) -> Option<i8> {
    let s = a as i16 + b as i16;
    (-127..=127).contains(&s).then_some(s as i8)
}

impl Report for PointerReport {
    fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        if self.absolute {
            out.push(self.buttons);
            out.extend_from_slice(&self.x.to_le_bytes());
            out.extend_from_slice(&self.y.to_le_bytes());
            out.push(self.wheel as u8);
            debug_assert_eq!(out.len() - start, d::POINTER_ABS_REPORT_LEN);
        } else {
            out.extend_from_slice(&[self.buttons, self.dx as u8, self.dy as u8, self.wheel as u8]);
            debug_assert_eq!(out.len() - start, d::POINTER_REL_REPORT_LEN);
        }
    }

    fn device(&self) -> usize {
        if self.absolute {
            PTR_ABS
        } else {
            PTR_REL
        }
    }

    fn merge(&mut self, new: &Self) -> bool {
        if self.keep || new.keep || self.absolute != new.absolute || self.buttons != new.buttons {
            return false;
        }
        let Some(wheel) = add_i8(self.wheel, new.wheel) else {
            return false;
        };
        if self.absolute {
            // The newest position wins; the wheel steps add up.
            self.x = new.x;
            self.y = new.y;
        } else {
            let (Some(dx), Some(dy)) = (add_i8(self.dx, new.dx), add_i8(self.dy, new.dy)) else {
                return false;
            };
            self.dx = dx;
            self.dy = dy;
        }
        self.wheel = wheel;
        true
    }

    fn keep(&self) -> bool {
        self.keep
    }

    fn drop_into(&self, next: &mut Self) -> bool {
        if self.keep || self.absolute != next.absolute || self.buttons != next.buttons {
            // A button change (or a switch of pointer) is a state change: keep it.
            return false;
        }
        // Fold what can be folded; the rest of a relative move is lost under overload.
        let mut n = *next;
        if n.merge_before(self) {
            *next = n;
        }
        true
    }
}

impl PointerReport {
    /// `self` follows `prev`: add `prev`'s relative movement and wheel to `self`.
    fn merge_before(&mut self, prev: &Self) -> bool {
        let Some(wheel) = add_i8(prev.wheel, self.wheel) else {
            return false;
        };
        if !self.absolute {
            let (Some(dx), Some(dy)) = (add_i8(prev.dx, self.dx), add_i8(prev.dy, self.dy)) else {
                return false;
            };
            self.dx = dx;
            self.dy = dy;
        }
        self.wheel = wheel;
        true
    }
}

/// The queue itself; no locking here.
#[derive(Debug)]
pub struct ReportQueue<T: Report> {
    items: VecDeque<T>,
    cap: usize,
    merge_at: usize,
    /// Reports merged into a queued one.
    pub merged: u64,
    /// Reports dropped because the queue was full.
    pub dropped: u64,
    /// Times [`Self::clear`] ran: a report taken before the last clear is stale.
    pub clears: u64,
}

impl<T: Report> Default for ReportQueue<T> {
    fn default() -> Self {
        Self::new(QUEUE_CAP, MERGE_AT)
    }
}

impl<T: Report> ReportQueue<T> {
    pub fn new(cap: usize, merge_at: usize) -> Self {
        assert!(cap >= 2 && merge_at >= 2);
        Self {
            items: VecDeque::with_capacity(cap + 1),
            cap,
            merge_at,
            merged: 0,
            dropped: 0,
            clears: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn items(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }

    /// Add a report. Merges into the newest one under back-pressure (never into the oldest:
    /// it may be the next to go out), drops the oldest droppable one when full.
    pub fn push(&mut self, r: T) {
        let n = self.items.len();
        if n >= self.merge_at {
            if let Some(last) = self.items.back_mut() {
                if last.merge(&r) {
                    self.merged += 1;
                    return;
                }
            }
        }
        if n >= self.cap {
            self.drop_one();
        }
        self.items.push_back(r);
    }

    fn drop_one(&mut self) {
        // The oldest report whose successor carries the same held state; else the oldest one
        // not marked `keep`; else the oldest. The newest report is never dropped.
        let n = self.items.len();
        let last = n.saturating_sub(1);
        let mut at = (0..last).find(|&i| !self.items[i].keep()).unwrap_or(0);
        for i in 0..last {
            let mut next = self.items[i + 1];
            if self.items[i].drop_into(&mut next) {
                self.items[i + 1] = next;
                at = i;
                break;
            }
        }
        self.items.remove(at);
        self.dropped += 1;
    }

    /// Take the oldest report for writing.
    pub fn pop(&mut self) -> Option<T> {
        self.items.pop_front()
    }

    /// Put a report that could not be written back in front.
    pub fn unpop(&mut self, r: T) {
        self.items.push_front(r);
    }

    /// Forget every queued report (the host went away: it resets its state itself).
    pub fn clear(&mut self) -> usize {
        let n = self.items.len();
        self.items.clear();
        self.clears += 1;
        n
    }
}

/// One digitizer report (pen or touch, docs/digitizer.md): the bytes, and the state it carries
/// (pen flags; touch contacts with their tips) so that only moves merge or drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigitizerReport {
    pub bytes: [u8; d::TOUCH_REPORT_LEN],
    pub len: u8,
    /// Pen: `[0xFF, flags, 0..]`; touch: `[count, id << 1 | tip, ...]`.
    pub state: [u8; 1 + crate::hid::digitizer::MAX_CONTACTS],
}

impl Report for DigitizerReport {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.bytes[..usize::from(self.len)]);
    }

    /// A move (the same pen flags, the same fingers with the same tips): the newest wins. Only
    /// under back-pressure (the queue merges from [`DIGITIZER_MERGE_AT`] waiting reports on).
    fn merge(&mut self, new: &Self) -> bool {
        if self.state != new.state {
            return false;
        }
        *self = *new;
        true
    }

    /// Dropped only when the next report carries the same state: a tip, button, range or
    /// finger change always reaches the host.
    fn drop_into(&self, next: &mut Self) -> bool {
        self.state == next.state
    }
}

/// Digitizer reports a queue holds at most.
pub const DIGITIZER_CAP: usize = 256;
/// Digitizer moves merge only once this many reports wait (~16 ms at the 1 ms interval): pen
/// strokes keep every sample while the host keeps up.
pub const DIGITIZER_MERGE_AT: usize = 16;
