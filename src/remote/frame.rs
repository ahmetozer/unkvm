// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Frames of the `api` channel (docs/remote.md, "api channel"). One frame
//! per data channel message, binary:
//!
//! ```text
//! type u8 | flags u8 | id u32 (big-endian) | payload
//! ```

pub const HEADER: usize = 6;
/// Largest body chunk the server sends; the browser should send at most this too.
pub const CHUNK: usize = 16 * 1024;
/// Largest request head (JSON).
pub const MAX_HEAD: usize = 16 * 1024;

pub const REQ: u8 = 0x01;
pub const BODY: u8 = 0x02;
pub const RES: u8 = 0x03;
pub const RESET: u8 = 0x04;

/// Flag: last frame of this direction of the request.
pub const END: u8 = 0x01;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame<'a> {
    pub kind: u8,
    pub flags: u8,
    pub id: u32,
    pub payload: &'a [u8],
}

pub fn decode(b: &[u8]) -> Option<Frame<'_>> {
    if b.len() < HEADER {
        return None;
    }
    Some(Frame {
        kind: b[0],
        flags: b[1],
        id: u32::from_be_bytes([b[2], b[3], b[4], b[5]]),
        payload: &b[HEADER..],
    })
}

pub fn encode(kind: u8, flags: u8, id: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(HEADER + payload.len());
    v.push(kind);
    v.push(flags);
    v.extend_from_slice(&id.to_be_bytes());
    v.extend_from_slice(payload);
    v
}

/// Request head: `{"method","path","headers":[[name,value],...]}`.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct ReqHead {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
}

/// Response head: `{"status","headers":[[name,value],...]}`.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct ResHead {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

/// RESET payload: `{"code","error"}`.
pub fn reset(id: u32, code: &str, error: &str) -> Vec<u8> {
    let p = serde_json::json!({ "code": code, "error": error }).to_string();
    encode(RESET, 0, id, p.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let b = encode(BODY, END, 0x01020304, b"abc");
        assert_eq!(&b[..HEADER], &[2, 1, 1, 2, 3, 4]);
        let f = decode(&b).unwrap();
        assert_eq!(
            f,
            Frame {
                kind: BODY,
                flags: END,
                id: 0x01020304,
                payload: b"abc"
            }
        );
        assert!(decode(&b[..5]).is_none());
        let h: ReqHead =
            serde_json::from_str(r#"{"method":"GET","path":"/api/x","headers":[["a","b"]]}"#)
                .unwrap();
        assert_eq!(h.headers, vec![("a".into(), "b".into())]);
    }
}
