// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! "Wake target": `POST /api/hid/wake`.
//!
//! A suspended target (or its USB host controller) stops reading the HID endpoints. The MCU
//! firmware answers a key or mouse report that arrives while the bus is suspended with a USB
//! remote wakeup, so a harmless input is enough to try: a Left Shift tap (no character, no
//! shortcut on its own) and a one-unit mouse nudge that returns to where it was. Nothing else
//! is sent, in particular no Enter. The events go through the normal backend calls, so the MCU
//! backend queues, counts and acknowledges them like any other input.
//!
//! The action is explicit: it works while the browser's input is paused (Settings panel open).

use super::Inner;
use super::{Control, Instant};
use crate::hid::{HidBackend, HidEvent, HidState, HidStats, Key};
use axum::{extract::State, http::StatusCode, response::IntoResponse, response::Response, Json};
use serde_json::{json, Value};
use std::time::Duration;

/// At most one wake action this often (all clients together).
pub const WAKE_MIN_INTERVAL: Duration = Duration::from_secs(2);
/// How long to wait for the MCU's replies to the events.
const ACK_WAIT: Duration = Duration::from_millis(2000);
/// How long to wait, after an acknowledged wake, for the target to start reading again.
const ONLINE_WAIT: Duration = Duration::from_millis(1500);
const POLL: Duration = Duration::from_millis(50);

/// Where the nudge goes when no client has sent a pointer position yet. The absolute range is
/// signed (-32768..=32767 across the screen), so (0, 0) is the middle of the
/// screen, never a corner: no hot corner can fire.
pub const SCREEN_CENTRE: (i16, i16) = (0, 0);

/// The events of one wake action: the nudge out, Shift down and up, the nudge back. The
/// keys sit between the two moves so the backend cannot merge them into no move at all.
pub fn wake_events(absolute: bool, pos: Option<(i16, i16)>) -> [HidEvent; 4] {
    let shift = Key::from_web_name("ShiftLeft").expect("key table has ShiftLeft");
    let (out, back) = if absolute {
        let (x, y) = pos.unwrap_or(SCREEN_CENTRE);
        // Always at least one unit in x, and away from an edge: never outward or clamped.
        let nx = if x < i16::MAX { x + 1 } else { x - 1 };
        let ny = if y == i16::MIN {
            y + 1
        } else if y == i16::MAX {
            y - 1
        } else {
            y
        };
        (
            HidEvent::MouseAbs { x: nx, y: ny },
            HidEvent::MouseAbs { x, y },
        )
    } else {
        (
            HidEvent::MouseRel { dx: 1, dy: 0 },
            HidEvent::MouseRel { dx: -1, dy: 0 },
        )
    };
    [
        out,
        HidEvent::Key {
            key: shift,
            down: true,
        },
        HidEvent::Key {
            key: shift,
            down: false,
        },
        back,
    ]
}

fn refuse(status: StatusCode, code: &str, error: &str, extra: Value) -> (StatusCode, Value) {
    let mut v = json!({ "ok": false, "code": code, "error": error });
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    (status, v)
}

/// Run one wake action. Returns the status and the JSON body.
pub(super) async fn run(inner: &Inner, now: Instant) -> (StatusCode, Value) {
    {
        let mut last = inner.wake_last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = *last {
            let since = now.saturating_duration_since(l);
            if since < WAKE_MIN_INTERVAL {
                let secs = (WAKE_MIN_INTERVAL - since).as_secs_f64().ceil().max(1.0) as u64;
                return refuse(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limited",
                    &format!("Wait {secs} s before waking the target again"),
                    json!({ "retry_after": secs }),
                );
            }
        }
        if !inner.hid.state().borrow().online {
            return refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "hid_offline",
                "The HID microcontroller does not answer, so nothing can be sent",
                json!({}),
            );
        }
        *last = Some(now);
    }
    // An explicit action: it counts as input (a keep-awake circle stops first).
    inner.keep_awake.user_input(None);
    let hid: &dyn HidBackend = &*inner.hid;
    let mut state_rx = hid.state();
    let absolute = inner
        .pointer
        .borrow()
        .view(&state_rx.borrow())
        .mouse_absolute;
    // The last position sent (already in the pointer area), else the captured display's centre.
    let pos = inner
        .last_abs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .or_else(|| Some(inner.map_abs(SCREEN_CENTRE.0, SCREEN_CENTRE.1)));
    let events = wake_events(absolute, pos);
    let before = hid.stats();
    for ev in events {
        match ev {
            HidEvent::Key { key, down } => hid.key(key, down),
            HidEvent::MouseAbs { x, y } => hid.mouse_abs(x, y),
            HidEvent::MouseRel { dx, dy } => hid.mouse_rel(dx, dy),
            _ => {}
        }
    }
    let want = before.events_sent + events.len() as u64;
    let deadline = tokio::time::Instant::now() + ACK_WAIT;
    let mut after = hid.stats();
    while !answered(&before, &after, want) {
        if after.error_replies > before.error_replies || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(POLL).await;
        after = hid.stats();
    }
    let sent = json!({ "key_presses": 1, "mouse_moves": 2 });
    let took = |s: &HidState| (s.keyboard_online, s.mouse_online);
    let (code, ok, acknowledged, status, text) = classify(&before, &after, want);
    let mut state = state_rx.borrow().clone();
    let mut code = code;
    let mut text = text.to_string();
    if code == "acknowledged" {
        if !(state.keyboard_online || state.mouse_online) {
            // Give the target a moment to wake and the MCU a status poll to show it.
            let end = tokio::time::Instant::now() + ONLINE_WAIT;
            while !(state.keyboard_online || state.mouse_online) {
                if tokio::time::timeout_at(end, state_rx.changed())
                    .await
                    .is_err()
                {
                    break;
                }
                state = state_rx.borrow_and_update().clone();
            }
        }
        if state.keyboard_online || state.mouse_online {
            code = "target_online";
            text = "Sent and acknowledged by the MCU; the target is reading the keyboard and mouse"
                .into();
        } else {
            code = "target_offline";
            text = "Sent and acknowledged by the MCU, but the target still has USB suspended or is not reading (asleep or powered off?)".into();
        }
    }
    let (kbd, mouse) = took(&state);
    tracing::info!(
        "control: wake target: {code} (keyboard_online={kbd} mouse_online={mouse}, absolute={absolute})"
    );
    (
        status,
        json!({
            "ok": ok,
            "code": code,
            "message": text,
            "sent": sent,
            "acknowledged": acknowledged,
            "keyboard_online": kbd,
            "mouse_online": mouse,
        }),
    )
}

/// Every event was sent and has a valid reply (each event gets one; status polls only add).
fn answered(before: &HidStats, after: &HidStats, want: u64) -> bool {
    after.events_sent >= want && after.ok_replies >= before.ok_replies + (want - before.events_sent)
}

/// What the MCU said to the events: `(code, ok, acknowledged, status, text)`.
fn classify(
    before: &HidStats,
    after: &HidStats,
    want: u64,
) -> (&'static str, bool, bool, StatusCode, &'static str) {
    if after.error_replies > before.error_replies {
        return (
            "mcu_error",
            false,
            false,
            StatusCode::BAD_GATEWAY,
            "Sent, but the MCU reported an error (see the Input section's error counts)",
        );
    }
    if !answered(before, after, want) {
        return (
            "no_ack",
            false,
            false,
            StatusCode::BAD_GATEWAY,
            "Sent to the MCU link, but no reply came back in time",
        );
    }
    ("acknowledged", true, true, StatusCode::OK, "")
}

pub(super) async fn wake_target(State(ctrl): State<Control>) -> Response {
    let (status, body) = run(&ctrl.0, Instant::now()).await;
    let mut r = (status, Json(body)).into_response();
    if status == StatusCode::TOO_MANY_REQUESTS {
        r.headers_mut()
            .insert(axum::http::header::RETRY_AFTER, "2".parse().unwrap());
    }
    r
}
