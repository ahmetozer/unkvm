// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The MCP tools: what each needs, its input schema, and what it does. They call the same code
//! as the web UI's routes: the video pipeline for a screenshot, the control service for keys and
//! the pointer, and the `/api/media` routes (which forward to the USB helper when the drive is
//! its) run in-process, without HTTP.

use super::config::{Scope, Scopes};
use super::hub::{Hub, LoginState};
use crate::hid::{HidEvent, Key, MouseButton};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;

/// How long a screenshot may take (capture start included).
const GRAB_WITHIN: Duration = Duration::from_secs(8);
/// `unkvm_login` called again with a code pending waits this long for the decision.
const LOGIN_WAIT: Duration = Duration::from_secs(60);
const KEY_HOLD: Duration = Duration::from_millis(60);
const CLICK_HOLD: Duration = Duration::from_millis(40);
const CLICK_GAP: Duration = Duration::from_millis(90);
/// Longest text for `type_text`, characters.
pub const MAX_TEXT: usize = 16 * 1024;

/// What the tools work with.
#[derive(Clone)]
pub struct Deps {
    pub ctrl: crate::control::Control,
    pub pipeline: Option<crate::video::Pipeline>,
    /// The `/api/media` routes, local or forwarded to the helper (as the web UI uses them).
    pub media: axum::Router,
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
            size. The mouse tools take coordinates in pixels of the latest screenshot.",
        schema: no_args,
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
            one first). Needs the absolute pointer.",
        schema: || xy(true),
        read_only: false,
    },
    Tool {
        name: "mouse_click",
        scope: Some(Scope::Control),
        title: "Click",
        description: "Click a mouse button, at x, y (pixels of the latest screenshot) when \
            given, else where the pointer is. count 2 is a double click.",
        schema: || {
            let mut v = xy(false);
            v["properties"]["button"] = json!({
                "type": "string", "enum": ["left", "right", "middle", "back", "forward"],
                "default": "left"
            });
            v["properties"]["count"] =
                json!({ "type": "integer", "minimum": 1, "maximum": 3, "default": 1 });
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
}

pub async fn call(ctx: &Ctx<'_>, tool: &Tool, args: &Value) -> Outcome {
    let r = match tool.name {
        "unkvm_login" => Ok(login(ctx).await),
        "screenshot" => screenshot(ctx).await,
        "status" => status(ctx).await,
        "type_text" => type_text(ctx, args).await,
        "press_keys" => press_keys(ctx, args).await,
        "mouse_move" => mouse_move(ctx, args),
        "mouse_click" => mouse_click(ctx, args).await,
        "mouse_scroll" => mouse_scroll(ctx, args).await,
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

async fn screenshot(ctx: &Ctx<'_>) -> Result<Outcome, String> {
    let p = ctx
        .deps
        .pipeline
        .as_ref()
        .ok_or("this KVM has no video pipeline (video.source)")?;
    let f = p
        .grab(GRAB_WITHIN)
        .await
        .map_err(|e| format!("no screenshot: {e:#}"))?;
    ctx.hub.set_screen(ctx.session, f.width, f.height);
    let v = ctx.deps.ctrl.video();
    let signal = serde_json::to_value(v.signal)
        .ok()
        .and_then(|s| s.as_str().map(str::to_owned))
        .unwrap_or_default();
    Ok(Outcome {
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
                     0,0 at the top left.",
                    f.width, f.height, if signal.is_empty() { "?" } else { &signal }
                )
            }),
        ],
        is_error: false,
        detail: format!("{}x{}, {} kB", f.width, f.height, f.data.len() / 1024),
    })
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

/// A pixel of a `size` wide picture as the HID's absolute range (its centre).
pub fn to_wire(px: u32, size: u32) -> i16 {
    let n = ((f64::from(px) + 0.5) / f64::from(size.max(1))).clamp(0.0, 1.0);
    (n * 65535.0 - 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

fn screen_of(ctx: &Ctx<'_>) -> Option<(u32, u32)> {
    ctx.hub.screen(ctx.session).or_else(|| {
        let v = ctx.deps.ctrl.video();
        (v.width > 0 && v.height > 0).then_some((v.width, v.height))
    })
}

/// Move to `x`, `y` of the args, when both are given. The position moved to, if any.
fn move_to(ctx: &Ctx<'_>, args: &Value, required: bool) -> Result<Option<(u32, u32)>, String> {
    let (x, y) = (args["x"].as_u64(), args["y"].as_u64());
    let (x, y) = match (x, y) {
        (Some(x), Some(y)) => (x, y),
        (None, None) if !required => return Ok(None),
        _ => return Err("give both x and y (integers, pixels of the latest screenshot)".into()),
    };
    let (w, h) =
        screen_of(ctx).ok_or("the screen size is not known yet: take a screenshot first")?;
    if x >= u64::from(w) || y >= u64::from(h) {
        return Err(format!("{x},{y} is outside the {w}x{h} screen"));
    }
    if !ctx.deps.ctrl.pointer_absolute() {
        return Err(
            "the pointer is relative now (mouse mode); moving to a position needs the absolute \
             pointer ([hid] pointer, or the backend's mouse mode)"
                .into(),
        );
    }
    let (x, y) = (x as u32, y as u32);
    ctx.deps.ctrl.inject(HidEvent::MouseAbs {
        x: to_wire(x, w),
        y: to_wire(y, h),
    });
    Ok(Some((x, y)))
}

fn mouse_move(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let (x, y) = move_to(ctx, args, true)?.expect("required");
    Ok(Outcome::text(
        format!("Pointer at {x},{y}."),
        format!("{x},{y}"),
    ))
}

async fn mouse_click(ctx: &Ctx<'_>, args: &Value) -> Result<Outcome, String> {
    let button = match args["button"].as_str().unwrap_or("left") {
        "left" => MouseButton::Left,
        "right" => MouseButton::Right,
        "middle" => MouseButton::Middle,
        "back" => MouseButton::Back,
        "forward" => MouseButton::Forward,
        b => return Err(format!("unknown button {b:?}")),
    };
    let count = args["count"].as_u64().unwrap_or(1).clamp(1, 3);
    let at = move_to(ctx, args, false)?;
    if at.is_some() {
        tokio::time::sleep(CLICK_GAP).await;
    }
    struct Release<'a>(&'a crate::control::Control, MouseButton, bool);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            if self.2 {
                self.0.inject(HidEvent::MouseButton {
                    button: self.1,
                    down: false,
                });
            }
        }
    }
    let mut g = Release(&ctx.deps.ctrl, button, false);
    for i in 0..count {
        if i > 0 {
            tokio::time::sleep(CLICK_GAP).await;
        }
        ctx.deps
            .ctrl
            .inject(HidEvent::MouseButton { button, down: true });
        g.2 = true;
        tokio::time::sleep(CLICK_HOLD).await;
        ctx.deps.ctrl.inject(HidEvent::MouseButton {
            button,
            down: false,
        });
        g.2 = false;
    }
    let name = args["button"].as_str().unwrap_or("left");
    let what = match count {
        1 => "clicked",
        2 => "double-clicked",
        _ => "triple-clicked",
    };
    let pos = at.map_or(String::new(), |(x, y)| format!(" at {x},{y}"));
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
    let at = move_to(ctx, args, false)?;
    for _ in 0..steps {
        ctx.deps.ctrl.inject(HidEvent::Wheel { dy });
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let dir = if dy > 0 { "up" } else { "down" };
    let pos = at.map_or(String::new(), |(x, y)| format!(" at {x},{y}"));
    Ok(Outcome::text(
        format!("Scrolled {dir} {steps} step(s){pos}."),
        format!("{dir} {steps}{pos}"),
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
