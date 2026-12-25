// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! HID: the backend trait, key map, mock backend and the PiKVM MCU backend.
// Public API for tasks that are not wired up yet (web input, USB gadget).
#![allow(dead_code)]

pub mod digitizer;
pub mod keep_awake;
mod keymap;
pub mod mcu;
mod mock;
pub mod otg;
pub mod pointer;
pub mod route;

pub use digitizer::{DigitizerCaps, DigitizerMode, PenSample, TouchFrame};
pub use keymap::Key;
pub use mock::MockHid;
pub use otg::{OtgConfig, OtgHid};
pub use pointer::PointerSettings;
pub use route::RoutedHid;

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    /// "Back" (extra button 1, kvmd BTN_BACK).
    Back,
    /// "Forward" (extra button 2, kvmd BTN_FORWARD).
    Forward,
}

/// One input event, as accepted by [`HidBackend`] and recorded by [`MockHid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidEvent {
    Key {
        key: Key,
        down: bool,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    MouseAbs {
        x: i16,
        y: i16,
    },
    MouseRel {
        dx: i8,
        dy: i8,
    },
    Wheel {
        dy: i8,
    },
    /// A pen sample (docs/digitizer.md).
    Pen(PenSample),
    /// A touch frame: every finger down, plus those lifted since the last frame.
    Touch(TouchFrame),
    Clear,
}

/// Merge `ev` into `back` when both are pointer moves of one kind or wheel steps (absolute:
/// the last wins; relative and wheel: summed while the sum fits). False: append `ev`. Keys,
/// buttons and clears never merge. Used by the control dispatcher and the link queue.
pub fn merge(back: &mut HidEvent, ev: HidEvent) -> bool {
    match (back, ev) {
        (HidEvent::MouseAbs { x, y }, HidEvent::MouseAbs { x: nx, y: ny }) => {
            (*x, *y) = (nx, ny);
            true
        }
        (HidEvent::MouseRel { dx, dy }, HidEvent::MouseRel { dx: ax, dy: ay }) => {
            match (dx.checked_add(ax), dy.checked_add(ay)) {
                (Some(sx), Some(sy)) if sx != i8::MIN && sy != i8::MIN => {
                    (*dx, *dy) = (sx, sy);
                    true
                }
                _ => false,
            }
        }
        // Pen and touch: only moves merge (the newest wins); a tip, button or range change, or
        // a finger down or up, is kept.
        (HidEvent::Pen(p), HidEvent::Pen(n)) if p.flags == n.flags => {
            *p = n;
            true
        }
        (HidEvent::Touch(t), HidEvent::Touch(n)) if t.same_shape(&n) && t.any_down() => {
            *t = n;
            true
        }
        (HidEvent::Wheel { dy }, HidEvent::Wheel { dy: a }) => match dy.checked_add(a) {
            Some(s) if s != i8::MIN => {
                *dy = s;
                true
            }
            _ => false,
        },
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyboardOutput {
    Disabled,
    Usb,
    Ps2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseOutput {
    Disabled,
    Usb,
    UsbRel,
    Ps2,
    UsbWin98,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Leds {
    pub caps: bool,
    pub num: bool,
    pub scroll: bool,
}

/// State published on the watch channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidState {
    /// The backend talks to its device.
    pub online: bool,
    /// The device asked for a reset or is switching outputs.
    pub busy: bool,
    pub keyboard_online: bool,
    pub mouse_online: bool,
    pub leds: Leds,
    /// `true` for absolute pointer, `false` for relative.
    pub mouse_absolute: bool,
    /// Active outputs, when the MCU firmware reports them (dynamic firmware only).
    pub keyboard_output: Option<KeyboardOutput>,
    pub mouse_output: Option<MouseOutput>,
    /// Host connected flag, when the firmware reports it.
    pub connected: Option<bool>,
    /// The backend takes both absolute and relative pointer messages at any time (the USB
    /// gadget has both pointers), so the page may drive either (`[hid] pointer`).
    #[serde(default)]
    pub mouse_switchable: bool,
    /// The pen and touch digitizer the pointer's device has (docs/digitizer.md); `null`: none.
    /// Absent from an older unkvm's state, which has none.
    #[serde(default)]
    pub digitizer: Option<DigitizerCaps>,
    /// The digitizer mode in force when it can be changed at run time (the USB gadget); `None`:
    /// it cannot be set here.
    #[serde(default)]
    pub digitizer_mode: Option<DigitizerMode>,
    /// The mode in the config file of the instance with the gadget (unsaved changes).
    #[serde(default)]
    pub digitizer_saved: Option<DigitizerMode>,
    /// Why the mode cannot be changed now; `None`: it can (when `digitizer_mode` is set).
    #[serde(default)]
    pub digitizer_note: Option<String>,
}

impl HidState {
    pub fn offline() -> Self {
        Self {
            online: false,
            busy: false,
            keyboard_online: false,
            mouse_online: false,
            leds: Leds::default(),
            mouse_absolute: true,
            keyboard_output: None,
            mouse_output: None,
            connected: None,
            mouse_switchable: false,
            digitizer: None,
            digitizer_mode: None,
            digitizer_saved: None,
            digitizer_note: None,
        }
    }
}

/// Error replies (and missing replies) of the HID device, by kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorCounts {
    /// No (complete) answer within the read timeout.
    pub no_response: u64,
    /// The answer failed its CRC check (the request is repeated).
    pub bad_crc: u64,
    /// The MCU reported a timeout while receiving the request (0x48).
    pub timeout: u64,
    /// The MCU reported a CRC error in the request (0x40).
    pub crc_error: u64,
    /// The MCU did not recognise the request (0x45).
    pub unknown: u64,
    /// The MCU had no previous command state: it was rebooted (0x24).
    pub rebooted: u64,
    /// Anything else that is not a valid answer.
    pub invalid: u64,
}

impl ErrorCounts {
    pub fn total(&self) -> u64 {
        self.no_response
            + self.bad_crc
            + self.timeout
            + self.crc_error
            + self.unknown
            + self.rebooted
            + self.invalid
    }
    /// `"timeout 2, no response 1"`; empty when all are zero.
    pub fn describe(&self) -> String {
        [
            ("no response", self.no_response),
            ("bad CRC", self.bad_crc),
            ("timeout", self.timeout),
            ("CRC error", self.crc_error),
            ("unknown request", self.unknown),
            ("rebooted", self.rebooted),
            ("invalid", self.invalid),
        ]
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(k, n)| format!("{k} {n}"))
        .collect::<Vec<_>>()
        .join(", ")
    }
}

/// Counters of the link to the HID device, for the UI (`hid_stats` message). Ages are
/// measured when the snapshot is taken.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidStats {
    /// "Reset HID" can work: a reset line is configured.
    pub can_reset: bool,
    /// Input commands handed to the device (keys, buttons, moves, wheel, clear).
    pub events_sent: u64,
    /// Status polls sent while idle.
    pub pings_sent: u64,
    /// Valid answers.
    pub ok_replies: u64,
    /// Error answers and missing answers; `errors` has them by kind.
    pub error_replies: u64,
    pub errors: ErrorCounts,
    /// Milliseconds since the last valid answer; `null` if there was none.
    pub last_ok_age_ms: Option<u64>,
    pub last_error: Option<String>,
    pub last_error_age_ms: Option<u64>,
    /// Resets done (reset pulses on the MCU's line, releases and re-plugs of the USB gadget).
    pub resets: u64,
    /// The reset levels that can work now (`reset`, `replug`); empty: none. Absent in the
    /// `hid_stats` of an older unkvm.
    #[serde(default)]
    pub reset_levels: Vec<ResetLevel>,
    /// Which device runs the reset: `local` (this one) or `helper` (the USB helper).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_by: Option<String>,
    /// Why a level is missing, one sentence for the help text (no reset line, the camera
    /// on the same gadget, the helper not connected or too old); `None` when all is offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_note: Option<String>,
    /// Keep-awake: mode, whether the pointer circles now, and which device runs it. Filled in
    /// by the control loop, not by backends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_awake: Option<keep_awake::Status>,
}

/// What "Reset HID" does (`POST /api/hid/reset`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetLevel {
    /// The backend's ordinary reset, which keeps the USB functions: the MCU's reset pulse;
    /// on the USB gadget: drop the queued reports and send "nothing held" on every device.
    #[default]
    Reset,
    /// USB gadget only: unbind and bind the UDC, as pulling the cable out and in. The
    /// target enumerates every function of the gadget again (microphone included).
    Replug,
}

impl ResetLevel {
    pub fn name(self) -> &'static str {
        match self {
            Self::Reset => "reset",
            Self::Replug => "replug",
        }
    }
}

/// Why [`HidBackend::reset`] cannot start, or why it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetError {
    /// The backend cannot do this level at all (mock re-plug, MCU re-plug, functions off).
    Unsupported(String),
    /// MCU backend without `hid.reset_pin`.
    NoResetLine,
    /// The level exists but not now (re-plug while the gadget serves the camera).
    Refused(String),
    /// The keyboard and pointer come from the USB helper, which is not connected.
    HelperNotConnected,
    /// The helper runs an unkvm that does not know the reset message.
    HelperUnsupported(String),
    /// It started and did not work.
    Failed(String),
}

impl ResetError {
    /// Stable code for the API.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "unsupported",
            Self::NoResetLine => "no_reset_line",
            Self::Refused(_) => "refused",
            Self::HelperNotConnected => "helper_not_connected",
            Self::HelperUnsupported(_) => "helper_unsupported",
            Self::Failed(_) => "failed",
        }
    }
    /// From an API code and its text (a helper's answer).
    pub fn from_code(code: &str, message: String) -> Self {
        match code {
            "unsupported" => Self::Unsupported(message),
            "no_reset_line" => Self::NoResetLine,
            "refused" => Self::Refused(message),
            "helper_not_connected" => Self::HelperNotConnected,
            "helper_unsupported" => Self::HelperUnsupported(message),
            _ => Self::Failed(message),
        }
    }
}

/// The text of [`ResetError::NoResetLine`].
pub const NO_RESET_LINE: &str = "No reset line is configured: set hid.reset_pin (PiKVM v1 SPI \
     HID, e.g. Zero 2 W: reset_pin = 25, reset_inverted = true) in the config file; `unkvm \
     doctor` prints the lines";

impl std::fmt::Display for ResetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(why)
            | Self::Refused(why)
            | Self::HelperUnsupported(why)
            | Self::Failed(why) => write!(f, "{why}"),
            Self::NoResetLine => write!(f, "{NO_RESET_LINE}"),
            Self::HelperNotConnected => write!(
                f,
                "The USB helper is not connected: nothing was reset (the keyboard and mouse \
                 come from it)"
            ),
        }
    }
}

/// Completes when a reset is over: what was done, in words (`Ok`), or why it failed.
pub type ResetDone = tokio::sync::oneshot::Receiver<Result<String, ResetError>>;

/// An input sink. Methods never block: they queue the event for the backend's own thread.
pub trait HidBackend: Send + Sync {
    fn key(&self, key: Key, down: bool);
    fn mouse_button(&self, button: MouseButton, down: bool);
    /// Absolute position, -32768..=32767 over the whole screen.
    fn mouse_abs(&self, x: i16, y: i16);
    /// Relative movement; -128 is treated as -127.
    fn mouse_rel(&self, dx: i8, dy: i8);
    /// Vertical wheel; -128 is treated as -127.
    fn wheel(&self, dy: i8);
    /// A pen sample (position as [`HidBackend::mouse_abs`]). Ignored by a backend without a
    /// pen digitizer ([`HidState::digitizer`]).
    fn pen(&self, s: PenSample) {
        let _ = s;
    }
    /// A touch frame (positions as [`HidBackend::mouse_abs`], ids the page's). Ignored by a
    /// backend without a touchscreen.
    fn touch(&self, f: TouchFrame) {
        let _ = f;
    }
    /// Switch the digitizer function to `mode` at run time (the target sees a re-plug); the
    /// receiver completes with what was done. The USB gadget and a helper with one can.
    fn set_digitizer(&self, mode: DigitizerMode) -> Result<ResetDone, ResetError> {
        let _ = mode;
        Err(ResetError::Unsupported(
            "This HID backend has no pen & touch digitizer to change".into(),
        ))
    }
    /// The digitizer mode `mode` was written into the config file of the instance with the
    /// gadget (`HidState::digitizer_saved`).
    fn digitizer_saved(&self, mode: DigitizerMode) {
        let _ = mode;
    }
    /// When the gadget is the helper's: ask it to write `mode` into its config file (the
    /// receiver completes once written). `None`: the gadget is this instance's.
    fn save_digitizer_remote(&self, mode: DigitizerMode) -> Option<ResetDone> {
        let _ = mode;
        None
    }
    /// Release every key and button. Call when the last client disconnects.
    fn clear(&self);
    /// Subscribe to state changes (online, LEDs, mouse mode).
    fn state(&self) -> watch::Receiver<HidState>;
    /// Counters of the link (events sent, replies, errors).
    fn stats(&self) -> HidStats {
        HidStats::default()
    }
    /// Reset the HID at `level` (see [`ResetLevel`]). The receiver completes once it is over.
    fn reset(&self, level: ResetLevel) -> Result<ResetDone, ResetError> {
        let _ = level;
        Err(ResetError::Unsupported(
            "This HID backend cannot be reset".into(),
        ))
    }
    /// The USB gadget's microphone function: bound (`Ok`), asked for but left out (`Err`,
    /// why), or not asked for / no gadget (`None`).
    fn usb_microphone(&self) -> Option<Result<(), String>> {
        None
    }
    /// The USB gadget's camera function: served (`Ok`, its sink), asked for but left out
    /// (`Err`, why), or not asked for / no gadget (`None`).
    fn usb_camera(&self) -> Option<Result<std::sync::Arc<crate::camera::uvc::Sink>, String>> {
        None
    }
    /// The USB gadget's virtual media drive: bound (`Ok`, its LUN directory in configfs),
    /// asked for but left out (`Err`, why), or not asked for / no gadget (`None`).
    fn usb_media(&self) -> Option<Result<std::path::PathBuf, String>> {
        None
    }
    /// The server is stopping: release everything and free the device (the USB gadget
    /// backend removes its gadget here). Input afterwards is ignored.
    fn shutdown(&self) {
        self.clear();
    }
}

/// Which backend `[hid]` selects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HidBackendKind {
    /// MCU serial when `device` is set, else the mock.
    #[default]
    Auto,
    Mock,
    McuSerial,
    /// Pico HID or Arduino over SPI (`[hid.spi]`).
    McuSpi,
    /// USB OTG gadget set up by this binary (`[hid.otg]`, docs/gadget.md). `gadget` is
    /// accepted as another name.
    #[serde(alias = "gadget")]
    Otg,
}

/// `[hid]` config section. With `backend = "auto"` an empty `device` selects the mock backend.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HidConfig {
    /// `auto` (default), `mock`, `mcu-serial`, `mcu-spi` or `otg`.
    pub backend: HidBackendKind,
    /// Serial device of the MCU HID (e.g. `/dev/kvmd-hid`); empty = mock.
    pub device: String,
    pub speed: u32,
    /// Serial read timeout, seconds.
    pub read_timeout: f64,
    pub read_retries: u32,
    pub common_retries: u32,
    /// Delay between retries, seconds.
    pub retries_delay: f64,
    pub errors_threshold: u32,
    /// What to do when the MCU reports "reset required" (pong bit 0x40, e.g. after its
    /// outputs were switched). Same meaning as kvmd's `reset_self`: `true` = the firmware
    /// reboots itself (Pico-based HID), unkvm only waits 1 s and reconnects; `false` = unkvm
    /// pulses `reset_pin` (Arduino-based HID). Ignored without a reset pin.
    pub reset_self: bool,
    /// Do not talk to the device (kvmd `noop`).
    pub noop: bool,
    pub gpio_device: String,
    /// GPIO line (on `gpio_device`) wired to the MCU reset; negative = none, and then
    /// "Reset HID" is not available. PiKVM v1 (SPI HID, Pi 2/3/Zero 2 W): 25 with
    /// `reset_inverted = true` (kvmd's defaults for those boards).
    pub reset_pin: i32,
    /// `false`: the line idles low and a reset drives it high. `true`: idles high, a reset
    /// drives it low (kvmd: the line idles at the value of `reset_inverted`).
    pub reset_inverted: bool,
    /// Length of the reset pulse, seconds (kvmd `reset_delay`, 0.1).
    pub reset_delay: f64,
    /// Wait after the pulse before talking to the MCU again, seconds (kvmd: 1).
    pub reset_settle: f64,
    /// Reset the MCU when the HID link starts (kvmd always does). Only with a reset pin.
    pub reset_on_start: bool,
    /// GPIO line that reads high while the target side of the MCU is powered; negative = none.
    pub power_detect_pin: i32,
    pub power_detect_pull_down: bool,
    /// Which pointer the page drives: `"default"` (the backend's: `otg.relative_mouse`, or what
    /// the MCU reports), `"absolute"` or `"relative"` (only with a backend that has both, the
    /// USB gadget). Changed at run time in Settings > Input (`PUT /api/hid/pointer`).
    pub pointer: pointer::PointerMode,
    /// The part of the target's absolute pointer range the captured display covers, as
    /// `[x, y, width, height]` in percent (default the whole range). For a target with several
    /// displays whose absolute range spans them all, e.g. `[50, 0, 50, 100]` when the captured
    /// display is the right one of two equal displays side by side.
    pub pointer_area: [f64; 4],
    /// `"auto"`: when the picture has black bars around it (a tablet mirrored into a wider
    /// capture mode), the pointer is mapped through the picture inside them, found on the
    /// server; `"off"`: the whole frame is the target's screen. Changed at run time in Settings
    /// > Input (`PUT /api/hid/pointer`).
    pub pointer_bars: pointer::BarsMode,
    /// Keep-awake (`[hid.keep_awake]`): a tiny pointer circle while nobody gives input, so the
    /// target never sleeps. Changed at run time in Settings > Input (`PUT /api/hid/keep_awake`).
    pub keep_awake: keep_awake::Settings,
    /// USB OTG gadget settings, used by `backend = "otg"`. Last: TOML tables follow plain keys.
    pub otg: OtgConfig,
    /// SPI link settings (`[hid.spi]`).
    pub spi: mcu::spi::SpiConfig,
}

impl Default for HidConfig {
    fn default() -> Self {
        Self {
            backend: HidBackendKind::Auto,
            device: String::new(),
            speed: 115_200,
            read_timeout: 2.0,
            read_retries: 5,
            common_retries: 5,
            retries_delay: 0.5,
            errors_threshold: 5,
            reset_self: false,
            noop: false,
            gpio_device: "/dev/gpiochip0".into(),
            reset_pin: -1,
            reset_inverted: false,
            reset_delay: 0.1,
            reset_settle: 1.0,
            reset_on_start: true,
            power_detect_pin: -1,
            power_detect_pull_down: false,
            pointer: Default::default(),
            pointer_area: [0.0, 0.0, 100.0, 100.0],
            pointer_bars: Default::default(),
            keep_awake: Default::default(),
            otg: OtgConfig::default(),
            spi: Default::default(),
        }
    }
}

/// Build the configured backend.
pub fn create(cfg: &HidConfig) -> anyhow::Result<Arc<dyn HidBackend>> {
    let kind = match cfg.backend {
        HidBackendKind::Auto if cfg.device.is_empty() => HidBackendKind::Mock,
        HidBackendKind::Auto => HidBackendKind::McuSerial,
        k => k,
    };
    match kind {
        HidBackendKind::Mock | HidBackendKind::Auto => {
            tracing::info!("hid: using mock backend");
            Ok(Arc::new(MockHid::with_digitizer(cfg.otg.digitizer)))
        }
        HidBackendKind::McuSerial => {
            anyhow::ensure!(
                !cfg.device.is_empty(),
                "hid.backend = \"mcu-serial\" needs hid.device"
            );
            Ok(Arc::new(mcu::McuSerialHid::new(cfg)?))
        }
        HidBackendKind::McuSpi => Ok(Arc::new(mcu::McuHid::new_spi(cfg)?)),
        HidBackendKind::Otg => Ok(Arc::new(OtgHid::new(&cfg.otg)?)),
    }
}

/// `unkvm hid-probe`: open the configured MCU link and print the state (online, LEDs) for
/// `seconds`. Sends no key or mouse event, only the backend's own status polls, unless
/// `allow_input`: then it taps Scroll Lock twice (the LED should flip on and back off), which
/// reaches the target PC. Fails if the device never came online.
pub async fn probe(cfg: &HidConfig, seconds: u64, allow_input: bool) -> anyhow::Result<()> {
    use std::time::{Duration, Instant};
    match cfg.backend {
        HidBackendKind::Otg => anyhow::bail!(
            "hid-probe does not use hid.backend = \"otg\": that creates a USB gadget on this machine"
        ),
        HidBackendKind::Mock => anyhow::bail!("hid.backend is \"mock\": there is no device to probe"),
        HidBackendKind::Auto if cfg.device.is_empty() => {
            anyhow::bail!("no HID link configured (hid.backend = \"mcu-spi\", or \"mcu-serial\" with hid.device)")
        }
        _ => {}
    }
    let hid = create(cfg)?;
    let mut rx = hid.state();
    let start = Instant::now();
    println!(
        "hid-probe: {} for {seconds} s",
        if allow_input {
            "ALLOW-INPUT: will tap Scroll Lock twice on the target"
        } else {
            "status polls only; no key or mouse event is sent"
        }
    );
    let line = |s: &HidState| {
        format!(
            "t={:.1}s online={} busy={} keyboard={} mouse={} leds caps={} num={} scroll={} outputs kbd={:?} mouse={:?}",
            start.elapsed().as_secs_f64(),
            s.online,
            s.busy,
            s.keyboard_online,
            s.mouse_online,
            s.leds.caps,
            s.leds.num,
            s.leds.scroll,
            s.keyboard_output,
            s.mouse_output
        )
    };
    println!("{}", line(&rx.borrow()));
    let mut ever_online = rx.borrow().online;
    let mut leds_seen = vec![rx.borrow().leds];
    let scroll = Key::from_web_name("ScrollLock");
    let taps = [Duration::from_secs(3), Duration::from_secs(5)];
    let mut next_tap = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    loop {
        let tap_at = match (allow_input, taps.get(next_tap)) {
            (true, Some(t)) => Some(tokio::time::Instant::from_std(start + *t)),
            _ => None,
        };
        tokio::select! {
            r = rx.changed() => {
                if r.is_err() { break; }
                let s = rx.borrow_and_update().clone();
                println!("{}", line(&s));
                ever_online |= s.online;
                if leds_seen.last() != Some(&s.leds) { leds_seen.push(s.leds); }
            }
            _ = async { tokio::time::sleep_until(tap_at.unwrap()).await }, if tap_at.is_some() => {
                if let Some(k) = scroll {
                    hid.key(k, true);
                    hid.key(k, false);
                    println!("t={:.1}s sent a Scroll Lock tap", start.elapsed().as_secs_f64());
                }
                next_tap += 1;
            }
            _ = tokio::time::sleep_until(deadline) => break,
        }
    }
    println!(
        "hid-probe: online at some point: {ever_online}; LED states seen: {}",
        leds_seen.len()
    );
    anyhow::ensure!(
        ever_online,
        "the HID device never came online (see the log; run `unkvm doctor`)"
    );
    Ok(())
}
