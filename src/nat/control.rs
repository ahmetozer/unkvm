// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The NAT module as a switch: started, stopped and restarted at run time when remote access is
//! turned on or off, or `port_mapping` / `stun` change (`PUT /api/remote/settings`). One status
//! channel outlives the restarts, so `GET /api/nat/status` and the published public addresses
//! always show the module that runs now. A stop releases the router mapping exactly as a clean
//! shutdown does and clears the published addresses; nothing is sent afterwards.

use super::manager::NatService;
use super::net::Target;
use super::stun::StunLink;
use super::{Mode, NatConfig, NatHandle, NatStatus};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// Finds the default gateway (tests: a fake router on loopback).
pub type FindFn = Arc<dyn Fn() -> Option<Target> + Send + Sync>;
/// Makes a STUN link for a new run (the WebRTC socket's seam; `None`: a separate socket).
pub type LinkFn = Box<dyn Fn() -> Option<StunLink> + Send + Sync>;

struct Running {
    cfg: NatConfig,
    svc: NatService,
}

struct Inner {
    remote: bool,
    running: Option<Running>,
}

pub struct NatControl {
    tx: watch::Sender<NatStatus>,
    udp_port: u16,
    tcp_port: u16,
    links: LinkFn,
    find: Option<FindFn>,
    public: Option<crate::remote::public::PublicAddrs>,
    /// `[nat]` as configured, with run-time changes of `port_mapping` and `stun`.
    base: Mutex<NatConfig>,
    /// Transitions one at a time (a stop waits for the router's release).
    inner: tokio::sync::Mutex<Inner>,
}

fn off_status() -> NatStatus {
    NatStatus {
        state: "off".into(),
        ..NatStatus::default()
    }
}

impl NatControl {
    /// Start with `[nat]` and whether remote access is on (the module runs when either is).
    pub async fn start(
        base: NatConfig,
        remote: bool,
        udp_port: u16,
        tcp_port: u16,
        links: LinkFn,
        public: Option<crate::remote::public::PublicAddrs>,
        find: Option<FindFn>,
    ) -> Arc<Self> {
        let (tx, rx) = watch::channel(off_status());
        if let Some(pubs) = public.clone() {
            let mut rx = rx;
            tokio::spawn(async move {
                while rx.changed().await.is_ok() {
                    let st = rx.borrow_and_update().clone();
                    super::apply_public(&pubs, &st);
                }
            });
        }
        let me = Arc::new(Self {
            tx,
            udp_port,
            tcp_port,
            links,
            find,
            public,
            base: Mutex::new(base),
            inner: tokio::sync::Mutex::new(Inner {
                remote,
                running: None,
            }),
        });
        {
            let mut g = me.inner.lock().await;
            me.apply(&mut g).await;
        }
        me
    }

    pub fn handle(&self) -> NatHandle {
        NatHandle::new(self.tx.subscribe())
    }

    /// `[nat]` as it is now (configured, with run-time changes).
    pub fn config(&self) -> NatConfig {
        self.base.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Remote access turned on or off: start or stop the module unless `[nat] enabled` keeps
    /// it running anyway. Returns when the change is done (a stop: the mapping is released).
    pub async fn set_remote(&self, on: bool) {
        let mut g = self.inner.lock().await;
        g.remote = on;
        self.apply(&mut g).await;
    }

    /// New `port_mapping` / `stun` choices: a running module is restarted with them.
    pub async fn set_modes(&self, port_mapping: Option<Mode>, stun: Option<Mode>) {
        let mut g = self.inner.lock().await;
        {
            let mut b = self.base.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(m) = port_mapping {
                b.port_mapping = m;
            }
            if let Some(s) = stun {
                b.stun = s;
            }
        }
        self.apply(&mut g).await;
    }

    /// Stop for good (server shutdown): releases the mapping.
    pub async fn shutdown(&self) {
        let mut g = self.inner.lock().await;
        self.stop_running(&mut g).await;
    }

    fn effective(&self, remote: bool) -> NatConfig {
        let b = self.config();
        NatConfig {
            enabled: b.enabled || remote,
            ..b
        }
    }

    async fn stop_running(&self, g: &mut Inner) {
        if let Some(r) = g.running.take() {
            r.svc.stop().await;
            tracing::info!("nat: stopped");
        }
        let off = off_status();
        if let Some(p) = &self.public {
            super::apply_public(p, &off);
        }
        self.tx.send_replace(off);
    }

    async fn apply(&self, g: &mut Inner) {
        let want = self.effective(g.remote);
        if let Some(r) = &g.running {
            if r.cfg == want {
                return;
            }
        } else if !want.enabled {
            return;
        }
        self.stop_running(g).await;
        if !want.enabled {
            return;
        }
        let link = (self.links)();
        let svc = NatService::start_on(
            &want,
            self.udp_port,
            self.tcp_port,
            link,
            self.tx.clone(),
            self.find.clone(),
        )
        .await;
        tracing::info!(
            "nat: started (port mapping {}, STUN {})",
            if want.port_mapping == Mode::Auto {
                "auto"
            } else {
                "off"
            },
            if want.stun == Mode::Auto {
                "auto"
            } else {
                "off"
            }
        );
        g.running = Some(Running { cfg: want, svc });
    }
}
