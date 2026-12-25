// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Per-connection hand-off to the HID backend.
//!
//! The backend is called from a dedicated thread, so a slow backend never
//! stalls the socket reader. Between the reader and that thread sits a queue
//! that merges adjacent mouse moves (absolute: last wins; relative and wheel:
//! summed) so it cannot grow with mouse traffic, while keys and buttons are
//! kept, in order. When the queue holds `CAP` unmergeable events the reader
//! waits (TCP backpressure) instead of dropping anything.

use crate::hid::{merge, HidBackend, HidEvent};
use std::collections::VecDeque;
use std::pin::pin;
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::Notify;

const CAP: usize = 1024;

#[derive(Default)]
struct State {
    q: VecDeque<HidEvent>,
    closed: bool,
}

struct Shared {
    st: Mutex<State>,
    ready: Condvar,
    space: Notify,
}

pub struct Dispatcher(Arc<Shared>);

impl Shared {
    /// Merge or append; false when full and not mergeable (unless `force`).
    fn try_push(&self, ev: HidEvent, force: bool) -> bool {
        let mut st = self.st.lock().unwrap();
        if let Some(back) = st.q.back_mut() {
            if merge(back, ev) {
                return true;
            }
        }
        if !force && st.q.len() >= CAP {
            return false;
        }
        st.q.push_back(ev);
        self.ready.notify_one();
        true
    }
}

fn apply(hid: &dyn HidBackend, ev: HidEvent) {
    match ev {
        HidEvent::Key { key, down } => hid.key(key, down),
        HidEvent::MouseButton { button, down } => hid.mouse_button(button, down),
        HidEvent::MouseAbs { x, y } => hid.mouse_abs(x, y),
        HidEvent::MouseRel { dx, dy } => hid.mouse_rel(dx, dy),
        HidEvent::Wheel { dy } => hid.wheel(dy),
        HidEvent::Pen(s) => hid.pen(s),
        HidEvent::Touch(f) => hid.touch(f),
        HidEvent::Clear => hid.clear(),
    }
}

impl Dispatcher {
    pub fn new(hid: Arc<dyn HidBackend>) -> std::io::Result<Self> {
        let sh = Arc::new(Shared {
            st: Mutex::new(State::default()),
            ready: Condvar::new(),
            space: Notify::new(),
        });
        let t = sh.clone();
        std::thread::Builder::new()
            .name("control-hid".into())
            .stack_size(128 * 1024)
            .spawn(move || loop {
                let ev = {
                    let mut st = t.st.lock().unwrap();
                    loop {
                        if let Some(ev) = st.q.pop_front() {
                            break ev;
                        }
                        if st.closed {
                            return;
                        }
                        st = t.ready.wait(st).unwrap();
                    }
                };
                t.space.notify_one();
                apply(&*hid, ev);
            })?;
        Ok(Self(sh))
    }

    /// Queue an event, waiting while the queue is full.
    pub async fn push(&self, ev: HidEvent) {
        loop {
            let mut n = pin!(self.0.space.notified());
            n.as_mut().enable();
            if self.0.try_push(ev, false) {
                return;
            }
            n.await;
        }
    }

    /// Queue an event even when full (releases at close).
    pub fn push_now(&self, ev: HidEvent) {
        self.0.try_push(ev, true);
    }

    /// Stop after the queue has drained.
    pub fn close(&self) {
        self.0.st.lock().unwrap().closed = true;
        self.0.ready.notify_all();
    }

    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.0.st.lock().unwrap().q.len()
    }
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{HidState, Key, MouseButton};
    use std::time::Duration;
    use tokio::sync::watch;

    /// A backend that takes `delay` per call and does not coalesce.
    struct Slow {
        delay: Duration,
        log: Mutex<Vec<HidEvent>>,
        tx: watch::Sender<HidState>,
    }
    impl Slow {
        fn new(delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                delay,
                log: Mutex::new(vec![]),
                tx: watch::channel(HidState::offline()).0,
            })
        }
        fn rec(&self, e: HidEvent) {
            std::thread::sleep(self.delay);
            self.log.lock().unwrap().push(e);
        }
    }
    impl HidBackend for Slow {
        fn key(&self, key: Key, down: bool) {
            self.rec(HidEvent::Key { key, down })
        }
        fn mouse_button(&self, button: MouseButton, down: bool) {
            self.rec(HidEvent::MouseButton { button, down })
        }
        fn mouse_abs(&self, x: i16, y: i16) {
            self.rec(HidEvent::MouseAbs { x, y })
        }
        fn mouse_rel(&self, dx: i8, dy: i8) {
            self.rec(HidEvent::MouseRel { dx, dy })
        }
        fn wheel(&self, dy: i8) {
            self.rec(HidEvent::Wheel { dy })
        }
        fn clear(&self) {
            self.rec(HidEvent::Clear)
        }
        fn state(&self) -> watch::Receiver<HidState> {
            self.tx.subscribe()
        }
    }

    #[tokio::test]
    async fn burst_of_moves_is_coalesced() {
        let hid = Slow::new(Duration::from_millis(5));
        let d = Dispatcher::new(hid.clone()).unwrap();
        for i in 0..1000i16 {
            d.push(HidEvent::MouseAbs { x: i, y: -i }).await;
            assert!(d.queued() <= 2);
        }
        d.close();
        while Arc::strong_count(&d.0) > 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let log = hid.log.lock().unwrap().clone();
        assert_eq!(log.last(), Some(&HidEvent::MouseAbs { x: 999, y: -999 }));
        assert!(log.len() < 100, "backend saw {} moves", log.len());
    }

    #[tokio::test]
    async fn keys_are_kept_in_order_and_moves_do_not_cross_them() {
        let hid = Slow::new(Duration::from_millis(1));
        let d = Dispatcher::new(hid.clone()).unwrap();
        let k = Key::from_web_name("KeyA").unwrap();
        let mut want = vec![];
        for i in 0..50i16 {
            d.push(HidEvent::MouseAbs { x: i, y: 0 }).await;
            d.push(HidEvent::Key { key: k, down: true }).await;
            d.push(HidEvent::Key {
                key: k,
                down: false,
            })
            .await;
            want.push(i);
        }
        d.close();
        while Arc::strong_count(&d.0) > 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let log = hid.log.lock().unwrap().clone();
        let keys: Vec<_> = log
            .iter()
            .filter_map(|e| match e {
                HidEvent::Key { down, .. } => Some(*down),
                _ => None,
            })
            .collect();
        assert_eq!(keys.len(), 100);
        assert!(keys.chunks(2).all(|c| c == [true, false]));
        let xs: Vec<_> = log
            .iter()
            .filter_map(|e| match e {
                HidEvent::MouseAbs { x, .. } => Some(*x),
                _ => None,
            })
            .collect();
        assert_eq!(xs, want);
    }

    #[test]
    fn relative_moves_sum() {
        let sh = Shared {
            st: Mutex::new(State::default()),
            ready: Condvar::new(),
            space: Notify::new(),
        };
        for _ in 0..10 {
            sh.try_push(HidEvent::MouseRel { dx: 3, dy: -1 }, false);
        }
        let st = sh.st.lock().unwrap();
        assert_eq!(st.q.len(), 1);
        assert_eq!(st.q[0], HidEvent::MouseRel { dx: 30, dy: -10 });
    }

    #[test]
    fn relative_overflow_starts_a_new_event() {
        let sh = Shared {
            st: Mutex::new(State::default()),
            ready: Condvar::new(),
            space: Notify::new(),
        };
        for _ in 0..3 {
            sh.try_push(HidEvent::MouseRel { dx: 100, dy: 0 }, false);
        }
        let st = sh.st.lock().unwrap();
        let sum: i32 =
            st.q.iter()
                .map(|e| match e {
                    HidEvent::MouseRel { dx, .. } => *dx as i32,
                    _ => 0,
                })
                .sum();
        assert_eq!(sum, 300);
        assert!(st.q.len() >= 3);
    }
}
