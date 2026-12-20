// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The link key: one line, printed by `unkvm link key` on the primary and pasted into the
//! helper's `link.key` (docs/link.md).
//!
//! ```text
//! ulk1.<F>.<S>
//! F  SHA-256 of the primary's DTLS certificate (the remote identity), 32 bytes
//! S  the link secret, Identity::link_secret(link.generation), 32 bytes
//! both base64url without padding (43 characters)
//! ```
//!
//! F lets the helper pin the primary's certificate; S keys the tag of the helper's dial
//! (`remote::dial`, prefix `ul1+`). The key is a secret: it is never logged, never shown in the
//! web UI and never written by unkvm.

use crate::remote::identity::{b64, b64_decode};

pub const PREFIX: &str = "ulk1.";
/// Length of the whole line.
pub const LEN: usize = PREFIX.len() + 43 + 1 + 43;

/// A parsed link key.
#[derive(Clone, PartialEq, Eq)]
pub struct LinkKey {
    /// The primary's DTLS certificate fingerprint (SHA-256).
    pub fingerprint: [u8; 32],
    /// The link secret.
    pub secret: [u8; 32],
}

impl std::fmt::Debug for LinkKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the secret.
        f.debug_struct("LinkKey")
            .field(
                "fingerprint",
                &crate::remote::identity::fingerprint_text(&self.fingerprint),
            )
            .finish_non_exhaustive()
    }
}

fn b64url(d: &[u8]) -> String {
    b64(d, false).replace('+', "-").replace('/', "_")
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    if s.contains(['+', '/']) {
        return None;
    }
    b64_decode(&s.replace('-', "+").replace('_', "/"))
}

/// Why a `link.key` value is not a link key (no part of the value is repeated).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyError {
    Empty,
    /// Not `ulk1.` at the start: another kind of line, or a newer key version.
    Prefix,
    Length(usize),
    /// Bad characters or base64 in the fingerprint or secret.
    Encoding,
}

impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeyError::Empty => write!(f, "link.key is empty"),
            KeyError::Prefix => write!(
                f,
                "link.key does not start with \"{PREFIX}\" (copy the whole line `unkvm link key` \
                 prints on the primary)"
            ),
            KeyError::Length(n) => write!(
                f,
                "link.key has {n} characters, a link key has {LEN} (copied only in part?)"
            ),
            KeyError::Encoding => write!(
                f,
                "link.key has characters that do not belong in a link key (copied with a line \
                 break or a typo?)"
            ),
        }
    }
}

impl LinkKey {
    pub fn encode(&self) -> String {
        format!(
            "{PREFIX}{}.{}",
            b64url(&self.fingerprint),
            b64url(&self.secret)
        )
    }

    pub fn parse(s: &str) -> Result<Self, KeyError> {
        let s = s.trim();
        if s.is_empty() {
            return Err(KeyError::Empty);
        }
        let Some(rest) = s.strip_prefix(PREFIX) else {
            return Err(KeyError::Prefix);
        };
        if s.len() != LEN {
            return Err(KeyError::Length(s.len()));
        }
        let (f, sec) = rest.split_once('.').ok_or(KeyError::Encoding)?;
        let fingerprint = b64url_decode(f)
            .and_then(|v| v.try_into().ok())
            .ok_or(KeyError::Encoding)?;
        let secret = b64url_decode(sec)
            .and_then(|v| v.try_into().ok())
            .ok_or(KeyError::Encoding)?;
        Ok(Self {
            fingerprint,
            secret,
        })
    }

    /// From the primary's identity and `link.generation`.
    pub fn of(id: &crate::remote::identity::Identity, generation: u32) -> Self {
        Self {
            fingerprint: id.fingerprint,
            secret: id.link_secret(generation),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::identity::Identity;

    fn id() -> Identity {
        Identity::derive(&rcgen::KeyPair::generate().unwrap().serialize_der()).unwrap()
    }

    #[test]
    fn encodes_and_parses() {
        let i = id();
        let k = LinkKey::of(&i, 0);
        let line = k.encode();
        assert_eq!(line.len(), LEN);
        assert!(line.starts_with("ulk1."));
        assert!(
            line[PREFIX.len()..]
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b'.'),
            "url-safe characters only"
        );
        assert_eq!(LinkKey::parse(&line).unwrap(), k);
        assert_eq!(LinkKey::parse(&format!("  {line}\n")).unwrap(), k);
        assert_eq!(k.fingerprint, i.fingerprint);
    }

    #[test]
    fn a_wrong_generation_is_another_key() {
        let i = id();
        assert_ne!(LinkKey::of(&i, 0), LinkKey::of(&i, 1));
        assert_eq!(LinkKey::of(&i, 3).secret, i.link_secret(3));
    }

    #[test]
    fn refuses_malformed_lines_without_echoing_them() {
        let line = LinkKey::of(&id(), 0).encode();
        assert_eq!(LinkKey::parse(""), Err(KeyError::Empty));
        assert_eq!(
            LinkKey::parse(&line.replace("ulk1.", "ulk2.")),
            Err(KeyError::Prefix)
        );
        assert_eq!(
            LinkKey::parse(&line[..LEN - 1]),
            Err(KeyError::Length(LEN - 1))
        );
        let mut bad = line.clone().into_bytes();
        bad[10] = b'+';
        assert_eq!(
            LinkKey::parse(std::str::from_utf8(&bad).unwrap()),
            Err(KeyError::Encoding)
        );
        let e = LinkKey::parse(&line[..LEN - 1]).unwrap_err().to_string();
        assert!(!e.contains(&line[PREFIX.len()..PREFIX.len() + 10]));
        let dbg = format!("{:?}", LinkKey::parse(&line).unwrap());
        assert!(!dbg.contains(&line[49..]), "Debug never shows the secret");
    }
}
