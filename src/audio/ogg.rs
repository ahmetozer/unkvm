// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Ogg/Opus files (RFC 3533, RFC 7845) for `audio-dump` and `audio-decode`:
//! a writer (one packet per page) and a reader that returns the packets.

use std::io::{self, Write};

fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    for (i, e) in t.iter_mut().enumerate() {
        let mut r = (i as u32) << 24;
        for _ in 0..8 {
            r = if r & 0x8000_0000 != 0 {
                (r << 1) ^ 0x04c1_1db7
            } else {
                r << 1
            };
        }
        *e = r;
    }
    t
}

/// The Ogg page checksum: CRC-32, polynomial 0x04c11db7, no reflection, init 0.
pub fn crc(data: &[u8]) -> u32 {
    static T: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = T.get_or_init(crc_table);
    data.iter()
        .fold(0u32, |c, &b| (c << 8) ^ t[(((c >> 24) as u8) ^ b) as usize])
}

pub struct OggOpusWriter<W: Write> {
    w: W,
    serial: u32,
    seq: u32,
    /// Samples (48 kHz) written so far, including the pre-skip.
    granule: u64,
    pre_skip: u16,
}

impl<W: Write> OggOpusWriter<W> {
    /// Writes the two header pages. `pre_skip`: the encoder's look-ahead.
    pub fn new(w: W, channels: u8, pre_skip: u16, serial: u32) -> io::Result<Self> {
        let mut s = Self {
            w,
            serial,
            seq: 0,
            granule: 0,
            pre_skip,
        };
        let mut head = b"OpusHead".to_vec();
        head.push(1);
        head.push(channels);
        head.extend(pre_skip.to_le_bytes());
        head.extend(48_000u32.to_le_bytes());
        head.extend(0i16.to_le_bytes());
        head.push(0);
        s.page(&head, 0x02, 0)?;
        let vendor = format!("unkvm {}", env!("CARGO_PKG_VERSION"));
        let mut tags = b"OpusTags".to_vec();
        tags.extend((vendor.len() as u32).to_le_bytes());
        tags.extend(vendor.as_bytes());
        tags.extend(0u32.to_le_bytes());
        s.page(&tags, 0, 0)?;
        s.granule = u64::from(pre_skip);
        Ok(s)
    }

    fn page(&mut self, packet: &[u8], flags: u8, granule: u64) -> io::Result<()> {
        let mut lacing = vec![255u8; packet.len() / 255];
        lacing.push((packet.len() % 255) as u8);
        assert!(lacing.len() <= 255, "packet too large for one page");
        let mut p = Vec::with_capacity(27 + lacing.len() + packet.len());
        p.extend(b"OggS");
        p.push(0);
        p.push(flags);
        p.extend(granule.to_le_bytes());
        p.extend(self.serial.to_le_bytes());
        p.extend(self.seq.to_le_bytes());
        p.extend([0; 4]);
        p.push(lacing.len() as u8);
        p.extend(&lacing);
        p.extend(packet);
        let c = crc(&p);
        p[22..26].copy_from_slice(&c.to_le_bytes());
        self.seq += 1;
        self.w.write_all(&p)
    }

    /// One Opus packet of `samples` samples per channel (48 kHz).
    pub fn packet(&mut self, data: &[u8], samples: u32) -> io::Result<()> {
        self.granule += u64::from(samples);
        self.page(data, 0, self.granule)
    }

    /// End of stream: an empty last page.
    pub fn finish(mut self) -> io::Result<W> {
        let g = self.granule.max(u64::from(self.pre_skip));
        self.page(&[], 0x04, g)?;
        self.w.flush()?;
        Ok(self.w)
    }
}

/// What `read` found.
#[derive(Debug)]
pub struct OggOpus {
    pub channels: u8,
    pub pre_skip: u16,
    pub packets: Vec<Vec<u8>>,
}

/// Read an Ogg/Opus stream: checks every page's CRC, joins packets that span pages.
pub fn read(data: &[u8]) -> Result<OggOpus, String> {
    let mut at = 0;
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    while at < data.len() {
        let h = data.get(at..at + 27).ok_or("truncated page header")?;
        if &h[..4] != b"OggS" {
            return Err(format!("no page at byte {at}"));
        }
        let nseg = h[26] as usize;
        let lacing = data
            .get(at + 27..at + 27 + nseg)
            .ok_or("truncated lacing")?;
        let body_len: usize = lacing.iter().map(|&l| l as usize).sum();
        let end = at + 27 + nseg + body_len;
        let page = data.get(at..end).ok_or("truncated page")?;
        let mut check = page.to_vec();
        check[22..26].fill(0);
        let want = u32::from_le_bytes(page[22..26].try_into().unwrap());
        if crc(&check) != want {
            return Err(format!("bad CRC in the page at byte {at}"));
        }
        let mut body = &page[27 + nseg..];
        for &l in lacing {
            cur.extend(&body[..l as usize]);
            body = &body[l as usize..];
            if l < 255 {
                packets.push(std::mem::take(&mut cur));
            }
        }
        at = end;
    }
    let head = packets.first().ok_or("empty stream")?;
    if head.len() < 19 || &head[..8] != b"OpusHead" {
        return Err("not an Ogg/Opus stream (no OpusHead)".into());
    }
    let channels = head[9];
    let pre_skip = u16::from_le_bytes([head[10], head[11]]);
    // Header, tags; the empty end-of-stream packet is dropped.
    let packets = packets
        .into_iter()
        .skip(2)
        .filter(|p| !p.is_empty())
        .collect();
    Ok(OggOpus {
        channels,
        pre_skip,
        packets,
    })
}

/// A 16-bit PCM WAV header for `frames` frames.
pub fn wav_header(channels: u16, rate: u32, frames: u32) -> Vec<u8> {
    let data = frames * u32::from(channels) * 2;
    let mut h = Vec::with_capacity(44);
    h.extend(b"RIFF");
    h.extend((36 + data).to_le_bytes());
    h.extend(b"WAVEfmt ");
    h.extend(16u32.to_le_bytes());
    h.extend(1u16.to_le_bytes());
    h.extend(channels.to_le_bytes());
    h.extend(rate.to_le_bytes());
    h.extend((rate * u32::from(channels) * 2).to_le_bytes());
    h.extend((channels * 2).to_le_bytes());
    h.extend(16u16.to_le_bytes());
    h.extend(b"data");
    h.extend(data.to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_of_a_known_page() {
        // CRC-32/MPEG-2 without the final inversion and init 0 (Ogg's): "123456789".
        assert_eq!(crc(b"123456789"), 0x89a1_897f);
    }

    #[test]
    fn written_stream_reads_back() {
        let mut w = OggOpusWriter::new(Vec::new(), 2, 120, 7).unwrap();
        w.packet(&[1, 2, 3], 960).unwrap();
        w.packet(&vec![9u8; 600], 960).unwrap();
        let bytes = w.finish().unwrap();
        let r = read(&bytes).unwrap();
        assert_eq!((r.channels, r.pre_skip), (2, 120));
        assert_eq!(r.packets.len(), 2);
        assert_eq!(r.packets[0], vec![1, 2, 3]);
        assert_eq!(r.packets[1].len(), 600);
        // The last page's granule position: pre-skip plus both packets.
        let last = bytes.len() - 28;
        assert_eq!(&bytes[last..last + 4], b"OggS");
        assert_eq!(bytes[last + 5], 0x04);
        let g = u64::from_le_bytes(bytes[last + 6..last + 14].try_into().unwrap());
        assert_eq!(g, 120 + 2 * 960);
        let mut bad = bytes.clone();
        bad[40] ^= 1;
        assert!(read(&bad).unwrap_err().contains("CRC"));
    }

    #[test]
    fn wav_header_layout() {
        let h = wav_header(2, 48_000, 480);
        assert_eq!(h.len(), 44);
        assert_eq!(&h[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 1920);
        assert_eq!(u32::from_le_bytes(h[28..32].try_into().unwrap()), 192_000);
    }
}
