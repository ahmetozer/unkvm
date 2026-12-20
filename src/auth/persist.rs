// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The one file that lets logins outlive a restart, beside the config file:
//! `session-secret`, 32 random bytes (hex), mode 0600, created once. The keys that seal the
//! session tokens are derived from it (`session.rs`); deleting or replacing it ends every
//! login. Login, activity and logout write nothing: the state is in the sealed token the
//! browser holds.
//!
//! The secret is never logged nor put into the config file. When the directory cannot be
//! written the store uses a secret in memory with one warning: logins then end with the
//! process.

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub const SECRET_FILE: &str = "session-secret";
/// The file an earlier build saved logins in.
pub const OLD_SESSIONS_FILE: &str = "sessions";

pub fn hex(b: &[u8]) -> String {
    use std::fmt::Write;
    b.iter()
        .fold(String::with_capacity(b.len() * 2), |mut s, x| {
            let _ = write!(s, "{x:02x}");
            s
        })
}

pub fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    parse_hex(s)?.try_into().ok()
}

/// Lower- or upper-case hex, an even number of digits.
pub fn parse_hex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    let nib = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    b.chunks(2)
        .map(|p| Some(nib(p[0])? << 4 | nib(p[1])?))
        .collect()
}

pub fn random32(rng: &SystemRandom) -> anyhow::Result<[u8; 32]> {
    let mut k = [0u8; 32];
    rng.fill(&mut k)
        .map_err(|_| anyhow::anyhow!("OS random number generator failed"))?;
    Ok(k)
}

/// Write `data` to `path` atomically: a new 0600 file beside it, synced, renamed over it.
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let r = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// The secret in `dir`, created when missing and replaced when unreadable as a secret.
/// Err: it cannot be kept on disk (the caller falls back to memory).
pub fn load_or_create_secret(dir: &Path, rng: &SystemRandom) -> anyhow::Result<[u8; 32]> {
    let path = dir.join(SECRET_FILE);
    match std::fs::read_to_string(&path) {
        Ok(s) => {
            if let Some(k) = parse_hex32(s.trim()) {
                tighten(&path);
                return Ok(k);
            }
            tracing::warn!(
                "{} is not a valid session secret; replacing it (saved logins end)",
                path.display()
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            "cannot read {} ({e}); replacing it (saved logins end)",
            path.display()
        ),
    }
    let k = random32(rng)?;
    write_private(&path, format!("{}\n", hex(&k)).as_bytes())
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))?;
    tracing::info!("created {} (keeps logins across restarts)", path.display());
    Ok(k)
}

/// A secret file someone made readable to others is set back to 0600.
fn tighten(path: &Path) {
    if let Ok(m) = std::fs::metadata(path) {
        if m.permissions().mode() & 0o077 != 0 {
            let ok = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).is_ok();
            tracing::warn!(
                "{} was readable by group or others{}",
                path.display(),
                if ok { "; set it to 0600" } else { "" }
            );
        }
    }
}

/// Older versions kept the live logins in a `sessions` file; sealed tokens need none. Removed at start
/// (a no-op once it is gone).
pub fn remove_leftover_sessions(dir: &Path) {
    for name in [OLD_SESSIONS_FILE, ".sessions.tmp"] {
        let p = dir.join(name);
        match std::fs::remove_file(&p) {
            Ok(()) => tracing::info!("removed {} (no longer used)", p.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("cannot remove {} ({e})", p.display()),
        }
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
