// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The viewer's microphone towards the target (docs/microphone.md).
//!
//! The browser sends Opus on the audio section it already has for the target's sound (then
//! `sendrecv`). The WebRTC engine hands the packets of the session that holds the microphone
//! to [`Mic`], which sends them where `[functions] microphone` says:
//!
//! - `local`: this host's [`player::Player`] decodes them and plays them into the USB gadget's
//!   UAC2 sound card (the target sees a USB microphone);
//! - `helper`: unchanged Opus over the link's `mic` channel; the helper plays them the same way.
//!   Opus is about 30-60 kbit/s where PCM would be 768; decoding costs the helper about as much
//!   as one packet copy saves the primary, and loss concealment works best where the loss is
//!   seen;
//! - `off`: dropped.

pub mod player;
pub mod playout;
#[cfg(test)]
pub mod sim;

use player::{MicPacket, Player, PlayoutStatus};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// `[microphone]`: how the viewer's microphone is played on this host (when
/// `[functions] microphone` is `local`, or on a helper).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MicConfig {
    /// `"auto"`: the USB gadget's UAC2 sound card; or a playback PCM (`/dev/snd/pcmC1D0p`),
    /// `"hw:N[,D]"`, a card id; `"null"` plays nothing in real time (tests).
    pub device: String,
    /// Latency from a packet's arrival to the host, ms (jitter buffer plus the device's two
    /// 10 ms periods), 30..500.
    pub latency_ms: u32,
}

impl Default for MicConfig {
    fn default() -> Self {
        Self {
            device: "auto".into(),
            latency_ms: 50,
        }
    }
}

impl MicConfig {
    pub fn latency(&self) -> u32 {
        self.latency_ms.clamp(30, 500)
    }
    /// A device other than the gadget's card is set.
    pub fn explicit_device(&self) -> bool {
        !crate::audio::device::is_auto(self.device.trim())
    }
    /// Start the player for this config.
    pub fn player(&self) -> std::io::Result<Player> {
        Player::start(player::opener(&self.device), self.latency())
    }
}

/// Link channel 3 (`mic`), one message per packet: version 1, RTP sequence number (u16 BE),
/// RTP timestamp (u32 BE), the Opus packet.
pub const WIRE_VERSION: u8 = 1;
const WIRE_HEAD: usize = 7;

pub fn encode(p: &MicPacket) -> Vec<u8> {
    let mut v = Vec::with_capacity(WIRE_HEAD + p.data.len());
    v.push(WIRE_VERSION);
    v.extend_from_slice(&p.seq.to_be_bytes());
    v.extend_from_slice(&p.ts.to_be_bytes());
    v.extend_from_slice(&p.data);
    v
}

pub fn decode(b: &[u8]) -> Option<MicPacket> {
    if b.len() <= WIRE_HEAD || b[0] != WIRE_VERSION {
        return None;
    }
    Some(MicPacket {
        seq: u16::from_be_bytes([b[1], b[2]]),
        ts: u32::from_be_bytes([b[3], b[4], b[5], b[6]]),
        data: b[WIRE_HEAD..].to_vec(),
    })
}

/// Where the packets go.
pub enum Route {
    Off,
    Local(Player),
    Helper(Arc<crate::link::primary::LinkPrimary>),
}

/// Why a packet of the holder was not played.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicDrop {
    /// Nowhere to play it: `[functions] microphone` is off, the USB helper is not connected or
    /// offers no microphone (the "no destination" of docs/microphone.md).
    NoDestination,
}

struct Inner {
    route: Route,
    source: crate::link::Source,
    why: String,
    /// The session holding the microphone.
    holder: Mutex<Option<String>>,
    packets: AtomicU64,
    ignored: AtomicU64,
    no_destination: AtomicU64,
}

/// The microphone's router (cheap to clone).
#[derive(Clone)]
pub struct Mic {
    inner: Arc<Inner>,
}

/// `GET /api/mic` `drops`: packets of the holder not played, by reason.
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct MicDrops {
    /// Nowhere to play them ("no destination": off, helper not connected or without a
    /// microphone).
    pub no_destination: u64,
    /// Dropped on the link to the helper so that audio never piles up ahead of keyboard and
    /// mouse (the oldest first, after a stall).
    pub link_backlog: u64,
    /// The local player's thread was behind (its `queue_full`).
    pub player_queue_full: u64,
}

/// `GET /api/mic`.
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct MicStatus {
    /// `local`, `helper` or `off` (`[functions] microphone` resolved).
    pub source: String,
    pub why: String,
    /// The packets have somewhere to go now.
    pub ready: bool,
    /// Why not, when not ready.
    pub reason: Option<String>,
    /// The WebRTC session holding the microphone.
    pub holder: Option<String>,
    /// Packets taken from the holder.
    pub packets: u64,
    /// Packets from sessions that do not hold the microphone (ignored).
    pub ignored: u64,
    /// Packets of the holder not played: the sum of `drops`.
    pub dropped: u64,
    /// Why they were dropped.
    pub drops: MicDrops,
    /// With the helper: microphone bytes waiting on the link now (engine plus SCTP; bounded,
    /// old audio is dropped beyond it).
    pub link_backlog_bytes: Option<usize>,
    /// The player's figures: this host's, or the helper's from its last health message.
    pub playout: Option<PlayoutStatus>,
}

impl Mic {
    pub fn new(route: Route, source: crate::link::Source, why: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(Inner {
                route,
                source,
                why: why.into(),
                holder: Mutex::new(None),
                packets: AtomicU64::new(0),
                ignored: AtomicU64::new(0),
                no_destination: AtomicU64::new(0),
            }),
        }
    }

    fn holder(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.inner.holder.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A session turns its microphone on (it takes the microphone from any other) or off.
    pub fn set(&self, session: &str, on: bool) {
        let mut h = self.holder();
        if on {
            if h.as_deref() != Some(session) {
                tracing::info!(
                    "mic: session {session} holds the microphone{} (to {})",
                    h.as_deref()
                        .map_or(String::new(), |o| format!(", taken from {o}")),
                    self.inner.source.as_str()
                );
            }
            *h = Some(session.to_owned());
        } else if h.as_deref() == Some(session) {
            tracing::info!("mic: session {session} released the microphone");
            *h = None;
        }
    }

    /// An Opus packet of `session`'s audio section (the engine's thread; never waits).
    pub fn packet(&self, session: &str, p: MicPacket) {
        if p.data.is_empty() {
            return; // padding, not audio
        }
        if self.holder().as_deref() != Some(session) {
            self.inner.ignored.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.inner.packets.fetch_add(1, Ordering::Relaxed);
        let r = match &self.inner.route {
            Route::Off => Err(MicDrop::NoDestination),
            Route::Local(pl) => {
                pl.push(p);
                Ok(())
            }
            Route::Helper(l) => l.send_mic(encode(&p)),
        };
        match r {
            Ok(()) => {}
            Err(MicDrop::NoDestination) => {
                self.inner.no_destination.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn status(&self) -> MicStatus {
        let (ready, reason, playout) = match &self.inner.route {
            Route::Off => (false, Some(self.inner.why.clone()), None),
            Route::Local(p) => {
                let st = p.status();
                match (&st.error, st.state.as_str()) {
                    (Some(e), "error") => (false, Some(e.clone()), Some(st)),
                    _ => (true, None, Some(st)),
                }
            }
            Route::Helper(l) => match l.mic_ready() {
                Ok(()) => (true, None, l.helper_mic()),
                Err(e) => (false, Some(e), l.helper_mic()),
            },
        };
        let (link_backlog, link_backlog_bytes) = match &self.inner.route {
            Route::Helper(l) => (l.mic_link_dropped(), l.mic_backlog()),
            _ => (0, None),
        };
        let drops = MicDrops {
            no_destination: self.inner.no_destination.load(Ordering::Relaxed),
            link_backlog,
            player_queue_full: match &self.inner.route {
                Route::Local(_) => playout.as_ref().map_or(0, |p| p.queue_full),
                _ => 0,
            },
        };
        MicStatus {
            source: self.inner.source.as_str().into(),
            why: self.inner.why.clone(),
            ready,
            reason,
            holder: self.holder().clone(),
            packets: self.inner.packets.load(Ordering::Relaxed),
            ignored: self.inner.ignored.load(Ordering::Relaxed),
            dropped: drops.no_destination + drops.link_backlog + drops.player_queue_full,
            drops,
            link_backlog_bytes,
            playout,
        }
    }
}

/// `GET /api/mic` (login required, as every `/api` route).
pub fn routes(mic: Option<Mic>) -> axum::Router {
    use axum::{routing::get, Json};
    axum::Router::new().route(
        "/api/mic",
        get(move || {
            let m = mic.clone();
            async move {
                Json(match m {
                    Some(m) => m.status(),
                    None => MicStatus {
                        source: "off".into(),
                        why: "no WebRTC on this host".into(),
                        reason: Some("no WebRTC on this host".into()),
                        ..Default::default()
                    },
                })
            }
        }),
    )
}

/// `unkvm mic-test`: a 1 kHz tone, `seconds` (0.2-3) long at `dbfs` (-60..-30), into the
/// playback device `device`, about two periods kept queued as the player does. Reports the
/// frames the host took (none: the host is not recording from the microphone).
pub fn tone_test(device: &str, seconds: f64, dbfs: f64) -> anyhow::Result<()> {
    use std::time::{Duration, Instant};
    let seconds = seconds.clamp(0.2, 3.0);
    let dbfs = dbfs.clamp(-60.0, -30.0);
    let mut sink = player::opener(device)().map_err(anyhow::Error::msg)?;
    let period = sink.period().max(48);
    let total = (seconds * f64::from(playout::RATE)) as usize;
    let amp = 32767.0 * 10f64.powf(dbfs / 20.0);
    println!(
        "playing a 1 kHz tone at {dbfs:.0} dBFS for {seconds:.1} s into {}",
        sink.describe()
    );
    let (mut written, mut xruns) = (0usize, 0u64);
    let t0 = Instant::now();
    let mut buf = Vec::with_capacity(period);
    while written < total && t0.elapsed() < Duration::from_secs_f64(seconds + 1.0) {
        let q = match sink.queued() {
            Ok(q) => q,
            Err(player::SinkError::Xrun) => {
                xruns += 1;
                0
            }
            Err(player::SinkError::Gone(e)) => anyhow::bail!("device failed: {e}"),
        };
        if q + period <= 2 * period {
            buf.clear();
            buf.extend((written..written + period).map(|i| {
                let t = i as f64 / f64::from(playout::RATE);
                (amp * (2.0 * std::f64::consts::PI * 1000.0 * t).sin()) as i16
            }));
            match sink.write(&buf) {
                Ok(n) => written += n,
                Err(player::SinkError::Xrun) => xruns += 1,
                Err(player::SinkError::Gone(e)) => anyhow::bail!("device failed: {e}"),
            }
            continue;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    std::thread::sleep(Duration::from_millis(50));
    let left = sink.queued().unwrap_or(0);
    let taken = written.saturating_sub(left);
    let secs = t0.elapsed().as_secs_f64();
    println!(
        "wrote {written} frames, the host took {taken} ({:.0} frames/s), {xruns} underruns, \
         {:.1} s",
        taken as f64 / secs,
        secs
    );
    if taken == 0 {
        println!(
            "the host took nothing: it is not recording from the microphone (or not attached); \
             the device accepted the samples"
        );
    }
    Ok(())
}

/// Lines for `unkvm doctor`. `root` is `/` on a device.
pub fn doctor(cfg: &crate::config::Config, root: &std::path::Path) -> Vec<String> {
    use crate::link::Source;
    let plan = cfg.functions.resolve_all(cfg);
    let r = &plan.microphone;
    let mut v = vec![format!("source: {} ({})", r.source.as_str(), r.why)];
    match r.source {
        Source::Local => {
            if !cfg.microphone.explicit_device()
                && cfg.hid.backend == crate::hid::HidBackendKind::Otg
                && cfg.hid.otg.microphone
            {
                v.push(format!(
                    "the USB gadget gets a UAC2 microphone function ({}: 48 kHz, 16-bit, mono, \
                     towards the host only); its sound card appears while `unkvm serve` runs",
                    crate::hid::otg::gadget::MIC_FUNC
                ));
                let modules = root.join("sys/module/usb_f_uac2");
                v.push(if modules.exists() {
                    "usb_f_uac2 is loaded".into()
                } else {
                    "usb_f_uac2 is not loaded now (it loads when the function is made; a \
                     kernel without it leaves the gadget without a microphone)"
                        .into()
                });
            }
            if cfg.microphone.device.trim().eq_ignore_ascii_case("null") {
                v.push("plays into nothing (microphone.device = \"null\")".into());
            } else {
                match player::find_device(&cfg.microphone.device, root) {
                    Ok(p) => v.push(format!("plays into {}", p.display())),
                    Err(e) => v.push(format!("playback device now: {e}")),
                }
            }
            v.push(format!(
                "latency target {} ms (microphone.latency_ms)",
                cfg.microphone.latency()
            ));
        }
        Source::Helper => v.push(
            "packets go to the USB helper over the link (Opus, channel 3); the helper plays \
             them (its own doctor shows its gadget)"
                .into(),
        ),
        _ => {}
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_form_round_trips() {
        let p = MicPacket {
            seq: 0xBEEF,
            ts: 0x0102_0304,
            data: vec![9, 8, 7],
        };
        let b = encode(&p);
        assert_eq!(b, vec![1, 0xBE, 0xEF, 1, 2, 3, 4, 9, 8, 7]);
        assert_eq!(decode(&b), Some(p));
        assert_eq!(decode(&b[..7]), None);
        assert_eq!(decode(&[2, 0, 0, 0, 0, 0, 0, 1]), None);
    }

    #[test]
    fn only_the_holder_is_played_and_off_drops() {
        let m = Mic::new(Route::Off, crate::link::Source::Off, "off in [functions]");
        let p = MicPacket {
            seq: 1,
            ts: 0,
            data: vec![0xF8],
        };
        m.packet("a", p.clone());
        m.set("a", true);
        m.packet("a", p.clone());
        m.set("b", true);
        m.packet("a", p.clone());
        m.set("a", false); // not the holder: no change
        let s = m.status();
        assert_eq!(s.holder.as_deref(), Some("b"));
        assert_eq!((s.packets, s.ignored, s.dropped), (1, 2, 1));
        assert_eq!(s.drops.no_destination, 1);
        assert!(!s.ready);
        assert_eq!(s.reason.as_deref(), Some("off in [functions]"));
        m.set("b", false);
        assert_eq!(m.status().holder, None);
    }
}
