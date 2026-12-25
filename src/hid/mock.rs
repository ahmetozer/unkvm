// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

use super::*;
use std::sync::Mutex;

/// Records events; default backend when no device is configured.
pub struct MockHid {
    events: Mutex<Vec<HidEvent>>,
    tx: watch::Sender<HidState>,
    sent: std::sync::atomic::AtomicU64,
    /// Tests: answer `reset` (record it, release everything) instead of refusing it.
    resettable: bool,
    resets: Mutex<Vec<ResetLevel>>,
}

impl MockHid {
    pub fn new() -> Self {
        let mut st = HidState::offline();
        st.online = true;
        st.keyboard_online = true;
        st.mouse_online = true;
        // It records either kind of pointer message, like the gadget takes both.
        st.mouse_switchable = true;
        Self {
            events: Mutex::new(Vec::new()),
            tx: watch::channel(st).0,
            sent: Default::default(),
            resettable: false,
            resets: Mutex::new(Vec::new()),
        }
    }
    /// A mock that also takes pen and touch (`[hid.otg] digitizer`, for trying the web UI's pen
    /// and touch without a gadget): it records them like the rest.
    pub fn with_digitizer(mode: DigitizerMode) -> Self {
        let me = Self::new();
        me.tx.send_modify(|s| {
            s.digitizer = mode.caps();
            s.digitizer_mode = Some(mode);
            s.digitizer_saved = Some(mode);
        });
        me
    }
    /// A mock whose `reset` level works (records it and releases everything; tests of the
    /// reset's way through the link). `replug` is refused, as on a gadget with a camera.
    pub fn resettable() -> Self {
        Self {
            resettable: true,
            ..Self::new()
        }
    }
    /// The resets asked for so far.
    pub fn resets(&self) -> Vec<ResetLevel> {
        self.resets.lock().unwrap().clone()
    }
    /// Everything received so far.
    pub fn events(&self) -> Vec<HidEvent> {
        self.events.lock().unwrap().clone()
    }
    /// Change the published state (tests).
    pub fn set_state(&self, st: HidState) {
        self.tx.send_replace(st);
    }
    fn push(&self, e: HidEvent) {
        // One line per event at debug level under its own target, so a person trying the web UI can
        // watch input arrive: RUST_LOG=info,unkvm::hid::mock=debug
        match e {
            HidEvent::Key { key, down } => {
                tracing::debug!(target: "unkvm::hid::mock", "key {} {}", key.web_name(), updown(down))
            }
            HidEvent::MouseButton { button, down } => {
                tracing::debug!(target: "unkvm::hid::mock", "mouse button {:?} {}", button, updown(down))
            }
            HidEvent::MouseAbs { x, y } => {
                tracing::debug!(target: "unkvm::hid::mock", "mouse abs x={x} y={y}")
            }
            HidEvent::MouseRel { dx, dy } => {
                tracing::debug!(target: "unkvm::hid::mock", "mouse rel dx={dx} dy={dy}")
            }
            HidEvent::Wheel { dy } => tracing::debug!(target: "unkvm::hid::mock", "wheel dy={dy}"),
            HidEvent::Pen(p) => tracing::debug!(
                target: "unkvm::hid::mock",
                "pen flags={:#04x} x={} y={} pressure={} tilt={},{}",
                p.flags, p.x, p.y, p.pressure, p.tilt_x, p.tilt_y
            ),
            HidEvent::Touch(t) => tracing::debug!(
                target: "unkvm::hid::mock",
                "touch {:?}",
                t.contacts().iter().map(|c| (c.id, c.tip, c.x, c.y)).collect::<Vec<_>>()
            ),
            HidEvent::Clear => tracing::debug!(target: "unkvm::hid::mock", "clear (release all)"),
        }
        let mut ev = self.events.lock().unwrap();
        ev.push(e);
        self.sent
            .store(ev.len() as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

fn updown(down: bool) -> &'static str {
    if down {
        "down"
    } else {
        "up"
    }
}

impl Default for MockHid {
    fn default() -> Self {
        Self::new()
    }
}

impl HidBackend for MockHid {
    fn key(&self, key: Key, down: bool) {
        self.push(HidEvent::Key { key, down });
    }
    fn mouse_button(&self, button: MouseButton, down: bool) {
        self.push(HidEvent::MouseButton { button, down });
    }
    fn mouse_abs(&self, x: i16, y: i16) {
        self.push(HidEvent::MouseAbs { x, y });
    }
    fn mouse_rel(&self, dx: i8, dy: i8) {
        self.push(HidEvent::MouseRel { dx, dy });
    }
    fn wheel(&self, dy: i8) {
        self.push(HidEvent::Wheel { dy });
    }
    /// Switches at once (no USB): only with a digitizer mode set (`with_digitizer`).
    fn set_digitizer(&self, mode: DigitizerMode) -> Result<ResetDone, ResetError> {
        if self.tx.borrow().digitizer_mode.is_none() {
            return Err(ResetError::Unsupported(
                "The mock HID backend has no pen & touch digitizer (set [hid.otg] digitizer)"
                    .into(),
            ));
        }
        self.tx.send_modify(|s| {
            s.digitizer = mode.caps();
            s.digitizer_mode = Some(mode);
        });
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(Ok(format!("pen & touch is {} (mock)", mode.name())));
        Ok(rx)
    }
    fn digitizer_saved(&self, mode: DigitizerMode) {
        self.tx.send_modify(|s| s.digitizer_saved = Some(mode));
    }
    fn pen(&self, s: PenSample) {
        self.push(HidEvent::Pen(s));
    }
    fn touch(&self, f: TouchFrame) {
        self.push(HidEvent::Touch(f));
    }
    fn clear(&self) {
        self.push(HidEvent::Clear);
    }
    fn state(&self) -> watch::Receiver<HidState> {
        self.tx.subscribe()
    }
    fn stats(&self) -> HidStats {
        let n = self.sent.load(std::sync::atomic::Ordering::Relaxed);
        HidStats {
            events_sent: n,
            ok_replies: n,
            can_reset: self.resettable,
            resets: self.resets.lock().unwrap().len() as u64,
            reset_levels: if self.resettable {
                vec![ResetLevel::Reset]
            } else {
                vec![]
            },
            ..HidStats::default()
        }
    }
    fn reset(&self, level: ResetLevel) -> Result<ResetDone, ResetError> {
        if !self.resettable {
            return Err(ResetError::Unsupported(
                "The mock HID backend has no device to reset (hid.backend is \"mock\")".into(),
            ));
        }
        self.resets.lock().unwrap().push(level);
        if level == ResetLevel::Replug {
            return Err(ResetError::Refused(
                "the mock HID backend has no USB gadget to re-plug".into(),
            ));
        }
        self.push(HidEvent::Clear);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(Ok("released every key and button (mock)".into()));
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_in_order() {
        let m = MockHid::new();
        let a = Key::from_web_name("KeyA").unwrap();
        m.key(a, true);
        m.mouse_abs(-1, 2);
        m.clear();
        assert_eq!(
            m.events(),
            vec![
                HidEvent::Key { key: a, down: true },
                HidEvent::MouseAbs { x: -1, y: 2 },
                HidEvent::Clear
            ]
        );
        assert!(m.state().borrow().online);
    }
}
