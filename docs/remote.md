# Remote dial-in

Reach the device from outside the LAN without a VPN, a relay or a signalling server. While
the browser is on the LAN (or a VPN) and logged in, it fetches an **endpoint record** and
keeps it. From outside it opens a WebRTC data channel connection (the **tunnel**) straight to
the device's WebRTC UDP port: it makes its own offer, writes the device's answer itself from
the record, and hides in the ICE username what the device needs to rebuild the offer. The
device sees the first STUN binding request, checks it, and only then creates a peer. Through
the tunnel the page reaches the whole HTTP API (`api` channel), the control protocol
(`control` channel) and the "Lowest latency" MJPEG pictures (`mjpeg` channel), after the same
password login as on the LAN.

Code: `src/remote/` (identity, gate, SDP, channels, endpoint; `chunk.rs` the MJPEG chunks),
`src/webrtc/tunnel.rs` (tunnels on the engine's sockets, MJPEG chunking and backpressure). Tests: `src/remote/tests.rs` (a str0m "browser" dials the
real engine on loopback, with the dialer in `src/link/dialer.rs`, which a helper instance also
dials with, docs/link.md), `src/remote/feasibility.rs`, unit tests in each file.

Status: the server side is implemented and tested in-process; the browser side is in
`web/src/lib/link.ts` and `web/src/lib/remote/` (`docs/web-ui.md`, "Remote access"). See "Using
it" for what the owner does and what was tried with a real browser.

## Using it

What the owner does, once:

1. Turn it on: at home or over the VPN, Settings > Remote access, the **Remote access** switch
   (one confirmation tap). No restart. Or `[remote] enabled = true` in the config file (below).
2. On each phone, tablet or laptop: open the page **at home or over the VPN** and log in. The
   page saves what it needs to reach the device from outside (the endpoint record) in that
   browser, and the device remembers that browser's login. On an iPhone or iPad an app added
   to the Home Screen keeps its own storage, separate from Safari: open the app itself once at
   home. Settings > Remote access shows what is saved.
3. Away from home, open the page (or the installed app) as usual. The page tries the home
   address for 2.5 s, then dials the device at its saved public address (the toolbar badge
   says Direct or Remote). If the device remembers the login, the page logs in by itself;
   otherwise it asks for the password, as on the LAN.

When the home internet address changes, the saved address no longer answers: open the page
once over the VPN or at home and it is refreshed automatically (the page refreshes the record
every 10 minutes and whenever it is shown while logged in). "Forget this device's saved
address" in Settings deletes the record and the remembered login from that browser.

Limits: the offline app shell (needed to open the page at all when the home address does not
answer) requires a certificate the device trusts ("Install certificate" in Settings, `/ca.crt`).
"Lowest latency" video travels inside the tunnel (`mjpeg` channel) and needs a fast connection;
set a bandwidth limit below the home upload speed. H.264 video is a second WebRTC connection, which a port-restricted NAT in front of the device can block although the
tunnel works (see "Video for a remote viewer"). A page load ends the tunnel and its login (the
remembered login then logs in again by itself). There is no push: nothing tells a browser that
the address changed.

## Turning it on

At run time from the web UI (Settings > Remote access, `PUT /api/remote/settings`, below), or in
the config file:

```toml
[remote]
enabled = false          # default: off. true admits dial-ins on webrtc.udp_port (and tcp_port)
public_address = []      # extra public addresses for the record: "ip", "ip:port", "name", "name:port"
                         # (port default webrtc.udp_port; names resolved at start and every 10 min;
                         # TCP: see ICE-TCP)
resume_days = 30         # lifetime of resume tokens (log in again after a re-dial without the
                         # password); 0 turns resume tokens off
```

Off by default: turning it on makes the device answer (gated) connections from the internet,
which is the owner's decision. It needs:

- a **persistent TLS private key** on disk: `tls.key`, or the generated `tls-key.pem` beside
  `config.toml`. The tunnel's identity is derived from it (below). With a certificate kept in
  memory only (read-only disk at first start) dial-in stays off; `unkvm doctor` and the
  endpoint record say why;
- the WebRTC engine (it runs on the WebRTC sockets; when no video pipeline could be set up
  there is no engine and dial-in is off);
- a way in from outside: the NAT module (`src/nat/`, UPnP/NAT-PMP/PCP mapping and STUN
  discovery from the WebRTC socket) or a manual port forward listed in `public_address`.

`unkvm doctor` prints a `remote:` section: the config file's `enabled` (the value at start; a
run-time switch is not seen there), on or off at start and why (or whether turning it on at run
time could work), the key file, the DTLS fingerprint, the clock state, configured public
addresses. The effective value is in `GET /api/remote/settings`.

## Switching at run time (`/api/remote/settings`)

`GET /api/remote/settings` and `PUT /api/remote/settings` (login required, like every `/api/`
route; direct HTTPS or through the tunnel). Code: `src/remote/settings.rs`,
`Remote::set_enabled` in `src/remote/mod.rs`, `src/nat/control.rs`.

```json
{
  "enabled": true,              // in force now
  "source": "runtime",          // "config": as the config file says; "runtime": switched this run, not saved
  "config_enabled": false,      // what the config file says (updated when a save succeeds)
  "available": true,            // whether turning it on can work
  "unavailable_reason": null,   // else why: no persistent TLS key, no WebRTC engine
  "resume_days": 30,
  "port_mapping": "auto",       // [nat] port_mapping, in force now
  "stun": "auto",               // [nat] stun, in force now
  "nat_always_on": false,       // [nat] enabled = true: NAT runs whatever this switch says
  "persisted": false,           // the last change reached the config file
  "persist_reason": "read_only",// null, "read_only" or a short write error
  "via_tunnel": false,
  "tunnels": 0                  // live tunnels
}
```

PUT takes any of `{"enabled": bool, "resume_days": 0-365, "port_mapping": "auto"|"off",
"stun": "auto"|"off"}` (unknown keys: 400) and answers with the same object after the change.
All four are **live**: `resume_days` applies to new tokens at once and a lower value shortens
older ones; a new `port_mapping` or `stun` restarts the NAT module (the old mapping is
released). Requests are handled one at a time.

- **On** (idempotent): derives the identity on the first switch-on of the run (and keeps it,
  with the resume tokens' revocations, until restart), installs the gate on the engine, serves
  the tunnels' channels, resolves `public_address`, starts the NAT module (`docs/nat.md`). The
  endpoint record says `enabled: true` at once and lists public addresses as soon as they are
  known. `409 {"error": "<why>", "code": "unavailable"}` when it cannot work: no persistent TLS
  key (the identity would change at every start), no WebRTC engine (no video pipeline).
- **Off** (idempotent): the gate is removed, so a dial is dropped like any invalid packet (no
  answer); every tunnel is closed (its login, control loop and MJPEG viewer end with it);
  `public_address` is withdrawn; the NAT module stops, which removes the router mapping exactly
  as a clean shutdown does, and clears the published public addresses; nothing more is sent to
  the router or to STUN servers. If `[nat] enabled = true` the NAT module keeps running (it was
  configured on its own). Direct sessions and video are not touched. The gate's replay cache is
  kept for the next switch-on.
- **Through the tunnel**: off is allowed; the request is answered (`"closing_tunnel": true`)
  and the tunnel it came through is closed about 1 s later (at the latest after 10 s); the page
  asks for confirmation first, since it can only be turned on again from the home network or
  VPN. On is a no-op there (remote access is on by definition): 200.
- **Saved** like the video settings (`src/state/`): applied in memory at once, then the changed
  keys (`[remote] enabled`, `resume_days`, `[nat] port_mapping`, `stun`) are written into the
  config file with `toml_edit` (the rest of the file, the password hash and the comments are
  kept; atomic replace, mode 0600) unless the config file's filesystem is read-only (checked
  with `statvfs` on every save). Then `persisted: false, persist_reason: "read_only"`: it lasts
  until the device restarts, and the page says so ("To keep it on after a restart, set
  [remote] enabled = true in the config file"). The server never remounts anything.
- Each change logs one INFO line: `remote: remote access turned on directly from 192.0.2.9` /
  `... turned off through tunnel 3 from 198.51.100.4` (no secrets).

Tested in `src/remote/tests.rs` (`off_on_off_at_run_time`, `rapid_switching_ends_in_the_last_state`,
`off_through_the_tunnel_answers_first_then_closes_it`, `settings_route_login_and_validation`,
`the_switch_is_saved_in_the_config_file_unless_it_is_read_only`,
`nat_follows_the_switch_and_is_silent_when_off` against the fake router and STUN server, and the
refusals without a key or an engine). **Tried in a real browser** (headless Chromium, the real
server on this host with `[remote] enabled = false`, `[nat] port_mapping` and `stun` off,
`public_address = ["127.0.0.1"]`, the HTTPS origin behind a proxy that could be closed; December
2026): login direct, Settings > Remote access switch on with its explanation and one tap; the
record and the resume token were stored at once and the config file got `enabled = true`; with
the origin refusing connections the page loaded from the service worker, dialled and resumed the
login without the password; from the tunnel the switch asked for the confirmation, the answer
came back, the server closed the tunnel 1 s later, the next dials were ignored and the page
showed "Remote access is off on the device ... Turn it on in Settings › Remote access while at
home or on the VPN".

## Identity (no state on disk)

Derived with HKDF-SHA256 (RFC 5869) when dial-in is first switched on in a run (at start, or from
the web UI), and kept until the process ends:

| | |
|---|---|
| IKM | DER bytes of the TLS private key (as in the PEM file) |
| salt | `unkvm remote dial-in v1, derived from the HTTPS private key` |
| gate key (32 bytes) | info `unkvm remote gate key` |
| DTLS P-256 key | info `unkvm remote dtls p-256 key` + one counter byte 0, 1, ... (first value in [1, n-1]) |
| certificate serial (16 bytes) | info `unkvm remote dtls serial` (top bits set to `01`) |
| resume root (32 bytes) | info `unkvm remote resume token root` (see "Resuming a login") |

The certificate is self-signed, CN `unkvm remote`, valid 2024-01-01 to 9999-12-31, ECDSA
P-256 with SHA-256, signed deterministically (RFC 6979, `p256` crate), so its bytes and its
SHA-256 fingerprint are identical after every restart. Neither the TLS key nor anything
derived is written anywhere. **The fingerprint and the gate key change when the TLS key
changes** (a new `tls.key`, or a deleted generated pair): browsers must then fetch the record
again on the LAN/VPN. A certificate tool that renews the key with each certificate (certbot's
default) changes them at every renewal.

## Endpoint record

`GET /api/remote/endpoint`. Login required (it is under `/api/`). Also allowed through the
tunnel, so a remote session can refresh it. Always `200`.

```json
{
  "version": 1,
  "enabled": true,
  "reason": null,
  "dtls_fingerprint": "AB:CD:...:EF",
  "gate_key": "<44 characters: 32 bytes, standard base64 with padding>",
  "udp_port": 8090,
  "tcp_port": 8090,
  "public_addresses": [{"addr": "203.0.113.7:61234", "protocol": "udp", "source": "stun"}],
  "local_addresses": ["192.168.1.20:8090"],
  "candidates": [
    {"protocol": "udp", "ip": "203.0.113.7", "port": 61234, "kind": "public"},
    {"protocol": "udp", "ip": "192.168.1.20", "port": 8090, "kind": "local"},
    {"protocol": "tcp", "ip": "192.168.1.20", "port": 8090, "kind": "local"}
  ],
  "server_time": 1765800000,
  "clock_synchronized": true,
  "via_tunnel": false
}
```

Disabled: `{"version": 1, "enabled": false, "reason": "<sentence>"}` and nothing else (no gate
key, no fingerprint). The reason says how to turn it on, or why it cannot be.

- `candidates`: put into the answer in this order (public UDP, local UDP, public TCP, local
  TCP). The public `ip:port` is what NAT discovery observed for the WebRTC socket (the
  external port may differ from `udp_port`) or a mapping or a configured `public_address`.
  It may be empty when nothing is known yet: the record then only works on the LAN/VPN.
- `tcp_port` is `null` when ICE-TCP is off.
- `server_time` (Unix seconds) and `clock_synchronized`: see "Clocks".
- `via_tunnel`: the request came through the tunnel.
- The `gate_key` is not a password and does not authenticate: it only lets the dial through
  the gate (see Security). Store it with the record (IndexedDB; a non-extractable HMAC
  `CryptoKey` is best).

**When to fetch:** on the LAN/VPN after login, and again through the tunnel after login
there. Keep the newest record. If the home IP changes and the stored public address no
longer answers, the owner opens the page over the VPN/LAN once more (no push mechanism).

## Dialling (browser side)

1. `pc = new RTCPeerConnection({ iceServers: [] })` (no STUN/TURN; the browser's own
   candidates are not needed by the server).
2. Before the offer, create the channels, negotiated (no DCEP round trip):
   `api = pc.createDataChannel("api", {negotiated: true, id: 1})`,
   `control = pc.createDataChannel("control", {negotiated: true, id: 2})`,
   `mjpeg = pc.createDataChannel("mjpeg", {negotiated: true, id: 3})`, all ordered and
   reliable on the browser's side (the defaults; see "mjpeg channel" for the server's side),
   `binaryType = "arraybuffer"`. Do not create other channels (unknown ids are ignored by the
   server). `mjpeg` is optional: a page without it works as before.
3. `offer = await pc.createOffer(); await pc.setLocalDescription(offer)`. From
   `pc.localDescription.sdp` read: the first `a=ice-ufrag:` value (the browser ufrag), the
   first `a=fingerprint:sha-256 ` value (32 bytes; any case), the `a=mid:` of the
   `m=application` section (the only section). Waiting for ICE gathering is not needed.
4. `t` = Unix seconds (u32), corrected by the stored clock offset (see "Clocks").
5. Tag: `HMAC-SHA256(gate_key, M)`, first 16 bytes, where
   `M = "unkvm dial v1" || 0x00 || fingerprint (32 bytes) || t (u32 big-endian) || browser ufrag (UTF-8)`.
6. Server ufrag (79 characters):

   ```text
   "uk1+" + B64(fingerprint) + "+" + hex8(t) + "+" + B64(tag)
   ```

   `B64` is standard base64 (`A-Z a-z 0-9 + /`) **without** `=` padding (43 characters for
   32 bytes, 22 for 16); `hex8` is 8 lowercase hex digits. All characters are ICE chars
   (RFC 8839). Byte offsets: prefix 0-3, fingerprint 4-46, `+` 47, time 48-55, `+` 56, tag 57-78.
7. Apply the answer, `await pc.setRemoteDescription({type: "answer", sdp})`, with CRLF line
   ends and a final CRLF:

   ```text
   v=0
   o=- 0 0 IN IP4 0.0.0.0
   s=-
   t=0 0
   a=group:BUNDLE <mid>
   a=ice-lite
   m=application 9 UDP/DTLS/SCTP webrtc-datachannel
   c=IN IP4 0.0.0.0
   a=mid:<mid>
   a=ice-ufrag:<server ufrag>
   a=ice-pwd:<server ufrag>
   a=fingerprint:sha-256 <dtls_fingerprint from the record>
   a=setup:passive
   a=sctp-port:5000
   a=max-message-size:65536
   a=candidate:<n> 1 udp <prio> <ip> <port> typ host
   a=candidate:<n> 1 tcp <prio> <ip> <port> typ host tcptype passive
   a=end-of-candidates
   ```

   The ICE password is the ufrag itself. One candidate line per record candidate, `n` = 1,
   2, ... in record order; priority for the i-th (0-based) candidate:
   UDP `(126 << 24) | ((65535 - i) << 8) | 255`, TCP `(90 << 24) | ((65535 - i) << 8) | 255`.
   `src/remote/sdp.rs` (`server_answer`) is the reference. The fingerprint pin is what makes
   the connection fail against anybody but this device.
8. Wait for `api` and `control` to be `open` (15 s is a sensible limit). A wrong key, a stale record, an
   unreachable address and a refused dial all look the same: nothing happens (the server
   never answers a dial it does not accept). On failure: say so, and offer to refresh the
   record on the LAN/VPN.
9. Log in through `api` (below), then use `api`, `control` and `mjpeg`. To end: `pc.close()`.

A re-dial (network change, laptop sleep) is a new `RTCPeerConnection` with a new offer, a new
`t` and so a new ufrag; it needs a new login (the old tunnel's login ended with it): with a
resume token (below) no password is needed.

### What the server does

A datagram on the WebRTC port that no video session and no tunnel accepts:

- STUN success or error **response** (class 2 or 3): to the raw seam (NAT discovery), never
  answered.
- STUN binding **request** whose USERNAME is `<server ufrag>:<browser ufrag>` with the `uk1+`
  prefix: checked in this order: layout (length 79, separators, canonical base64, lowercase
  hex; browser ufrag 4-256 ICE chars), per-source-IP rate, tag (constant-time compare), time
  window (when the clock is synchronised), replay. Passing all and fitting the limits makes a
  tunnel: an ICE-lite str0m `Rtc` with local ICE ufrag and password = the server ufrag, the
  derived DTLS certificate, the offer rebuilt from the username (below) so that str0m checks
  the browser's DTLS certificate against the fingerprint in the username, and the three
  negotiated channels. The request is then handled by that `Rtc` (which answers it).
- The same with the `ul1+` prefix: a helper instance's dial (docs/link.md), tagged with the
  link secret, admitted with `link.accept` even while remote access is off, into a slot of its
  own; its dial time is not checked. With remote access off, `uk1+` requests are dropped as
  foreign packets.
- Anything else: dropped, no reply, no log line per packet (a summary of gate drops by reason
  is logged once a minute at most).

The rebuilt offer (`sdp::browser_offer`; MESSAGE-INTEGRITY of the browser's requests is keyed
with the server ufrag, which str0m checks):

```text
v=0 / o=- 0 0 IN IP4 0.0.0.0 / s=- / t=0 0 / a=group:BUNDLE 0
m=application 9 UDP/DTLS/SCTP webrtc-datachannel
c=IN IP4 0.0.0.0 / a=mid:0
a=ice-ufrag:<browser ufrag> / a=ice-pwd:unkvmBrowserPwdUnused0000
a=fingerprint:sha-256 <browser fingerprint> / a=setup:active
a=sctp-port:5000 / a=max-message-size:65536
```

The browser's ICE password is never needed (the server is ICE-lite and sends no checks), so
it is not in the username.

### Browser limits (RFC 8839, libwebrtc)

The server ufrag is 79 characters, the password the same string. RFC 8839 allows 4-256 ICE
chars for `ice-ufrag` and 22-256 for `ice-pwd`; libwebrtc (Chrome, Edge, Safari) validates
exactly these bounds and the ICE-char set when applying a description. STUN USERNAME is
limited to 513 bytes (79 + 1 + browser ufrag). Firefox's SDP parser accepts any token. The
same technique works with ufrags up to 233 characters in Chrome and Safari.
**Tried with a real browser** (headless Chromium 147 on aarch64, the real server on this
host, a dial to its own addresses, December 2026): Chromium accepted the 79-character ufrag and
password and the synthesized ICE-lite answer, the negotiated channels opened in about 60 ms,
and login, the record refresh, Settings calls and the control ping/pong worked through the
tunnel; with the HTTPS origin refusing connections the page loaded from the service worker and
dialled. With resume tokens (same setup, NAT on with `port_mapping` and `stun` off): after a
direct login the token was stored; with the origin refusing connections the next dial resumed
the login without the password form; logout deleted the token and the following dial asked for
the password. "Lowest latency" over the `mjpeg` channel (same setup, test-pattern video
1280x720 at 30 fps, ~35 KB pictures, mock HID): after the resumed dial the page showed pictures
within 0.6 s, decoded 30.0 pictures/s at 8.4 Mbit/s on the channel, the server measured capture
to sent ~12 ms and ack round trip (including the browser's decode) ~13-18 ms median; Settings
showed "data channel" and "Lowest latency (remote data channel)"; a 300 kbit/s cap gave 1.3
pictures/s at 330 kbit/s with the skipped pictures counted in `dropped_cap`; no switch to
H.264; the tunnel's end released the viewer. Not tried: Safari, Firefox, a real NAT, cellular,
ICE-TCP, H.264 video over a tunnel (that Chromium build has no H.264 decoder; the offer did
reach the device through `api`) and the switch to H.264 on a slow link.
Before that, the in-process tests use str0m on both sides
(`remote::feasibility`, `remote::tests`), which showed that str0m accepts the long ufrag,
the synthesized answer (as the offerer) and the rebuilt offer (as the ICE-lite answerer), that
negotiated channels open on both sides without DCEP, and that a wrong fingerprint fails DTLS
(`remote fingerprint no match`).

## Clocks

The Pi has no RTC: before NTP it runs at a fixed old date. The server asks the kernel
(`adjtimex`, `STA_UNSYNC`/`TIME_ERROR`):

- synchronised (or unknown): `|server time - t|` must be at most **300 s**;
- not synchronised: `t` is not checked (logged once); only the replay cache refuses repeats.

Browser: when fetching the record, store `offset = server_time - Date.now()/1000` unless
`clock_synchronized` is `false` (`true` or `null`, unknown: the server checks `t` against its
clock, so the offset matters; `false`: `t` is not checked, store 0); dial with
`t = Date.now()/1000 + offset`. (Without the offset a
browser clock more than 5 minutes off makes every dial fail silently.)

Replay cache: the tags of accepted dials, kept 15 minutes, at most 512 (only accepted dials
enter it, so only gate-key holders can fill it). While a tunnel lives its own packets (and
STUN retransmissions of the same username from other browser addresses) go to the tunnel and
never reach the gate. After a restart the cache is empty: with an unsynchronised clock an
old dial passes the gate again, but cannot complete DTLS without the browser's certificate
key (see Security).

## api channel (id 1)

Binary messages, one frame each, at most 65536 bytes (the negotiated max-message-size):

```text
type u8 | flags u8 | id u32 big-endian | payload
```

| type | name | direction | payload |
|---|---|---|---|
| 0x01 | REQ | browser to server | JSON request head, at most 16 KiB |
| 0x02 | BODY | both | body bytes (server sends at most 16 KiB per frame; browser should too) |
| 0x03 | RES | server to browser | JSON response head |
| 0x04 | RESET | both | JSON `{"code","error"}` from the server; anything (ignored) from the browser |

Flag `0x01` END: the last frame of this direction of the request. `id`: chosen by the browser,
unique among its requests in flight; may be reused once the response's END arrived.

- **Request:** `REQ` with `{"method": "POST", "path": "/api/login?x=1", "headers": [["Content-Type", "application/json"]]}`.
  With END set there is no body; otherwise `BODY` frames follow, the last with END. The
  server collects the whole body (at most **1 MiB** per request, 2 MiB being collected per
  tunnel) and then runs the route. `path` must start with `/` (path and query only).
- **Headers the server ignores:** `Cookie`, `Host`, `Origin`, `Connection`, `Upgrade`,
  `Keep-Alive`, `Transfer-Encoding`, `TE`, `Trailer`, `Content-Length` (set from the body),
  `Proxy-Authorization`, `Sec-WebSocket-*`. The server sets `Host: unkvm.tunnel`, adds the
  tunnel's session cookie, and gives the route the tunnel's real source address (the login
  limiter's key).
- **Response:** `RES` `{"status": 200, "headers": [["content-type", "application/json"], ...]}`
  (never END), then one or more `BODY` frames, the last with END (possibly empty). Response
  `Set-Cookie` headers are removed (see Login).
- **Cancel:** the browser sends `RESET` with the request's id; the route is aborted (a paste
  stops, keys are released).
- **Errors** (`RESET` from the server, nothing else follows for that id): `bad_request` (bad
  head, id in use, bad method/path/header), `busy` (more than **8** requests in flight on this
  tunnel), `too_large` (body over the limit), `internal` (the response body failed).
  Everything else is an ordinary HTTP status in `RES` (401 without login, 429 rate limited, ...).
- **WebSocket routes** (`/api/control`, `/api/video/mjpeg`) do not work through `api` (no
  upgrade); use the `control` and `mjpeg` channels.
- Flow control: the server's sends wait while more than 256 KiB of this tunnel are queued or
  in SCTP's buffer; SCTP's own window paces the browser. A browser that sends more than
  1 MiB the server has not processed yet loses the tunnel.

### Login

Exactly as on the LAN, through `api`: `POST /api/login` `{"password": "..."}` gives `200
{"ok": true}` (or 401, 429 with `Retry-After`). The session token in the response's
`Set-Cookie` is **kept by the tunnel** (a per-tunnel cookie jar) and added to every later
request on this tunnel; it never reaches the page, and a `Cookie` header from the page is
ignored. `POST /api/logout` ends it; `GET /api/session` checks it. The same session idle
timeout applies (`auth.session_idle_timeout_secs`); a resealed token in a later response
(the sliding timeout) replaces the jar's token without ending the login. When the tunnel ends (closed, ICE lost,
idle), its login session is ended too, which also ends a video session the page opened under
it. A logged-in tunnel is not evicted by a newer dial (see Limits).

### Resuming a login

So that the owner does not type the password at every re-dial. Requires dial-in to be on and
`[remote] resume_days` > 0 (default 30; changeable at run time, see "Switching at run time").

**Get a token** (logged in; through the tunnel or direct HTTPS on the LAN):
`POST /api/remote/resume-token`, no body.

- `200 {"token": "ukr1.<87 characters>", "id": "<32 lowercase hex>", "expires": <unix s>}`
- `404 {"error": "resume_disabled"}`, `503 {"error": "clock_unsynchronized"}`, `401` (no login).

Store `token` with the endpoint record (IndexedDB), with `id`. It is a secret like a password.

**Resume** (no login needed; the first request on a new tunnel, or direct HTTPS):
`POST /api/remote/resume` with `Content-Type: application/json` and
`{"token": "ukr1...."}` in the body (never in the URL: query strings are ignored).

| Answer | Meaning | Browser |
|---|---|---|
| `200 {"ok": true, "token": ..., "id": ..., "expires": ...}` | logged in (the session cookie stays in the tunnel, as for `/api/login`) | replace the stored token with the new one (sliding renewal; the old one keeps working until it expires) |
| `401 {"error": "invalid_token"}` | not this device's, tampered, or the password or TLS key changed | drop the token, show the password form |
| `401 {"error": "expired"}` | past `expires` (or past `issued + resume_days` if that was lowered) | drop it, password form |
| `401 {"error": "revoked"}` | revoked this run (below) | drop it, password form |
| `429` with `Retry-After` | too many failed attempts from this address | wait, or password form (same lockout) |
| `503 {"error": "clock_unsynchronized"}` | the device clock is not synchronised (no NTP yet): expiry cannot be judged | **keep** the token, show the password form; retry resume on the next dial |
| `404 {"error": "resume_disabled"}` | `resume_days = 0` or dial-in off | keep or drop; password form |
| `403 {"error": "setup_required"}` | no password set | |

Every refusal body carries the code twice, `{"error": "<code>", "code": "<code>"}` (429 is
the login limiter's `{"error": "..."}` with `Retry-After`). The `200` body may lack `token`
(if issuing failed); keep the old one then.

**Revoke** (logged in): `POST /api/remote/revoke-resume`.

- `{"token": "ukr1...."}` or `{"id": "<32 hex>"}`: block that one token (a token must carry
  this device's signature, any age). On logout the page sends its own token here, then
  deletes it locally (`POST /api/logout` alone does not touch tokens).
- empty body, `{}` or `{"all": true}`: "sign out everywhere": every token issued until now
  stops working. Any other body is `400`, never "all".
- `200 {"ok": true, "revoked": "id" | "all"}`, `400 {"error": "bad id" | "bad token" | "bad body"}`,
  `404 {"error": "resume_disabled", "code": "resume_disabled"}`.
- **Only until the server restarts** (nothing is written to disk on a read-only root). The
  durable way to revoke every token is a new password (`unkvm passwd`, then restart). Login
  sessions already open are not ended by a revocation.

**Format** (`src/remote/resume.rs`), opaque to the browser:
`"ukr1." + B64(1 | id 16 bytes | issued ms u64 BE | expires ms u64 BE | HMAC 32 bytes)`, B64 as
in the ufrag (standard alphabet, no padding). The HMAC-SHA256 covers
`"unkvm resume token v1" || 0x00 || the 33 bytes before it`; its key is
HKDF-SHA256(salt `unkvm remote resume v1`, IKM = resume root || u32 BE length || password
record, info `unkvm remote resume token key`): the stored argon2 PHC string of the password
is fed to the KDF in memory only. A new password (even the same one hashed again) or a new
TLS key invalidates every token without any state. The server checks, in order: the rate
limit (429 while locked out); the layout and HMAC (constant-time) -> `invalid_token`; the
clock -> `clock_unsynchronized`; expiry (and an issue time more than 5 min in the future) ->
`expired`; the revocation time and blocked ids -> `revoked`. `invalid_token`, `expired` and
`revoked` count as failed login attempts in the password limiter, keyed on the real source
address (the tunnel's UDP peer); 5 free, then 30 s doubling to 15 min, shared with
`/api/login`. A success clears the address's record, as a correct password does. Tokens are
never logged (only "login resumed from <ip>" / "refused resume from <ip>: <code>").

**Clock:** without a synchronised clock (the Pi has no RTC and starts at an old date until
NTP) expiry and revocation times mean nothing, so resume is refused with
`clock_unsynchronized` (not counted as a failure) and no tokens are issued; the password
works as always. A clock that reports synchronised but is wrong is trusted.

## control channel (id 2)

The control protocol of the LAN page unchanged: client messages as
binary messages (one per message, max 4096 bytes), server messages as text (JSON) messages.

- The loop starts with the **first message after login** (send a ping, type 7). The server
  then sends the usual initial messages (`hid`, `hid_stats`, `video`, `clients`,
  `input_stats`) followed by the pong.
- Without a login (or after it ended) any message is answered with
  `{"type": "error", "code": "login_required", "error": "..."}` and not processed. Log in and
  send again.
- When the login ends (logout, idle timeout) or the tunnel closes, every key and button this
  client held is released, as for a closed WebSocket.

## Video for a remote viewer

The page opens its normal second `RTCPeerConnection` for H.264 exactly as on the LAN,
but sends the offer through `api`:
`POST /api/webrtc/offer` with `{"type": "offer", "sdp": ..., "client_id": ...}`, then
`.../playing`, `.../keyframe` and `DELETE` the same way. The answer's candidates include the
host addresses, `webrtc.external_addresses`, and every public UDP address in the record
(NAT discovery and `remote.public_address`): the server adds them to every answer. Use
`iceServers: []` here too.

Caveat: the video connection is a second 5-tuple. The server is ICE-lite and never sends
first, so a NAT on the device's side that filters by remote address *and port*
(port-restricted) may drop the browser's checks to the video connection even though the
tunnel works. It works through a port mapping (UPnP/NAT-PMP/PCP or manual forward, no
filtering) and through NATs with endpoint-independent filtering. If it fails, "Lowest latency"
(the `mjpeg` channel, inside the tunnel) still shows the screen; the page offers it on the "Cannot reach the device for
video" and "No picture" messages.

## mjpeg channel (id 3)

The "Lowest latency" MJPEG pictures through
the tunnel: the same messages, caps, stats and viewer limit as the WebSocket
`/api/video/mjpeg`, cut into chunks. Code: `src/remote/service.rs` (`on_mjpeg`, `ChannelIo`),
`src/web/mjpeg.rs` (`serve`, shared with the WebSocket), `src/webrtc/tunnel.rs` (chunking and
the send buffer), `src/remote/chunk.rs`; browser `web/src/lib/remote/mjpegchannel.ts`,
`mjpegchunk.ts`.

**Channel.** Negotiated, id 3, label `mjpeg`. Each side's `ordered` flag only governs what that
side sends (SCTP marks every DATA chunk ordered or unordered; receivers deliver either):

- the server sends **unordered and reliable**. Unordered: a lost packet delays only the picture
  it belongs to; a newer picture whose chunks all arrived is delivered at once instead of waiting
  behind the retransmission (no head-of-line blocking between pictures). Reliable: every picture
  that was started is completed, so the last picture of a screen that then goes still always
  arrives (with partial reliability, `maxRetransmits`/`maxPacketLifeTime`, one lost packet of
  ~85 would lose a 100 KB picture: at 1% loss more than half of them, and a still screen could
  stay wrong until the 4 s refresh). Stale data cannot pile up anyway: the server bounds what is
  in flight (below), so retransmissions concern at most a picture or two.
- the browser sends **ordered and reliable** (the default): its few text messages (start,
  caps, acks, stop) keep their order.

**Chunks (server to browser, binary).** One MJPEG message (the 32-byte picture header of the
WebSocket protocol followed by the JPEG; a keepalive is the header alone) is cut into messages
of at most **16 KiB** (16384 bytes), each starting with a 12-byte header, little-endian like the
picture header:

```text
seq u32 | index u16 | count u16 | total u32 | payload
```

`seq` is the picture header's `seq`; `total` the length of the whole message; chunk `index`
(0 to `count - 1`) carries bytes `[index * 16372, ...)` of it. 16 KiB is what every WebRTC
implementation sends and receives without trouble; larger messages would save little (the SCTP
packets are ~1200 bytes either way) and need max-message-size agreement (Safari and Firefox
have had limits of 64 KiB and below). A 720p picture of 60-200 KB is 4-13 chunks.
`seq` carries on across streams on one tunnel (a new stream starts after the last seq sent),
so late chunks of a stopped stream are recognised as old.

**Reassembly (browser).** Chunks may come in any order and a newer picture may complete before
an older one. Keep up to **4** pictures in progress (a fifth ends the oldest); ignore chunks of
a seq at or before the last one completed or given up (serial-number order, seq wraps); ignore
a duplicate index; give up a picture whose chunks disagree on `count` or `total`, whose `count`
is 0 or over 1024, whose `index` is not below `count`, whose `total` is over 4 MiB + 256, or
whose payload would exceed `total` or ends short of it. A completed picture ends every older
one still in progress. Every picture given up or ended is **acked at once** (`{"ack": seq}`) so
the server's window does not wait for it; a completed one is acked after decoding, as on the
WebSocket. `src/remote/vectors.json` (`mjpeg_chunks`, `mjpeg_reassembly`) pins the cutting and
these rules for the server's reference code and the page.

**Browser to server, text JSON:**

- `{"start": true}`: begin a stream (requires the tunnel's login; it may carry `max_fps` and
  `max_kbps` too). A start while a stream runs replaces it. Refusals come back as
  `{"type": "error", "code", "error"}`: `login_required`, `off`
  (`video.mjpeg_passthrough = false`), `no_pipeline`, `unavailable` (the source has no JPEG
  frames), `busy` (the MJPEG viewer limit, shared with WebSocket viewers: `webrtc.max_sessions`).
- `{"stop": true}`: end it (the page does this when it leaves the mode). Nothing is sent back.
- `{"ack": seq}`, `{"max_fps": N}`, `{"max_kbps": N}`: as on the WebSocket (same limits, same
  4 s minimum refresh). Messages before a start, or after the stream ended, are ignored.

**Server to browser, text JSON:** the stats message once a second, the same as on the WebSocket
with `"transport": "datachannel"` (`dropped_backpressure` counts pictures skipped because the
channel was behind); `{"type": "stopped"}` when the server ended the stream (logout, idle
timeout, the pipeline gone, no ack for 30 s); the errors above.

**Flow control: drop at the source, send the newest.**

- Window: at most **4** messages wait for their ack (one on a WebSocket, where the ack round trip
  is short). More than one keeps the link busy across a round trip; the send buffer bounds the
  delay.
- Send buffer: the next picture is handed to the engine only while the channel's **backlog**,
  bytes of held pictures not yet written into SCTP plus the channel's SCTP buffered amount
  (str0m's `Channel::buffered_amount()`, which counts data until the browser's SACK, so it
  includes what is in flight), is at most **64 KiB** (`MJPEG_LOW_WATER`). Otherwise pictures are
  skipped at the source (counted in `dropped` and `dropped_backpressure`) and the newest goes
  when there is room; the engine signals that (a `Notify` permit) when the backlog falls to the
  mark. So at most about one picture plus 64 KiB is ever queued for a viewer, whatever the link
  does: with a stalled link the pictures stay in the tap and are replaced, nothing grows.
- Engine side: the engine thread holds the pictures (the tap's buffer, shared by reference
  count, never copied whole) and writes their chunks into SCTP one at a time (one reused scratch
  buffer) while the channel holds less than **128 KiB** (`MJPEG_PUMP_WINDOW`), after `api` and
  `control` messages, so input waits behind at most that much video. Each tunnel's SCTP send
  buffer is 512 KiB (str0m's default of 128 KiB is shared by all channels), so pictures cannot
  starve `api`/`control` writes. At most 8 messages are held per tunnel (the window keeps it at
  4); `api` flow control does not count the `mjpeg` buffer.
- Throughput is therefore about 64-128 KiB per round trip: 40-80 Mbit/s at 10 ms, 5-10 Mbit/s
  at 100 ms. A higher-latency link gets fewer pictures, not more delay.
- All channels share one SCTP association and its congestion window: on a link that cannot
  carry the pictures, input messages wait behind up to 128 KiB of chunks. Set `max_kbps` below
  the home upload rate; the page switches to H.264 by itself when far too little gets through.

**Ends** on `{"stop": true}`, a new start, logout or the login's idle timeout (`stopped` is
sent), the tunnel's end (its queue closes), the pipeline going away, or 30 s without an ack.
The viewer's place in the MJPEG limit and the JPEG subscription are released at once; pictures
held by the engine are dropped with the tunnel.

**Cost on the device** (`remote::tests::mjpeg_tunnel_throughput`, `cargo test --release --
--ignored mjpeg_tunnel_throughput --nocapture`; release build, loopback on a Raspberry Pi 5,
the str0m test browser on the same machine, December 2026): 720p pictures of 62 KB went at
96 Mbit/s with the engine thread at 16% of a core, about 13-16 ms of engine CPU per MB sent
(0.8-1.3 ms per picture); a 20 Mbit/s cap: 40 pictures/s, 4%. The engine thread does the DTLS
encryption and SCTP work for every picture, beside the H.264 sessions; a slow viewer costs
nothing extra (pictures are skipped before they reach the engine), a fast one costs CPU in
proportion to the bytes. **Estimate, not measured:** a Pi Zero 2 W (Cortex-A53 at 1 GHz, no
AES instructions, so DTLS's AES-GCM runs in software) needs perhaps 5-8 times that, 70-130 ms
per MB: 720p at 2.5 MB/s would take a quarter of a core or more, on top of capture. Cap it with
`max_kbps` there.

## Limits (Pi Zero 2 W)

| Limit | Value |
|---|---|
| Tunnels at once | 2 |
| Tunnels not open yet (handshaking) | 2 |
| At the limit | the oldest tunnel without a login is closed for the new dial; if all are logged in, the dial is dropped (the browser's retransmissions get in once one ends) |
| Handshake (first request to both channels open) | 10 s |
| Idle (no packet from the browser; browsers send ICE consent checks every ~5 s) | 15 s |
| Dial attempts per source IP (well-formed usernames) | 20 per minute |
| Accepted tags remembered | 15 min, 512 |
| Time window | +-300 s (synchronised clock only) |
| Requests in flight per tunnel | 8 |
| Request body | 1 MiB (2 MiB being collected per tunnel) |
| Request head | 16 KiB |
| Channel message | 65536 bytes (max-message-size) |
| Server body chunk | 16 KiB |
| Outbound queued per tunnel (then sends wait) | 256 KiB plus one message |
| Inbound not yet processed (then the tunnel ends) | 1 MiB |
| Events from the engine to the tunnel task | 256 messages (then the tunnel ends) |
| `mjpeg` chunk | 16 KiB (12-byte header) |
| `mjpeg` unacked messages | 4 |
| `mjpeg` backlog before pictures are skipped | 64 KiB (plus the picture being sent) |
| `mjpeg` bytes in SCTP's buffer | 128 KiB (plus one chunk) |
| `mjpeg` messages held by the engine | 8 (4 in practice) |
| SCTP send buffer per tunnel | 512 KiB |
| MJPEG viewers (WebSocket and channel together) | `webrtc.max_sessions` (4) |

A tunnel's end removes its `Rtc`, its TCP connection (ICE-TCP), its queued data and held
pictures, its request tasks, its control loop (keys released), its MJPEG viewer and its login
session.

## ICE-TCP

A dial over ICE-TCP (the record's TCP candidates, RFC 4571 framing on `webrtc.tcp_port`)
takes the same path: the first framed STUN request on a new connection goes through the gate,
and the connection is bound to its tunnel. Implemented but **not covered by an automated
test** (the test dialer speaks UDP only). The NAT module would have to map the TCP port for
public TCP candidates. A configured `public_address` without a port is taken as a forward of
both WebRTC ports as they are (UDP on `udp_port`, TCP on `tcp_port`); with a port ("ip:port") it
is the external UDP port, and a TCP candidate on that same port is added only when `tcp_port`
equals `udp_port` (one forwarding rule for both protocols); otherwise the TCP forward's port is
unknown and no public TCP candidate is given.

## Seam for NAT discovery (`src/nat/`)

Two interfaces, so the NAT module can be wired in without touching `src/webrtc/`:

1. **Public addresses**: `crate::remote::public::PublicAddrs` (in `AppState::public_addrs`,
   created in `AppState::start` and shared with the WebRTC engine).
   `set(source: &str, addrs: Vec<(SocketAddr, Proto)>)` replaces that source's entries (empty
   list withdraws them); sources such as `"stun"`, `"upnp"`, `"nat-pmp"`, `"pcp"`; `"config"`
   is used for `remote.public_address`. `get()`, `udp()`, `subscribe()` read. The STUN-observed
   `ip:port` **of the WebRTC socket** belongs here (the external port may differ from
   `udp_port`).
2. **Raw UDP on the WebRTC socket**: `WebRtc::raw_udp() -> Option<RawUdp>` (call once; a second
   call replaces the receiver).
   - `RawUdp::send(from: Option<IpAddr>, to: SocketAddr, data: Vec<u8>) -> bool`: sends one
     datagram from the WebRTC UDP port (`from`: which local address; `None`: the one the
     kernel routes `to` from, else any non-loopback socket of the same family). At most 32
     waiting and 1500 bytes each; false when dropped. Nothing reports a failed send.
   - `RawUdp::rx: tokio::sync::mpsc::Receiver<RawDatagram>`: every STUN success or error
     response (class 2 or 3, magic cookie) arriving on any WebRTC UDP socket, as
     `RawDatagram { local, remote, data }`. Bounded at 32; more are dropped. STUN requests
     (dial-ins, scans) are never passed on, and nothing is ever answered on behalf of the seam.
   - `RawUdp::udp_port`.

   Wiring (after both branches are merged), e.g. in `main.rs` after `AppState::start`:
   `let raw = state.webrtc.as_ref().and_then(|w| w.raw_udp());` and give the NAT module
   `raw` and `state.public_addrs.clone()`. Its periodic binding requests through the seam keep
   the router's mapping of the WebRTC port alive and tell the public `ip:port`.

## Security

**Authentication is the password**, exactly as on the LAN: through the tunnel every route
goes through the same guard, `POST /api/login` with the same argon2 check and the same rate
limiter (keyed on the tunnel's real source address), the same session store and idle timeout.
There is no pairing, no per-device key and no device list (owner's decision).

**Resume tokens** are bearer credentials equal in power to a login: whoever has one (a stolen
unlocked device, a copied browser profile) can log in until it expires, is revoked, or the
password changes, the same exposure as a long-lived login cookie. They are kept by the page
(IndexedDB), so a script injected into the page could read them, unlike the session cookie
kept in the tunnel. Mitigations: lifetime `resume_days` (0 turns them off), "sign out
everywhere" (until restart), a new password (permanent), the shared rate limit (a guessed or
forged token is a failed login). Tokens are only accepted in a JSON body, never logged.

**The gate key is not authentication.** It is handed to every logged-in browser and only
lets a dial through the gate. Its purposes: the port stays silent to scanners (no answer
without a valid tag: nothing to fingerprint, no amplification), and the CPU and memory of the
Pi are spent only on dials from browsers that once logged in. Someone holding it (a former
session, a stolen record) can create tunnels and try passwords at the login rate limit, the
same as on the LAN. It changes only with the TLS key.

**DTLS pinning protects against impersonation.** The browser pins the device's DTLS
fingerprint from a record fetched over an authenticated HTTPS session; DTLS fails against
anybody else, so a man in the middle (or a new owner of the public IP) gets nothing, not even
the password. The device pins the browser's certificate fingerprint carried (and covered by
the tag) in the username, so a captured username cannot be completed by anyone without the
browser's private key. The HTTPS certificate itself is usually self-signed: the record is as
trustworthy as the first LAN/VPN connection (trust on first use).

**What an on-path observer sees** (WebRTC hides none of this): both public `ip:port`s; the
server ufrag in clear in every STUN request (browser certificate fingerprint, dial time, tag,
not the gate key) and the browser ufrag; that it is unkvm (`uk1+` prefix); in DTLS 1.2 the
device's certificate (its fingerprint identifies the device across networks; it is not
secret); timing and volume of the traffic (input bursts, video). Everything above DTLS
(requests, password, session token, input, video) is encrypted. Since the ICE password equals
the ufrag, an on-path attacker can forge STUN messages for the connection and disrupt it (any
on-path attacker can drop packets anyway) but cannot inject data.

**Replays** of a captured dial: refused by the replay cache (and the time window when the
clock is synchronised). Even when accepted (after a restart with an unsynchronised clock),
DTLS cannot complete without the browser's key; the tunnel ends at the handshake timeout.

**Denial of service:** dials with no valid tag cost one HMAC (after a cheap layout check and
the per-IP rate); tunnels, handshakes and queues are capped (Limits). A gate-key holder can
keep the two tunnel slots busy with tunnels that never log in; they are the first to be
evicted by any newer dial, and a logged-in tunnel is never evicted.

**Not logged:** the gate key, session tokens, resume tokens, passwords. The DTLS fingerprint is logged (it is
public).
