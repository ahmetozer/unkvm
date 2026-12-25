// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `[mcp]` and `[[mcp.token]]` (docs/mcp.md).

use serde::{Deserialize, Serialize};

/// What an MCP client may do. A tool needs one scope; `unkvm_login` needs none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Screenshots and the status summary.
    View,
    /// Keyboard and mouse.
    Control,
    /// Virtual media: list, insert, eject.
    Media,
}

impl Scope {
    pub const ALL: [Scope; 3] = [Scope::View, Scope::Control, Scope::Media];

    pub fn name(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Control => "control",
            Self::Media => "media",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|c| c.name().eq_ignore_ascii_case(s.trim()))
    }
}

/// A set of scopes (sorted, no repeats).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Scopes(Vec<Scope>);

impl Scopes {
    pub fn new(it: impl IntoIterator<Item = Scope>) -> Self {
        let mut v: Vec<Scope> = it.into_iter().collect();
        v.sort();
        v.dedup();
        Self(v)
    }
    pub fn has(&self, s: Scope) -> bool {
        self.0.contains(&s)
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn names(&self) -> Vec<&'static str> {
        self.0.iter().map(|s| s.name()).collect()
    }
    /// "view, control" or "none".
    pub fn text(&self) -> String {
        if self.0.is_empty() {
            "none".into()
        } else {
            self.names().join(", ")
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct McpConfig {
    /// Serve the MCP endpoint `/mcp`. Off by default.
    pub enabled: bool,
    /// An extra plain-HTTP listener that serves only `/mcp`, e.g. "0.0.0.0:8081" (for clients
    /// that do not trust the device's certificate). Empty: none; `/mcp` is still served on
    /// `server.listen` (HTTPS unless `tls.enabled = false`).
    pub http_listen: String,
    /// Let a client without a token ask for access with a one-time code that a logged-in user
    /// approves in the web UI.
    pub pairing: bool,
    /// How long a pairing code stays valid, seconds.
    pub pairing_code_secs: u64,
    /// Tool calls kept in memory for the web UI's log.
    pub log_size: usize,
    /// Persistent access tokens (`unkvm mcp-token add`).
    #[serde(rename = "token", skip_serializing_if = "Vec::is_empty")]
    pub tokens: Vec<TokenEntry>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            http_listen: String::new(),
            pairing: true,
            pairing_code_secs: 300,
            log_size: 50,
            tokens: Vec::new(),
        }
    }
}

/// `[[mcp.token]]`: a name, the scopes, and either the argon2id hash of the token or a file
/// that holds the token itself (e.g. a systemd credential).
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TokenEntry {
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hash: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub file: String,
    pub scopes: Vec<Scope>,
}

impl std::fmt::Debug for TokenEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenEntry")
            .field("name", &self.name)
            .field("hash", &if self.hash.is_empty() { "" } else { "<set>" })
            .field("file", &self.file)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// A token name: 1 to 64 of letters, digits, '.', '_', '-'.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err("the name must be 1 to 64 characters".into());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        return Err("the name may only hold letters, digits, '.', '_' and '-'".into());
    }
    Ok(())
}

impl TokenEntry {
    /// Why the entry cannot be used, if it cannot.
    pub fn problem(&self) -> Option<String> {
        if let Err(e) = check_name(&self.name) {
            return Some(e);
        }
        match (self.hash.is_empty(), self.file.is_empty()) {
            (true, true) => return Some("neither hash nor file is set".into()),
            (false, false) => return Some("set hash or file, not both".into()),
            _ => {}
        }
        if self.scopes.is_empty() {
            return Some("no scopes (view, control, media)".into());
        }
        None
    }
}
