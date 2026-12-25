// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The MCP tools: what each needs, its input schema, and what it does. They call the same code
//! as the web UI's routes: the video pipeline for a screenshot, the control service for keys and
//! the pointer, the `/api/media` routes (which forward to the USB helper when the drive is
//! its) run in-process, without HTTP, and the settings are changed by the same functions as the
//! web page's Settings (never the login, the network, remote access, the link or MCP itself).

use super::config::{Scope, Scopes};
use super::hub::{Hub, LoginState};
use super::pointer;
use crate::control::{keep_awake, pointer as pointer_api};
use crate::hid::{HidEvent, Key, MouseButton};
use crate::video::jpeg_tap::JpegFrame;
use crate::web::video as video_api;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;

/// How long a screenshot may take (capture start included).
const GRAB_WITHIN: Duration = Duration::from_secs(8);
/// `unkvm_login` called again with a code pending waits this long for the decision.
const LOGIN_WAIT: Duration = Duration::from_secs(60);
const KEY_HOLD: Duration = Duration::from_millis(60);
/// `wake_target`: how long it waits for a picture, seconds.
const WAKE_WAIT_DEFAULT: u64 = 5;
const WAKE_WAIT_MAX: u64 = 30;
/// Time between two looks at the screen while waiting.
const WAKE_POLL: Duration = Duration::from_millis(250);
/// Longest text for `type_text`, characters.
pub const MAX_TEXT: usize = 16 * 1024;

/// What the tools work with.
#[derive(Clone)]
pub struct Deps {
    pub ctrl: crate::control::Control,
    pub pipeline: Option<crate::video::Pipeline>,
    /// The `/api/media` routes, local or forwarded to the helper (as the web UI uses them).
    pub media: axum::Router,
    /// What `/api/video/settings` works on; `None`: no video settings.
    pub video: Option<crate::web::AppState>,
}

pub struct Tool {
    pub name: &'static str,
    /// `None`: `unkvm_login` (only for sessions without access).
    pub scope: Option<Scope>,
    pub title: &'static str,
    pub description: &'static str,
    pub schema: fn() -> Value,
    pub read_only: bool,
}

fn no_args() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

fn xy(required: bool) -> Value {
    let mut v = json!({
        "type": "object",
        "properties": {
            "x": { "type": "integer", "minimum": 0, "description": "Pixels from the left of the last screenshot." },
            "y": { "type": "integer", "minimum": 0, "description": "Pixels from the top of the last screenshot." }
        }
    });
    if required {
        v["required"] = json!(["x", "y"]);
    }
    v
}

pub const TOOLS: &[Tool] = &[
    Tool {
        name: "unkvm_login",
        scope: None,
        title: "Ask for access to the KVM",
        description: "Ask the owner of this unkvm KVM for access. The first call returns a short \
            one-time code and the address of the unkvm web page: tell the user both. They check \
            the code there and approve it. Call this tool again after telling them: it waits up \
            to 60 s for the decision. Once approved the KVM tools (screenshot, keyboard, mouse, \
            virtual media) appear.",
        schema: no_args,
        read_only: true,
    },
    Tool {
        name: "screenshot",
        scope: Some(Scope::View),
        title: "Screenshot of the target",
        description: "A JPEG of the target computer's screen as the KVM captures it, with its \
            size. The mouse tools take coordinates in pixels of the latest screenshot. When the \
            target's picture has black bars around it (a tablet or a different shape than the \
            capture), the text says where the picture is: the pointer reaches only that part, \
            and coordinates are mapped through it.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "area": {
                        "type": "string", "enum": ["auto", "full"], "default": "auto",
                        "description": "auto: find black bars around the target's picture and \
                            map the mouse through the picture inside them. full: the pointer \
                            spans the whole image (when dark edges of the target's own screen \
                            are taken for bars, e.g. a full-screen video)."
                    }
                }
            })
        },
        read_only: true,
    },
    Tool {
        name: "status",
        scope: Some(Scope::View),
        title: "KVM status",
        description: "The KVM's state: video signal and resolution, keyboard and mouse (online, \
            absolute pointer, lock lights), the USB helper when there is one, and virtual media.",
        schema: no_args,
        read_only: true,
    },
    Tool {
        name: "type_text",
        scope: Some(Scope::Control),
        title: "Type text",
        description: "Type text on the target as key presses of a US keyboard layout (the \
            target should use a US layout). Newline presses Enter, tab presses Tab. Characters \
            not on a US keyboard are skipped and counted.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "The text to type." },
                    "delay_ms": { "type": "integer", "minimum": 0, "maximum": 1000,
                                  "description": "Delay between keys, ms (default from the config)." }
                },
                "required": ["text"]
            })
        },
        read_only: false,
    },
    Tool {
        name: "press_keys",
        scope: Some(Scope::Control),
        title: "Press keys",
        description: "Press key combinations on the target, e.g. \"ctrl+alt+delete\", \"enter\", \
            \"alt+f4\", \"meta+r\". Several combinations separated by spaces are pressed one \
            after another (\"ctrl+a ctrl+c\"). Keys: letters, digits, f1-f24, enter, esc, tab, \
            space, backspace, delete, insert, home, end, pageup, pagedown, up, down, left, right, \
            capslock, printscreen, pause, menu; modifiers ctrl, shift, alt, altgr, meta (win); \
            or a browser key code such as KeyA or NumpadEnter.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "keys": { "type": "string", "description": "Combinations, e.g. \"ctrl+alt+delete\"." }
                },
                "required": ["keys"]
            })
        },
        read_only: false,
    },
    Tool {
        name: "mouse_move",
        scope: Some(Scope::Control),
        title: "Move the mouse",
        description: "Move the target's pointer to x, y: pixels of the latest screenshot (take \
            one first), on the target's picture (inside any black bars). Needs the absolute \
            pointer.",
        schema: || xy(true),
        read_only: false,
    },
    Tool {
        name: "mouse_click",
        scope: Some(Scope::Control),
        title: "Click",
        description: "Click a mouse button, at x, y (pixels of the latest screenshot) when \
            given, else where the pointer is. count 2 is a double click. The pointer glides \
            onto the point and rests before the press, and the button is held 0.12 s, as a hand \
            clicks. hold_ms makes a long press.",
        schema: || {
            let mut v = xy(false);
            v["properties"]["button"] = json!({
                "type": "string", "enum": ["left", "right", "middle", "back", "forward"],
                "default": "left"
            });
            v["properties"]["count"] =
                json!({ "type": "integer", "minimum": 1, "maximum": 3, "default": 1 });
            v["properties"]["hold_ms"] = json!({
                "type": "integer", "minimum": 0, "maximum": 5000, "default": 120,
                "description": "How long each press is held, ms (long press: 800 or more)."
            });
            v["properties"]["settle_ms"] = json!({
                "type": "integer", "minimum": 0, "maximum": 2000, "default": 150,
                "description": "Rest between arriving at x, y and the press, ms."
            });
            v
        },
        read_only: false,
    },
    Tool {
        name: "mouse_scroll",
        scope: Some(Scope::Control),
        title: "Scroll",
        description: "Turn the mouse wheel up or down by a number of steps, at x, y (pixels of \
            the latest screenshot) when given.",
        schema: || {
            let mut v = xy(false);
            v["properties"]["direction"] = json!({ "type": "string", "enum": ["up", "down"] });
            v["properties"]["steps"] =
                json!({ "type": "integer", "minimum": 1, "maximum": 50, "default": 3 });
            v["required"] = json!(["direction"]);
            v
        },
        read_only: false,
    },
    Tool {
        name: "mouse_drag",
        scope: Some(Scope::Control),
        title: "Drag",
        description: "Press a mouse button at the first point of a path, move through every \
            point holding it, release at the last: drag and drop, selecting, drawing (e.g. a \
            stroke in a drawing app). Points are pixels of the latest screenshot, on the \
            target's picture. Moves between the points are filled in at most `spacing` pixels \
            apart, `step_ms` apart, so strokes are smooth; give more points for curves.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "array", "minItems": 2, "maxItems": 1000,
                        "items": {
                            "type": "array", "minItems": 2, "maxItems": 2,
                            "items": { "type": "integer", "minimum": 0 }
                        },
                        "description": "[[x, y], ...]: pixels of the latest screenshot."
                    },
                    "button": {
                        "type": "string", "enum": ["left", "right", "middle", "back", "forward"],
                        "default": "left"
                    },
                    "spacing": {
                        "type": "integer", "minimum": 1, "maximum": 200, "default": 6,
                        "description": "Largest move between two reports, pixels."
                    },
                    "step_ms": {
                        "type": "integer", "minimum": 0, "maximum": 200, "default": 8,
                        "description": "Time between two moves, milliseconds."
                    }
                },
                "required": ["path"]
            })
        },
        read_only: false,
    },
    Tool {
        name: "wake_target",
        scope: Some(Scope::Control),
        title: "Wake the target's screen",
        description: "Wake a sleeping target: a Shift tap (types nothing) and a tiny pointer \
            nudge that returns (no click), then wait until the screen shows a picture that is \
            not black. Answers whether it woke, with a screenshot when the session may view.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "wait_secs": {
                        "type": "integer", "minimum": 0, "maximum": WAKE_WAIT_MAX,
                        "default": WAKE_WAIT_DEFAULT,
                        "description": "Longest wait for the picture, seconds."
                    }
                }
            })
        },
        read_only: false,
    },
    Tool {
        name: "settings_get",
        scope: Some(Scope::Control),
        title: "Read the KVM's settings",
        description: "The settings the web page changes at run time, with what may be chosen: \
            video (bitrate, frame limit, capture mode = resolution and fps, encoder, MJPEG \
            decoder, JPEG quality of the capture device with whether it has that setting, \
            presets), pointer (absolute or relative, captured area), keep_awake and \
            digitizer (the USB pen & touch device: mode, null when it cannot be set).",
        schema: no_args,
        read_only: true,
    },
    Tool {
        name: "settings_set",
        scope: Some(Scope::Control),
        title: "Change the KVM's settings",
        description: "Change settings as the web page does: give only what should change. They \
            apply at once and are kept in memory until unkvm restarts (not written to its \
            config file). capture must be one of \
            settings_get's video.capture.modes. jpeg_quality only works where settings_get \
            says video.jpeg_quality.supported. pointer.mode relative refuses x, y in the \
            mouse tools. keep_awake.mode always stops the target sleeping: after idle_secs \
            without input the pointer circles and returns, with no click or key. digitizer \
            (off, pen, touch, pen+touch) adds or removes the USB pen & touch device: the target \
            sees the USB device re-plug and keyboard and mouse drop for a few seconds.",
        schema: || {
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "video": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "bitrate_kbps": { "type": "integer", "minimum": 100, "maximum": 20000 },
                            "fps_limit": { "type": "integer", "minimum": 0, "maximum": 120,
                                           "description": "0: no limit." },
                            "gop": { "type": "integer", "minimum": 0, "maximum": 1000 },
                            "auto": { "type": "boolean", "description": "Auto bitrate." },
                            "preset": { "type": "string" },
                            "capture": {
                                "type": "object",
                                "properties": {
                                    "width": { "type": "integer" },
                                    "height": { "type": "integer" },
                                    "fps": { "type": "integer" }
                                },
                                "required": ["width", "height", "fps"]
                            },
                            "jpeg_quality": { "type": "integer", "minimum": 0, "maximum": 100,
                                              "description": "Capture device's JPEG quality; \
                                                0: its own (back after a re-plug)." },
                            "jpeg_decoder": { "type": "string",
                                              "enum": ["auto", "software", "hardware"] },
                            "encoder": { "type": "string",
                                         "enum": ["auto", "hardware", "software"] }
                        }
                    },
                    "pointer": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "mode": { "type": "string",
                                      "enum": ["default", "absolute", "relative"] },
                            "area": {
                                "type": "array", "minItems": 4, "maxItems": 4,
                                "items": { "type": "number" },
                                "description": "[x, y, width, height] in percent."
                            },
                            "bars": {
                                "type": "string", "enum": ["auto", "off"],
                                "description": "auto: the web page's pointer goes through \
                                    the picture inside black bars found around it; off: the \
                                    whole frame."
                            }
                        }
                    },
                    "digitizer": {
                        "type": "string", "enum": ["off", "pen", "touch", "pen+touch"],
                        "description": "The USB pen & touch device (re-plugs the USB device)."
                    },
                    "keep_awake": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "mode": { "type": "string", "enum": ["off", "on_stream", "always"] },
                            "idle_secs": { "type": "integer", "minimum": 1, "maximum": 86400 },
                            "radius": { "type": "integer", "minimum": 1, "maximum": 50 },
                            "period_ms": { "type": "integer", "minimum": 200, "maximum": 60000 },
                            "interval_ms": { "type": "integer", "minimum": 20, "maximum": 1000 }
                        }
                    }
                }
            })
        },
        read_only: false,
    },
    Tool {
        name: "media_list",
        scope: Some(Scope::Media),
        title: "List virtual media images",
        description: "The disk images on the KVM that can be inserted into its virtual USB drive, \
            and the one inserted now.",
        schema: no_args,
        read_only: true,
    },
    Tool {
        name: "media_insert",
        scope: Some(Scope::Media),
        title: "Insert a virtual media image",
        description: "Insert an image (a name from media_list) into the virtual USB drive the \
            target sees: as a CD-ROM (mode \"cd\", for .iso installers) or as a removable disk \
            (mode \"flash\"). An image already inserted is replaced.",
        schema: || {
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "mode": { "type": "string", "enum": ["cd", "flash"], "default": "cd" }
                },
                "required": ["name"]
            })
        },
        read_only: false,
    },
    Tool {
        name: "media_eject",
        scope: Some(Scope::Media),
        title: "Eject virtual media",
        description: "Eject the image from the virtual USB drive.",
        schema: no_args,
        read_only: false,
    },
];

pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.name == name)
}

/// Whether a session with `scopes` (`None`: no access) sees `t`.
pub fn allowed(t: &Tool, scopes: Option<&Scopes>) -> bool {
    match (t.scope, scopes) {
        (None, None) => true,
        (Some(s), Some(sc)) => sc.has(s),
        _ => false,
    }
}

/// `tools/list` for a session with `scopes`.
pub fn list(scopes: Option<&Scopes>) -> Value {
    let tools: Vec<Value> = TOOLS
        .iter()
        .filter(|t| allowed(t, scopes))
        .map(|t| {
            json!({
                "name": t.name,
                "title": t.title,
                "description": t.description,
                "inputSchema": (t.schema)(),
                "annotations": {
                    "title": t.title,
                    "readOnlyHint": t.read_only,
                    "destructiveHint": false,
                    "openWorldHint": false
                }
            })
        })
        .collect();
    json!({ "tools": tools })
}

/// A tool's answer.
pub struct Outcome {
    pub content: Vec<Value>,
    pub is_error: bool,
    /// For the log: what was done, never typed text.
    pub detail: String,
}

impl Outcome {
    fn text(t: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            content: vec![json!({ "type": "text", "text": t.into() })],
            is_error: false,
            detail: detail.into(),
        }
    }
    fn error(t: impl Into<String>) -> Self {
        let t = t.into();
        Self {
            content: vec![json!({ "type": "text", "text": t.clone() })],
            is_error: true,
            detail: t,
        }
    }
    pub fn result(&self) -> Value {
        json!({ "content": self.content, "isError": self.is_error })
    }
}

/// Where a tool runs: the session and what it needs.
pub struct Ctx<'a> {
    pub hub: &'a Hub,
    pub session: &'a str,
    pub deps: &'a Deps,
    /// The web UI's address as this client reaches the device (for `unkvm_login`).
    pub ui_url: String,
    /// The session may see the screen.
    pub view: bool,
}

pub async fn call(ctx: &Ctx<'_>, tool: &Tool, args: &Value) -> Outcome {
    let r = match tool.name {
        "unkvm_login" => Ok(login(ctx).await),
        "screenshot" => screenshot(ctx, args).await,
        "status" => status(ctx).await,
        "type_text" => type_text(ctx, args).await,
        "press_keys" => press_keys(ctx, args).await,
        "mouse_move" => mouse_move(ctx, args).await,
        "mouse_click" => mouse_click(ctx, args).await,
        "mouse_scroll" => mouse_scroll(ctx, args).await,
        "mouse_drag" => mouse_drag(ctx, args).await,
        "wake_target" => wake_target(ctx, args).await,
        "settings_get" => settings_get(ctx).await,
        "settings_set" => settings_set(ctx, args).await,
        "media_list" => media_list(ctx).await,
        "media_insert" => media_insert(ctx, args).await,
        "media_eject" => media_eject(ctx).await,
        _ => Err("unknown tool".to_string()),
    };
    r.unwrap_or_else(Outcome::error)
}

fn login_text(ctx: &Ctx<'_>, st: &LoginState) -> Outcome {
    match st {
        LoginState::Authorised(sc) => Outcome::text(
            format!(
                "Access granted: {}. The KVM tools are available now (if your client does not \
                 list them yet, reconnect to this MCP server).",
                sc.text()
            ),
            "authorised",
        ),
        LoginState::Pending { code, left_s } => Outcome::text(
            format!(
                "Pairing code: {code}\n\nTell the user: open the unkvm web page {} (logged in), \
                 check that it shows the code {code} for this request, choose what the AI may do \
                 and approve it. The code is valid for {} more minute(s) and can be used once. \
                 Then call unkvm_login again.",
                ctx.ui_url,
                left_s.div_ceil(60)
            ),
            format!("code {code}"),
        ),
        LoginState::Denied => Outcome::error(
            "The request was denied in the unkvm web UI. Call unkvm_login again only if the user \
             wants to ask once more.",
        ),
        LoginState::Expired => Outcome::error(
            "The pairing code expired before it was approved. Call unkvm_login again for a new \
             one.",
        ),
        LoginState::Off => Outcome::error(
            "Pairing is off on this KVM (mcp.pairing = false): connect with a token \
             (Authorization: Bearer, see `unkvm mcp-token add` in docs/mcp.md).",
        ),
        LoginState::Full => Outcome::error(
            "Too many pairing requests are waiting for approval; try again in a few minutes.",
        ),
    }
}

async fn login(ctx: &Ctx<'_>) -> Outcome {
    let before = ctx.hub.login_state(ctx.session);
    let Some(now) = ctx.hub.login(ctx.session) else {
        return Outcome::error("the session ended");
    };
    // A second call while the code waits: wait for the decision.
    if matches!(
        (&before, &now),
        (Some(LoginState::Pending { .. }), LoginState::Pending { .. })
    ) {
        let mut rx = ctx.hub.changes();
        let end = tokio::time::Instant::now() + LOGIN_WAIT;
        loop {
            match ctx.hub.login_state(ctx.session) {
                Some(LoginState::Pending { .. }) => {}
                Some(LoginState::Denied) | Some(LoginState::Expired) => {
                    // Reported (and cleared) by `login`.
                    let st = ctx.hub.login(ctx.session).unwrap_or(LoginState::Expired);
                    return login_text(ctx, &st);
                }
                Some(st) => return login_text(ctx, &st),
                None => return Outcome::error("the session ended"),
            }
            if tokio::time::Instant::now() >= end {
                break;
            }
            // Codes expire by time: look again now and then even without a change.
            if let Ok(Err(_)) = tokio::time::timeout(Duration::from_secs(2), rx.changed()).await {
                break;
            }
            ctx.hub.reap();
        }
        let st = ctx
            .hub
            .login_state(ctx.session)
            .unwrap_or(LoginState::Expired);
        return login_text(ctx, &st);
    }
    login_text(ctx, &now)
}

async fn screenshot(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let full = match args["area"].as_str().unwrap_or("auto") {
        "auto" => false,
        "full" => true,
        a => return Err(format!("area must be \"auto\" or \"full\", not {a:?}")),
    };
    let p = ctx
        .deps
        .pipeline
        .as_ref()
        .ok_or("this KVM has no video pipeline (video.source)")?;
    let f = p
        .grab(GRAB_WITHIN)
        .await
        .map_err(|e| format!("no screenshot: {e:#}"))?;
    Ok(picture(ctx, &f, full).await)
}

/// A frame as the answer's content; it becomes the session's latest screenshot.
async fn picture(ctx: &Ctx<'_>, f: &JpegFrame, full: bool) -> Outcome {
    let screen = if full {
        pointer::Screen::full(f.width, f.height)
    } else {
        let (jpeg, w, h) = (f.data.clone(), f.width, f.height);
        let sample =
            tokio::task::spawn_blocking(move || crate::video::bars::analyse_jpeg(&jpeg, w, h))
                .await
                .ok()
                .flatten();
        // The same look serves the web pointer's detector; this session starts from what that
        // one concluded.
        if let Some(s) = sample {
            ctx.deps.ctrl.observe_bars(s);
        }
        let shared = ctx.deps.ctrl.pointer().content.map(|c| pointer::Screen {
            width: c.width,
            height: c.height,
            area: c.area,
        });
        let bars = sample.map_or(pointer::Bars::Unsure, |s| s.bars);
        pointer::next_screen(
            f.width,
            f.height,
            bars,
            ctx.hub.screen(ctx.session).or(shared),
        )
    };
    ctx.hub.set_screen(ctx.session, screen);
    let area = if screen.has_bars() {
        format!(
            " The target's picture is {} of this image, with black bars around it: the pointer \
             reaches only that part, and coordinates are mapped through it.",
            screen.describe_area()
        )
    } else {
        String::new()
    };
    let v = ctx.deps.ctrl.video();
    let signal = serde_json::to_value(v.signal)
        .ok()
        .and_then(|s| s.as_str().map(str::to_owned))
        .unwrap_or_default();
    Outcome {
        content: vec![
            json!({
                "type": "image",
                "data": crate::remote::identity::b64(&f.data, true),
                "mimeType": "image/jpeg"
            }),
            json!({
                "type": "text",
                "text": format!(
                    "Screen {}x{} (video signal: {}). Mouse coordinates are pixels of this image, \
                     0,0 at the top left.{area}",
                    f.width, f.height, if signal.is_empty() { "?" } else { &signal }
                )
            }),
        ],
        is_error: false,
        detail: format!(
            "{}x{}, {} kB{}",
            f.width,
            f.height,
            f.data.len() / 1024,
            if screen.has_bars() {
                format!(", picture {}", screen.describe_area())
            } else {
                String::new()
            }
        ),
    }
}

async fn wake_target(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let wait = match &args["wait_secs"] {
        Value::Null => WAKE_WAIT_DEFAULT,
        v => v
            .as_u64()
            .filter(|&s| s <= WAKE_WAIT_MAX)
            .ok_or_else(|| format!("wait_secs must be 0 to {WAKE_WAIT_MAX}"))?,
    };
    let p = ctx.deps.pipeline.as_ref();
    // Keep the capture running between the looks.
    // The source's JPEGs when it has them (nothing is encoded for those).
    let _running = p.map(|p| match p.subscribe_jpeg() {
        Ok(j) => (Some(j), None),
        Err(_) => (None, p.subscribe().ok()),
    });
    let before = match p {
        Some(p) => look(p, Duration::from_secs(2)).await,
        None => None,
    };
    let was_lit = before.as_ref().is_some_and(|(_, lit)| *lit);
    let sent_us = crate::video::now_us();
    let (_, w) = ctx.deps.ctrl.wake().await;
    let code = w["code"].as_str().unwrap_or("");
    if code == "hid_offline" {
        return Err(w["error"].as_str().unwrap_or(code).to_owned());
    }
    let input = match code {
        "rate_limited" => "Nothing sent: the target was woken moments ago.".to_owned(),
        _ => format!(
            "Sent a Shift tap and a pointer nudge ({}).",
            w["message"].as_str().unwrap_or(code)
        ),
    };
    let mut last = None;
    if let Some(p) = p {
        let end = tokio::time::Instant::now() + Duration::from_secs(wait);
        loop {
            let left = end.saturating_duration_since(tokio::time::Instant::now());
            if !was_lit {
                tokio::time::sleep(WAKE_POLL.min(left)).await;
            }
            let within = left.clamp(Duration::from_millis(500), Duration::from_secs(2));
            if let Some((f, lit)) = look(p, within).await {
                // A frame from before the input says nothing about it.
                let fresh = f.captured_us >= sent_us;
                last = Some((f, lit && (fresh || was_lit)));
            }
            if was_lit
                || last.as_ref().is_some_and(|(_, lit)| *lit)
                || tokio::time::Instant::now() >= end
            {
                break;
            }
        }
    }
    let lit = last.as_ref().is_some_and(|(_, lit)| *lit);
    let (woke, what) = match (p, was_lit, lit) {
        (None, ..) => ("unknown", "this KVM has no video to look at.".to_owned()),
        (_, true, _) => (
            "already_on",
            "the screen already showed a picture before the input.".to_owned(),
        ),
        (_, false, true) => ("yes", "the screen shows a picture now.".to_owned()),
        _ if last.is_some() => ("no", format!("the screen is still black after {wait} s.")),
        _ => (
            "no",
            format!("no picture from the video source within {wait} s."),
        ),
    };
    let summary = format!("woke: {woke} - {what} {input}");
    let text = json!({ "type": "text", "text": summary });
    let mut content = vec![text];
    if let Some((f, _)) = last.filter(|_| ctx.view) {
        content.extend(picture(ctx, &f, false).await.content);
    }
    Ok(Outcome {
        content,
        is_error: false,
        detail: format!("woke: {woke}"),
    })
}

/// The screen now, and whether it shows anything but black.
async fn look(p: &crate::video::Pipeline, within: Duration) -> Option<(JpegFrame, bool)> {
    let f = p.grab(within).await.ok()?;
    let jpeg = f.data.clone();
    let lit = tokio::task::spawn_blocking(move || pointer::lit_jpeg(&jpeg))
        .await
        .unwrap_or(false);
    Some((f, lit))
}

async fn settings_get(ctx: &Ctx<'_>) -> Result<Outcome, String> {
    let video = match &ctx.deps.video {
        Some(st) => video_api::settings_value(st).await,
        None => Value::Null,
    };
    let c = &ctx.deps.ctrl;
    let v = json!({
        "video": video,
        "pointer": c.pointer_info(),
        "keep_awake": c.keep_awake_info(),
        "digitizer": digitizer_info(c),
    });
    Ok(Outcome::text(
        serde_json::to_string_pretty(&v).unwrap_or_default(),
        "",
    ))
}

/// The pen & touch digitizer for `settings_get`.
fn digitizer_info(c: &crate::control::Control) -> Value {
    let h = c.hid_state();
    json!({
        "mode": h.digitizer_mode,
        "capabilities": h.digitizer,
        "note": h.digitizer_note,
    })
}

async fn settings_set(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let o = args.as_object().ok_or("settings must be an object")?;
    if let Some(k) = o
        .keys()
        .find(|k| !matches!(k.as_str(), "video" | "pointer" | "keep_awake" | "digitizer"))
    {
        return Err(format!("unknown setting group {k:?}"));
    }
    if o.is_empty() {
        return Err("give video, pointer, keep_awake or digitizer".into());
    }
    let digitizer = o
        .get("digitizer")
        .map(|v| serde_json::from_value::<crate::hid::DigitizerMode>(v.clone()))
        .transpose()
        .map_err(|e| format!("digitizer: {e}"))?;
    // Every group is read before any is applied.
    let pointer = o
        .get("pointer")
        .map(|v| serde_json::from_value::<pointer_api::Patch>(v.clone()))
        .transpose()
        .map_err(|e| format!("pointer: {e}"))?;
    let awake = o
        .get("keep_awake")
        .map(|v| serde_json::from_value::<keep_awake::Patch>(v.clone()))
        .transpose()
        .map_err(|e| format!("keep_awake: {e}"))?;
    let c = &ctx.deps.ctrl;
    let mut done = serde_json::Map::new();
    let applied = |done: &serde_json::Map<String, Value>| {
        if done.is_empty() {
            String::new()
        } else {
            let names = done.keys().cloned().collect::<Vec<_>>().join(", ");
            format!(" (already applied: {names})")
        }
    };
    if let Some(v) = o.get("video") {
        let st = ctx
            .deps
            .video
            .clone()
            .ok_or("this KVM has no video settings")?;
        let r = video_api::update_settings(st, v.to_string()).await;
        let status = r.status();
        let b = axum::body::to_bytes(r.into_body(), 1 << 20)
            .await
            .unwrap_or_default();
        let b: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(match b["error"].as_str() {
                Some(e) => format!("video: {e}"),
                None => format!("video settings answered {status}"),
            });
        }
        done.insert("video".into(), b);
    }
    if let Some(p) = pointer {
        let v = c
            .set_pointer(p)
            .await
            .map_err(|e| format!("pointer: {e}{}", applied(&done)))?;
        done.insert("pointer".into(), v);
    }
    if let Some(p) = awake {
        let v = c
            .set_keep_awake(p)
            .await
            .map_err(|e| format!("keep_awake: {e}{}", applied(&done)))?;
        done.insert("keep_awake".into(), v);
    }
    if let Some(m) = digitizer {
        let (status, v) = c.set_digitizer(m).await;
        if !status.is_success() {
            return Err(format!(
                "digitizer: {}{}",
                v["error"].as_str().unwrap_or("failed"),
                applied(&done)
            ));
        }
        done.insert("digitizer".into(), v);
    }
    // Nothing here writes the config file.
    for v in done.values_mut() {
        v["persisted"] = json!(false);
    }
    Ok(Outcome::text(
        serde_json::to_string_pretty(&done).unwrap_or_default(),
        args.to_string(),
    ))
}

async fn media_call(
    ctx: &Ctx<'_>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    use tower_service::Service;
    let mut req = Request::builder().method(method).uri(path);
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let req = req
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .expect("valid request");
    let mut svc = ctx.deps.media.clone();
    let _ = std::future::poll_fn(|cx| Service::<Request<Body>>::poll_ready(&mut svc, cx)).await;
    let r = match svc.call(req).await {
        Ok(r) => r,
        Err(e) => match e {},
    };
    let st = r.status();
    let b = axum::body::to_bytes(r.into_body(), 1 << 20)
        .await
        .unwrap_or_default();
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

fn media_error(st: StatusCode, v: &Value) -> String {
    match v["error"].as_str() {
        Some(e) => e.to_owned(),
        None => format!("virtual media answered {st}"),
    }
}

/// The media status, shortened for a model.
fn media_summary(v: &Value) -> Value {
    if v["available"] != true {
        return json!({ "available": false, "reason": v["reason"] });
    }
    let images: Vec<Value> = v["images"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|i| json!({ "name": i["name"], "size_bytes": i["size"] }))
                .collect()
        })
        .unwrap_or_default();
    json!({ "available": true, "inserted": v["inserted"], "images": images })
}

async fn media_status(ctx: &Ctx<'_>) -> Value {
    let (st, v) = media_call(ctx, Method::GET, "/api/media", None).await;
    if st.is_success() {
        media_summary(&v)
    } else {
        json!({ "available": false, "reason": media_error(st, &v) })
    }
}

async fn status(ctx: &Ctx<'_>) -> Result<Outcome, String> {
    let c = &ctx.deps.ctrl;
    let hid = c.hid_state();
    let v = json!({
        "video": c.video(),
        "keyboard_mouse": {
            "online": hid.online,
            "busy": hid.busy,
            "keyboard_online": hid.keyboard_online,
            "mouse_online": hid.mouse_online,
            "absolute_pointer": c.pointer_absolute(),
            "leds": hid.leds,
        },
        "usb_helper": c.helper_status(),
        "keep_awake": c.keep_awake_info(),
        "web_viewers": c.clients(),
        "media": media_status(ctx).await,
    });
    Ok(Outcome::text(
        serde_json::to_string_pretty(&v).unwrap_or_default(),
        "",
    ))
}

async fn type_text(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let text = args["text"].as_str().ok_or("text is required")?;
    if text.chars().count() > MAX_TEXT {
        return Err(format!("text is longer than {MAX_TEXT} characters"));
    }
    let delay = args["delay_ms"].as_u64();
    let r = ctx
        .deps
        .ctrl
        .type_text(text, delay, || {}, std::future::pending())
        .await;
    let mut t = format!("Typed {} characters.", r.typed);
    if r.skipped > 0 {
        t.push_str(&format!(" Skipped {} not on a US keyboard.", r.skipped));
    }
    Ok(Outcome::text(
        t,
        format!("{} chars, {} skipped", r.typed, r.skipped),
    ))
}

/// A key by a friendly name, a character or a browser key code.
pub fn key_named(name: &str) -> Option<Key> {
    let l = name.to_ascii_lowercase();
    let web = match l.as_str() {
        "ctrl" | "control" | "lctrl" | "ctrlleft" => "ControlLeft",
        "rctrl" | "ctrlright" => "ControlRight",
        "shift" | "lshift" => "ShiftLeft",
        "rshift" => "ShiftRight",
        "alt" | "option" | "lalt" => "AltLeft",
        "altgr" | "ralt" => "AltRight",
        "meta" | "win" | "windows" | "super" | "cmd" | "command" | "gui" | "lmeta" => "MetaLeft",
        "rmeta" | "rwin" => "MetaRight",
        "enter" | "return" => "Enter",
        "esc" | "escape" => "Escape",
        "tab" => "Tab",
        "space" | "spacebar" => "Space",
        "backspace" | "bksp" => "Backspace",
        "delete" | "del" => "Delete",
        "insert" | "ins" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pageup" | "pgup" => "PageUp",
        "pagedown" | "pgdn" => "PageDown",
        "up" | "arrowup" => "ArrowUp",
        "down" | "arrowdown" => "ArrowDown",
        "left" | "arrowleft" => "ArrowLeft",
        "right" | "arrowright" => "ArrowRight",
        "capslock" | "caps" => "CapsLock",
        "printscreen" | "prtsc" | "print" | "sysrq" => "PrintScreen",
        "pause" | "break" => "Pause",
        "scrolllock" => "ScrollLock",
        "numlock" => "NumLock",
        "menu" | "contextmenu" | "apps" => "ContextMenu",
        "plus" => "Equal",
        "minus" => "Minus",
        "power" => "Power",
        _ => "",
    };
    if !web.is_empty() {
        return Key::from_web_name(web);
    }
    if let Some(n) = l.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
        if (1..=24).contains(&n) {
            return Key::from_web_name(&format!("F{n}"));
        }
    }
    let mut cs = name.chars();
    if let (Some(c), None) = (cs.next(), cs.next()) {
        return crate::control::paste::us_key(c.to_ascii_lowercase()).map(|(k, _)| k);
    }
    Key::all().find(|k| k.web_name().eq_ignore_ascii_case(name))
}

/// "ctrl+alt+delete enter" as key combinations.
pub fn parse_combos(s: &str) -> Result<Vec<Vec<Key>>, String> {
    let mut out = Vec::new();
    for combo in s.split_whitespace() {
        let mut keys = Vec::new();
        for part in combo.split('+') {
            if part.is_empty() {
                return Err(format!(
                    "{combo:?}: an empty key name (write \"plus\" for +)"
                ));
            }
            let k = key_named(part).ok_or_else(|| format!("unknown key {part:?}"))?;
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        if keys.len() > 6 {
            return Err(format!("{combo:?}: more than 6 keys at once"));
        }
        out.push(keys);
    }
    if out.is_empty() {
        return Err("no keys given".into());
    }
    if out.len() > 32 {
        return Err("more than 32 combinations".into());
    }
    Ok(out)
}

async fn press_keys(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let s = args["keys"].as_str().ok_or("keys is required")?;
    let combos = parse_combos(s)?;
    for c in &combos {
        ctx.deps.ctrl.press_combo(c, KEY_HOLD).await;
        tokio::time::sleep(KEY_HOLD).await;
    }
    let text = combos
        .iter()
        .map(|c| c.iter().map(|k| k.web_name()).collect::<Vec<_>>().join("+"))
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Outcome::text(format!("Pressed {text}."), text))
}

fn screen_of(ctx: &Ctx<'_>) -> Option<pointer::Screen> {
    ctx.hub.screen(ctx.session).or_else(|| {
        let v = ctx.deps.ctrl.video();
        (v.width > 0 && v.height > 0).then(|| pointer::Screen::full(v.width, v.height))
    })
}

fn need_screen(ctx: &Ctx<'_>) -> Result<pointer::Screen, String> {
    screen_of(ctx).ok_or_else(|| "the screen size is not known yet: take a screenshot first".into())
}

fn need_absolute(ctx: &Ctx<'_>) -> Result<(), String> {
    if ctx.deps.ctrl.pointer_absolute() {
        return Ok(());
    }
    Err(
        "the pointer is relative now (mouse mode); moving to a position needs the absolute \
         pointer: call settings_set with {\"pointer\": {\"mode\": \"absolute\"}}"
            .into(),
    )
}

/// A point of the latest screenshot and that screenshot's geometry.
type At = ((u32, u32), pointer::Screen);

/// `x`, `y` of the args, checked against the screen, when both are given.
fn point(ctx: &Ctx<'_>, args: &Value, required: bool) -> Result<Option<At>, String> {
    let (x, y) = (args["x"].as_u64(), args["y"].as_u64());
    let (x, y) = match (x, y) {
        (Some(x), Some(y)) => (x, y),
        (None, None) if !required => return Ok(None),
        _ => return Err("give both x and y (integers, pixels of the latest screenshot)".into()),
    };
    let screen = need_screen(ctx)?;
    let p = screen.check(x, y)?;
    need_absolute(ctx)?;
    Ok(Some((p, screen)))
}

fn button_of(args: &Value) -> Result<(MouseButton, &str), String> {
    let name = args["button"].as_str().unwrap_or("left");
    let b = match name {
        "left" => MouseButton::Left,
        "right" => MouseButton::Right,
        "middle" => MouseButton::Middle,
        "back" => MouseButton::Back,
        "forward" => MouseButton::Forward,
        b => return Err(format!("unknown button {b:?}")),
    };
    Ok((b, name))
}

async fn mouse_move(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let ((x, y), screen) = point(ctx, args, true)?.expect("required");
    pointer::play(
        &ctx.deps.ctrl,
        &pointer::arrive(&screen, f64::from(x), f64::from(y)),
    )
    .await;
    Ok(Outcome::text(
        format!("Pointer at {x},{y}."),
        format!("{x},{y}"),
    ))
}

async fn mouse_click(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let (button, name) = button_of(args)?;
    let count = args["count"].as_u64().unwrap_or(1).clamp(1, 3) as u32;
    let at = point(ctx, args, false)?;
    let screen = match at {
        Some((_, s)) => s,
        None => screen_of(ctx).unwrap_or(pointer::Screen::full(1, 1)),
    };
    let ms = |k: &str, d: Duration, max: u64| {
        args[k]
            .as_u64()
            .map_or(d, |v| Duration::from_millis(v.min(max)))
    };
    let plan = pointer::click_plan(
        &screen,
        at.map(|(p, _)| p),
        button,
        count,
        ms("settle_ms", pointer::timing::SETTLE, 2000),
        ms("hold_ms", pointer::timing::HOLD, 5000),
    );
    pointer::play(&ctx.deps.ctrl, &plan).await;
    let what = match count {
        1 => "clicked",
        2 => "double-clicked",
        _ => "triple-clicked",
    };
    let pos = at.map_or(String::new(), |((x, y), _)| format!(" at {x},{y}"));
    Ok(Outcome::text(
        format!("{} {what}{pos}.", capitalise(name)),
        format!("{name} x{count}{pos}"),
    ))
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

async fn mouse_scroll(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let dy: i8 = match args["direction"].as_str() {
        Some("up") => 1,
        Some("down") => -1,
        _ => return Err("direction must be \"up\" or \"down\"".into()),
    };
    let steps = args["steps"].as_u64().unwrap_or(3).clamp(1, 50);
    let at = point(ctx, args, false)?;
    let mut plan = Vec::new();
    let mut wait = Duration::ZERO;
    if let Some(((x, y), screen)) = at {
        plan = pointer::arrive(&screen, f64::from(x), f64::from(y));
        wait = pointer::timing::SETTLE;
    }
    for _ in 0..steps {
        plan.push(pointer::Step {
            wait,
            ev: HidEvent::Wheel { dy },
        });
        wait = pointer::timing::WHEEL_STEP;
    }
    pointer::play(&ctx.deps.ctrl, &plan).await;
    let dir = if dy > 0 { "up" } else { "down" };
    let pos = at.map_or(String::new(), |((x, y), _)| format!(" at {x},{y}"));
    Ok(Outcome::text(
        format!("Scrolled {dir} {steps} step(s){pos}."),
        format!("{dir} {steps}{pos}"),
    ))
}

async fn mouse_drag(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let (button, name) = button_of(args)?;
    let raw = args["path"]
        .as_array()
        .ok_or("path must be a list of [x, y] points")?;
    if raw.len() > 1000 {
        return Err("a path has at most 1000 points".into());
    }
    let screen = need_screen(ctx)?;
    let mut path = Vec::with_capacity(raw.len());
    for (i, p) in raw.iter().enumerate() {
        let xy = match p.as_array().map(|a| a.as_slice()) {
            Some([x, y]) => x.as_u64().zip(y.as_u64()),
            _ => None,
        };
        let (x, y) = xy.ok_or_else(|| format!("point {i} must be [x, y], integers"))?;
        path.push(screen.check(x, y).map_err(|e| format!("point {i}: {e}"))?);
    }
    need_absolute(ctx)?;
    let spacing = args["spacing"].as_u64().unwrap_or(6).clamp(1, 200) as f64;
    let every = Duration::from_millis(args["step_ms"].as_u64().unwrap_or(8).min(200));
    let plan = pointer::drag_plan(&screen, &path, button, spacing, every)?;
    pointer::play(&ctx.deps.ctrl, &plan).await;
    let (a, b) = (path[0], path[path.len() - 1]);
    Ok(Outcome::text(
        format!(
            "Dragged with the {name} button from {},{} to {},{} through {} point(s).",
            a.0,
            a.1,
            b.0,
            b.1,
            path.len()
        ),
        format!(
            "{name} {},{} -> {},{} ({} points)",
            a.0,
            a.1,
            b.0,
            b.1,
            path.len()
        ),
    ))
}

async fn media_list(ctx: &Ctx<'_>) -> Result<Outcome, String> {
    let (st, v) = media_call(ctx, Method::GET, "/api/media", None).await;
    if !st.is_success() {
        return Err(media_error(st, &v));
    }
    let s = media_summary(&v);
    let n = s["images"].as_array().map_or(0, Vec::len);
    Ok(Outcome::text(
        serde_json::to_string_pretty(&s).unwrap_or_default(),
        format!("{n} images"),
    ))
}

async fn media_insert(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let name = args["name"].as_str().ok_or("name is required")?;
    let mode = args["mode"].as_str().unwrap_or("cd");
    if mode != "cd" && mode != "flash" {
        return Err("mode must be \"cd\" or \"flash\"".into());
    }
    let (st, v) = media_call(
        ctx,
        Method::POST,
        "/api/media/insert",
        Some(json!({ "name": name, "mode": mode })),
    )
    .await;
    if !st.is_success() {
        return Err(media_error(st, &v));
    }
    let as_ = if mode == "cd" {
        "a CD-ROM"
    } else {
        "a removable disk"
    };
    Ok(Outcome::text(
        format!("{name} is in the virtual drive as {as_}."),
        format!("{name} ({mode})"),
    ))
}

async fn media_eject(ctx: &Ctx<'_>) -> Result<Outcome, String> {
    let (st, v) = media_call(ctx, Method::POST, "/api/media/eject", None).await;
    if !st.is_success() {
        return Err(media_error(st, &v));
    }
    Ok(Outcome::text("The virtual drive is empty.", "ejected"))
}
