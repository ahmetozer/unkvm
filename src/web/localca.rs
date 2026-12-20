// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! A small local certificate authority, so that the HTTPS certificate can be trusted by the
//! owner's devices (a service worker is not registered on an untrusted origin).
//!
//! `unkvm tls init-ca` makes a CA key and certificate beside the config file and signs the
//! HTTPS (leaf) certificate with it; `unkvm tls renew` signs it again. Both need a writable
//! disk. The leaf PRIVATE KEY on disk is never replaced when it exists: the remote dial-in
//! identity is derived from it (`src/remote/identity.rs`). At run time nothing is written; the
//! server only reads the public CA certificate, to serve it (`/ca.crt`, `/ca.mobileconfig`)
//! and to report the state.
//!
//! Requirements met, see docs/tls.md for the sources: leaf validity at most 825 days, SAN with
//! every name, ExtendedKeyUsage serverAuth, ECDSA P-256 with SHA-256, a CA with CA:TRUE,
//! keyCertSign and (by default) name constraints limited to the same names.

use super::tls::{write_new, GENERATED_CERT, GENERATED_KEY};
use anyhow::Context;
use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DnType, ExtendedKeyUsagePurpose,
    GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose, NameConstraints, SanType,
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use serde::Serialize;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use time::OffsetDateTime;

pub const CA_CERT: &str = "tls-ca.pem";
pub const CA_KEY: &str = "tls-ca-key.pem";

/// Apple: TLS server certificates must be valid for 825 days or fewer.
pub const MAX_LEAF_DAYS: u32 = 825;
pub const DEFAULT_LEAF_DAYS: u32 = 800;
pub const DEFAULT_CA_DAYS: u32 = 3650;
/// A WARN is logged, and doctor says so, below this many days.
pub const WARN_DAYS: i64 = 30;
/// The leaf starts this long before now, against a device clock that is a little behind.
const BACKDATE_DAYS: i64 = 1;

pub struct Opts {
    /// Names and IP addresses for the leaf's SAN (and the CA's name constraints).
    pub names: Vec<String>,
    pub leaf_days: u32,
    pub ca_days: u32,
    pub name_constraints: bool,
}

pub fn ca_cert_path(dir: &Path) -> PathBuf {
    dir.join(CA_CERT)
}

/// The public CA certificate as DER, if there is a CA. Never reads the key.
pub fn ca_der(dir: &Path) -> Option<Vec<u8>> {
    let pem = std::fs::read(ca_cert_path(dir)).ok()?;
    pem_to_der(&pem)
}

fn pem_to_der(pem: &[u8]) -> Option<Vec<u8>> {
    use rustls::pki_types::pem::PemObject;
    CertificateDer::pem_slice_iter(pem)
        .next()?
        .ok()
        .map(|c| c.to_vec())
}

fn is_ip(n: &str) -> Option<IpAddr> {
    n.trim_matches(['[', ']']).parse().ok()
}

/// Names for the certificate when none are given: this host's names, loopback, the address
/// the server listens on and the one the default route uses, then `extra` (`tls.names`).
pub fn default_names(listen: &str, extra: &[String]) -> Vec<String> {
    let mut v = super::tls::host_names();
    v.push("127.0.0.1".into());
    v.push("::1".into());
    if let Some(ip) = listen
        .parse::<std::net::SocketAddr>()
        .ok()
        .map(|a| a.ip())
        .filter(|ip| !ip.is_unspecified())
    {
        v.push(ip.to_string());
    }
    // The source address of the default route: connect() on UDP sends nothing.
    if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if s.connect("192.0.2.1:9").is_ok() {
            if let Ok(a) = s.local_addr() {
                if !a.ip().is_unspecified() {
                    v.push(a.ip().to_string());
                }
            }
        }
    }
    v.extend(extra.iter().cloned());
    normalize(v)
}

/// Trimmed, lower-case, without duplicates; IPs in canonical form.
pub fn normalize(names: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in names {
        let n = n.trim().trim_end_matches('.').to_ascii_lowercase();
        if n.is_empty() {
            continue;
        }
        let n = is_ip(&n).map(|i| i.to_string()).unwrap_or(n);
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

fn sans(names: &[String]) -> anyhow::Result<Vec<SanType>> {
    names
        .iter()
        .map(|n| {
            Ok(match is_ip(n) {
                Some(ip) => SanType::IpAddress(ip),
                None => SanType::DnsName(
                    n.clone()
                        .try_into()
                        .map_err(|_| anyhow::anyhow!("invalid DNS name {n:?}"))?,
                ),
            })
        })
        .collect()
}

fn ca_params(
    names: &[String],
    days: u32,
    constrain: bool,
    now: OffsetDateTime,
) -> anyhow::Result<CertificateParams> {
    let mut p = CertificateParams::new(Vec::<String>::new())?;
    p.distinguished_name.push(DnType::OrganizationName, "unkvm");
    p.distinguished_name.push(
        DnType::CommonName,
        format!(
            "unkvm local CA ({})",
            names.first().map(String::as_str).unwrap_or("kvm")
        ),
    );
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.not_before = now - time::Duration::days(BACKDATE_DAYS);
    p.not_after = now + time::Duration::days(days as i64);
    if constrain {
        let permitted = names
            .iter()
            .map(|n| match is_ip(n) {
                Some(ip) => GeneralSubtree::IpAddress(CidrSubnet::from_addr_prefix(
                    ip,
                    if ip.is_ipv4() { 32 } else { 128 },
                )),
                None => GeneralSubtree::DnsName(n.clone()),
            })
            .collect();
        p.name_constraints = Some(NameConstraints {
            permitted_subtrees: permitted,
            excluded_subtrees: Vec::new(),
        });
    }
    Ok(p)
}

fn serial() -> rcgen::SerialNumber {
    let mut b = [0u8; 16];
    aws_lc_rs::rand::fill(&mut b).expect("random");
    b[0] &= 0x7f; // positive
    b[0] |= 0x40; // no leading zero byte: always 16 bytes
    rcgen::SerialNumber::from_slice(&b)
}

fn leaf_params(
    names: &[String],
    days: u32,
    now: OffsetDateTime,
) -> anyhow::Result<CertificateParams> {
    anyhow::ensure!(!names.is_empty(), "no names for the certificate");
    anyhow::ensure!(
        (1..=MAX_LEAF_DAYS - BACKDATE_DAYS as u32).contains(&days),
        "the certificate must be valid for 1 to {} days (Apple refuses more than {MAX_LEAF_DAYS})",
        MAX_LEAF_DAYS - BACKDATE_DAYS as u32
    );
    let mut p = CertificateParams::new(Vec::<String>::new())?;
    p.subject_alt_names = sans(names)?;
    p.distinguished_name.push(DnType::OrganizationName, "unkvm");
    p.distinguished_name
        .push(DnType::CommonName, names[0].clone());
    p.is_ca = IsCa::ExplicitNoCa;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    p.not_before = now - time::Duration::days(BACKDATE_DAYS);
    p.not_after = now + time::Duration::days(days as i64);
    p.serial_number = Some(serial());
    p.use_authority_key_identifier_extension = true;
    Ok(p)
}

/// The leaf key: the one on disk when there is one (so everything derived from it stays), else new.
fn leaf_key(dir: &Path) -> anyhow::Result<(KeyPair, bool)> {
    let path = dir.join(GENERATED_KEY);
    match std::fs::read_to_string(&path) {
        Ok(pem) => Ok((
            KeyPair::from_pem(&pem)
                .with_context(|| format!("reading the TLS key {}", path.display()))?,
            true,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((
            KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?,
            false,
        )),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Check that `leaf` chains to `ca` for every name, as a TLS client would (rustls/webpki).
pub fn verify_chain(ca: &[u8], leaf: &[u8], names: &[String], now: i64) -> Result<(), String> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(ca.to_vec()))
        .map_err(|e| format!("CA certificate unusable: {e}"))?;
    let v = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        super::tls::provider(),
    )
    .build()
    .map_err(|e| e.to_string())?;
    use rustls::client::danger::ServerCertVerifier;
    let leaf = CertificateDer::from(leaf.to_vec());
    let at = UnixTime::since_unix_epoch(std::time::Duration::from_secs(now.max(0) as u64));
    for n in names {
        let sn = ServerName::try_from(n.clone()).map_err(|e| format!("{n}: {e}"))?;
        v.verify_server_cert(&leaf, &[], &sn, &[], at)
            .map_err(|e| format!("{n}: {e}"))?;
    }
    Ok(())
}

fn now_utc() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

fn ensure_dir(dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    Ok(())
}

/// What was done, for the CLI to print.
pub struct Done {
    pub names: Vec<String>,
    pub key_reused: bool,
    pub leaf_not_after: String,
    pub ca_fingerprint: String,
}

/// A signed leaf, checked against the CA, not yet written.
struct Leaf {
    key: KeyPair,
    key_reused: bool,
    cert_pem: String,
    not_after: String,
    ca_fingerprint: String,
}

fn make_leaf(
    dir: &Path,
    ca_key: &KeyPair,
    ca_pem: &str,
    names: &[String],
    days: u32,
    now: OffsetDateTime,
) -> anyhow::Result<Leaf> {
    let (key, key_reused) = leaf_key(dir)?;
    let issuer = Issuer::from_ca_cert_pem(ca_pem, ca_key)?;
    let params = leaf_params(names, days, now)?;
    let not_after = date(params.not_after);
    let cert = params.signed_by(&key, &issuer)?;
    let ca_der = pem_to_der(ca_pem.as_bytes()).context("CA certificate")?;
    // Never install a certificate the clients would refuse (e.g. a name outside the CA's constraints).
    verify_chain(&ca_der, cert.der(), names, now.unix_timestamp()).map_err(|e| {
        anyhow::anyhow!(
            "the new certificate would not be trusted ({e}). If the name is new, run \
             `unkvm tls init-ca --replace` (a new CA, to install again on every device)"
        )
    })?;
    Ok(Leaf {
        key,
        key_reused,
        cert_pem: cert.pem(),
        not_after,
        ca_fingerprint: fingerprint(&ca_der),
    })
}

/// Write the leaf: its key only when it is new (an existing key file is never touched), then the
/// certificate, whose presence marks the pair complete.
fn write_leaf(dir: &Path, l: &Leaf) -> anyhow::Result<()> {
    if !l.key_reused {
        write_new(
            &dir.join(GENERATED_KEY),
            l.key.serialize_pem().as_bytes(),
            0o600,
        )?;
    }
    write_new(&dir.join(GENERATED_CERT), l.cert_pem.as_bytes(), 0o644)
}

fn done(names: Vec<String>, l: Leaf) -> Done {
    Done {
        names,
        key_reused: l.key_reused,
        leaf_not_after: l.not_after,
        ca_fingerprint: l.ca_fingerprint,
    }
}

/// Create the CA and sign the leaf with it. Refuses to replace an existing CA unless `replace`.
pub fn init_ca(dir: &Path, o: &Opts, replace: bool) -> anyhow::Result<Done> {
    let now = now_utc();
    ensure_dir(dir)?;
    anyhow::ensure!(
        replace || !ca_cert_path(dir).exists() && !dir.join(CA_KEY).exists(),
        "a CA already exists in {} (use `unkvm tls renew` to sign the certificate again, or \
         --replace for a new CA that every device must install again)",
        dir.display()
    );
    let names = normalize(o.names.clone());
    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let ca_pem = ca_params(&names, o.ca_days, o.name_constraints, now)?
        .self_signed(&ca_key)?
        .pem();
    // Everything is made and checked in memory first; then written: CA key, CA cert, leaf.
    let leaf = make_leaf(dir, &ca_key, &ca_pem, &names, o.leaf_days, now)?;
    write_new(&dir.join(CA_KEY), ca_key.serialize_pem().as_bytes(), 0o600)?;
    write_new(&ca_cert_path(dir), ca_pem.as_bytes(), 0o644)?;
    write_leaf(dir, &leaf)?;
    Ok(done(names, leaf))
}

/// Sign the leaf again with the same key and the same CA. `names`: empty keeps the names of
/// the current leaf (the defaults when there is none).
pub fn renew(dir: &Path, names: Vec<String>, days: u32) -> anyhow::Result<Done> {
    let now = now_utc();
    let ca_pem = std::fs::read_to_string(ca_cert_path(dir))
        .with_context(|| format!("no CA in {} (run `unkvm tls init-ca` first)", dir.display()))?;
    let key_pem = std::fs::read_to_string(dir.join(CA_KEY))
        .with_context(|| format!("reading the CA key {}", dir.join(CA_KEY).display()))?;
    let ca_key = KeyPair::from_pem(&key_pem).context("parsing the CA key")?;
    let names = if names.is_empty() {
        leaf_info(dir).map(|i| i.names).unwrap_or_default()
    } else {
        names
    };
    let names = normalize(names);
    let leaf = make_leaf(dir, &ca_key, &ca_pem, &names, days, now)?;
    write_leaf(dir, &leaf)?;
    Ok(done(names, leaf))
}

fn date(t: OffsetDateTime) -> String {
    format!("{:04}-{:02}-{:02}", t.year(), t.month() as u8, t.day())
}

fn fingerprint(der: &[u8]) -> String {
    crate::remote::identity::fingerprint_text(
        aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, der).as_ref(),
    )
}

struct LeafInfo {
    der: Vec<u8>,
    not_before: i64,
    not_after: i64,
    names: Vec<String>,
}

fn leaf_info(dir: &Path) -> Option<LeafInfo> {
    let der = pem_to_der(&std::fs::read(dir.join(GENERATED_CERT)).ok()?)?;
    let (_, x) = x509_parser::parse_x509_certificate(&der).ok()?;
    let mut names = Vec::new();
    if let Ok(Some(san)) = x.subject_alternative_name() {
        for g in &san.value.general_names {
            match g {
                x509_parser::extensions::GeneralName::DNSName(d) => names.push(d.to_string()),
                x509_parser::extensions::GeneralName::IPAddress(b) => {
                    let ip = match b.len() {
                        4 => IpAddr::from(<[u8; 4]>::try_from(*b).ok()?),
                        16 => IpAddr::from(<[u8; 16]>::try_from(*b).ok()?),
                        _ => continue,
                    };
                    names.push(ip.to_string());
                }
                _ => {}
            }
        }
    }
    let (nb, na) = (
        x.validity().not_before.timestamp(),
        x.validity().not_after.timestamp(),
    );
    Some(LeafInfo {
        der,
        not_before: nb,
        not_after: na,
        names,
    })
}

/// The local CA state, for `unkvm doctor`, `unkvm tls status` and `GET /api/tls`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Status {
    pub ca_present: bool,
    /// SHA-256 of the CA certificate (compare with what the device shows).
    pub ca_fingerprint: Option<String>,
    pub ca_not_after: Option<String>,
    /// The generated HTTPS certificate was found and read.
    pub leaf_present: bool,
    pub leaf_not_after: Option<String>,
    pub days_left: Option<i64>,
    /// `Some(true)`: the leaf chains to the CA for every name in it. `None`: no CA or no leaf.
    pub chains_to_ca: Option<bool>,
    pub chain_error: Option<String>,
    pub names: Vec<String>,
    /// Human text when something needs attention.
    pub warning: Option<String>,
}

pub fn status(dir: &Path, now: i64) -> Status {
    let ca = ca_der(dir);
    let leaf = leaf_info(dir);
    let mut s = Status {
        ca_present: ca.is_some(),
        ca_fingerprint: ca.as_deref().map(fingerprint),
        ca_not_after: ca.as_deref().and_then(|d| {
            let (_, x) = x509_parser::parse_x509_certificate(d).ok()?;
            OffsetDateTime::from_unix_timestamp(x.validity().not_after.timestamp())
                .ok()
                .map(date)
        }),
        leaf_present: leaf.is_some(),
        leaf_not_after: None,
        days_left: None,
        chains_to_ca: None,
        chain_error: None,
        names: Vec::new(),
        warning: None,
    };
    if let Some(l) = &leaf {
        s.leaf_not_after = OffsetDateTime::from_unix_timestamp(l.not_after)
            .ok()
            .map(date);
        s.days_left = Some((l.not_after - now).div_euclid(86_400));
        s.names = l.names.clone();
        if let Some(ca) = &ca {
            match verify_chain(ca, &l.der, &l.names, now) {
                Ok(()) => s.chains_to_ca = Some(true),
                Err(e) => {
                    s.chains_to_ca = Some(false);
                    s.chain_error = Some(e);
                }
            }
        }
        let _ = l.not_before;
    }
    if s.ca_present {
        s.warning = if !s.leaf_present {
            Some("a CA exists but there is no HTTPS certificate: run `unkvm tls renew`".into())
        } else if s.days_left.is_some_and(|d| d < 0) {
            Some(
                "the HTTPS certificate has EXPIRED (or the clock is wrong): run `unkvm tls renew`"
                    .into(),
            )
        } else if s.chains_to_ca == Some(false) {
            Some(format!(
                "the HTTPS certificate does not chain to the CA ({}): run `unkvm tls renew`",
                s.chain_error.as_deref().unwrap_or("unknown")
            ))
        } else if s.days_left.is_some_and(|d| d < WARN_DAYS) {
            Some(format!(
                "the HTTPS certificate expires in {} days: run `unkvm tls renew` (disk writable)",
                s.days_left.unwrap_or(0)
            ))
        } else {
            None
        };
    }
    s
}

pub fn now_unix() -> i64 {
    now_utc().unix_timestamp()
}

/// Lines for `unkvm doctor` and `unkvm tls status`.
pub fn report(s: &Status) -> Vec<String> {
    let mut v = Vec::new();
    if !s.ca_present {
        v.push(
            "no local CA: the HTTPS certificate is self-signed (browsers warn; the installable web \
             app needs a trusted certificate: `unkvm tls init-ca`, see docs/tls.md)"
                .into(),
        );
        return v;
    }
    v.push(format!(
        "local CA present (SHA-256 {}, valid until {})",
        s.ca_fingerprint.as_deref().unwrap_or("?"),
        s.ca_not_after.as_deref().unwrap_or("?")
    ));
    match (&s.leaf_not_after, s.days_left) {
        (Some(d), Some(n)) => v.push(format!(
            "HTTPS certificate valid until {d} ({n} days left) for {}",
            s.names.join(", ")
        )),
        _ => v.push("no generated HTTPS certificate".into()),
    }
    match s.chains_to_ca {
        Some(true) => v.push("HTTPS certificate chains to the CA for every name: ok".into()),
        Some(false) => v.push(format!(
            "HTTPS certificate does NOT chain to the CA: {}",
            s.chain_error.as_deref().unwrap_or("")
        )),
        None => {}
    }
    if let Some(w) = &s.warning {
        v.push(format!("WARNING: {w}"));
    }
    v
}

/// At start: log the state of a local CA, a WARN when it needs attention.
pub fn log_status(dir: &Path) {
    let s = status(dir, now_unix());
    if let Some(w) = &s.warning {
        tracing::warn!("local CA: {w}");
    } else if s.ca_present {
        tracing::info!(
            "local CA: HTTPS certificate valid until {} ({} days left)",
            s.leaf_not_after.as_deref().unwrap_or("?"),
            s.days_left.unwrap_or(0)
        );
    }
}

// --- downloads ---

fn uuid(seed: &[u8], label: &str) -> String {
    let mut d = Vec::from(seed);
    d.extend_from_slice(label.as_bytes());
    let h = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &d);
    let b = h.as_ref();
    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5], (b[6] & 0x0f) | 0x40, b[7], (b[8] & 0x3f) | 0x80, b[9],
        b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// An Apple configuration profile that installs the CA certificate (unsigned: iOS shows
/// "Not Signed" and asks the owner to confirm).
pub fn mobileconfig(ca_der: &[u8]) -> String {
    let (u1, u2) = (uuid(ca_der, "payload"), uuid(ca_der, "profile"));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>PayloadContent</key>
	<array>
		<dict>
			<key>PayloadCertificateFileName</key>
			<string>unkvm-ca.crt</string>
			<key>PayloadContent</key>
			<data>{b64}</data>
			<key>PayloadDescription</key>
			<string>Adds the unkvm local CA certificate</string>
			<key>PayloadDisplayName</key>
			<string>unkvm local CA</string>
			<key>PayloadIdentifier</key>
			<string>local.unkvm.ca.cert.{u1}</string>
			<key>PayloadType</key>
			<string>com.apple.security.root</string>
			<key>PayloadUUID</key>
			<string>{u1}</string>
			<key>PayloadVersion</key>
			<integer>1</integer>
		</dict>
	</array>
	<key>PayloadDescription</key>
	<string>Makes this device trust the certificate of your unkvm</string>
	<key>PayloadDisplayName</key>
	<string>unkvm local CA</string>
	<key>PayloadIdentifier</key>
	<string>local.unkvm.ca.{u2}</string>
	<key>PayloadRemovalDisallowed</key>
	<false/>
	<key>PayloadType</key>
	<string>Configuration</string>
	<key>PayloadUUID</key>
	<string>{u2}</string>
	<key>PayloadVersion</key>
	<integer>1</integer>
</dict>
</plist>
"#,
        b64 = crate::remote::identity::b64(ca_der, true)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use x509_parser::prelude::*;

    fn opts(names: &[&str]) -> Opts {
        Opts {
            names: names.iter().map(|s| s.to_string()).collect(),
            leaf_days: DEFAULT_LEAF_DAYS,
            ca_days: DEFAULT_CA_DAYS,
            name_constraints: true,
        }
    }

    const NAMES: &[&str] = &[
        "unkvm.local",
        "localhost",
        "192.168.1.50",
        "127.0.0.1",
        "::1",
    ];

    fn dir_with_ca() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        init_ca(d.path(), &opts(NAMES), false).unwrap();
        d
    }

    fn read_der(p: &Path) -> Vec<u8> {
        super::pem_to_der(&std::fs::read(p).unwrap()).unwrap()
    }

    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn leaf_meets_apple_requirements() {
        let d = dir_with_ca();
        let der = read_der(&d.path().join(GENERATED_CERT));
        let (_, x) = X509Certificate::from_der(&der).unwrap();
        // SHA-256 with ECDSA, on a P-256 key.
        assert_eq!(
            x.signature_algorithm.algorithm.to_id_string(),
            "1.2.840.10045.4.3.2"
        );
        let spki = &x.tbs_certificate.subject_pki;
        assert_eq!(spki.algorithm.algorithm.to_id_string(), "1.2.840.10045.2.1");
        assert_eq!(
            spki.algorithm
                .parameters
                .as_ref()
                .unwrap()
                .as_oid()
                .unwrap()
                .to_id_string(),
            "1.2.840.10045.3.1.7"
        );
        // Not a CA, serverAuth, digitalSignature.
        assert!(!x
            .basic_constraints()
            .unwrap()
            .map(|b| b.value.ca)
            .unwrap_or(false));
        let eku = x.extended_key_usage().unwrap().unwrap().value;
        assert!(eku.server_auth);
        assert!(x.key_usage().unwrap().unwrap().value.digital_signature());
        // Valid for at most 825 days (and not more than a day before now).
        let v = x.validity();
        let days = (v.not_after.timestamp() - v.not_before.timestamp()) / 86_400;
        assert!(days <= MAX_LEAF_DAYS as i64, "{days} days");
        assert!(days >= 700);
        assert!(v.not_before.timestamp() <= now_unix());
        // The SAN has every name, DNS and IP; the CN is not what carries them.
        let mut got = leaf_info(d.path()).unwrap().names;
        got.sort();
        let mut want: Vec<String> = NAMES.iter().map(|s| s.to_string()).collect();
        want.sort();
        assert_eq!(got, want);
        // An authority key identifier ties it to the CA.
        assert!(x
            .extensions()
            .iter()
            .any(|e| e.oid.to_id_string() == "2.5.29.35"));
        assert!(x.serial.bits() > 64);
    }

    #[test]
    fn ca_has_ca_flags_and_name_constraints() {
        let d = dir_with_ca();
        let der = read_der(&ca_cert_path(d.path()));
        let (_, x) = X509Certificate::from_der(&der).unwrap();
        assert_eq!(
            x.signature_algorithm.algorithm.to_id_string(),
            "1.2.840.10045.4.3.2"
        );
        let bc = x.basic_constraints().unwrap().unwrap();
        assert!(bc.critical && bc.value.ca);
        let ku = x.key_usage().unwrap().unwrap();
        assert!(ku.critical && ku.value.key_cert_sign());
        let nc = x.name_constraints().unwrap().unwrap();
        assert!(nc.critical);
        let permitted = nc.value.permitted_subtrees.as_ref().unwrap();
        assert_eq!(permitted.len(), NAMES.len());
        assert!(nc.value.excluded_subtrees.is_none());
        // Without constraints (the option) there is none.
        let d2 = tempfile::tempdir().unwrap();
        let mut o = opts(NAMES);
        o.name_constraints = false;
        init_ca(d2.path(), &o, false).unwrap();
        let der = read_der(&ca_cert_path(d2.path()));
        let (_, x) = X509Certificate::from_der(&der).unwrap();
        assert!(x.name_constraints().unwrap().is_none());
    }

    #[test]
    fn files_and_modes() {
        let d = dir_with_ca();
        assert_eq!(mode(&d.path().join(CA_KEY)), 0o600);
        assert_eq!(mode(&d.path().join(GENERATED_KEY)), 0o600);
        assert_eq!(mode(&ca_cert_path(d.path())), 0o644);
        let pem = std::fs::read_to_string(ca_cert_path(d.path())).unwrap();
        assert!(!pem.contains("PRIVATE"));
    }

    #[test]
    fn chain_verifies_with_webpki_for_every_name() {
        let d = dir_with_ca();
        let ca = ca_der(d.path()).unwrap();
        let leaf = read_der(&d.path().join(GENERATED_CERT));
        let names: Vec<String> = NAMES.iter().map(|s| s.to_string()).collect();
        verify_chain(&ca, &leaf, &names, now_unix()).unwrap();
        // Not for another name, not before it exists, not after it expires, not against another CA.
        assert!(verify_chain(&ca, &leaf, &["evil.example".into()], now_unix()).is_err());
        assert!(verify_chain(&ca, &leaf, &names, now_unix() + 900 * 86_400).is_err());
        let other = dir_with_ca();
        assert!(verify_chain(&ca_der(other.path()).unwrap(), &leaf, &names, now_unix()).is_err());
    }

    #[test]
    fn name_constraints_refuse_other_names() {
        let d = tempfile::tempdir().unwrap();
        let now = now_utc();
        let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let names = vec!["a.local".to_string(), "10.0.0.1".to_string()];
        let ca_pem = ca_params(&names, 100, true, now)
            .unwrap()
            .self_signed(&ca_key)
            .unwrap()
            .pem();
        // A name inside the constraints is fine, one outside is refused before anything is written.
        make_leaf(d.path(), &ca_key, &ca_pem, &names, 100, now).unwrap();
        let e = make_leaf(
            d.path(),
            &ca_key,
            &ca_pem,
            &["b.example".to_string()],
            100,
            now,
        )
        .err()
        .unwrap();
        assert!(format!("{e}").contains("not be trusted"), "{e}");
        let e = make_leaf(
            d.path(),
            &ca_key,
            &ca_pem,
            &["10.0.0.2".to_string()],
            100,
            now,
        )
        .err()
        .unwrap();
        assert!(format!("{e}").contains("not be trusted"), "{e}");
        assert!(std::fs::read_dir(d.path()).unwrap().next().is_none());
    }

    #[test]
    fn existing_leaf_key_is_kept_and_the_remote_identity_unchanged() {
        let d = tempfile::tempdir().unwrap();
        // A pair as the server generates it.
        let (cert, key, _) = {
            let ck = rcgen::generate_simple_self_signed(vec!["unkvm.local".to_string()]).unwrap();
            (ck.cert.pem(), ck.signing_key.serialize_pem(), ())
        };
        write_new(&d.path().join(GENERATED_KEY), key.as_bytes(), 0o600).unwrap();
        write_new(&d.path().join(GENERATED_CERT), cert.as_bytes(), 0o644).unwrap();
        let key_file = d.path().join(GENERATED_KEY);
        let before = std::fs::read(&key_file).unwrap();
        let id = crate::remote::identity::Identity::from_key_file(&key_file).unwrap();
        let spki_of = |p: &Path| {
            let der = read_der(p);
            let (_, x) = X509Certificate::from_der(&der).unwrap();
            x.tbs_certificate.subject_pki.raw.to_vec()
        };
        let spki_before = spki_of(&d.path().join(GENERATED_CERT));

        let done = init_ca(d.path(), &opts(NAMES), false).unwrap();
        assert!(done.key_reused);
        assert_eq!(
            std::fs::read(&key_file).unwrap(),
            before,
            "key file must be byte-identical"
        );
        assert_eq!(
            spki_of(&d.path().join(GENERATED_CERT)),
            spki_before,
            "same public key"
        );
        let id2 = crate::remote::identity::Identity::from_key_file(&key_file).unwrap();
        assert_eq!(id.fingerprint, id2.fingerprint);
        assert_eq!(id.gate_key, id2.gate_key);

        // Renewal keeps it too, and the CA.
        let ca_before = std::fs::read(ca_cert_path(d.path())).unwrap();
        let cert_before = std::fs::read(d.path().join(GENERATED_CERT)).unwrap();
        let done = renew(d.path(), vec![], 800).unwrap();
        assert!(done.key_reused);
        assert_eq!(std::fs::read(&key_file).unwrap(), before);
        assert_eq!(std::fs::read(ca_cert_path(d.path())).unwrap(), ca_before);
        assert_ne!(
            std::fs::read(d.path().join(GENERATED_CERT)).unwrap(),
            cert_before
        );
        assert_eq!(spki_of(&d.path().join(GENERATED_CERT)), spki_before);
        assert_eq!(done.names.len(), NAMES.len(), "renew keeps the names");
        assert_eq!(status(d.path(), now_unix()).chains_to_ca, Some(true));
    }

    #[test]
    fn a_new_key_is_made_only_when_there_is_none() {
        let d = dir_with_ca();
        assert!(d.path().join(GENERATED_KEY).is_file());
        let d2 = tempfile::tempdir().unwrap();
        assert!(!init_ca(d2.path(), &opts(NAMES), false).unwrap().key_reused);
    }

    #[test]
    fn init_refuses_an_existing_ca_and_renew_needs_one() {
        let d = dir_with_ca();
        assert!(init_ca(d.path(), &opts(NAMES), false).is_err());
        let fp = status(d.path(), now_unix()).ca_fingerprint;
        init_ca(d.path(), &opts(NAMES), true).unwrap();
        assert_ne!(status(d.path(), now_unix()).ca_fingerprint, fp);
        let empty = tempfile::tempdir().unwrap();
        assert!(renew(empty.path(), vec![], 800).is_err());
    }

    #[test]
    fn validity_over_825_days_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let mut o = opts(NAMES);
        o.leaf_days = 825;
        assert!(init_ca(d.path(), &o, false).is_err());
        o.leaf_days = 824;
        init_ca(d.path(), &o, false).unwrap();
        let der = read_der(&d.path().join(GENERATED_CERT));
        let (_, x) = X509Certificate::from_der(&der).unwrap();
        let v = x.validity();
        assert!((v.not_after.timestamp() - v.not_before.timestamp()) / 86_400 <= 825);
        assert!(renew(d.path(), vec![], 900).is_err());
    }

    #[test]
    fn status_reports_expiry_and_chain() {
        let none = tempfile::tempdir().unwrap();
        let s = status(none.path(), now_unix());
        assert!(!s.ca_present && s.chains_to_ca.is_none() && s.warning.is_none());
        assert!(report(&s)[0].contains("self-signed"));

        let d = dir_with_ca();
        let s = status(d.path(), now_unix());
        assert!(s.ca_present && s.leaf_present);
        assert_eq!(s.chains_to_ca, Some(true));
        assert!(
            (798..=800).contains(&s.days_left.unwrap()),
            "{:?}",
            s.days_left
        );
        assert!(s.warning.is_none());
        assert!(report(&s).iter().any(|l| l.contains("days left")));

        let na = leaf_info(d.path()).unwrap().not_after;
        let s = status(d.path(), na - 10 * 86_400);
        assert_eq!(s.days_left, Some(10));
        assert!(s.warning.as_ref().unwrap().contains("expires in 10 days"));
        let s = status(d.path(), na + 86_400);
        assert!(s.warning.as_ref().unwrap().contains("EXPIRED"));
        assert_eq!(s.chains_to_ca, Some(false));

        // A leaf from another CA does not chain.
        let other = dir_with_ca();
        std::fs::copy(
            other.path().join(GENERATED_CERT),
            d.path().join(GENERATED_CERT),
        )
        .unwrap();
        let s = status(d.path(), now_unix());
        assert_eq!(s.chains_to_ca, Some(false));
        assert!(s.warning.unwrap().contains("does not chain"));
        assert_eq!(
            serde_json::to_value(status(d.path(), 0)).unwrap()["ca_present"],
            true
        );
    }

    #[test]
    fn mobileconfig_wraps_the_ca() {
        let d = dir_with_ca();
        let der = ca_der(d.path()).unwrap();
        let p = mobileconfig(&der);
        assert!(p.contains("com.apple.security.root"));
        assert!(p.contains(&crate::remote::identity::b64(&der, true)));
        assert!(p.contains(&uuid(&der, "profile")));
        assert!(!p.contains("PRIVATE"));
    }

    async fn get(app: &axum::Router, path: &str) -> (u16, axum::http::HeaderMap, Vec<u8>) {
        let r = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (st, h) = (r.status().as_u16(), r.headers().clone());
        (
            st,
            h,
            r.into_body().collect().await.unwrap().to_bytes().to_vec(),
        )
    }

    #[tokio::test]
    async fn download_routes_need_no_login_have_the_right_headers_and_never_leak_a_key() {
        let d = dir_with_ca();
        let state = super::super::AppState {
            config_path: Some(d.path().join("config.toml")),
            ..Default::default()
        };
        let cheap = argon2::Params::new(256, 1, 1, None).unwrap();
        let auth_cfg = crate::config::Auth {
            password_hash: crate::auth::password::hash("correct horse battery", &cheap).unwrap(),
            ..Default::default()
        };
        let auth = crate::auth::Auth::new(&auth_cfg, None);
        let app = crate::auth::protect(super::super::router_with(&state), auth);

        let (st, h, body) = get(&app, "/ca.crt").await;
        assert_eq!(st, 200);
        assert_eq!(h["content-type"], "application/x-x509-ca-cert");
        assert!(h["content-disposition"]
            .to_str()
            .unwrap()
            .contains("unkvm-ca.crt"));
        assert_eq!(body, ca_der(d.path()).unwrap());
        assert!(X509Certificate::from_der(&body).is_ok());

        let (st, h, body) = get(&app, "/ca.mobileconfig").await;
        assert_eq!(st, 200);
        assert_eq!(h["content-type"], "application/x-apple-aspen-config");
        assert!(String::from_utf8(body)
            .unwrap()
            .contains("com.apple.security.root"));

        // The status needs a login.
        assert_eq!(get(&app, "/api/tls").await.0, 401);

        // No route returns a private key, whatever the path.
        let secrets: Vec<Vec<u8>> = [CA_KEY, GENERATED_KEY]
            .iter()
            .map(|f| {
                let pem = std::fs::read_to_string(d.path().join(f)).unwrap();
                pem.lines()
                    .filter(|l| !l.starts_with("-----"))
                    .collect::<String>()
                    .into_bytes()
            })
            .collect();
        for p in [
            "/ca.crt",
            "/ca.mobileconfig",
            "/ca.key",
            "/ca-key.pem",
            "/tls-ca-key.pem",
            "/tls-key.pem",
            "/tls-cert.pem",
            "/tls-ca.pem",
            "/config.toml",
            "/../tls-ca-key.pem",
            "/%2e%2e/tls-ca-key.pem",
            "/ca.crt/../tls-ca-key.pem",
            "/api/tls",
            "/login",
            "/",
        ] {
            let (_, _, body) = get(&app, p).await;
            let text = String::from_utf8_lossy(&body);
            assert!(!text.contains("PRIVATE KEY"), "{p}");
            for s in &secrets {
                let s = String::from_utf8_lossy(s);
                assert!(!text.contains(&*s), "{p}");
            }
        }
    }

    #[tokio::test]
    async fn without_a_ca_the_downloads_are_404() {
        let d = tempfile::tempdir().unwrap();
        let state = super::super::AppState {
            config_path: Some(d.path().join("config.toml")),
            ..Default::default()
        };
        let app = super::super::router_with(&state);
        assert_eq!(get(&app, "/ca.crt").await.0, 404);
        assert_eq!(get(&app, "/ca.mobileconfig").await.0, 404);
        let (st, _, b) = get(&app, "/api/tls").await;
        assert_eq!(st, 200);
        assert!(String::from_utf8(b)
            .unwrap()
            .contains("\"ca_present\":false"));
    }
}
