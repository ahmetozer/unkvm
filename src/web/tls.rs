// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! HTTPS: certificate loading or self-signed generation, and the TLS listener.
//!
//! The rustls crypto provider is `aws-lc-rs` (the same library str0m uses for
//! WebRTC, so there is one crypto stack in the binary), passed explicitly (no
//! process-wide default is installed; see [`provider`]). It offers the
//! post-quantum hybrid X25519MLKEM768 key exchange.

use anyhow::Context;
use axum::{extract::ConnectInfo, Router};
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tower_service::Service;

pub const GENERATED_CERT: &str = "tls-cert.pem";
pub const GENERATED_KEY: &str = "tls-key.pem";

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

fn resolve(dir: &Path, p: &str) -> PathBuf {
    let p = Path::new(p);
    if p.is_absolute() {
        p.to_owned()
    } else {
        dir.join(p)
    }
}

/// Certificate and key paths to use: the configured ones, or a self-signed
/// pair beside the config file, generated if missing.
pub fn cert_paths(
    tls: &crate::config::Tls,
    config_dir: &Path,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    match (tls.cert.is_empty(), tls.key.is_empty()) {
        (false, false) => {
            let key = resolve(config_dir, &tls.key);
            crate::auth::password::warn_if_readable(&key, "TLS private key");
            Ok((resolve(config_dir, &tls.cert), key))
        }
        (true, true) => {
            let cert = config_dir.join(GENERATED_CERT);
            let key = config_dir.join(GENERATED_KEY);
            if !cert.exists() || !key.exists() {
                generate(config_dir, &cert, &key)?;
            }
            Ok((cert, key))
        }
        _ => anyhow::bail!("tls.cert and tls.key must be set together"),
    }
}

/// The HTTPS private key file as it is on disk now, without generating
/// anything: the configured `tls.key`, else the generated `tls-key.pem` when
/// the generated pair exists. `None` when there is none (HTTPS then runs on a
/// certificate kept in memory). Remote dial-in derives its identity from it.
pub fn key_on_disk(tls: &crate::config::Tls, config_dir: &Path) -> Option<PathBuf> {
    if !tls.key.is_empty() {
        let k = resolve(config_dir, &tls.key);
        return k.is_file().then_some(k);
    }
    let (c, k) = (
        config_dir.join(GENERATED_CERT),
        config_dir.join(GENERATED_KEY),
    );
    (c.is_file() && k.is_file()).then_some(k)
}

pub(super) fn write_new(path: &Path, data: &[u8], mode: u32) -> anyhow::Result<()> {
    let tmp = path.with_extension("pem.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

pub(super) fn host_names() -> Vec<String> {
    let mut names = vec![
        "unkvm".to_owned(),
        "unkvm.local".to_owned(),
        "localhost".to_owned(),
    ];
    if let Ok(h) = std::fs::read_to_string("/etc/hostname") {
        let h = h.trim();
        if !h.is_empty() && !names.iter().any(|n| n == h) {
            names.push(h.to_owned());
            names.push(format!("{h}.local"));
        }
    }
    names
}

/// A new self-signed certificate: (certificate PEM, key PEM, names).
fn make_pair() -> anyhow::Result<(String, String, Vec<String>)> {
    let names = host_names();
    let ck = rcgen::generate_simple_self_signed(names.clone())
        .context("generating self-signed certificate")?;
    Ok((ck.cert.pem(), ck.signing_key.serialize_pem(), names))
}

fn generate(dir: &Path, cert: &Path, key: &Path) -> anyhow::Result<()> {
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    let (cert_pem, key_pem, names) = make_pair()?;
    // Key first, private from the moment it exists; the cert last, since its
    // presence is what marks the pair complete.
    write_new(key, key_pem.as_bytes(), 0o600)?;
    write_new(cert, cert_pem.as_bytes(), 0o644)?;
    tracing::info!(
        "generated self-signed certificate {} for {}",
        cert.display(),
        names.join(", ")
    );
    Ok(())
}

/// The server's TLS config. A configured pair is used as is. Otherwise the generated pair
/// beside the config file is used, generated first if missing. On a read-only disk (no write
/// is attempted) or when writing fails, the certificate is kept in memory only: a new one at
/// every start, with a warning.
pub fn load_config(
    tls: &crate::config::Tls,
    config_dir: &Path,
) -> anyhow::Result<rustls::ServerConfig> {
    load_config_with(tls, config_dir, &|p| crate::state::fs_readonly(p))
}

pub fn load_config_with(
    tls: &crate::config::Tls,
    config_dir: &Path,
    ro: &dyn Fn(&Path) -> bool,
) -> anyhow::Result<rustls::ServerConfig> {
    if !(tls.cert.is_empty() && tls.key.is_empty()) {
        let (c, k) = cert_paths(tls, config_dir)?;
        return server_config(&c, &k);
    }
    let (c, k) = (
        config_dir.join(GENERATED_CERT),
        config_dir.join(GENERATED_KEY),
    );
    if !(c.exists() && k.exists()) {
        let why = if ro(&c) {
            "read-only disk".to_owned()
        } else {
            match generate(config_dir, &c, &k) {
                Ok(()) => return server_config(&c, &k),
                Err(e) => crate::state::short_reason(&e),
            }
        };
        tracing::warn!(
            "cannot store a generated TLS certificate ({why}); using one kept in memory, new at \
             every start (browsers will warn again). Generate it once while the disk is \
             writable, or set tls.cert and tls.key"
        );
        let (cert_pem, key_pem, _) = make_pair()?;
        return server_config_pem(cert_pem.as_bytes(), key_pem.as_bytes());
    }
    server_config(&c, &k)
}

/// The one place the crypto provider is chosen.
pub fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

pub fn server_config(cert: &Path, key: &Path) -> anyhow::Result<rustls::ServerConfig> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .with_context(|| format!("reading {}", cert.display()))?
        .collect::<Result<_, _>>()
        .with_context(|| format!("parsing {}", cert.display()))?;
    anyhow::ensure!(!certs.is_empty(), "no certificate in {}", cert.display());
    let key = PrivateKeyDer::from_pem_file(key)
        .with_context(|| format!("reading private key {}", key.display()))?;
    build(certs, key)
}

fn server_config_pem(cert: &[u8], key: &[u8]) -> anyhow::Result<rustls::ServerConfig> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert)
        .collect::<Result<_, _>>()
        .context("parsing certificate")?;
    let key = PrivateKeyDer::from_pem_slice(key).context("parsing private key")?;
    build(certs, key)
}

fn build(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> anyhow::Result<rustls::ServerConfig> {
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("certificate and key do not match")?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(cfg)
}

/// Accept TLS connections forever and serve `app` on each (HTTP/1.1 with
/// upgrades, so WebSockets work). The peer address is passed to handlers as
/// `ConnectInfo<SocketAddr>`.
pub async fn serve(listener: TcpListener, cfg: rustls::ServerConfig, app: Router) {
    let acceptor = TlsAcceptor::from(Arc::new(cfg));
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let stream = match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    tracing::debug!("TLS handshake with {peer}: {e}");
                    return;
                }
                Err(_) => return,
            };
            let svc = hyper::service::service_fn(
                move |mut req: hyper::Request<hyper::body::Incoming>| {
                    req.extensions_mut().insert(ConnectInfo(peer));
                    let mut app = app.clone();
                    app.call(req)
                },
            );
            let r = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT)
                .serve_connection(TokioIo::new(stream), svc)
                .with_upgrades()
                .await;
            if let Err(e) = r {
                tracing::debug!("connection from {peer}: {e}");
            }
        });
    }
}
