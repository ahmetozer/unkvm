// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `GET/PUT /api/remote/settings`: remote access switched on and off at run time, with
//! `resume_days` and the NAT choices (`port_mapping`, `stun`). Login required (under `/api/`).
//!
//! Saved like the video settings (`crate::state`): applied in memory at once, then written into
//! the config file unless its filesystem is read-only (nothing is remounted). The answer says
//! whether it was saved (`persisted`, `persist_reason`) so the page can say "until the device
//! restarts".

use super::service::{CloseTunnelAfter, ViaTunnel};
use super::{Remote, Unavailable};
use crate::nat::Mode;
use axum::extract::{ConnectInfo, Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Largest `resume_days` accepted from the page.
pub const MAX_RESUME_DAYS: u32 = 365;

/// The keys this route changes, as the config file has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileValues {
    pub enabled: bool,
    pub resume_days: u32,
    pub port_mapping: Mode,
    pub stun: Mode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Persist {
    ok: bool,
    /// "read_only", or a short reason the write failed.
    reason: Option<String>,
}

/// Where changes are saved, and what the config file says.
pub struct Store {
    config_path: Option<PathBuf>,
    read_only: crate::state::ReadOnlyCheck,
    file: Mutex<FileValues>,
    last: Mutex<Persist>,
    /// `enabled` was changed by a request this run.
    touched: std::sync::atomic::AtomicBool,
    /// One request at a time: the switch and the file stay in the same order.
    put: tokio::sync::Mutex<()>,
}

impl Store {
    pub fn new(
        config_path: Option<PathBuf>,
        read_only: crate::state::ReadOnlyCheck,
        cfg: &crate::config::Config,
    ) -> Self {
        Self {
            config_path,
            read_only,
            file: Mutex::new(FileValues {
                enabled: cfg.remote.enabled,
                resume_days: cfg.remote.resume_days,
                port_mapping: cfg.nat.port_mapping,
                stun: cfg.nat.stun,
            }),
            last: Mutex::new(Persist {
                ok: true,
                reason: None,
            }),
            touched: Default::default(),
            put: Default::default(),
        }
    }

    /// No config file (tests): nothing is saved.
    #[cfg(test)]
    pub fn memory(enabled: bool) -> Self {
        let mut cfg = crate::config::Config::default();
        cfg.remote.enabled = enabled;
        Self::new(None, Arc::new(|_: &std::path::Path| false), &cfg)
    }

    pub fn file(&self) -> FileValues {
        *self.file.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn last(&self) -> Persist {
        self.last.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Save the values of `now` that differ from the file. Never fails: the change is in
    /// force regardless.
    async fn save(&self, now: FileValues) -> Persist {
        use toml_edit::value;
        let file = self.file();
        if file == now {
            let p = Persist {
                ok: true,
                reason: None,
            };
            *self.last.lock().unwrap_or_else(|e| e.into_inner()) = p.clone();
            return p;
        }
        let (cp, ro) = (self.config_path.clone(), self.read_only.clone());
        let mode = |m: Mode| if m == Mode::Auto { "auto" } else { "off" };
        let saved = tokio::task::spawn_blocking(move || {
            crate::state::save_keys(cp.as_deref(), &*ro, |doc| {
                use crate::config::set_key;
                if now.enabled != file.enabled {
                    set_key(doc, "remote", "enabled", value(now.enabled));
                }
                if now.resume_days != file.resume_days {
                    set_key(
                        doc,
                        "remote",
                        "resume_days",
                        value(i64::from(now.resume_days)),
                    );
                }
                if now.port_mapping != file.port_mapping {
                    set_key(doc, "nat", "port_mapping", value(mode(now.port_mapping)));
                }
                if now.stun != file.stun {
                    set_key(doc, "nat", "stun", value(mode(now.stun)));
                }
            })
        })
        .await
        .unwrap_or_else(|e| crate::state::Saved::Failed(e.to_string()));
        let p = match saved {
            crate::state::Saved::Config => {
                *self.file.lock().unwrap_or_else(|e| e.into_inner()) = now;
                Persist {
                    ok: true,
                    reason: None,
                }
            }
            crate::state::Saved::ReadOnly => Persist {
                ok: false,
                reason: Some("read_only".into()),
            },
            crate::state::Saved::Failed(why) => {
                tracing::warn!(
                    "remote settings are applied but could not be saved ({why}); they last \
                     until restart"
                );
                Persist {
                    ok: false,
                    reason: Some(why),
                }
            }
        };
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = p.clone();
        p
    }
}

/// The values in force now.
fn current(r: &Remote) -> FileValues {
    let (port_mapping, stun) = match &r.nat {
        Some(n) => {
            let c = n.config();
            (c.port_mapping, c.stun)
        }
        None => {
            let f = r.store.file();
            (f.port_mapping, f.stun)
        }
    };
    FileValues {
        enabled: r.is_on(),
        resume_days: r.resume_days.load(std::sync::atomic::Ordering::Relaxed),
        port_mapping,
        stun,
    }
}

async fn view(r: &Remote, via_tunnel: bool) -> Value {
    let now = current(r);
    let file = r.store.file();
    let last = r.store.last();
    let available = r.available();
    let touched = r.store.touched.load(std::sync::atomic::Ordering::Relaxed);
    let tunnels = match &r.webrtc {
        Some(w) => w.snapshot().await.map_or(0, |s| s.tunnels.len()),
        None => 0,
    };
    let mode = |m: Mode| if m == Mode::Auto { "auto" } else { "off" };
    json!({
        "enabled": now.enabled,
        "source": if touched && now.enabled != file.enabled { "runtime" } else { "config" },
        "config_enabled": file.enabled,
        "available": available.is_ok(),
        "unavailable_reason": available.err().map(|Unavailable(w)| w),
        "resume_days": now.resume_days,
        "port_mapping": mode(now.port_mapping),
        "stun": mode(now.stun),
        "nat_always_on": r.nat.as_ref().is_some_and(|n| n.config().enabled),
        "persisted": last.ok,
        "persist_reason": last.reason,
        "via_tunnel": via_tunnel,
        "tunnels": tunnels,
    })
}

fn error(status: StatusCode, msg: impl Into<String>, code: &str) -> Response {
    (status, Json(json!({ "error": msg.into(), "code": code }))).into_response()
}

/// `GET /api/remote/settings`.
pub async fn get_settings(
    State(r): State<Arc<Remote>>,
    _: crate::auth::Session,
    via: Option<Extension<ViaTunnel>>,
) -> Json<Value> {
    Json(view(&r, via.is_some()).await)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Patch {
    enabled: Option<bool>,
    resume_days: Option<u32>,
    port_mapping: Option<Mode>,
    stun: Option<Mode>,
}

/// `PUT /api/remote/settings`.
pub async fn put_settings(
    State(r): State<Arc<Remote>>,
    _: crate::auth::Session,
    peer: Option<ConnectInfo<SocketAddr>>,
    via: Option<Extension<ViaTunnel>>,
    body: axum::body::Bytes,
) -> Response {
    let p: Patch = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("bad body: {e}"),
                "bad_body",
            )
        }
    };
    if p.resume_days.is_some_and(|d| d > MAX_RESUME_DAYS) {
        return error(
            StatusCode::BAD_REQUEST,
            format!("resume_days must be 0 to {MAX_RESUME_DAYS}"),
            "bad_body",
        );
    }
    let tunnel = via.map(|Extension(ViaTunnel(id))| id);
    let who = match (tunnel, peer) {
        (Some(id), Some(ConnectInfo(a))) => format!("through tunnel {id} from {}", a.ip()),
        (Some(id), None) => format!("through tunnel {id}"),
        (None, Some(ConnectInfo(a))) => format!("directly from {}", a.ip()),
        (None, None) => "directly".into(),
    };
    let _one = r.store.put.lock().await;
    let before = current(&r);
    // Over the tunnel, remote access is on by definition: on is a no-op there.
    let turn_on = p.enabled == Some(true) && !before.enabled && tunnel.is_none();
    let turn_off = p.enabled == Some(false) && before.enabled;
    if turn_on {
        if let Err(Unavailable(why)) = r.available() {
            return error(StatusCode::CONFLICT, why, "unavailable");
        }
    }
    if let Some(d) = p.resume_days.filter(|d| *d != before.resume_days) {
        r.resume_days.store(d, std::sync::atomic::Ordering::Relaxed);
        if let Some(rd) = r.ready.get() {
            rd.resume.set_days(d);
        }
        tracing::info!("remote: resume_days set to {d} ({who})");
    }
    let pm = p.port_mapping.filter(|m| *m != before.port_mapping);
    let stun = p.stun.filter(|m| *m != before.stun);
    if pm.is_some() || stun.is_some() {
        if let Some(n) = &r.nat {
            n.set_modes(pm, stun).await;
            let c = n.config();
            tracing::info!(
                "nat: port_mapping {:?}, stun {:?} ({who})",
                c.port_mapping,
                c.stun
            );
        }
    }
    if turn_on {
        if let Err(Unavailable(why)) = r.set_enabled(true, None).await {
            return error(StatusCode::CONFLICT, why, "unavailable");
        }
        r.store
            .touched
            .store(true, std::sync::atomic::Ordering::Relaxed);
        tracing::info!("remote: remote access turned on {who}");
    }
    if turn_off {
        let _ = r.set_enabled(false, tunnel).await;
        r.store
            .touched
            .store(true, std::sync::atomic::Ordering::Relaxed);
        tracing::info!("remote: remote access turned off {who}");
    }
    r.store.save(current(&r)).await;
    let mut v = view(&r, tunnel.is_some()).await;
    if turn_off && tunnel.is_some() {
        v["closing_tunnel"] = json!(true);
        let mut res = Json(v).into_response();
        res.extensions_mut().insert(CloseTunnelAfter);
        return res;
    }
    Json(v).into_response()
}
