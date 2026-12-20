// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! EDID for the HDMI-CSI bridge.
//!
//! The built-in EDID is kvmd's `configs/kvmd/edid/_1080p-by-default.hex`
//! (PiKVM, GPL-3.0, commit 6a91a8f): 256 bytes, preferred mode 1920x1080 at
//! 50 Hz with reduced blanking, which fits a TC358743 on two CSI lanes.

use std::path::Path;

const BUILTIN_HEX: &str = include_str!("edid-1080p.hex");

/// The built-in 1080p EDID.
pub fn builtin() -> Vec<u8> {
    parse_hex(BUILTIN_HEX).expect("built-in EDID is valid")
}

/// Parse the hex format kvmd and `v4l2-ctl --set-edid=file=` use: hex
/// digits, whitespace ignored. Checks length and block checksums.
pub fn parse_hex(s: &str) -> anyhow::Result<Vec<u8>> {
    let digits: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    anyhow::ensure!(digits.len().is_multiple_of(2), "odd number of hex digits");
    let mut out = Vec::with_capacity(digits.len() / 2);
    for pair in digits.as_chunks::<2>().0 {
        let txt = std::str::from_utf8(pair)?;
        out.push(u8::from_str_radix(txt, 16).map_err(|_| anyhow::anyhow!("bad hex {txt:?}"))?);
    }
    validate(&out)?;
    Ok(out)
}

pub fn validate(edid: &[u8]) -> anyhow::Result<()> {
    anyhow::ensure!(
        !edid.is_empty() && edid.len().is_multiple_of(128) && edid.len() <= 4 * 128,
        "EDID must be 1 to 4 blocks of 128 bytes, got {} bytes",
        edid.len()
    );
    anyhow::ensure!(
        edid[..8] == [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0],
        "EDID header missing"
    );
    for (i, block) in edid.as_chunks::<128>().0.iter().enumerate() {
        let sum = block.iter().fold(0u8, |a, b| a.wrapping_add(*b));
        anyhow::ensure!(sum == 0, "EDID block {i} checksum is wrong");
    }
    Ok(())
}

/// Resolve the `video.edid` setting: `"builtin"`, `"none"`/`""` (leave the
/// bridge's EDID alone), or a path to a hex file.
pub fn from_setting(setting: &str) -> anyhow::Result<Option<Vec<u8>>> {
    match setting.trim() {
        "" | "none" => Ok(None),
        "builtin" => Ok(Some(builtin())),
        path => {
            let s = std::fs::read_to_string(Path::new(path))
                .map_err(|e| anyhow::anyhow!("reading EDID {path}: {e}"))?;
            parse_hex(&s)
                .map(Some)
                .map_err(|e| anyhow::anyhow!("EDID {path}: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_is_valid_1080p() {
        let e = builtin();
        assert_eq!(e.len(), 256);
        // First detailed timing descriptor at byte 54.
        let d = &e[54..72];
        let pixclk_10khz = u32::from(d[0]) | (u32::from(d[1]) << 8);
        let hactive = u32::from(d[2]) | ((u32::from(d[4]) >> 4) << 8);
        let vactive = u32::from(d[5]) | ((u32::from(d[7]) >> 4) << 8);
        assert_eq!((hactive, vactive), (1920, 1080));
        assert_eq!(pixclk_10khz, 11502);
    }

    #[test]
    fn rejects_bad_checksum_and_length() {
        let mut e = builtin();
        e[20] ^= 1;
        assert!(validate(&e).is_err());
        assert!(validate(&builtin()[..100]).is_err());
        assert!(parse_hex("00ff").is_err());
        assert!(parse_hex("zz").is_err());
    }

    #[test]
    fn settings() {
        assert!(from_setting("none").unwrap().is_none());
        assert_eq!(from_setting("builtin").unwrap().unwrap().len(), 256);
        assert!(from_setting("/nonexistent/edid.hex").is_err());
    }
}
