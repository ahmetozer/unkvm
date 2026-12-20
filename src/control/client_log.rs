// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `POST /api/client-log`: the web UI reports what only the browser can see (input layer
//! failed to start, uncaught page errors, touch gestures cancelled by the browser), so the
//! device log names it. Behind the login like every `/api/*` route. Rate-limited and
//! truncated: it is a diagnostic channel, not storage.

use axum::{
    extract::ConnectInfo,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Request body limit for the route.
pub const MAX_BODY: usize = 4096;
/// Characters of `message` (and of the user agent) kept in the log line
/// (a `video-stall` report with the browser's video statistics is about 500).
const MAX_CHARS: usize = 1000;
/// At most this many lines per window, across all clients; the rest are counted.
const PER_WINDOW: u32 = 30;
const WINDOW: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
pub struct Entry {
    kind: String,
    message: String,
}

struct Limit {
    start: Option<Instant>,
    logged: u32,
    dropped: u32,
}

static LIMIT: Mutex<Limit> = Mutex::new(Limit {
    start: None,
    logged: 0,
    dropped: 0,
});

/// Plain text for one log line: control characters become spaces, at most `max` chars.
pub fn clean(s: &str, max: usize) -> String {
    let mut out: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

/// Kinds the UI sends; anything else is logged as "other".
fn kind_name(k: &str) -> (&'static str, bool) {
    match k {
        "input-attach" => ("input-attach", true),
        "window-error" => ("window-error", true),
        "touch" => ("touch", false),
        // Mouse, trackpad and pen: presses ended other than by their pointerup, per pointerType.
        "pointer" => ("pointer", false),
        // Connected, but the video element shows no picture: its statistics and what the page did.
        "video-stall" => ("video-stall", true),
        // The page recovered, or the user acted on a video message.
        "video" => ("video", false),
        _ => ("other", false),
    }
}

/// Returns the number of earlier lines dropped, or `None` if this one must be dropped too.
fn admit(now: Instant) -> Option<u32> {
    let mut l = LIMIT.lock().unwrap_or_else(|e| e.into_inner());
    if l.start.is_none_or(|s| now.duration_since(s) >= WINDOW) {
        l.start = Some(now);
        l.logged = 0;
    }
    if l.logged >= PER_WINDOW {
        l.dropped += 1;
        return None;
    }
    l.logged += 1;
    Some(std::mem::take(&mut l.dropped))
}

pub async fn post(
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    _session: crate::auth::Session,
    Json(e): Json<Entry>,
) -> Response {
    let Some(dropped) = admit(Instant::now()) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let peer = peer.map_or_else(|| "?".into(), |ConnectInfo(a)| a.to_string());
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-");
    let ua = clean(ua, MAX_CHARS);
    let msg = clean(&e.message, MAX_CHARS);
    let (kind, serious) = kind_name(&e.kind);
    let more = if dropped > 0 {
        format!(" ({dropped} earlier reports dropped by the rate limit)")
    } else {
        String::new()
    };
    if serious {
        tracing::warn!("browser {peer}: {kind}: {msg} [{ua}]{more}");
    } else {
        tracing::info!("browser {peer}: {kind}: {msg} [{ua}]{more}");
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_strips_control_chars_and_truncates() {
        assert_eq!(clean("a\nb\u{1b}[31mc", 100), "a b [31mc");
        assert_eq!(clean("abcdef", 3), "abc…");
        assert_eq!(clean("ab", 3), "ab");
    }

    #[test]
    fn kinds() {
        assert_eq!(kind_name("input-attach"), ("input-attach", true));
        assert_eq!(kind_name("touch"), ("touch", false));
        assert_eq!(kind_name("pointer"), ("pointer", false));
        assert_eq!(kind_name("video-stall"), ("video-stall", true));
        assert_eq!(kind_name("video"), ("video", false));
        assert_eq!(kind_name("rm -rf"), ("other", false));
    }
}
