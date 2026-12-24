// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Persistent MCP tokens: `[[mcp.token]]` entries, `unkvm mcp-token add|list|remove`, and the
//! check of an `Authorization: Bearer` header.
//!
//! A token is `umcp_` and 64 hex digits (256 random bits). The config holds its argon2id hash
//! (the password's parameters) or the path of a file that holds the token itself. A hash costs
//! about a tenth of a second on a small board, so a token is checked once: the SHA-256 digest of
//! a token that matched is kept in memory with its entry, and later requests compare digests.
//! Removing the entry from the config revokes the token at the next start.

use super::config::{check_name, Scope, Scopes, TokenEntry};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

pub const PREFIX: &str = "umcp_";
/// Wrong tokens remembered (so a client retrying one does not cost a hash each time).
const NEGATIVE_CACHE: usize = 64;
/// Longer bearer values are refused unread.
const MAX_TOKEN_LEN: usize = 512;

pub type Digest = [u8; 32];

pub fn digest(token: &str) -> Digest {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, token.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A new random token.
pub fn generate() -> anyhow::Result<String> {
    let mut b = [0u8; 32];
    SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| anyhow::anyhow!("OS random number generator failed"))?;
    Ok(format!("{PREFIX}{}", hex(&b)))
}

/// Who a valid token is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenId {
    pub name: String,
    pub scopes: Scopes,
    pub digest: Digest,
}

enum Secret {
    Hash(String),
    /// The token from `file`, read at start.
    Plain(String),
}

struct Loaded {
    name: String,
    scopes: Scopes,
    secret: Secret,
}

/// Checks bearer tokens against the configured entries.
pub struct Verifier {
    entries: Vec<Loaded>,
    good: Mutex<HashMap<Digest, usize>>,
    bad: Mutex<Vec<Digest>>,
    /// One argon2 computation at a time (19 MiB each).
    permit: tokio::sync::Semaphore,
}

impl Verifier {
    /// The usable entries of `tokens`; `dir` is the config file's directory (relative `file`
    /// paths start there). Unusable entries are logged and left out.
    pub fn new(tokens: &[TokenEntry], dir: &Path) -> Self {
        let mut entries = Vec::new();
        for t in tokens {
            if let Some(p) = t.problem() {
                tracing::warn!("mcp: token {:?} not used: {p}", t.name);
                continue;
            }
            if entries.iter().any(|e: &Loaded| e.name == t.name) {
                tracing::warn!("mcp: token {:?} not used: the name is taken", t.name);
                continue;
            }
            let secret = if !t.hash.is_empty() {
                if argon2::password_hash::phc::PasswordHash::new(t.hash.trim()).is_err() {
                    tracing::warn!("mcp: token {:?} not used: the hash is malformed", t.name);
                    continue;
                }
                Secret::Hash(t.hash.trim().to_owned())
            } else {
                let p = dir.join(&t.file);
                match std::fs::read_to_string(&p) {
                    Ok(s) if s.trim().len() >= 16 => Secret::Plain(s.trim().to_owned()),
                    Ok(_) => {
                        tracing::warn!(
                            "mcp: token {:?} not used: {} holds fewer than 16 characters",
                            t.name,
                            p.display()
                        );
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            "mcp: token {:?} not used: reading {}: {e}",
                            t.name,
                            p.display()
                        );
                        continue;
                    }
                }
            };
            entries.push(Loaded {
                name: t.name.clone(),
                scopes: Scopes::new(t.scopes.iter().copied()),
                secret,
            });
        }
        Self {
            entries,
            good: Mutex::new(HashMap::new()),
            bad: Mutex::new(Vec::new()),
            permit: tokio::sync::Semaphore::new(1),
        }
    }

    pub fn names(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.name.clone()).collect()
    }

    fn id(&self, i: usize, d: Digest) -> TokenId {
        TokenId {
            name: self.entries[i].name.clone(),
            scopes: self.entries[i].scopes.clone(),
            digest: d,
        }
    }

    /// The entry `token` belongs to, if any.
    pub async fn verify(&self, token: &str) -> Option<TokenId> {
        let token = token.trim();
        if token.is_empty() || token.len() > MAX_TOKEN_LEN {
            return None;
        }
        let d = digest(token);
        if let Some(&i) = self.good.lock().unwrap().get(&d) {
            return Some(self.id(i, d));
        }
        if self.bad.lock().unwrap().contains(&d) {
            return None;
        }
        for (i, e) in self.entries.iter().enumerate() {
            if let Secret::Plain(p) = &e.secret {
                if aws_lc_rs::constant_time::verify_slices_are_equal(p.as_bytes(), token.as_bytes())
                    .is_ok()
                {
                    self.good.lock().unwrap().insert(d, i);
                    return Some(self.id(i, d));
                }
            }
        }
        let _permit = self.permit.acquire().await.expect("never closed");
        // Another request may have checked the same token meanwhile.
        if let Some(&i) = self.good.lock().unwrap().get(&d) {
            return Some(self.id(i, d));
        }
        for (i, e) in self.entries.iter().enumerate() {
            let Secret::Hash(h) = &e.secret else {
                continue;
            };
            let (t, h) = (token.to_owned(), h.clone());
            let ok = tokio::task::spawn_blocking(move || crate::auth::password::verify(&t, &h))
                .await
                .unwrap_or(false);
            if ok {
                self.good.lock().unwrap().insert(d, i);
                return Some(self.id(i, d));
            }
        }
        let mut bad = self.bad.lock().unwrap();
        if bad.len() >= NEGATIVE_CACHE {
            bad.remove(0);
        }
        bad.push(d);
        None
    }
}

/// `unkvm mcp-token add`: a new token for `name` with `scopes`, its hash appended to the config
/// file as a `[[mcp.token]]` entry. Returns the token (shown once; only the hash is stored).
pub fn add(config_path: &Path, name: &str, scopes: &[Scope]) -> anyhow::Result<String> {
    add_with(config_path, name, scopes, &crate::auth::password::params())
}

pub(crate) fn add_with(
    config_path: &Path,
    name: &str,
    scopes: &[Scope],
    params: &argon2::Params,
) -> anyhow::Result<String> {
    check_name(name).map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        !scopes.is_empty(),
        "give at least one scope: --scopes view,control,media"
    );
    crate::state::ensure_writable(config_path)?;
    let cfg = crate::config::Config::load(Some(config_path))?;
    anyhow::ensure!(
        !cfg.mcp.tokens.iter().any(|t| t.name == name),
        "a token named {name:?} exists; remove it first (unkvm mcp-token remove {name})"
    );
    let token = generate()?;
    let hash = crate::auth::password::hash(&token, params)?;
    let scopes = Scopes::new(scopes.iter().copied());
    crate::config::update_file(config_path, |doc| {
        if !doc.contains_key("mcp") {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            doc["mcp"] = toml_edit::Item::Table(t);
        }
        let Some(mcp) = doc["mcp"].as_table_like_mut() else {
            return;
        };
        if !mcp.get("token").is_some_and(|i| i.is_array_of_tables()) {
            mcp.insert(
                "token",
                toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()),
            );
        }
        let Some(arr) = mcp
            .get_mut("token")
            .and_then(|i| i.as_array_of_tables_mut())
        else {
            return;
        };
        let mut t = toml_edit::Table::new();
        t.insert("name", toml_edit::value(name));
        t.insert("hash", toml_edit::value(hash.as_str()));
        let mut a = toml_edit::Array::new();
        for s in scopes.names() {
            a.push(s);
        }
        t.insert("scopes", toml_edit::value(a));
        arr.push(t);
    })?;
    Ok(token)
}

/// `unkvm mcp-token remove`: drop the entry named `name`. False when there is none.
pub fn remove(config_path: &Path, name: &str) -> anyhow::Result<bool> {
    crate::state::ensure_writable(config_path)?;
    let cfg = crate::config::Config::load(Some(config_path))?;
    if !cfg.mcp.tokens.iter().any(|t| t.name == name) {
        return Ok(false);
    }
    crate::config::update_file(config_path, |doc| {
        let Some(arr) = doc
            .get_mut("mcp")
            .and_then(|m| m.as_table_like_mut())
            .and_then(|m| m.get_mut("token"))
            .and_then(|i| i.as_array_of_tables_mut())
        else {
            return;
        };
        arr.retain(|t| t.get("name").and_then(|n| n.as_str()) != Some(name));
    })?;
    Ok(true)
}

/// `unkvm mcp-token list`: one line per entry (never the hash).
pub fn list_lines(tokens: &[TokenEntry]) -> Vec<String> {
    if tokens.is_empty() {
        return vec!["no MCP tokens ([[mcp.token]] in the config file)".into()];
    }
    tokens
        .iter()
        .map(|t| {
            let scopes = Scopes::new(t.scopes.iter().copied()).text();
            let kind = if t.file.is_empty() {
                "hash".to_string()
            } else {
                format!("file {}", t.file)
            };
            match t.problem() {
                Some(p) => format!("{}: {scopes} ({kind}) NOT USABLE: {p}", t.name),
                None => format!("{}: {scopes} ({kind})", t.name),
            }
        })
        .collect()
}
