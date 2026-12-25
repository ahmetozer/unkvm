// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! HID routing (docs/link.md "Functions"): keyboard calls go to the keyboard's source, pointer
//! calls to the pointer's source (the local backend, the helper's [`crate::link::primary::LinkHid`],
//! or nothing when the function is off). The state is merged: keyboard and LEDs from the
//! keyboard's source, the mouse fields from the pointer's. Fixed for the run.

use super::*;

pub struct RoutedHid {
    keyboard: Option<Arc<dyn HidBackend>>,
    pointer: Option<Arc<dyn HidBackend>>,
    tx: watch::Sender<HidState>,
    task: Option<tokio::task::JoinHandle<()>>,
}

fn same(a: &Arc<dyn HidBackend>, b: &Arc<dyn HidBackend>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

/// The state of the two sources together.
pub fn merged(k: Option<&HidState>, p: Option<&HidState>) -> HidState {
    let mut s = HidState::offline();
    s.online = k.is_some_and(|k| k.online) || p.is_some_and(|p| p.online);
    s.busy = k.is_some_and(|k| k.busy) || p.is_some_and(|p| p.busy);
    if let Some(k) = k {
        s.keyboard_online = k.online && k.keyboard_online;
        s.leds = k.leds;
        s.keyboard_output = k.keyboard_output;
        s.connected = k.connected;
    }
    if let Some(p) = p {
        s.mouse_online = p.online && p.mouse_online;
        s.mouse_absolute = p.mouse_absolute;
        s.mouse_output = p.mouse_output;
        s.mouse_switchable = p.mouse_switchable;
        s.digitizer = p.digitizer.filter(|_| p.online);
        s.digitizer_mode = p.digitizer_mode;
        s.digitizer_saved = p.digitizer_saved;
        s.digitizer_note = p.digitizer_note.clone();
        if k.is_none() {
            s.connected = p.connected;
        }
    }
    s
}

impl RoutedHid {
    /// Route between two sources; call within a tokio runtime (a task merges the states).
    pub fn new(
        keyboard: Option<Arc<dyn HidBackend>>,
        pointer: Option<Arc<dyn HidBackend>>,
    ) -> Self {
        let st = |b: &Option<Arc<dyn HidBackend>>| b.as_ref().map(|b| b.state());
        let (mut krx, mut prx) = (st(&keyboard), st(&pointer));
        let now = merged(
            krx.as_mut().map(|r| r.borrow_and_update().clone()).as_ref(),
            prx.as_mut().map(|r| r.borrow_and_update().clone()).as_ref(),
        );
        let tx = watch::channel(now).0;
        let task = (krx.is_some() || prx.is_some()).then(|| {
            let tx = tx.clone();
            tokio::spawn(async move {
                async fn changed(r: &mut Option<watch::Receiver<HidState>>) -> bool {
                    match r {
                        Some(r) => r.changed().await.is_ok(),
                        None => std::future::pending().await,
                    }
                }
                loop {
                    tokio::select! {
                        ok = changed(&mut krx) => if !ok { break },
                        ok = changed(&mut prx) => if !ok { break },
                    }
                    let k = krx.as_mut().map(|r| r.borrow_and_update().clone());
                    let p = prx.as_mut().map(|r| r.borrow_and_update().clone());
                    tx.send_if_modified(|s| {
                        let m = merged(k.as_ref(), p.as_ref());
                        let differs = *s != m;
                        *s = m;
                        differs
                    });
                }
            })
        });
        Self {
            keyboard,
            pointer,
            tx,
            task,
        }
    }

    /// The distinct sources (one call each for `clear`).
    fn sources(&self) -> Vec<&Arc<dyn HidBackend>> {
        let mut v: Vec<&Arc<dyn HidBackend>> = Vec::new();
        for b in [&self.keyboard, &self.pointer].into_iter().flatten() {
            if !v.iter().any(|x| same(x, b)) {
                v.push(b);
            }
        }
        v
    }
}

impl Drop for RoutedHid {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

impl HidBackend for RoutedHid {
    fn set_digitizer(&self, mode: DigitizerMode) -> Result<ResetDone, ResetError> {
        match &self.pointer {
            Some(p) => p.set_digitizer(mode),
            None => Err(ResetError::Unsupported("No pointer device".into())),
        }
    }
    fn digitizer_saved(&self, mode: DigitizerMode) {
        if let Some(p) = &self.pointer {
            p.digitizer_saved(mode);
        }
    }
    fn save_digitizer_remote(&self, mode: DigitizerMode) -> Option<ResetDone> {
        self.pointer.as_ref()?.save_digitizer_remote(mode)
    }
    fn pen(&self, s: super::PenSample) {
        if let Some(p) = &self.pointer {
            p.pen(s);
        }
    }
    fn touch(&self, f: super::TouchFrame) {
        if let Some(p) = &self.pointer {
            p.touch(f);
        }
    }
    fn key(&self, key: Key, down: bool) {
        if let Some(k) = &self.keyboard {
            k.key(key, down);
        }
    }
    fn mouse_button(&self, button: MouseButton, down: bool) {
        if let Some(p) = &self.pointer {
            p.mouse_button(button, down);
        }
    }
    fn mouse_abs(&self, x: i16, y: i16) {
        if let Some(p) = &self.pointer {
            p.mouse_abs(x, y);
        }
    }
    fn mouse_rel(&self, dx: i8, dy: i8) {
        if let Some(p) = &self.pointer {
            p.mouse_rel(dx, dy);
        }
    }
    fn wheel(&self, dy: i8) {
        if let Some(p) = &self.pointer {
            p.wheel(dy);
        }
    }
    fn clear(&self) {
        for b in self.sources() {
            b.clear();
        }
    }
    fn shutdown(&self) {
        for b in self.sources() {
            b.shutdown();
        }
    }
    fn state(&self) -> watch::Receiver<HidState> {
        self.tx.subscribe()
    }
    fn stats(&self) -> HidStats {
        let src = self.sources();
        let all: Vec<HidStats> = src.iter().map(|b| b.stats()).collect();
        let mut out = all.first().cloned().unwrap_or_default();
        for s in all.iter().skip(1) {
            out.can_reset |= s.can_reset;
            out.events_sent += s.events_sent;
            out.pings_sent += s.pings_sent;
            out.ok_replies += s.ok_replies;
            out.error_replies += s.error_replies;
            out.resets += s.resets;
            if out.last_error.is_none() {
                out.last_error = s.last_error.clone();
                out.last_error_age_ms = s.last_error_age_ms;
            }
            for l in &s.reset_levels {
                if !out.reset_levels.contains(l) {
                    out.reset_levels.push(*l);
                }
            }
            if out.reset_note.is_none() {
                out.reset_note = s.reset_note.clone();
            }
        }
        // Who resets: the first source that can.
        if let Some(s) = all.iter().find(|s| !s.reset_levels.is_empty()) {
            out.reset_by = s.reset_by.clone();
        }
        out
    }
    /// Every distinct source is reset (usually one: keyboard and pointer from the same
    /// device). One that refuses while another works adds its reason to the result.
    fn reset(&self, level: ResetLevel) -> Result<ResetDone, ResetError> {
        let mut started = Vec::new();
        let mut refused = Vec::new();
        for b in self.sources() {
            match b.reset(level) {
                Ok(rx) => started.push(rx),
                Err(e) => refused.push(e),
            }
        }
        if started.is_empty() {
            return Err(refused.into_iter().next().unwrap_or_else(|| {
                ResetError::Unsupported(
                    "No HID function is configured ([functions] keyboard and pointer are off)"
                        .into(),
                )
            }));
        }
        if started.len() == 1 && refused.is_empty() {
            return Ok(started.remove(0));
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut done = Vec::new();
            let mut first_err = None;
            for r in started {
                match r.await {
                    Ok(Ok(m)) => done.push(m),
                    Ok(Err(e)) => {
                        first_err.get_or_insert(e);
                    }
                    Err(_) => {
                        first_err
                            .get_or_insert(ResetError::Failed("the HID backend stopped".into()));
                    }
                }
            }
            let notes: Vec<String> = refused.iter().map(|e| e.to_string()).collect();
            let _ = tx.send(match first_err {
                Some(e) => Err(e),
                None => {
                    let mut m = done.join("; ");
                    if !notes.is_empty() {
                        m.push_str(&format!(" (not reset: {})", notes.join("; ")));
                    }
                    Ok(m)
                }
            });
        });
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Key {
        Key::from_web_name("KeyA").unwrap()
    }

    #[tokio::test]
    async fn routes_each_call_to_its_source() {
        let k = Arc::new(MockHid::new());
        let p = Arc::new(MockHid::new());
        let r = RoutedHid::new(Some(k.clone()), Some(p.clone()));
        r.key(key(), true);
        r.mouse_abs(1, 2);
        r.mouse_rel(3, 4);
        r.mouse_button(MouseButton::Left, true);
        r.wheel(-1);
        r.clear();
        assert_eq!(
            k.events(),
            vec![
                HidEvent::Key {
                    key: key(),
                    down: true
                },
                HidEvent::Clear
            ]
        );
        assert_eq!(
            p.events(),
            vec![
                HidEvent::MouseAbs { x: 1, y: 2 },
                HidEvent::MouseRel { dx: 3, dy: 4 },
                HidEvent::MouseButton {
                    button: MouseButton::Left,
                    down: true
                },
                HidEvent::Wheel { dy: -1 },
                HidEvent::Clear
            ]
        );
    }

    #[tokio::test]
    async fn one_source_for_both_is_cleared_once_and_off_drops() {
        let m = Arc::new(MockHid::new());
        let r = RoutedHid::new(Some(m.clone()), Some(m.clone()));
        r.clear();
        assert_eq!(m.events(), vec![HidEvent::Clear]);
        let k = Arc::new(MockHid::new());
        let r = RoutedHid::new(Some(k.clone()), None);
        r.mouse_abs(5, 5);
        r.clear();
        assert_eq!(k.events(), vec![HidEvent::Clear]);
        let st = r.state().borrow().clone();
        assert!(st.keyboard_online && !st.mouse_online);
    }

    #[tokio::test]
    async fn state_is_merged_and_follows_changes() {
        let k = Arc::new(MockHid::new());
        let p = Arc::new(MockHid::new());
        let mut ks = HidState::offline();
        ks.online = true;
        ks.keyboard_online = true;
        ks.mouse_online = true; // ignored: the pointer comes from p
        ks.leds.caps = true;
        k.set_state(ks);
        let mut ps = HidState::offline();
        ps.online = true;
        ps.mouse_online = true;
        ps.mouse_absolute = false;
        ps.leds.num = true; // ignored: LEDs come from the keyboard
        p.set_state(ps.clone());
        let r = RoutedHid::new(Some(k.clone()), Some(p.clone()));
        let mut rx = r.state();
        let s = rx.borrow_and_update().clone();
        assert!(s.online && s.keyboard_online && s.mouse_online);
        assert!(s.leds.caps && !s.leds.num);
        assert!(!s.mouse_absolute);
        // The pointer's source goes offline: only the mouse light changes.
        ps.online = false;
        p.set_state(ps);
        tokio::time::timeout(std::time::Duration::from_secs(1), rx.changed())
            .await
            .unwrap()
            .unwrap();
        let s = rx.borrow().clone();
        assert!(s.online && s.keyboard_online && !s.mouse_online);
    }

    #[tokio::test]
    async fn reset_goes_to_the_source_that_serves_input() {
        let m = Arc::new(MockHid::resettable());
        let r = RoutedHid::new(Some(m.clone()), Some(m.clone()));
        assert_eq!(r.stats().reset_levels, vec![ResetLevel::Reset]);
        let done = r.reset(ResetLevel::Reset).unwrap().await.unwrap();
        assert!(done.unwrap().contains("released"));
        assert_eq!(m.resets(), vec![ResetLevel::Reset]);
        // Keyboard from one that can, pointer from one that cannot: the first is reset and
        // the result says what the other could not do.
        let k = Arc::new(MockHid::resettable());
        let p = Arc::new(MockHid::new());
        let r = RoutedHid::new(Some(k.clone()), Some(p));
        let msg = r.reset(ResetLevel::Reset).unwrap().await.unwrap().unwrap();
        assert!(
            msg.contains("released") && msg.contains("not reset: The mock"),
            "{msg}"
        );
        assert_eq!(k.resets().len(), 1);
        // Nothing can: the refusal itself.
        let r = RoutedHid::new(Some(Arc::new(MockHid::new())), None);
        assert_eq!(
            r.reset(ResetLevel::Reset).err().unwrap().code(),
            "unsupported"
        );
        let r = RoutedHid::new(None, None);
        assert_eq!(
            r.reset(ResetLevel::Reset).err().unwrap().code(),
            "unsupported"
        );
    }
}
