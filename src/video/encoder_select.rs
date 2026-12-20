// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Encoder selection: `video.encoder = "auto" | "m2m" | "software"` ("hardware" is
//! accepted for "m2m"), at start from the config and later from the web API
//! through [`EncoderSwitch`] and [`Switchable`]: a new choice replaces the
//! running encoder before the next frame, which is a keyframe; the WebRTC
//! sessions follow the codec of the frames (H.264 and VP8 are both
//! negotiated), so no renegotiation is needed.
//!
//! - `auto`: the V4L2 M2M encoder at `video.encoder_device` if that node is a
//!   memory-to-memory device that produces H.264; otherwise the software
//!   encoder, with one log line saying why. The probe only lists formats, so
//!   a driver can pass it and still refuse to configure or start (a profile
//!   it lacks, a busy firmware): if the hardware encoder fails before it has
//!   produced a picture, [`HardwareFirst`] switches to the software encoder
//!   for the rest of the process, with one warning, and the frame is encoded
//!   in software instead of being lost.
//! - `m2m`: the hardware encoder or an error.
//! - `software`: the software encoder or an error if it is not compiled in
//!   (cargo feature `sw-encoder`).

use super::h264::LevelChoice;
use super::m2m::{self, M2mConfig, M2mEncoder};
use super::types::{EncodedFrame, RawFrame};
use super::v4l2::FourCc;
use super::Encoder;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    Auto,
    M2m,
    Software,
}

impl EncoderKind {
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        match s {
            "auto" | "" => Ok(Self::Auto),
            "m2m" | "hardware" => Ok(Self::M2m),
            "software" => Ok(Self::Software),
            other => anyhow::bail!(
                "unknown video.encoder {other:?} (expected \"auto\", \"m2m\" or \"software\")"
            ),
        }
    }

    /// The name in the web API: "auto", "hardware" or "software".
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::M2m => "hardware",
            Self::Software => "software",
        }
    }

    /// The name written to `video.encoder` in the config file ("m2m" for the hardware one, which
    /// every version reads).
    pub fn config_name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::M2m => "m2m",
            Self::Software => "software",
        }
    }
}

/// The live encoder choice, shared by the pipeline's [`Switchable`] encoder and the web API, with
/// the choices this device cannot make and why (found once at start).
pub struct EncoderSwitch {
    state: std::sync::Mutex<(EncoderKind, u64)>,
    unavailable: Vec<(EncoderKind, String)>,
}

impl Default for EncoderSwitch {
    fn default() -> Self {
        Self::new(EncoderKind::Auto)
    }
}

impl EncoderSwitch {
    pub fn new(choice: EncoderKind) -> Self {
        Self::with_unavailable(choice, Vec::new())
    }

    pub fn with_unavailable(choice: EncoderKind, unavailable: Vec<(EncoderKind, String)>) -> Self {
        Self {
            state: std::sync::Mutex::new((choice, 0)),
            unavailable,
        }
    }

    /// The choice in force and its generation (changes at every [`EncoderSwitch::set`]).
    pub fn get(&self) -> (EncoderKind, u64) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn choice(&self) -> EncoderKind {
        self.get().0
    }

    /// Choose an encoder; the pipeline builds it before its next frame. Setting the same value
    /// again builds it anew (a hardware encoder that `auto` gave up on is tried again).
    pub fn set(&self, choice: EncoderKind) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *g = (choice, g.1 + 1);
    }

    /// Why `kind` cannot be chosen on this device, `None` if it can.
    pub fn unavailable(&self, kind: EncoderKind) -> Option<&str> {
        self.unavailable
            .iter()
            .find(|(k, _)| *k == kind)
            .map(|(_, why)| why.as_str())
    }

    pub fn unavailable_all(&self) -> &[(EncoderKind, String)] {
        &self.unavailable
    }
}

/// The choices `v` leaves impossible here: no hardware H.264 encoder at `encoder_device`, or a
/// build without the software one.
pub fn unavailable(v: &crate::config::Video) -> Vec<(EncoderKind, String)> {
    let mut out = Vec::new();
    if let Err(why) = probe_m2m(Path::new(&v.encoder_device)) {
        out.push((
            EncoderKind::M2m,
            format!("no hardware H.264 encoder ({why})"),
        ));
    }
    if !cfg!(feature = "sw-encoder") {
        out.push((
            EncoderKind::Software,
            "this build has no software encoder (cargo feature sw-encoder)".into(),
        ));
    }
    out
}

/// The server's one encoder switch, shared by the pipeline and the web API. The first call fixes
/// the starting choice (`video.encoder`) and probes what is available.
pub fn process_switch(v: &crate::config::Video) -> std::sync::Arc<EncoderSwitch> {
    static SWITCH: std::sync::OnceLock<std::sync::Arc<EncoderSwitch>> = std::sync::OnceLock::new();
    SWITCH
        .get_or_init(|| {
            std::sync::Arc::new(EncoderSwitch::with_unavailable(
                EncoderKind::parse(&v.encoder).unwrap_or(EncoderKind::Auto),
                unavailable(v),
            ))
        })
        .clone()
}

/// Builds the encoder for a choice.
pub type Opener = Box<dyn FnMut(EncoderKind) -> anyhow::Result<Box<dyn Encoder>> + Send>;

/// The pipeline's encoder when the choice can change at run time: the encoder of the
/// [`EncoderSwitch`]'s choice, rebuilt (with the current bitrate, gop and frame rate, starting
/// with a keyframe) before the first frame after every [`EncoderSwitch::set`]. If the new one
/// cannot be built the error goes to the pipeline's retry, which tries again after its back-off.
pub struct Switchable {
    switch: std::sync::Arc<EncoderSwitch>,
    open: Opener,
    cur: Option<Box<dyn Encoder>>,
    gen: u64,
    bitrate_kbps: Option<u32>,
    gop: Option<u32>,
    fps: Option<u32>,
}

impl Switchable {
    /// Builds the encoder of the current choice now: an error means there is none.
    pub fn new(switch: std::sync::Arc<EncoderSwitch>, mut open: Opener) -> anyhow::Result<Self> {
        let (kind, gen) = switch.get();
        let cur = open(kind)?;
        Ok(Self {
            switch,
            open,
            cur: Some(cur),
            gen,
            bitrate_kbps: None,
            gop: None,
            fps: None,
        })
    }

    fn follow(&mut self) -> anyhow::Result<&mut Box<dyn Encoder>> {
        let (kind, gen) = self.switch.get();
        if gen != self.gen {
            self.gen = gen;
            // The old one first: a hardware encoder chosen again needs its device back.
            self.cur = None;
            tracing::info!(
                "video encoder: switching to \"{}\" (set from the web page)",
                kind.name()
            );
        }
        if self.cur.is_none() {
            let mut e = (self.open)(kind)?;
            if let Some(k) = self.bitrate_kbps {
                e.set_bitrate_kbps(k);
            }
            if let Some(g) = self.gop {
                e.set_gop(g);
            }
            if let Some(r) = self.fps {
                e.set_source_fps(r);
            }
            e.force_keyframe();
            self.cur = Some(e);
        }
        Ok(self.cur.as_mut().expect("set above"))
    }
}

impl Encoder for Switchable {
    fn encode(&mut self, f: &RawFrame) -> anyhow::Result<Option<EncodedFrame>> {
        self.follow()?.encode(f)
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.bitrate_kbps = Some(kbps);
        if let Some(e) = &mut self.cur {
            e.set_bitrate_kbps(kbps);
        }
    }

    fn set_gop(&mut self, frames: u32) {
        self.gop = Some(frames);
        if let Some(e) = &mut self.cur {
            e.set_gop(frames);
        }
    }

    fn force_keyframe(&mut self) {
        if let Some(e) = &mut self.cur {
            e.force_keyframe();
        }
    }

    fn set_source_fps(&mut self, fps: u32) {
        self.fps = Some(fps);
        if let Some(e) = &mut self.cur {
            e.set_source_fps(fps);
        }
    }

    fn note(&self) -> Option<String> {
        self.cur.as_ref().and_then(|e| e.note())
    }

    fn describe(&self) -> Option<String> {
        self.cur.as_ref().and_then(|e| e.describe())
    }
}

/// Is there a hardware H.264 encoder at `path`? `Err` says why not.
pub fn probe_m2m(path: &Path) -> Result<String, String> {
    let d = m2m::device::RealM2m::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let coded = d
        .coded_formats()
        .map_err(|e| format!("{}: listing formats: {e}", path.display()))?;
    let c = d.capability();
    if !coded.contains(&FourCc::H264) {
        return Err(format!(
            "{} ({}) does not produce H.264",
            path.display(),
            c.driver
        ));
    }
    Ok(format!("{} ({}, {})", path.display(), c.driver, c.card))
}

fn software(v: &crate::config::Video, why: &str) -> anyhow::Result<Box<dyn Encoder>> {
    #[cfg(feature = "sw-encoder")]
    {
        let _ = why;
        Ok(Box::new(super::Vp8Encoder::new(
            v.bitrate_kbps,
            v.fps,
            v.gop,
        )?))
    }
    #[cfg(not(feature = "sw-encoder"))]
    {
        let _ = v;
        anyhow::bail!("{why}, and this build has no software encoder (cargo feature sw-encoder)")
    }
}

fn hardware(v: &crate::config::Video, desc: &str) -> Box<dyn Encoder> {
    tracing::info!("video encoder: hardware H.264 at {desc}");
    let mut cfg = M2mConfig::new(&v.encoder_device, v.bitrate_kbps, v.gop);
    cfg.fps = v.fps;
    cfg.level = level_choice(v);
    Box::new(M2mEncoder::new(cfg))
}

/// `video.h264_level`; an unknown value is logged and treated as "auto".
pub fn level_choice(v: &crate::config::Video) -> LevelChoice {
    LevelChoice::parse(&v.h264_level).unwrap_or_else(|e| {
        tracing::warn!("{e}; using \"auto\"");
        LevelChoice::Auto
    })
}

/// Builds the software encoder; the argument says why it is needed.
pub type SoftwareFactory = Box<dyn FnMut(&str) -> anyhow::Result<Box<dyn Encoder>> + Send>;

/// `video.encoder = "auto"` with a hardware encoder that passed the probe:
/// the hardware encoder until it fails without ever having produced a
/// picture, then the software encoder. Once the hardware encoder has worked,
/// later failures go to the pipeline's retry as before (a hardware encoder
/// that worked is worth retrying; one that never started is not).
pub struct HardwareFirst {
    hw: Option<Box<dyn Encoder>>,
    sw: Option<Box<dyn Encoder>>,
    make_sw: SoftwareFactory,
    produced: bool,
    bitrate_kbps: Option<u32>,
    gop: Option<u32>,
    fps: Option<u32>,
    why: Option<String>,
}

impl HardwareFirst {
    pub fn new(hw: Box<dyn Encoder>, make_sw: SoftwareFactory) -> Self {
        Self {
            hw: Some(hw),
            sw: None,
            make_sw,
            produced: false,
            bitrate_kbps: None,
            gop: None,
            fps: None,
            why: None,
        }
    }

    fn current(&mut self) -> &mut dyn Encoder {
        match (&mut self.hw, &mut self.sw) {
            (Some(h), _) => h.as_mut(),
            (None, Some(s)) => s.as_mut(),
            (None, None) => unreachable!("one encoder is always present"),
        }
    }
}

impl Encoder for HardwareFirst {
    fn encode(&mut self, f: &RawFrame) -> anyhow::Result<Option<EncodedFrame>> {
        let Some(hw) = self.hw.as_mut() else {
            return self.current().encode(f);
        };
        let e = match hw.encode(f) {
            Ok(out) => {
                self.produced |= out.is_some();
                return Ok(out);
            }
            Err(e) if self.produced => return Err(e),
            Err(e) => e,
        };
        let desc = hw.describe().unwrap_or_else(|| "hardware".into());
        let why = format!("{desc} failed before its first picture: {e:#}");
        let mut sw = match (self.make_sw)(&why) {
            Ok(sw) => sw,
            Err(sw_err) => {
                tracing::warn!("video encoder: {why}; no software fallback: {sw_err:#}");
                return Err(e);
            }
        };
        tracing::warn!(
            "video encoder: {why}; using the software encoder for the rest of this process \
             (video.encoder = \"auto\"; set \"m2m\" to keep retrying the hardware one)"
        );
        if let Some(k) = self.bitrate_kbps {
            sw.set_bitrate_kbps(k);
        }
        if let Some(g) = self.gop {
            sw.set_gop(g);
        }
        if let Some(r) = self.fps {
            sw.set_source_fps(r);
        }
        sw.force_keyframe();
        self.hw = None;
        self.sw = Some(sw);
        self.why = Some(why);
        self.current().encode(f)
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.bitrate_kbps = Some(kbps);
        self.current().set_bitrate_kbps(kbps);
    }

    fn set_gop(&mut self, frames: u32) {
        self.gop = Some(frames);
        self.current().set_gop(frames);
    }

    fn force_keyframe(&mut self) {
        self.current().force_keyframe();
    }

    fn set_source_fps(&mut self, fps: u32) {
        self.fps = Some(fps);
        self.current().set_source_fps(fps);
    }

    fn note(&self) -> Option<String> {
        match (&self.hw, &self.why) {
            (Some(h), _) => h.note(),
            (None, Some(why)) => Some(format!("software fallback: {why}")),
            (None, None) => None,
        }
    }

    fn describe(&self) -> Option<String> {
        match (&self.hw, &self.sw) {
            (Some(h), _) => h.describe(),
            (None, Some(s)) => s.describe(),
            (None, None) => None,
        }
    }
}

/// Build the encoder `video.encoder` asks for.
pub fn open_encoder(v: &crate::config::Video) -> anyhow::Result<Box<dyn Encoder>> {
    open_with(v, probe_m2m)
}

/// The pipeline's encoder: the [`process_switch`] choice, switchable at run time.
pub fn open_switchable(v: &crate::config::Video) -> anyhow::Result<Box<dyn Encoder>> {
    // An unknown `video.encoder` is an error, as before (the switch would read it as "auto").
    EncoderKind::parse(&v.encoder)?;
    let v2 = v.clone();
    Ok(Box::new(Switchable::new(
        process_switch(v),
        Box::new(move |kind| open_kind(&v2, kind, probe_m2m)),
    )?))
}

fn open_with(
    v: &crate::config::Video,
    probe: impl Fn(&Path) -> Result<String, String>,
) -> anyhow::Result<Box<dyn Encoder>> {
    open_kind(v, EncoderKind::parse(&v.encoder)?, probe)
}

fn open_kind(
    v: &crate::config::Video,
    kind: EncoderKind,
    probe: impl Fn(&Path) -> Result<String, String>,
) -> anyhow::Result<Box<dyn Encoder>> {
    let path = Path::new(&v.encoder_device);
    match kind {
        EncoderKind::Software => software(v, "video.encoder is \"software\""),
        EncoderKind::M2m => match probe(path) {
            Ok(desc) => Ok(hardware(v, &desc)),
            Err(why) => anyhow::bail!(
                "video.encoder is \"m2m\" but there is no hardware H.264 encoder: {why}"
            ),
        },
        EncoderKind::Auto => match probe(path) {
            Ok(desc) => {
                let v2 = v.clone();
                Ok(Box::new(HardwareFirst::new(
                    hardware(v, &desc),
                    Box::new(move |why: &str| software(&v2, why)),
                )))
            }
            Err(why) => {
                let why = format!("no hardware H.264 encoder ({why})");
                let e = software(v, &why)?;
                tracing::info!("video encoder: {why}; using the software encoder");
                Ok(e)
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(kind: &str) -> crate::config::Video {
        crate::config::Video {
            encoder: kind.into(),
            encoder_device: "/dev/unkvm-no-such-encoder".into(),
            ..Default::default()
        }
    }

    /// Fails every frame after producing `ok` pictures; records settings.
    struct Scripted {
        name: &'static str,
        ok: u32,
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Encoder for Scripted {
        fn encode(&mut self, f: &RawFrame) -> anyhow::Result<Option<EncodedFrame>> {
            self.log
                .lock()
                .unwrap()
                .push(format!("{} encode", self.name));
            anyhow::ensure!(self.ok > 0, "{} refused", self.name);
            self.ok -= 1;
            Ok(Some(EncodedFrame {
                codec: super::super::types::Codec::H264,
                key: false,
                width: f.width,
                height: f.height,
                captured_us: f.captured_us,
                sequence: 0,
                data: bytes::Bytes::from_static(b"x"),
            }))
        }
        fn set_bitrate_kbps(&mut self, k: u32) {
            self.log
                .lock()
                .unwrap()
                .push(format!("{} bitrate {k}", self.name));
        }
        fn set_gop(&mut self, g: u32) {
            self.log
                .lock()
                .unwrap()
                .push(format!("{} gop {g}", self.name));
        }
        fn force_keyframe(&mut self) {
            self.log.lock().unwrap().push(format!("{} key", self.name));
        }
        fn describe(&self) -> Option<String> {
            Some(self.name.into())
        }
    }

    fn raw() -> RawFrame {
        RawFrame {
            format: super::super::types::PixelFormat::I420,
            width: 2,
            height: 2,
            captured_us: 1,
            data: bytes::Bytes::from_static(&[0; 6]),
        }
    }

    fn pair(hw_ok: u32) -> (HardwareFirst, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let l2 = log.clone();
        let hw = Box::new(Scripted {
            name: "hw",
            ok: hw_ok,
            log: log.clone(),
        });
        let e = HardwareFirst::new(
            hw,
            Box::new(move |_why: &str| {
                Ok(Box::new(Scripted {
                    name: "sw",
                    ok: u32::MAX,
                    log: l2.clone(),
                }) as Box<dyn Encoder>)
            }),
        );
        (e, log)
    }

    #[test]
    fn auto_falls_back_to_software_when_hardware_fails_before_its_first_picture() {
        let (mut e, log) = pair(0);
        e.set_bitrate_kbps(1500);
        e.set_gop(90);
        // The failing frame is encoded in software, not lost.
        assert!(e.encode(&raw()).unwrap().is_some());
        assert!(e.encode(&raw()).unwrap().is_some());
        assert_eq!(
            *log.lock().unwrap(),
            [
                "hw bitrate 1500",
                "hw gop 90",
                "hw encode",
                "sw bitrate 1500",
                "sw gop 90",
                "sw key",
                "sw encode",
                "sw encode",
            ]
        );
        assert_eq!(e.describe().as_deref(), Some("sw"));
        let note = e.note().unwrap();
        assert!(
            note.contains("hw failed before its first picture") && note.contains("hw refused"),
            "{note}"
        );
    }

    #[test]
    fn auto_keeps_a_hardware_encoder_that_worked() {
        let (mut e, log) = pair(1);
        assert!(e.encode(&raw()).unwrap().is_some());
        // Later failures go to the pipeline's retry, still on hardware.
        assert!(e.encode(&raw()).is_err());
        assert!(!log.lock().unwrap().iter().any(|l| l.starts_with("sw")));
        assert_eq!(e.describe().as_deref(), Some("hw"));
        assert!(e.note().is_none());
    }

    #[test]
    fn parse_names() {
        assert_eq!(EncoderKind::parse("auto").unwrap(), EncoderKind::Auto);
        assert_eq!(EncoderKind::parse("m2m").unwrap(), EncoderKind::M2m);
        assert_eq!(EncoderKind::parse("hardware").unwrap(), EncoderKind::M2m);
        for k in [EncoderKind::Auto, EncoderKind::M2m, EncoderKind::Software] {
            assert_eq!(EncoderKind::parse(k.name()).unwrap(), k);
            assert_eq!(EncoderKind::parse(k.config_name()).unwrap(), k);
        }
        assert_eq!(EncoderKind::M2m.name(), "hardware");
        assert_eq!(EncoderKind::M2m.config_name(), "m2m");
        assert_eq!(
            EncoderKind::parse("software").unwrap(),
            EncoderKind::Software
        );
        assert!(EncoderKind::parse("x264").is_err());
    }

    #[test]
    fn missing_or_non_v4l2_device_is_not_an_encoder() {
        let e = probe_m2m(Path::new("/dev/unkvm-no-such-encoder")).unwrap_err();
        assert!(e.contains("No such file"), "{e}");
        // /dev/null opens but answers no V4L2 ioctl.
        let e = probe_m2m(Path::new("/dev/null")).unwrap_err();
        assert!(e.contains("/dev/null"), "{e}");
    }

    #[test]
    fn m2m_without_device_is_an_error() {
        let e = open_encoder(&video("m2m")).err().unwrap().to_string();
        assert!(e.contains("no hardware H.264 encoder"), "{e}");
    }

    #[test]
    fn auto_with_hardware_picks_m2m_without_opening_it_yet() {
        // The encoder opens the device on the first frame, so this succeeds
        // even though the path does not exist.
        assert!(open_with(&video("auto"), |_| Ok("fake".into())).is_ok());
        assert!(open_with(&video("m2m"), |_| Ok("fake".into())).is_ok());
    }

    #[cfg(feature = "sw-encoder")]
    #[test]
    fn auto_falls_back_to_software_here() {
        assert!(open_encoder(&video("auto")).is_ok());
        assert!(open_encoder(&video("software")).is_ok());
    }

    #[cfg(not(feature = "sw-encoder"))]
    #[test]
    fn without_software_encoder_auto_and_software_fail_clearly() {
        let e = open_encoder(&video("auto")).err().unwrap().to_string();
        assert!(
            e.contains("no hardware H.264 encoder") && e.contains("sw-encoder"),
            "{e}"
        );
        let e = open_encoder(&video("software")).err().unwrap().to_string();
        assert!(e.contains("sw-encoder"), "{e}");
    }

    /// A [`Switchable`] whose opener builds a `Scripted` encoder named after the choice and
    /// records what it was asked for.
    fn switchable(
        switch: &std::sync::Arc<EncoderSwitch>,
        fail: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> (Switchable, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let l2 = log.clone();
        let e = Switchable::new(
            switch.clone(),
            Box::new(move |kind: EncoderKind| {
                l2.lock().unwrap().push(format!("open {}", kind.name()));
                anyhow::ensure!(
                    !fail.load(std::sync::atomic::Ordering::SeqCst),
                    "cannot open {}",
                    kind.name()
                );
                Ok(Box::new(Scripted {
                    name: kind.name(),
                    ok: u32::MAX,
                    log: l2.clone(),
                }) as Box<dyn Encoder>)
            }),
        )
        .unwrap();
        (e, log)
    }

    #[test]
    fn switchable_rebuilds_the_chosen_encoder_before_the_next_frame_with_a_keyframe() {
        let switch = std::sync::Arc::new(EncoderSwitch::new(EncoderKind::Auto));
        let (mut e, log) = switchable(&switch, Default::default());
        e.set_bitrate_kbps(1200);
        e.set_gop(0);
        e.set_source_fps(25);
        e.encode(&raw()).unwrap();
        assert_eq!(e.describe().as_deref(), Some("auto"));
        switch.set(EncoderKind::Software);
        e.encode(&raw()).unwrap();
        e.encode(&raw()).unwrap();
        assert_eq!(e.describe().as_deref(), Some("software"));
        // A later rate change reaches the new encoder.
        e.set_bitrate_kbps(800);
        // The same choice again: built anew (a retry).
        switch.set(EncoderKind::Software);
        e.encode(&raw()).unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            [
                "open auto",
                "auto bitrate 1200",
                "auto gop 0",
                "auto encode",
                "open software",
                "software bitrate 1200",
                "software gop 0",
                "software key",
                "software encode",
                "software encode",
                "software bitrate 800",
                "open software",
                "software bitrate 800",
                "software gop 0",
                "software key",
                "software encode",
            ]
        );
    }

    #[test]
    fn switchable_that_cannot_build_the_new_encoder_reports_it_and_tries_again() {
        let switch = std::sync::Arc::new(EncoderSwitch::new(EncoderKind::Software));
        let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut e, log) = switchable(&switch, fail.clone());
        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        switch.set(EncoderKind::M2m);
        let err = e.encode(&raw()).unwrap_err().to_string();
        assert!(err.contains("cannot open hardware"), "{err}");
        assert_eq!(e.describe(), None, "the old encoder is gone");
        // The pipeline retries after its back-off: the opener is asked again.
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(e.encode(&raw()).unwrap().is_some());
        assert_eq!(e.describe().as_deref(), Some("hardware"));
        let opens: Vec<_> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("open"))
            .cloned()
            .collect();
        assert_eq!(opens, ["open software", "open hardware", "open hardware"]);
    }

    #[test]
    fn switch_counts_generations_and_names_what_is_unavailable() {
        let s = EncoderSwitch::with_unavailable(
            EncoderKind::Auto,
            vec![(EncoderKind::M2m, "no hardware H.264 encoder".into())],
        );
        assert_eq!(s.get(), (EncoderKind::Auto, 0));
        s.set(EncoderKind::Software);
        s.set(EncoderKind::Software);
        assert_eq!(s.get(), (EncoderKind::Software, 2));
        assert_eq!(
            s.unavailable(EncoderKind::M2m),
            Some("no hardware H.264 encoder")
        );
        assert_eq!(s.unavailable(EncoderKind::Software), None);
        assert_eq!(s.unavailable(EncoderKind::Auto), None);
    }
}
