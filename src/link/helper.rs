// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The helper's side of the link (docs/link.md): dial the primary, offer the local functions,
//! run the ordinary control loop (`control::serve`, as for a browser) on channel 2 into the
//! local HID backend, report health and the USB host state, and dial again when the link is
//! lost.
//!
//! Safety: the watchdog releases every key and button when nothing came on channel 2 for
//! `watchdog_ms` (the primary pings every 250 ms); a lost link releases everything too (the
//! control loop's end), and a new link starts with release-all.

use super::dialer::{self, Chan, DEvent, DialOpts, DialWriter};
use super::key::LinkKey;
use super::proto::{
    Health, Hello, LinkMsg, Offered, ResetResult, UsbState, FEATURE_DIGITIZER, FEATURE_HID_RESET,
    FEATURE_KEEP_AWAKE, FEATURE_MEDIA,
};
use crate::control::{self, Control, Incoming};
use crate::remote::dial::Kind;
use crate::webrtc::tunnel::{
    STREAM_LINK, STREAM_LINK_CAMERA, STREAM_LINK_CONTROL, STREAM_LINK_MEDIA, STREAM_LINK_MIC,
};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// The channels of a helper's dial.
pub const CHANNELS: [Chan; 5] = [
    Chan {
        id: STREAM_LINK,
        label: "link",
        ordered: true,
        reliable: true,
    },
    Chan {
        id: STREAM_LINK_CONTROL,
        label: "control",
        ordered: true,
        reliable: true,
    },
    Chan {
        id: STREAM_LINK_MIC,
        label: "mic",
        ordered: false,
        reliable: false,
    },
    Chan {
        id: STREAM_LINK_CAMERA,
        label: "camera",
        ordered: true,
        reliable: true,
    },
    Chan {
        id: STREAM_LINK_MEDIA,
        label: "media",
        ordered: true,
        reliable: true,
    },
];

/// From the dial to the open channels at most this long.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
/// Nothing from the primary for this long: the link is dead, dial again.
pub const DEAD_AFTER: Duration = Duration::from_secs(3);
/// Health is sent this often.
pub const HEALTH_EVERY: Duration = Duration::from_secs(5);
/// The USB host state is read this often (sent on change).
const USB_EVERY: Duration = Duration::from_secs(1);
/// A reset asked for by the primary is answered within this long (the primary gives up
/// after [`super::primary::RESET_ANSWER_TIMEOUT`]).
pub const RESET_ANSWER_WITHIN: Duration = Duration::from_secs(11);
/// The reconnect delay starts again from the bottom after this long connected.
const BACKOFF_RESET: Duration = Duration::from_secs(10);
/// At most one "still trying" line this often.
const TRYING_LOG_EVERY: Duration = Duration::from_secs(60);

/// Reconnect delays: 0.5, 1, 2, 4, then 5 s, each +-20 %.
pub struct Backoff {
    n: u32,
}

impl Backoff {
    pub fn new() -> Self {
        Self { n: 0 }
    }
    pub fn reset(&mut self) {
        self.n = 0;
    }
    /// The delay without jitter.
    pub fn base(&self) -> Duration {
        match self.n {
            0 => Duration::from_millis(500),
            1 => Duration::from_secs(1),
            2 => Duration::from_secs(2),
            3 => Duration::from_secs(4),
            _ => Duration::from_secs(5),
        }
    }
    pub fn next(&mut self) -> Duration {
        let b = self.base();
        self.n = self.n.saturating_add(1);
        let mut r = [0u8; 2];
        let _ = aws_lc_rs::rand::fill(&mut r);
        let f = 0.8 + 0.4 * (u16::from_le_bytes(r) as f64 / u16::MAX as f64);
        b.mul_f64(f)
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

/// What the helper runs with.
pub struct Helper {
    pub primary: String,
    pub key: LinkKey,
    pub ctrl: Control,
    /// What the hello offers.
    pub offered: Offered,
    /// Where the USB host state is read (`hid.otg.udc_root`, `hid.otg.udc`).
    pub udc_root: std::path::PathBuf,
    pub udc: String,
    /// Watchdog releases since start (also in the health message).
    pub releases: Arc<AtomicU64>,
    /// Tests: stall every dial's reading (a link that stops).
    pub stall: Arc<std::sync::atomic::AtomicBool>,
    /// Tests: every dial reads at most this many bytes a second (0: no limit; a slow link).
    pub read_bps: Arc<AtomicU64>,
    /// Plays the primary's microphone packets (channel 3) when this helper offers it.
    pub mic: Option<Arc<crate::mic::player::Player>>,
    /// Sends the primary's camera frames (channel 4) when this helper offers the camera.
    pub camera: Option<Arc<crate::camera::uvc::Sink>>,
    /// Answer `hid_reset` (and say so in the hello). Tests turn it off to act as an older
    /// helper, which neither says so nor answers.
    pub hid_reset: bool,
    /// Run keep-awake as the primary says (and say so in the hello). Tests turn it off to act
    /// as an older helper.
    pub keep_awake: bool,
    /// Virtual media, served to the primary (docs/virtual-media.md "Over the link"); `None`:
    /// not served (tests: an older helper).
    pub media: Option<crate::media::Media>,
    /// Answer `digitizer` and `digitizer_save` (and say so in the hello).
    pub digitizer: bool,
    /// This helper's config file, where `digitizer_save` writes `[hid.otg] digitizer`.
    pub config_path: Option<std::path::PathBuf>,
}

impl Helper {
    /// `mic`: the player when the gadget has its microphone function (else not offered);
    /// `camera`: the sink when the gadget's camera function is served (else not offered);
    /// `media`: this helper's virtual media (off ones too: the primary shows why).
    pub fn from_config(
        cfg: &crate::config::Config,
        ctrl: Control,
        mic: Option<crate::mic::player::Player>,
        camera: Option<Arc<crate::camera::uvc::Sink>>,
        media: crate::media::Media,
    ) -> anyhow::Result<Self> {
        let key = LinkKey::parse(&cfg.link.key).map_err(|e| anyhow::anyhow!("link.key: {e}"))?;
        let plan = cfg.functions.resolve_all(cfg);
        let local = |s: super::Source| s == super::Source::Local;
        let otg = cfg.hid.backend == crate::hid::HidBackendKind::Otg;
        Ok(Self {
            primary: cfg.link.primary.trim().to_owned(),
            key,
            ctrl,
            offered: Offered {
                keyboard: local(plan.keyboard.source).then(|| serde_json::json!({ "boot": otg })),
                pointer: local(plan.pointer.source)
                    .then(|| serde_json::json!({ "absolute": true, "relative": true })),
                microphone: mic
                    .is_some()
                    .then(|| serde_json::json!({ "rate": 48000, "channels": 1 })),
                camera: camera.as_ref().map(|_| {
                    let sizes: Vec<String> = cfg
                        .camera
                        .frames()
                        .unwrap_or_default()
                        .iter()
                        .map(|f| format!("{}x{}", f.width, f.height))
                        .collect();
                    serde_json::json!({ "format": "mjpeg", "sizes": sizes, "fps": cfg.camera.fps })
                }),
            },
            udc_root: cfg.hid.otg.udc_root.clone(),
            udc: cfg.hid.otg.udc.clone(),
            releases: Arc::new(AtomicU64::new(0)),
            stall: Default::default(),
            read_bps: Default::default(),
            mic: mic.map(Arc::new),
            camera,
            hid_reset: true,
            keep_awake: true,
            media: Some(media),
            digitizer: true,
            config_path: None,
        })
    }
}

/// Resolve "host:port" (again for every attempt: the primary's address may change).
pub async fn resolve(primary: &str) -> Result<SocketAddr, String> {
    if let Ok(a) = primary.parse::<SocketAddr>() {
        return Ok(a);
    }
    let (host, port) = crate::resolve::split_host_port(primary)
        .ok_or_else(|| format!("{primary}: want host:port"))?;
    let all = crate::resolve::lookup(host, port)
        .await
        .map_err(|e| format!("could not resolve {host}: {e}"))?
        .addrs;
    all.iter()
        .find(|a| a.is_ipv4())
        .or(all.first())
        .copied()
        .ok_or_else(|| format!("{primary}: no address"))
}

fn unix_now() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

/// How one dial ended.
enum Outcome {
    /// The channels never opened.
    Failed(String),
    /// It was up for this long; why it ended; the dial's traffic.
    Ended(Duration, String, String),
}

/// Dial the primary forever (until the task is dropped).
pub async fn run(h: Helper) {
    let cert = match DialOpts::new_cert() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("link: {e:#}; no link");
            return;
        }
    };
    tracing::info!(
        "link: helper of {}; offers {}",
        h.primary,
        h.offered.names().join(", ")
    );
    let mut backoff = Backoff::new();
    let mut last_error: Option<String> = None;
    let mut trying_logged: Option<Instant> = None;
    let mut failures = 0u64;
    loop {
        let outcome = match resolve(&h.primary).await {
            Err(e) => Outcome::Failed(format!("cannot resolve link.primary: {e}")),
            Ok(addr) => attempt(&h, addr, &cert).await,
        };
        match outcome {
            Outcome::Failed(why) => {
                failures += 1;
                if last_error.as_deref() != Some(&why) {
                    tracing::warn!("link: cannot reach the primary: {why}; retrying");
                    last_error = Some(why);
                    trying_logged = Some(Instant::now());
                } else if trying_logged.is_none_or(|t| t.elapsed() >= TRYING_LOG_EVERY) {
                    tracing::info!("link: still trying ({failures} attempts so far)");
                    trying_logged = Some(Instant::now());
                }
            }
            Outcome::Ended(up, why, traffic) => {
                tracing::warn!(
                    "link: lost after {:.1} s: {why}; {traffic}; dialing again",
                    up.as_secs_f64()
                );
                last_error = None;
                failures = 0;
                if up >= BACKOFF_RESET {
                    backoff.reset();
                }
            }
        }
        tokio::time::sleep(backoff.next()).await;
    }
}

async fn attempt(h: &Helper, addr: SocketAddr, cert: &str0m::config::DtlsCert) -> Outcome {
    let Some(ip) = crate::webrtc::tunnel::route_source(addr) else {
        return Outcome::Failed(format!("no route to {addr}"));
    };
    let o = DialOpts {
        server: addr,
        server_fp: h.key.fingerprint,
        key: h.key.secret,
        kind: Kind::Helper,
        creds: DialOpts::fresh_creds(),
        cert: cert.clone(),
        t: unix_now(),
        channels: CHANNELS.to_vec(),
        bind: SocketAddr::new(ip, 0),
        stall: h.stall.clone(),
        read_bps: h.read_bps.clone(),
    };
    let started = Instant::now();
    let mut d = match dialer::dial(o) {
        Ok(d) => d,
        Err(e) => return Outcome::Failed(format!("socket: {e}")),
    };
    // Both channels open, or why not.
    let mut open: Vec<u16> = Vec::new();
    let deadline = tokio::time::Instant::now() + OPEN_TIMEOUT;
    while open.len() < CHANNELS.len() {
        match tokio::time::timeout_at(deadline, d.rx.recv()).await {
            Ok(Some(DEvent::Open(s))) => {
                if !open.contains(&s) {
                    open.push(s);
                }
            }
            Ok(Some(DEvent::Data(..))) => {}
            Ok(Some(DEvent::Closed(why))) => return Outcome::Failed(why),
            Ok(None) => return Outcome::Failed("dialer stopped".into()),
            Err(_) => {
                return Outcome::Failed(format!(
                    "no answer from {addr} within {} s (wrong address or key, the primary \
                     without link.accept, or UDP blocked on the way)",
                    OPEN_TIMEOUT.as_secs()
                ))
            }
        }
    }
    tracing::info!(
        "link: connected to the primary {addr} from {} in {} ms",
        d.local,
        started.elapsed().as_millis()
    );
    let up = Instant::now();
    let why = session(h, &mut d).await;
    Outcome::Ended(up.elapsed(), why, d.traffic.summary())
}

/// The control loop's transport: channel 2 of the link, with the watchdog.
struct LinkTransport {
    rx: mpsc::Receiver<Vec<u8>>,
    w: DialWriter,
    watchdog_ms: Arc<AtomicU32>,
    last: Instant,
    fired: bool,
    releases: Arc<AtomicU64>,
}

impl control::Transport for LinkTransport {
    async fn recv(&mut self) -> Incoming {
        if !self.fired {
            let wd = Duration::from_millis(u64::from(self.watchdog_ms.load(Ordering::Relaxed)));
            let at = tokio::time::Instant::from_std(self.last + wd);
            match tokio::time::timeout_at(at, self.rx.recv()).await {
                Ok(Some(b)) => {
                    self.last = Instant::now();
                    return Incoming::Binary(b);
                }
                Ok(None) => return Incoming::Closed,
                Err(_) => {
                    self.fired = true;
                    let n = self.releases.fetch_add(1, Ordering::Relaxed) + 1;
                    tracing::warn!(
                        "link: nothing from the primary for {} ms: released every key and \
                         button (watchdog, {n} since start)",
                        wd.as_millis()
                    );
                    return Incoming::Binary(vec![crate::control::codec::T_RELEASE_ALL]);
                }
            }
        }
        match self.rx.recv().await {
            Some(b) => {
                self.fired = false;
                self.last = Instant::now();
                tracing::info!("link: input from the primary again after the watchdog release");
                Incoming::Binary(b)
            }
            None => Incoming::Closed,
        }
    }
    async fn send_text(&mut self, text: String) -> bool {
        self.w.write(STREAM_LINK_CONTROL, false, text.into_bytes())
    }
}

/// Serve an open link until it ends; the reason.
async fn session(h: &Helper, d: &mut dialer::Dialer) -> String {
    let w = d.writer();
    // A new link starts with release-all.
    h.ctrl.hid().clear();
    let usb_now = usb_state(&h.udc_root, &h.udc);
    let hello = LinkMsg::Hello(Hello {
        link: super::VERSION,
        version: Some(env!("CARGO_PKG_VERSION").into()),
        functions: Some(h.offered.clone()),
        usb: Some(UsbState {
            state: usb_now.clone(),
        }),
        features: {
            let f: Vec<String> = [
                (h.hid_reset, FEATURE_HID_RESET),
                (h.keep_awake, FEATURE_KEEP_AWAKE),
                (h.media.is_some(), FEATURE_MEDIA),
                (h.digitizer, FEATURE_DIGITIZER),
            ]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, n)| (*n).to_owned())
            .collect();
            (!f.is_empty()).then_some(f)
        },
        ..Default::default()
    });
    w.write(STREAM_LINK, false, hello.to_json().into_bytes());
    let watchdog_ms = Arc::new(AtomicU32::new(1000));
    let (ctx, crx) = mpsc::channel::<Vec<u8>>(256);
    let serve = tokio::spawn(control::serve(
        h.ctrl.clone(),
        crate::auth::Session::standalone(),
        LinkTransport {
            rx: crx,
            w: w.clone(),
            watchdog_ms: watchdog_ms.clone(),
            last: Instant::now(),
            fired: false,
            releases: h.releases.clone(),
        },
        "link".into(),
    ));
    let mut last_rx = Instant::now();
    let mut usb = usb_now;
    // Virtual media requests: run here, never waited for in this loop (bodies are bounded by
    // the credit window); dropped with the link, which breaks off bodies still arriving.
    let mut media = h
        .media
        .as_ref()
        .map(|m| super::media::Server::new(m.clone(), w.clone()));
    // Camera frames: reassembled (a new link starts a new sequence), handed to the sink; the
    // target's use of the camera goes to the primary on every change.
    let mut cam_rx = crate::remote::chunk::Reassembler::with_limit(
        crate::camera::HEADER_LEN + crate::camera::max_bytes(1920, 1080) as usize,
    );
    let mut cam_host = h.camera.as_ref().map(|c| c.host());
    if let Some(c) = &mut cam_host {
        let st = c.borrow_and_update().clone();
        w.write(
            STREAM_LINK,
            false,
            LinkMsg::Camera(st).to_json().into_bytes(),
        );
    }
    let mut health = tokio::time::interval(HEALTH_EVERY);
    let mut usb_tick = tokio::time::interval(USB_EVERY);
    let mut dead = tokio::time::interval(Duration::from_millis(250));
    let why = loop {
        tokio::select! {
            ev = d.rx.recv() => match ev {
                None => break "dialer stopped".to_owned(),
                Some(DEvent::Closed(why)) => break why,
                Some(DEvent::Open(_)) => {}
                Some(DEvent::Data(s, data)) => {
                    last_rx = Instant::now();
                    match s {
                        STREAM_LINK_CONTROL => {
                            if ctx.send(data).await.is_err() {
                                break "control loop ended".into();
                            }
                        }
                        STREAM_LINK_MEDIA => {
                            if let Some(m) = &mut media {
                                m.on_data(&data);
                            }
                        }
                        STREAM_LINK_MIC => {
                            if let (Some(pl), Some(p)) = (&h.mic, crate::mic::decode(&data)) {
                                pl.push(p);
                            }
                        }
                        STREAM_LINK_CAMERA => {
                            if let Some(c) = &h.camera {
                                for o in cam_rx.push(&data) {
                                    if let crate::remote::chunk::Out::Complete { data, .. } = o {
                                        if let Ok(f) = crate::camera::Frame::parse(data.into()) {
                                            let _ = c.put(Arc::new(f));
                                        }
                                    }
                                }
                            }
                        }
                        STREAM_LINK => {
                            let msg = LinkMsg::parse(&data);
                            if let Some(LinkMsg::HidReset { id, level }) = msg {
                                if h.hid_reset {
                                    tokio::spawn(answer_reset(h.ctrl.hid(), w.clone(), id, level));
                                }
                            } else if let Some(LinkMsg::Digitizer { id, mode }) = msg {
                                if h.digitizer {
                                    tokio::spawn(answer_digitizer(h.ctrl.hid(), w.clone(), id, mode));
                                }
                            } else if let Some(LinkMsg::DigitizerSave { id, mode }) = msg {
                                if h.digitizer {
                                    tokio::spawn(save_digitizer(h.ctrl.hid(), h.config_path.clone(), w.clone(), id, mode));
                                }
                            } else if let Some(LinkMsg::KeepAwake(k)) = msg {
                                if h.keep_awake {
                                    h.ctrl.keep_awake().configure(&k);
                                }
                            } else if let Some(LinkMsg::Hello(p)) = msg {
                                if p.link != super::VERSION {
                                    break format!(
                                        "the primary speaks link version {}, this helper {}: update one of them",
                                        p.link, super::VERSION
                                    );
                                }
                                if let Some(ms) = p.watchdog_ms {
                                    watchdog_ms.store(ms.clamp(100, 60_000), Ordering::Relaxed);
                                }
                                tracing::info!(
                                    "link: the primary uses {}; watchdog {} ms",
                                    p.use_.as_deref().map_or("nothing".into(), |u| u.join(", ")),
                                    watchdog_ms.load(Ordering::Relaxed)
                                );
                            }
                        }
                        _ => {}
                    }
                }
            },
            _ = health.tick() => {
                let rel = h.releases.load(Ordering::Relaxed);
                let mut m = tokio::task::spawn_blocking(move || read_health(rel)).await.unwrap_or_default();
                m.mic = h.mic.as_ref().map(|p| p.status());
                m.camera = h.camera.as_ref().map(|c| c.status());
                w.write(STREAM_LINK, false, LinkMsg::Health(Box::new(m)).to_json().into_bytes());
            }
            r = async { cam_host.as_mut().unwrap().changed().await }, if cam_host.is_some() => {
                if r.is_err() {
                    cam_host = None;
                } else if let Some(c) = &mut cam_host {
                    let st = c.borrow_and_update().clone();
                    w.write(STREAM_LINK, false, LinkMsg::Camera(st).to_json().into_bytes());
                }
            }
            _ = usb_tick.tick() => {
                let now = usb_state(&h.udc_root, &h.udc);
                if now != usb {
                    tracing::info!("link: USB host state {usb} -> {now}");
                    usb = now;
                    w.write(STREAM_LINK, false, LinkMsg::Usb { state: usb.clone() }.to_json().into_bytes());
                }
            }
            _ = dead.tick() => {
                if last_rx.elapsed() >= DEAD_AFTER {
                    break format!("nothing from the primary for {} s", DEAD_AFTER.as_secs());
                }
            }
        }
    };
    // Keep-awake's `on_stream` stops (nobody tells this helper about viewers now); `always`
    // goes on while the link is down.
    h.ctrl.keep_awake().link_lost();
    drop(media);
    // The control loop ends: it releases what the link held (and clears, being the last
    // client).
    drop(ctx);
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
    why
}

/// Reset the local HID for the primary and send the answer on `link`.
async fn answer_reset(
    hid: Arc<dyn crate::hid::HidBackend>,
    w: DialWriter,
    id: u64,
    level: crate::hid::ResetLevel,
) {
    use crate::hid::ResetError;
    tracing::info!("link: the primary asks for a HID reset ({})", level.name());
    let r = match hid.reset(level) {
        Ok(rx) => match tokio::time::timeout(RESET_ANSWER_WITHIN, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(ResetError::Failed("the HID backend stopped".into())),
            Err(_) => Err(ResetError::Failed(format!(
                "the reset did not finish within {} s",
                RESET_ANSWER_WITHIN.as_secs()
            ))),
        },
        Err(e) => Err(e),
    };
    match &r {
        Ok(m) => tracing::info!("link: HID reset ({}): {m}", level.name()),
        Err(e) => tracing::warn!("link: HID reset ({}): {e}", level.name()),
    }
    let m = LinkMsg::HidResetResult(ResetResult::new(id, r));
    w.write(STREAM_LINK, false, m.to_json().into_bytes());
}

/// Switch the gadget's digitizer as the primary asked and answer `digitizer_result`.
async fn answer_digitizer(
    hid: Arc<dyn crate::hid::HidBackend>,
    w: DialWriter,
    id: u64,
    mode: crate::hid::DigitizerMode,
) {
    let r = match hid.set_digitizer(mode) {
        Ok(rx) => match tokio::time::timeout(Duration::from_secs(20), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(crate::hid::ResetError::Failed(
                "the HID backend stopped".into(),
            )),
            Err(_) => Err(crate::hid::ResetError::Failed(
                "the pen & touch change did not finish within 20 s".into(),
            )),
        },
        Err(e) => Err(e),
    };
    match &r {
        Ok(m) => tracing::info!("link: pen & touch {}: {m}", mode.name()),
        Err(e) => tracing::warn!("link: pen & touch {}: {e}", mode.name()),
    }
    let m = LinkMsg::DigitizerResult(ResetResult::new(id, r));
    w.write(STREAM_LINK, false, m.to_json().into_bytes());
}

/// Write the digitizer mode into this helper's config file (the primary's Save) and answer.
async fn save_digitizer(
    hid: Arc<dyn crate::hid::HidBackend>,
    config_path: Option<std::path::PathBuf>,
    w: DialWriter,
    id: u64,
    mode: crate::hid::DigitizerMode,
) {
    let saved = tokio::task::spawn_blocking(move || {
        crate::state::save_keys(config_path.as_deref(), &crate::state::fs_readonly, |doc| {
            crate::config::set_sub_key(
                doc,
                "hid",
                "otg",
                "digitizer",
                toml_edit::value(mode.name()),
            )
        })
    })
    .await
    .unwrap_or_else(|e| crate::state::Saved::Failed(e.to_string()));
    let r = match saved {
        crate::state::Saved::Config => {
            hid.digitizer_saved(mode);
            Ok(format!(
                "[hid.otg] digitizer = \"{}\" saved on the helper",
                mode.name()
            ))
        }
        crate::state::Saved::ReadOnly => Err(crate::hid::ResetError::Refused(
            "not saved: the helper's config file is on a read-only filesystem".into(),
        )),
        crate::state::Saved::Failed(why) => Err(crate::hid::ResetError::Failed(format!(
            "the helper could not save its config file: {why}"
        ))),
    };
    let m = LinkMsg::DigitizerResult(ResetResult::new(id, r));
    w.write(STREAM_LINK, false, m.to_json().into_bytes());
}

/// The UDC's state ("configured", "suspended", "not attached", ...), or why there is none.
pub fn usb_state(root: &std::path::Path, udc: &str) -> String {
    let name = if udc.is_empty() {
        let mut v: Vec<String> = std::fs::read_dir(root)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        match v.into_iter().next() {
            Some(n) => n,
            None => return "no USB device controller".into(),
        }
    } else {
        udc.to_owned()
    };
    std::fs::read_to_string(root.join(&name).join("state"))
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| "unknown".into())
}

fn read(p: &str) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

/// The wireless interface and its signal level from `/proc/net/wireless`.
pub fn wifi() -> Option<(String, i32)> {
    let t = read("/proc/net/wireless")?;
    let l = t.lines().nth(2)?;
    let (iface, rest) = l.split_once(':')?;
    let level = rest.split_whitespace().nth(2)?.trim_end_matches('.');
    Some((iface.trim().to_owned(), level.parse::<f64>().ok()? as i32))
}

/// Wi-Fi power save of `iface`, if `iw` is installed.
pub fn power_save(iface: &str) -> Option<bool> {
    let o = std::process::Command::new("iw")
        .args(["dev", iface, "get", "power_save"])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&o.stdout);
    if s.contains(": on") {
        Some(true)
    } else if s.contains(": off") {
        Some(false)
    } else {
        None
    }
}

/// The helper's health from the kernel's files (each `None` when not there).
pub fn read_health(watchdog_releases: u64) -> Health {
    let wifi = wifi();
    Health {
        temp_c: read("/sys/class/thermal/thermal_zone0/temp")
            .and_then(|s| s.trim().parse::<f64>().ok())
            .map(|m| (m / 100.0).round() / 10.0),
        throttled: read("/sys/devices/platform/soc/soc:firmware/get_throttled")
            .map(|s| s.trim().to_owned()),
        wifi_rssi_dbm: wifi.as_ref().map(|w| w.1),
        wifi_power_save: wifi.as_ref().and_then(|w| power_save(&w.0)),
        uptime_s: read("/proc/uptime")
            .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
            .map(|s| s as u64),
        load1: read("/proc/loadavg").and_then(|s| s.split_whitespace().next()?.parse().ok()),
        mem_free_mb: read("/proc/meminfo").and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemAvailable:"))?
                .split_whitespace()
                .nth(1)?
                .parse::<u64>()
                .ok()
                .map(|kb| kb / 1024)
        }),
        clock_synced: crate::remote::dial::clock_synchronized(),
        watchdog_releases,
        mic: None,
        camera: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_steps_and_jitter() {
        let mut b = Backoff::new();
        let want = [500u64, 1000, 2000, 4000, 5000, 5000, 5000];
        for w in want {
            let d = b.next().as_millis() as u64;
            assert!(
                d >= w * 8 / 10 && d <= w * 12 / 10,
                "{d} ms not within 20 % of {w}"
            );
        }
        b.reset();
        assert_eq!(b.base(), Duration::from_millis(500));
    }

    #[test]
    fn usb_state_reads_the_udc() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(usb_state(d.path(), ""), "no USB device controller");
        std::fs::create_dir_all(d.path().join("3f980000.usb")).unwrap();
        std::fs::write(d.path().join("3f980000.usb/state"), "configured\n").unwrap();
        assert_eq!(usb_state(d.path(), ""), "configured");
        assert_eq!(usb_state(d.path(), "other"), "unknown");
    }

    #[tokio::test]
    async fn resolves_literal_addresses() {
        assert_eq!(
            resolve("127.0.0.1:8090").await.unwrap(),
            "127.0.0.1:8090".parse::<SocketAddr>().unwrap()
        );
        assert!(resolve("no-such-host.invalid:1").await.is_err());
    }
}
