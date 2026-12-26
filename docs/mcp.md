# AI access (MCP)

unkvm has a built-in [Model Context Protocol](https://modelcontextprotocol.io) server. An AI
client such as Claude Code connects to it directly (nothing to install on the client's side)
and gets tools to see the target's screen, type, click and use virtual media. It is off by
default.

## Turning it on

```toml
[mcp]
enabled = true
# http_listen = "0.0.0.0:8081"   # optional: also serve /mcp over plain HTTP on this address
# pairing = true                 # let a client without a token ask for a code (default on)
```

Restart unkvm. The endpoint is `/mcp`:

| Where | Address | When |
|---|---|---|
| `server.listen` | `https://<device>:8080/mcp` (`http://` with `tls.enabled = false`) | always, with `enabled = true` |
| `mcp.http_listen` | `http://<device>:8081/mcp` | only when set |

`/mcp` on the main listener uses the same certificate as the web UI. A client that does not
trust that certificate either gets it installed (below) or uses `http_listen`. Plain HTTP
carries the token and every screenshot unencrypted: use it only on a network you trust. The
`http_listen` listener serves `/mcp` and nothing else. `/mcp` is not reachable through remote
access (the NAT/WebRTC tunnel is for the web UI); approving a pairing request is (below).

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | serve `/mcp` |
| `http_listen` | `""` | extra plain-HTTP listener for `/mcp` only, e.g. `"0.0.0.0:8081"` |
| `pairing` | `true` | a client without a token may ask for a one-time code to approve in the web UI |
| `pairing_code_secs` | `300` | how long a code is valid (30-3600) |
| `log_size` | `50` | tool calls kept in memory for the web UI's log |
| `[[mcp.token]]` | none | persistent tokens: `name`, `hash` or `file`, `scopes` |

## Tools and scopes

| Tool | Scope | What it does |
|---|---|---|
| `screenshot` | view | a JPEG of the target's screen, its size and where the target's picture is in it (black bars) |
| `status` | view | video signal and size, keyboard and mouse state, the USB helper, virtual media |
| `type_text` | control | types text as US-layout key presses (as Paste in the web UI) |
| `press_keys` | control | key combinations: `ctrl+alt+delete`, `alt+f4`, `meta+r`, `enter`; several separated by spaces |
| `mouse_move` | control | moves the pointer to x, y in pixels of the latest screenshot |
| `mouse_click` | control | left, right, middle, back or forward; single, double or triple; at x, y or where the pointer is |
| `mouse_scroll` | control | wheel up or down by steps, optionally at x, y |
| `mouse_drag` | control | press at the first point of a path `[[x, y], ...]`, move through the points holding the button, release at the last (drag and drop, drawing) |
| `wake_target` | control | wakes the screen (a Shift tap and a pointer nudge that returns; nothing typed or clicked), then waits for a picture: `wait_secs` (0-30, default 5) |
| `settings_get` | control | the run-time settings and what may be chosen: `video`, `pointer`, `keep_awake`, `digitizer` |
| `settings_set` | control | changes them; a partial object, e.g. `{"video": {"fps_limit": 30}}` |
| `media_list` | media | the images in `[media] isodir` and the one inserted |
| `media_insert` | media | insert an image as a CD-ROM or a removable disk |
| `media_eject` | media | eject it |
| `unkvm_login` | (none) | ask for access with a pairing code; the only tool a client without access sees |

The tools run the same code as the web UI: the screenshot is the capture's own JPEG when the
source has them (a USB dongle in MJPEG mode), else the next raw frame encoded on the device; it
starts the capture for a moment when nobody is watching. Keys and the pointer go to the same HID
as the page's (to the USB helper when it has them), mapped into `[hid] pointer_area` like the
page's. `mouse_*` with coordinates need the absolute pointer (`settings_set`, `pointer.mode`). With a USB helper, virtual media is
the helper's drive, reached over the link exactly as the web UI's.

### Waking and keeping awake

`wake_target` sends the input of the web page's Wake target button and then looks at the capture
until the picture is not black. It answers `woke: yes`, `no` (still black, or no video signal)
or `already_on` (the screen showed a picture before; a source that draws its own "no signal"
card counts as that), `unknown` without video, and adds a screenshot for a session with `view`.

### Settings

`settings_get` and `settings_set` work on the web page's Settings, through the same code, so
they are checked the same way. A change applies at once and is kept in memory until unkvm
restarts: the config file is not written (the answer says `persisted: false`), and there is no
MCP tool to save. The web page's panel lists it as unsaved, and its Save button writes it like
any other change. An open settings panel shows video changes when it is opened again.

| Group | Fields |
|---|---|
| `video` | `bitrate_kbps` (100-20000), `fps_limit` (0-120, 0: none), `gop` (0-1000), `auto`, `preset`, `capture` `{width, height, fps}` (resolution and frame rate, one of `capture.modes`), `encoder` (`auto`, `hardware`, `software`), `jpeg_decoder` (`auto`, `hardware`, `software`), `jpeg_quality` (1-100, 0: the capture device's own; `settings_get` gives `{supported, value, backend, error}`, and it can only be set where `supported`) |
| `pointer` | `mode` (`default`, `absolute`, `relative`; [`[hid] pointer`](config.md)), `area` `[x, y, width, height]` in percent |
| `keep_awake` | `mode` (`off`, `on_stream`, `always`), `idle_secs`, `radius`, `period_ms`, `interval_ms` ([`[hid.keep_awake]`](config.md)) |
| `digitizer` | `off`, `pen`, `touch` or `pen+touch`: the USB pen & touch device ([digitizer.md](digitizer.md)); the target sees the USB device re-plug. `settings_get` gives `mode` (null when it cannot be set), `capabilities` and `note` |

To keep the target from sleeping, set `keep_awake.mode` to `always`: an AI client is not a
viewer, so `on_stream` does not run for it alone. It waits while anyone gives input or holds a
mouse button. Login, network, remote access, link and MCP settings are not reachable.

### The mouse

**Coordinates.** The mouse tools take pixels of the session's latest screenshot. A source whose
shape differs from the capture's arrives with black bars: an iPad mirrored over HDMI is its
own picture in the middle of a 1920x1080 frame, with bars left and right. The absolute pointer
spans the target's own screen, which is the picture inside the bars, so `screenshot` looks for
bars (left and right, top and bottom, or both) and the mouse tools map a pixel through the
picture inside them. The screenshot's text then says where the picture is (`x 175..1744, y
0..1079`), and a point on the bars is refused with that range. How the bars are found:

- Lines at the bars' own level (the frame's corners, plus 3) are bar first: a dark app next to
  a bar (iPadOS dark mode, #050505) is dark, but brighter than the black the source's output
  draws. When nothing is found that way (noisy bars, or none), every near-black line counts.
- The bar is the narrower side on both sides (the source is centred; dark content can only
  make one side look wider), and a side without a bar means no bars on that axis.
- A black or unclear screenshot of the same size keeps the bars found before, and bars that
  grew by at most 4 % of the frame keep the narrower ones before them (the narrowest seen is
  the real one). A bigger change is a new shape (a tablet turned to portrait).

The detector is the server's one (`src/video/bars.rs`), which also maps the web page's pointer
([web-ui.md](web-ui.md), "Black bars"): each screenshot is one more sample for it, and a session
without a screenshot of its own yet starts from the bars it has concluded. The session still
takes the bars of its own screenshot at once (the AI clicks on what it just saw). The mouse
tools' positions are already mapped through the bars, so the server applies only `[hid]
pointer_area` to them, not `[hid] pointer_bars`.

Without bars the whole image is the pointer's range, as before. When dark edges of the
target's own screen are taken for bars (a full-screen video with its own black bars),
`screenshot` with `area: "full"` turns the detection off for that screenshot. `[hid]
pointer_area` applies after this, as for the page.

**iPadOS.** iPadOS moves its pointer from the absolute pointer but ignores that pointer's
buttons, the web page's clicks too; set `[hid.otg] relative_buttons = true` on the instance with
the gadget ([gadget.md](gadget.md)).

**Timing.** A click is played as a hand makes it in the web page: the pointer glides onto the
point in 9 moves 16 ms apart (one per frame, from 40 px up and left; the last move is exactly
the point), rests 150 ms (`settle_ms`), the point is sent again right before the press (the page
sends the position with every press), and the button is held 120 ms (`hold_ms`; 800 or more is
a long press); a double or triple click waits 120 ms between a release and the next press.
`mouse_move` glides the same way and `mouse_scroll` at x, y rests before the wheel.
`mouse_drag` arrives the same way, presses, waits 80 ms, then moves through the path with moves
at most `spacing` pixels apart (default 6) and `step_ms` apart (default 8), waits 80 ms and
releases; at most 1000 points, 20000 moves and 60 s. A button still down when a call is
cancelled (the client went away) is released.

## Access

The browser's login never authorises `/mcp`, and an MCP token never opens the web UI or any
`/api` route. There are two ways in:

### A persistent token

On the device:

```sh
unkvm mcp-token add claude-laptop --scopes view,control
```

It prints the token once (`umcp_` and 64 hex digits) and appends only its argon2id hash to the
config file:

```toml
[[mcp.token]]
name = "claude-laptop"
hash = "$argon2id$v=19$..."
scopes = ["view", "control"]
```

Restart unkvm. `unkvm mcp-token list` shows the names and scopes, `unkvm mcp-token remove
<name>` deletes an entry; removing it revokes the token at the next start. Instead of `hash`, an
entry may name a `file` that holds the token itself (e.g. a systemd credential; relative paths
start at the config file's directory). Like `unkvm passwd`, `mcp-token add` and `remove` need a
writable config disk.

On the client's computer:

```sh
claude mcp add --transport http unkvm https://<device>:8080/mcp \
  --header "Authorization: Bearer umcp_..."
```

### Pairing with a code (memory only)

Without a token, add the server and start Claude Code:

```sh
claude mcp add --transport http unkvm https://<device>:8080/mcp
```

The session sees only `unkvm_login`. Ask the AI to log in to unkvm: it calls the tool and shows a
short code (for example `K7M-4Q2`, valid 5 minutes, usable once) and the web UI's address. In the
web UI (logged in) a notice shows the request: the client's name, its address and the code.
Check that the code is the one the AI shows, choose what it may do (see the screen, keyboard and
mouse, virtual media) and for how long (1 hour to until restart), and approve or deny. On
approval that MCP session gets the tools (unkvm tells the client, `notifications/tools/list_changed`;
calling `unkvm_login` again also reports the result). Nothing is written to disk: a restart of
unkvm, or of the client, needs a new pairing.

The approval is an ordinary web UI action, so it works from wherever the web UI does: the local
network or [remote access](remote.md) from a phone on another network.

This also suits Claude Code running on a server over SSH: nothing needs to reach back to the
client, the code is read off the terminal.

### In the web UI

While an AI client has access, the toolbar has an orange AI button that opens Settings > AI access, which
lists the clients with what they may do, a Disconnect for each, and the recent tool calls (the
tool and a short summary; typed text is never kept). Disconnecting a paired client ends its
session. Disconnecting a token's session also holds that token off until unkvm restarts (or
"Allow again"), since its client would otherwise reconnect at once; to revoke it for good,
remove its `[[mcp.token]]` entry.

## HTTPS and Claude Code

Claude Code (Node.js) does not use the system's certificate store. With the device's own
certificate (the generated one or the local CA of [tls.md](tls.md)), point it at the CA:

```sh
# the CA certificate, PEM (public; tls-ca.pem beside the config file)
scp root@<device>:/etc/unkvm/tls-ca.pem ~/unkvm-ca.pem
# or download it and convert: curl -ko ca.crt https://<device>:8080/ca.crt
#   openssl x509 -inform der -in ca.crt -out ~/unkvm-ca.pem
# compare its fingerprint with `unkvm tls status` on the device
export NODE_EXTRA_CA_CERTS=~/unkvm-ca.pem
claude
```

The certificate must name the address used in the URL (`unkvm tls init-ca --name <name>`). With
the self-signed certificate (no CA) there is nothing to point at: use the local CA, or
`http_listen`.

## Protocol

Streamable HTTP (MCP revisions 2025-11-25, 2025-06-18 and 2025-03-26): one JSON-RPC message per
POST, answered with `application/json`; `initialize` returns the `Mcp-Session-Id` every later
request carries; GET with `Accept: text/event-stream` opens a stream for
`notifications/tools/list_changed`; DELETE ends the session. A session made with a token must
present the same token on every request. A request whose `Origin` header names another host
than its `Host` is refused (browsers' DNS rebinding). Only tools are offered (no resources or
prompts).

The server is a small hand-written layer over the existing axum server rather than the official
Rust SDK (rmcp): it needs only tools over one transport, the per-session authorisation decides
what `tools/list` shows, and it adds no dependencies to the static binary.

## Security notes

- Anyone who can call `control` tools can do on the target what a person at its keyboard can.
  Grant `view` only where that is enough.
- Tokens are 256-bit random values; the config holds only their hashes. A token is checked with
  argon2 once per process, then by its SHA-256 digest in memory.
- Pairing codes are short-lived and single-use, and an approval binds the one session that
  asked. The session id then acts as the credential: over plain HTTP anyone on the network path
  can read it, as with the token.
- There is no rate limiting (unkvm is meant for a local network); keep `/mcp` off the internet.
- Sessions, approvals, pairing requests and the tool log are kept in memory only.
