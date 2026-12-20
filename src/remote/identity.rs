// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The remote dial-in identity: the DTLS certificate the browser pins and the
//! gate key, both derived from the HTTPS private key on disk, so they are the
//! same after every restart without anything being written at run time (the
//! root filesystem may be read-only).
//!
//! Derivation (HKDF-SHA256, RFC 5869):
//!
//! - IKM: the DER bytes of the TLS private key (PKCS#8, SEC1 or PKCS#1, as in
//!   the PEM file);
//! - salt: [`SALT`], fixed;
//! - info: one label per output ([`INFO_GATE`], [`INFO_DTLS`] with a counter,
//!   [`INFO_SERIAL`], [`INFO_RESUME`], [`INFO_LINK`] with the link generation).
//!
//! HKDF is one-way: the outputs (the gate key is handed to every logged-in
//! browser) say nothing about the TLS key, and the TLS key itself is never
//! used for anything but HTTPS. Domain separation: the salt names this use and
//! each output has its own label, so no output equals or reveals another.
//!
//! The certificate must come out byte for byte the same each time (its
//! SHA-256 is what the browser pins). Fixed fields (name, serial from HKDF,
//! validity 2024-01-01 to 9999-12-31) and a deterministic ECDSA signature
//! (RFC 6979, through the `p256` crate; aws-lc's ECDSA uses a random nonce)
//! make it so.

use aws_lc_rs::{agreement, digest, hkdf};
use p256::ecdsa::signature::Signer;
use std::path::Path;

pub const SALT: &[u8] = b"unkvm remote dial-in v1, derived from the HTTPS private key";
pub const INFO_GATE: &[u8] = b"unkvm remote gate key";
pub const INFO_DTLS: &[u8] = b"unkvm remote dtls p-256 key";
pub const INFO_SERIAL: &[u8] = b"unkvm remote dtls serial";
pub const INFO_RESUME: &[u8] = b"unkvm remote resume token root";
/// The helper link's secret (docs/link.md), followed by `link.generation` as u32 big-endian.
pub const INFO_LINK: &[u8] = b"unkvm link secret v1";

/// What the tunnel needs from the identity.
#[derive(Clone)]
pub struct Identity {
    /// HMAC-SHA256 key of the dial tag (32 bytes).
    pub gate_key: [u8; 32],
    /// Certificate (DER) and private key (SEC1 DER) for str0m.
    pub dtls: str0m::config::DtlsCert,
    /// SHA-256 of the certificate.
    pub fingerprint: [u8; 32],
    /// Root of the resume token key (combined with the password record).
    pub resume_root: [u8; 32],
    /// HKDF state for outputs derived on demand ([`Identity::link_secret`]).
    prk: hkdf::Prk,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the keys.
        f.debug_struct("Identity")
            .field("fingerprint", &fingerprint_text(&self.fingerprint))
            .finish_non_exhaustive()
    }
}

/// "AB:CD:...": 32 uppercase pairs, as in SDP `a=fingerprint:sha-256`.
pub fn fingerprint_text(fp: &[u8]) -> String {
    fp.iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Parse "AB:CD:..." (32 pairs, any case).
#[cfg_attr(not(test), allow(dead_code))] // the browser's side; tests and docs/remote.md
pub fn parse_fingerprint(s: &str) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    let mut n = 0;
    for part in s.split(':') {
        if n == 32 || part.len() != 2 {
            return None;
        }
        out[n] = u8::from_str_radix(part, 16).ok()?;
        n += 1;
    }
    (n == 32).then_some(out)
}

struct Len(usize);
impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn expand(prk: &hkdf::Prk, info: &[&[u8]], out: &mut [u8]) -> anyhow::Result<()> {
    prk.expand(info, Len(out.len()))
        .and_then(|okm| okm.fill(out))
        .map_err(|_| anyhow::anyhow!("HKDF expand failed"))
}

/// A P-256 key whose signatures are deterministic (RFC 6979), for rcgen.
struct DetKey {
    sk: p256::ecdsa::SigningKey,
    public: Vec<u8>,
}

impl rcgen::PublicKeyData for DetKey {
    fn der_bytes(&self) -> &[u8] {
        &self.public
    }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl rcgen::SigningKey for DetKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let sig: p256::ecdsa::Signature = self.sk.sign(msg);
        let (r, s) = sig.split_bytes();
        Ok(der_ecdsa_sig(&r, &s))
    }
}

/// DER `SEQUENCE { INTEGER r, INTEGER s }` from 32-byte big-endian values.
fn der_ecdsa_sig(r: &[u8], s: &[u8]) -> Vec<u8> {
    fn int(v: &[u8]) -> Vec<u8> {
        let mut v: Vec<u8> = v.iter().copied().skip_while(|b| *b == 0).collect();
        if v.is_empty() || v[0] & 0x80 != 0 {
            v.insert(0, 0);
        }
        let mut o = vec![0x02, v.len() as u8];
        o.extend(v);
        o
    }
    let body = [int(r), int(s)].concat();
    let mut o = vec![0x30, body.len() as u8];
    o.extend(body);
    o
}

/// SEC1 `ECPrivateKey` DER for P-256 (version 1, key, named curve, public key).
fn sec1_der(d: &[u8; 32], public: &[u8]) -> Vec<u8> {
    let mut v = vec![0x30, 0x77, 0x02, 0x01, 0x01, 0x04, 0x20];
    v.extend_from_slice(d);
    // [0] prime256v1
    v.extend_from_slice(&[
        0xa0, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
    ]);
    // [1] BIT STRING, 65-byte uncompressed point
    v.extend_from_slice(&[0xa1, 0x44, 0x03, 0x42, 0x00]);
    v.extend_from_slice(public);
    v
}

impl Identity {
    /// Derive from the DER bytes of a private key.
    pub fn derive(secret_der: &[u8]) -> anyhow::Result<Self> {
        anyhow::ensure!(secret_der.len() >= 32, "private key too short");
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, SALT).extract(secret_der);
        let mut gate_key = [0u8; 32];
        expand(&prk, &[INFO_GATE], &mut gate_key)?;
        let mut resume_root = [0u8; 32];
        expand(&prk, &[INFO_RESUME], &mut resume_root)?;

        // A scalar in [1, n-1]: retry with the next counter (probability of a
        // retry about 2^-32).
        let mut d = [0u8; 32];
        let mut sk = None;
        for ctr in 0u8..=255 {
            expand(&prk, &[INFO_DTLS, &[ctr]], &mut d)?;
            if let Ok(k) = p256::ecdsa::SigningKey::from_slice(&d) {
                sk = Some(k);
                break;
            }
        }
        let sk = sk.ok_or_else(|| anyhow::anyhow!("no valid P-256 scalar"))?;
        let public = agreement::PrivateKey::from_private_key(&agreement::ECDH_P256, &d)
            .map_err(|_| anyhow::anyhow!("P-256 key"))?
            .compute_public_key()
            .map_err(|_| anyhow::anyhow!("P-256 public key"))?
            .as_ref()
            .to_vec();

        let mut serial = [0u8; 16];
        expand(&prk, &[INFO_SERIAL], &mut serial)?;
        serial[0] &= 0x7f; // positive
        serial[0] |= 0x40; // and 16 bytes long in DER

        let mut params = rcgen::CertificateParams::new(Vec::<String>::new())
            .map_err(|e| anyhow::anyhow!("certificate params: {e}"))?;
        let mut dn = rcgen::DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, "unkvm remote");
        params.distinguished_name = dn;
        params.is_ca = rcgen::IsCa::NoCa;
        params.not_before = rcgen::date_time_ymd(2024, 1, 1);
        params.not_after = rcgen::date_time_ymd(9999, 12, 31);
        params.serial_number = Some(serial.to_vec().into());
        let key = DetKey {
            sk,
            public: public.clone(),
        };
        let cert = params
            .self_signed(&key)
            .map_err(|e| anyhow::anyhow!("self-signing the DTLS certificate: {e}"))?;
        let der = cert.der().to_vec();
        let mut fingerprint = [0u8; 32];
        fingerprint.copy_from_slice(digest::digest(&digest::SHA256, &der).as_ref());
        let private_key = sec1_der(&d, &public);
        d.fill(0);
        Ok(Self {
            prk,
            gate_key,
            resume_root,
            dtls: str0m::config::DtlsCert {
                certificate: der,
                private_key,
            },
            fingerprint,
        })
    }

    /// The secret of the helper link for `generation` (`link.generation`): the S of the link
    /// key `unkvm link key` prints (docs/link.md). A new generation revokes the old key.
    pub fn link_secret(&self, generation: u32) -> [u8; 32] {
        let mut out = [0u8; 32];
        expand(&self.prk, &[INFO_LINK, &generation.to_be_bytes()], &mut out)
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        out
    }

    /// Derive from a PEM private key file.
    pub fn from_key_file(path: &Path) -> anyhow::Result<Self> {
        use rustls::pki_types::{pem::PemObject, PrivateKeyDer};
        let key = PrivateKeyDer::from_pem_file(path)
            .map_err(|e| anyhow::anyhow!("reading private key {}: {e}", path.display()))?;
        Self::derive(key.secret_der())
    }
}

/// Standard base64 (RFC 4648 alphabet), with or without `=` padding.
pub fn b64(data: &[u8], pad: bool) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else if pad {
                s.push('=');
            }
        }
    }
    s
}

/// Decode standard base64 without padding. `None` for any other character,
/// a bad length, or non-zero unused bits (so each value has one text).
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let b = s.as_bytes();
    if b.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() * 3 / 4);
    for c in b.chunks(4) {
        let mut n = 0u32;
        for (i, &x) in c.iter().enumerate() {
            n |= val(x)? << (18 - 6 * i);
        }
        let bytes = c.len() - 1;
        let unused = n & ((1 << (24 - 8 * bytes as u32)) - 1);
        if unused != 0 {
            return None;
        }
        for i in 0..bytes {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> Vec<u8> {
        // Any secret bytes work as IKM; a real PKCS#8 key from rcgen here.
        let kp = rcgen::KeyPair::generate().unwrap();
        kp.serialize_der()
    }

    #[test]
    fn derivation_is_deterministic() {
        let k = test_key();
        let a = Identity::derive(&k).unwrap();
        let b = Identity::derive(&k).unwrap();
        assert_eq!(a.gate_key, b.gate_key);
        assert_eq!(
            a.dtls.certificate, b.dtls.certificate,
            "same certificate bytes"
        );
        assert_eq!(a.dtls.private_key, b.dtls.private_key);
        assert_eq!(a.fingerprint, b.fingerprint);
        let other = Identity::derive(&test_key()).unwrap();
        assert_ne!(a.gate_key, other.gate_key);
        assert_ne!(a.fingerprint, other.fingerprint);
    }

    #[test]
    fn outputs_are_separated() {
        let k = test_key();
        let a = Identity::derive(&k).unwrap();
        // The gate key is not the DTLS scalar (bytes 7..39 of the SEC1 DER).
        assert_ne!(&a.dtls.private_key[7..39], &a.gate_key[..]);
        assert_ne!(a.resume_root, a.gate_key);
        assert_ne!(&a.dtls.private_key[7..39], &a.resume_root[..]);
        assert_eq!(a.resume_root, Identity::derive(&k).unwrap().resume_root);
    }

    #[test]
    fn link_secret_is_separated_and_per_generation() {
        let k = test_key();
        let a = Identity::derive(&k).unwrap();
        let s0 = a.link_secret(0);
        assert_eq!(s0, Identity::derive(&k).unwrap().link_secret(0));
        assert_ne!(s0, a.link_secret(1), "a new generation is a new secret");
        assert_ne!(s0, a.gate_key);
        assert_ne!(s0, a.resume_root);
        assert_ne!(s0, Identity::derive(&test_key()).unwrap().link_secret(0));
    }

    #[test]
    fn signature_verifies_and_key_loads() {
        let k = test_key();
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, SALT).extract(&k);
        let mut d = [0u8; 32];
        expand(&prk, &[INFO_DTLS, &[0]], &mut d).unwrap();
        let sk = p256::ecdsa::SigningKey::from_slice(&d).unwrap();
        let public = agreement::PrivateKey::from_private_key(&agreement::ECDH_P256, &d)
            .unwrap()
            .compute_public_key()
            .unwrap()
            .as_ref()
            .to_vec();
        let key = DetKey {
            sk,
            public: public.clone(),
        };
        let sig = rcgen::SigningKey::sign(&key, b"hello").unwrap();
        aws_lc_rs::signature::UnparsedPublicKey::new(
            &aws_lc_rs::signature::ECDSA_P256_SHA256_ASN1,
            &public,
        )
        .verify(b"hello", &sig)
        .expect("DER signature verifies with aws-lc");
        // The SEC1 key loads as an ECDSA key (as dimpl loads it).
        let id = Identity::derive(&k).unwrap();
        assert!(aws_lc_rs::signature::EcdsaKeyPair::from_private_key_der(
            &aws_lc_rs::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            &id.dtls.private_key
        )
        .is_ok());
    }

    #[test]
    fn small_ints_get_minimal_der() {
        let mut r = [0u8; 32];
        r[31] = 1;
        let mut s = [0u8; 32];
        s[0] = 0x80;
        let d = der_ecdsa_sig(&r, &s);
        assert_eq!(&d[..5], &[0x30, 3 + 35, 0x02, 0x01, 0x01]);
        assert_eq!(&d[5..8], &[0x02, 33, 0x00]);
    }

    #[test]
    fn fingerprint_text_roundtrip() {
        let fp: [u8; 32] = std::array::from_fn(|i| i as u8 * 7);
        let t = fingerprint_text(&fp);
        assert_eq!(t.len(), 95);
        assert_eq!(parse_fingerprint(&t), Some(fp));
        assert_eq!(parse_fingerprint(&t.to_lowercase()), Some(fp));
        assert_eq!(parse_fingerprint(&t[3..]), None);
    }

    #[test]
    fn base64_roundtrip() {
        for n in 0..40 {
            let v: Vec<u8> = (0..n).map(|i| (i * 37 + 5) as u8).collect();
            let s = b64(&v, false);
            assert!(!s.contains('='));
            assert_eq!(b64_decode(&s), Some(v.clone()));
            assert_eq!(b64(&v, true).len() % 4, 0);
        }
        assert_eq!(b64(b"foobar", true), "Zm9vYmFy");
        assert_eq!(b64(b"fo", true), "Zm8=");
        // Non-zero unused bits: not the canonical text.
        assert_eq!(b64_decode("Zm8"), Some(b"fo".to_vec()));
        assert_eq!(b64_decode("Zm9"), None);
        assert_eq!(b64_decode("Zm8="), None);
        assert_eq!(b64_decode("Zm+"), None);
    }
}
