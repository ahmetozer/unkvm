// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Password hashing (argon2id) and storing the hash in the config file.
//!
//! Parameters: argon2id, m = 19 MiB, t = 2, p = 1 (the OWASP minimum, and the
//! argon2 crate's default). Chosen for the smallest target, a Pi Zero 2 W with
//! under 512 MB RAM: 19 MiB per hash is affordable when only one hash runs at a
//! time (callers serialise hashing behind a semaphore), and one verification
//! takes on the order of a tenth of a second on a Cortex-A53, which with the
//! login rate limit makes online guessing slow without making login sluggish.
//! Verification always uses the parameters recorded in the stored hash, so
//! they can be raised later without invalidating existing passwords.

use argon2::{
    password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier},
    Algorithm, Argon2, Params, Version,
};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub const MIN_LEN: usize = 8;
/// Longer inputs are refused before hashing.
pub const MAX_LEN: usize = 1024;

pub fn params() -> Params {
    Params::new(19 * 1024, 2, 1, None).expect("valid argon2 params")
}

pub fn check_policy(password: &str) -> Result<(), &'static str> {
    if password.chars().count() < MIN_LEN {
        return Err("password must be at least 8 characters");
    }
    if password.len() > MAX_LEN {
        return Err("password is too long");
    }
    Ok(())
}

/// Hash with a fresh random salt; returns a PHC string (`$argon2id$v=19$...`).
pub fn hash(password: &str, params: &Params) -> anyhow::Result<String> {
    let a = Argon2::new(Algorithm::Argon2id, Version::V0x13, params.clone());
    let h = a
        .hash_password(password.as_bytes())
        .map_err(|e| anyhow::anyhow!("hashing password: {e}"))?;
    Ok(h.to_string())
}

/// Constant-time check (the comparison of hash outputs inside `phc` uses
/// `subtle`). A malformed stored hash never verifies.
pub fn verify(password: &str, phc: &str) -> bool {
    if password.len() > MAX_LEN {
        return false;
    }
    let parsed = match PasswordHash::new(phc) {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("stored password hash is malformed: {e}");
            return false;
        }
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Set `auth.password_hash` in the TOML file at `path`, keeping the rest of the
/// file (comments included). The file is replaced atomically and left mode 0600.
pub fn store_hash(path: &Path, phc: &str) -> anyhow::Result<()> {
    crate::config::update_file(path, |doc| {
        crate::config::set_key(doc, "auth", "password_hash", toml_edit::value(phc));
    })
}

/// Warn if a file holding secrets can be read by group or others.
pub fn warn_if_readable(path: &Path, what: &str) {
    if let Ok(m) = std::fs::metadata(path) {
        if m.permissions().mode() & 0o077 != 0 {
            tracing::warn!(
                "{what} {} is readable by group or others; run: chmod 600 {}",
                path.display(),
                path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cheap() -> Params {
        Params::new(256, 1, 1, None).unwrap()
    }

    #[test]
    fn hash_and_verify() {
        let h = hash("correct horse", &cheap()).unwrap();
        assert!(h.starts_with("$argon2id$v=19$"));
        assert!(verify("correct horse", &h));
        assert!(!verify("wrong horse", &h));
        assert!(!verify("correct horse", "not a hash"));
    }

    #[test]
    fn default_params_are_owasp() {
        let p = params();
        assert_eq!((p.m_cost(), p.t_cost(), p.p_cost()), (19456, 2, 1));
    }

    #[test]
    fn policy() {
        assert!(check_policy("short").is_err());
        assert!(check_policy("long enough").is_ok());
        assert!(check_policy(&"x".repeat(MAX_LEN + 1)).is_err());
    }

    #[test]
    fn store_keeps_other_keys_and_is_private() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        std::fs::write(&p, "# my comment\n[server]\nlisten = \"127.0.0.1:1\"\n").unwrap();
        store_hash(&p, "$argon2id$x").unwrap();
        let s = std::fs::read_to_string(&p).unwrap();
        assert!(s.contains("# my comment"));
        assert!(s.contains("listen = \"127.0.0.1:1\""));
        let c: crate::config::Config = toml::from_str(&s).unwrap();
        assert_eq!(c.auth.password_hash, "$argon2id$x");
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
