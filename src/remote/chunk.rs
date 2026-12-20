// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Chunks of the `mjpeg` channel (docs/remote.md, "mjpeg channel"). One
//! MJPEG message (the 32-byte header of the WebSocket protocol followed by the
//! JPEG) is cut into data channel messages of at most
//! [`MAX_MESSAGE`] bytes, each with a 12-byte header (little-endian, like the
//! picture header):
//!
//! ```text
//! seq u32 | index u16 | count u16 | total u32 | payload
//! ```
//!
//! `seq` is the picture header's `seq`; `total` the length of the whole
//! message. Chunk `index` carries bytes `[index * stride, ...)` of it, where
//! `stride = MAX_MESSAGE - 12`. The channel is unordered: chunks of a picture
//! can arrive in any order and a newer picture can complete before an older
//! one. The browser is the receiver (`web/src/lib/remote/mjpegchunk.ts`);
//! `Reassembler` here is its reference for the tests and the test dialer,
//! and both are pinned to `vectors.json`.

use std::ops::Range;

pub const CHUNK_HEADER: usize = 12;
/// Largest message on the channel. 16 KiB is what every browser sends and
/// receives without trouble (the SDP's max-message-size is larger).
pub const MAX_MESSAGE: usize = 16 * 1024;
/// Largest message a receiver accepts (a JPEG the tap passes plus its header).
pub const MAX_TOTAL: usize = crate::video::jpeg_tap::MAX_JPEG_BYTES + 256;
/// Most chunks of one message a receiver accepts.
pub const MAX_COUNT: usize = 1024;
/// Pictures being reassembled at once; a further one ends the oldest.
pub const MAX_PENDING: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkHeader {
    pub seq: u32,
    pub index: u16,
    pub count: u16,
    pub total: u32,
}

impl ChunkHeader {
    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.index.to_le_bytes());
        out.extend_from_slice(&self.count.to_le_bytes());
        out.extend_from_slice(&self.total.to_le_bytes());
    }

    pub fn parse(b: &[u8]) -> Option<(ChunkHeader, &[u8])> {
        if b.len() < CHUNK_HEADER {
            return None;
        }
        let h = ChunkHeader {
            seq: u32::from_le_bytes(b[0..4].try_into().ok()?),
            index: u16::from_le_bytes([b[4], b[5]]),
            count: u16::from_le_bytes([b[6], b[7]]),
            total: u32::from_le_bytes(b[8..12].try_into().ok()?),
        };
        Some((h, &b[CHUNK_HEADER..]))
    }
}

/// Payload bytes per chunk for this message size.
pub fn stride(max_message: usize) -> usize {
    max_message - CHUNK_HEADER
}

/// Chunks for a message of `total` bytes (at least one: a keepalive is a header only).
pub fn count(total: usize, max_message: usize) -> usize {
    total.div_ceil(stride(max_message)).max(1)
}

/// Which bytes of the message chunk `index` carries.
pub fn range(index: usize, total: usize, max_message: usize) -> Range<usize> {
    let s = stride(max_message);
    (index * s).min(total)..((index + 1) * s).min(total)
}

/// Write chunk `index` of the message `head ++ body` into `out` (cleared first):
/// the frame stays where it is, nothing but this chunk is copied.
pub fn fill(
    out: &mut Vec<u8>,
    seq: u32,
    index: usize,
    head: &[u8],
    body: &[u8],
    max_message: usize,
) {
    let total = head.len() + body.len();
    let n = count(total, max_message);
    out.clear();
    ChunkHeader {
        seq,
        index: index as u16,
        count: n as u16,
        total: total as u32,
    }
    .write(out);
    let r = range(index, total, max_message);
    let hl = head.len();
    if r.start < hl {
        out.extend_from_slice(&head[r.start..r.end.min(hl)]);
    }
    if r.end > hl {
        out.extend_from_slice(&body[r.start.max(hl) - hl..r.end - hl]);
    }
}

/// Every chunk of a message (tests and vectors; the engine sends them one at a time with [`fill`]).
#[cfg_attr(not(test), allow(dead_code))]
pub fn split(seq: u32, message: &[u8], max_message: usize) -> Vec<Vec<u8>> {
    (0..count(message.len(), max_message))
        .map(|i| {
            let mut v = Vec::new();
            fill(&mut v, seq, i, message, &[], max_message);
            v
        })
        .collect()
}

/// `a` is after `b` in u32 serial-number order (seq wraps).
pub fn newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// What a received chunk produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// A whole message: header and JPEG.
    Complete { seq: u32, data: Vec<u8> },
    /// A message that will not be completed (superseded by a newer one, too
    /// many in progress, inconsistent or too large). The receiver acks it so
    /// the sender's window does not wait for it.
    Discarded(u32),
}

struct Partial {
    seq: u32,
    count: u16,
    total: u32,
    chunks: Vec<Option<Vec<u8>>>,
    have: usize,
    bytes: usize,
}

/// The receiver: reassembles messages from chunks in any order, drops what
/// is stale. Chunks of a seq at or before the last completed one are ignored.
pub struct Reassembler {
    last: Option<u32>,
    pending: Vec<Partial>,
    max_total: usize,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::with_limit(MAX_TOTAL)
    }
}

impl Reassembler {
    /// A receiver of messages of at most `max_total` bytes.
    pub fn with_limit(max_total: usize) -> Self {
        Self {
            last: None,
            pending: Vec::new(),
            max_total,
        }
    }

    pub fn push(&mut self, msg: &[u8]) -> Vec<Out> {
        let mut out = Vec::new();
        let Some((h, payload)) = ChunkHeader::parse(msg) else {
            return out;
        };
        if self.last.is_some_and(|l| !newer(h.seq, l)) {
            return out; // already completed or given up
        }
        let bad = h.count == 0
            || h.index >= h.count
            || usize::from(h.count) > MAX_COUNT
            || h.total as usize > self.max_total;
        let pos = self.pending.iter().position(|p| p.seq == h.seq);
        let consistent = pos.is_none_or(|i| {
            let p = &self.pending[i];
            p.count == h.count && p.total == h.total
        });
        if bad || !consistent {
            if let Some(i) = pos {
                self.pending.remove(i);
            }
            self.give_up(h.seq, &mut out);
            return out;
        }
        let i = match pos {
            Some(i) => i,
            None => {
                if self.pending.len() >= MAX_PENDING {
                    let oldest = (0..self.pending.len())
                        .min_by(|&a, &b| {
                            let (x, y) = (self.pending[a].seq, self.pending[b].seq);
                            if newer(x, y) {
                                std::cmp::Ordering::Greater
                            } else {
                                std::cmp::Ordering::Less
                            }
                        })
                        .unwrap_or(0);
                    let p = self.pending.remove(oldest);
                    out.push(Out::Discarded(p.seq));
                }
                self.pending.push(Partial {
                    seq: h.seq,
                    count: h.count,
                    total: h.total,
                    chunks: vec![None; usize::from(h.count)],
                    have: 0,
                    bytes: 0,
                });
                self.pending.len() - 1
            }
        };
        let p = &mut self.pending[i];
        let slot = &mut p.chunks[usize::from(h.index)];
        if slot.is_some() {
            return out; // a duplicate
        }
        if p.bytes + payload.len() > p.total as usize {
            self.pending.remove(i);
            self.give_up(h.seq, &mut out);
            return out;
        }
        *slot = Some(payload.to_vec());
        p.have += 1;
        p.bytes += payload.len();
        if p.have < usize::from(p.count) {
            return out;
        }
        let p = self.pending.remove(i);
        if p.bytes != p.total as usize {
            self.give_up(p.seq, &mut out);
            return out;
        }
        let mut data = Vec::with_capacity(p.bytes);
        for c in p.chunks.into_iter().flatten() {
            data.extend_from_slice(&c);
        }
        // Older pictures still in progress are not wanted any more.
        let mut older: Vec<u32> = Vec::new();
        self.pending.retain(|q| {
            let keep = newer(q.seq, p.seq);
            if !keep {
                older.push(q.seq);
            }
            keep
        });
        older.sort_by(|a, b| {
            if newer(*a, *b) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        });
        out.extend(older.into_iter().map(Out::Discarded));
        self.last = Some(p.seq);
        out.push(Out::Complete { seq: p.seq, data });
        out
    }

    /// A message that will not complete: reported once, later chunks ignored.
    fn give_up(&mut self, seq: u32, out: &mut Vec<Out>) {
        out.push(Out::Discarded(seq));
        if self.last.is_none_or(|l| newer(seq, l)) {
            // Only moves forward: older chunks of it (and anything older) are now stale.
            self.last = Some(seq);
        }
    }

    /// Pictures in progress.
    #[allow(dead_code)]
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + 3) as u8).collect()
    }

    #[test]
    fn fill_matches_split_of_the_concatenation() {
        let head = msg(32);
        let body: Vec<u8> = (0..50_000).map(|i| (i % 251) as u8).collect();
        let whole: Vec<u8> = head.iter().chain(body.iter()).copied().collect();
        let all = split(9, &whole, MAX_MESSAGE);
        assert_eq!(all.len(), 4);
        for (i, c) in all.iter().enumerate() {
            let mut v = Vec::new();
            fill(&mut v, 9, i, &head, &body, MAX_MESSAGE);
            assert_eq!(&v, c);
            assert!(v.len() <= MAX_MESSAGE);
        }
        // A chunk boundary inside the head works too.
        let mut v = Vec::new();
        fill(&mut v, 1, 1, &head, &body, 30);
        assert_eq!(&v[CHUNK_HEADER..], &whole[18..36]);
    }

    #[test]
    fn keepalive_is_one_chunk() {
        let c = split(5, &msg(32), MAX_MESSAGE);
        assert_eq!(c.len(), 1);
        let (h, p) = ChunkHeader::parse(&c[0]).unwrap();
        assert_eq!((h.seq, h.index, h.count, h.total), (5, 0, 1, 32));
        assert_eq!(p.len(), 32);
    }

    #[test]
    fn in_any_order_and_duplicates() {
        let m = msg(100);
        let mut c = split(3, &m, 30);
        c.reverse();
        c.insert(1, c[0].clone());
        let mut r = Reassembler::default();
        let mut got = vec![];
        for x in &c {
            got.extend(r.push(x));
        }
        assert_eq!(got, vec![Out::Complete { seq: 3, data: m }]);
        assert!(r.push(&c[0]).is_empty(), "stale after completion");
    }

    #[test]
    fn newer_completes_first_older_is_discarded() {
        let (a, b) = (msg(70), msg(40));
        let ca = split(1, &a, 30);
        let cb = split(2, &b, 30);
        let mut r = Reassembler::default();
        assert!(r.push(&ca[0]).is_empty());
        let mut got = vec![];
        for x in &cb {
            got.extend(r.push(x));
        }
        assert_eq!(
            got,
            vec![Out::Discarded(1), Out::Complete { seq: 2, data: b }]
        );
        assert!(r.push(&ca[1]).is_empty());
        assert_eq!(r.pending(), 0);
    }

    #[test]
    fn bounded_and_refuses_bad_chunks() {
        let mut r = Reassembler::default();
        for s in 1..=MAX_PENDING as u32 {
            assert!(r.push(&split(s, &msg(70), 30)[0]).is_empty());
        }
        assert_eq!(r.push(&split(10, &msg(70), 30)[0]), vec![Out::Discarded(1)]);
        assert_eq!(r.pending(), MAX_PENDING);
        // Oversized, index out of range, inconsistent count.
        let mut big = split(20, &msg(10), 30)[0].clone();
        big[8..12].copy_from_slice(&((MAX_TOTAL + 1) as u32).to_le_bytes());
        assert_eq!(r.push(&big), vec![Out::Discarded(20)]);
        let mut r = Reassembler::default();
        let mut c = split(4, &msg(70), 30);
        c[1][4] = 9;
        assert_eq!(r.push(&c[1]), vec![Out::Discarded(4)]);
        let mut r = Reassembler::default();
        let c = split(4, &msg(70), 30);
        assert!(r.push(&c[0]).is_empty());
        let mut other = c[1].clone();
        other[6] = 7;
        assert_eq!(r.push(&other), vec![Out::Discarded(4)]);
        assert!(r.push(&c[2]).is_empty(), "the rest of it is stale");
        assert!(r.push(&[1, 2, 3]).is_empty(), "too short");
    }

    #[test]
    fn seq_wraps() {
        assert!(newer(0, u32::MAX));
        assert!(!newer(u32::MAX, 0));
        let mut r = Reassembler::default();
        let m = msg(5);
        assert_eq!(
            r.push(&split(u32::MAX, &m, 30)[0]),
            vec![Out::Complete {
                seq: u32::MAX,
                data: m.clone()
            }]
        );
        assert_eq!(
            r.push(&split(0, &m, 30)[0]),
            vec![Out::Complete { seq: 0, data: m }]
        );
    }
}
