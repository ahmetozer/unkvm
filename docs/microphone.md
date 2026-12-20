# Microphone (viewer to target)

The viewer's microphone reaches the target computer as a **USB microphone**: the target sees
an audio input device named after the gadget ("unkvm Composite Device", interface "unkvm
Microphone") and records from it like from any USB microphone. The opposite direction (target
sound in the browser) is [audio.md](audio.md).

The microphone is **off by default** and after every reload of the page. The microphone button
in the toolbar (or Settings > Sound) turns it on; the browser asks for permission the first
time. The button is red while the microphone is live.

## Path

```
browser mic -> getUserMedia (echo cancellation, noise suppression, AGC: Settings > Sound; mono)
  -> Opus on the page's audio transceiver (sendrecv) -> WebRTC engine (the session holding the mic)
  -> local:  Opus decoder -> jitter buffer -> ALSA playback on the gadget's UAC2 card
  -> helper: link channel 3 (Opus unchanged) -> the helper's decoder -> jitter buffer -> its UAC2 card
  -> USB isochronous IN -> the target's audio input
```

### Browser

- The audio transceiver is created `sendrecv` with no track (H.264 mode: in the video's
  PeerConnection; "Lowest latency" mode: in the small audio-only PeerConnection, which now runs
  while sound **or** the microphone is on). Turning the microphone on is
  `sender.replaceTrack(track)` plus `POST /api/webrtc/session/{id}/mic {"on":true}`; off is
  `replaceTrack(null)` and `{"on":false}`. No renegotiation either way.
- `getUserMedia({audio: {echoCancellation, noiseSuppression, autoGainControl, channelCount: 1}})`.
  The three switches are settings in Settings > Sound > microphone, remembered per browser
  (`localStorage` key `unkvm.mic`). Defaults: **echo cancellation on, automatic level on, noise
  suppression off**. Changing one while the microphone is live calls `track.applyConstraints`;
  if the browser refuses, the capture restarts with the new constraints and the new track goes to
  the same sender with `replaceTrack` (no renegotiation). The panel shows what `track.getSettings()`
  reports, because a browser may ignore a switch.
- **Why noise suppression is off by default (the echo loop).** With the target's sound on, it
  plays from the browser's speaker into its microphone: target sound -> speaker -> microphone ->
  target. Browser noise suppression and echo cancellation then pump on that loop and can mute the
  voice for long stretches. Measured on the device: per-10 s peaks of -1.6 to -6 dBFS while the
  target was silent, -35 to -44 dBFS while it played at -2 to -6 dBFS. Echo cancellation stays on
  (it helps on speakers); the best cure is headphones, or sound off. The page shows "Use
  headphones, or mute sound, to avoid echo." while the microphone is live and the target's sound
  is on.
- States shown on the button and in Settings > Sound: off, asking for permission, live,
  blocked (permission refused), no microphone (the browser has none, or no secure context),
  no destination (`[functions] microphone` is off, the USB helper is not connected or offers no
  microphone; packets are then dropped and counted as `drops.no_destination`, nothing is sent to
  a helper that does not offer the microphone). Live with "the target is not recording from it"
  when the host does not read the device. "Microphone on (not sent)" with the device's reason
  when it refused the microphone for this connection (see below).
- A session that cannot carry the microphone (no audio section, or a receive-only one) is
  refused (`409`) and does not take it from the session holding it.
- One session holds the microphone at a time: the newest one that turned it on.

### Server

- The engine forwards Opus payloads of the audio section (`Event::MediaData`) of a session
  whose page said `mic on` to the microphone router (`src/mic/mod.rs`). Empty payloads
  (padding) are dropped.
- **Where Opus is decoded: where it is played.** With `[functions] microphone = "helper"` the
  primary forwards the packets unchanged over the link's `mic` channel (3, unordered, no
  retransmissions: a late packet is useless), only while the helper is connected and offers the
  microphone. SCTP sends unordered data first, so the channel is kept small: at most 3 KiB in
  SCTP plus 1 KiB waiting; beyond that the oldest packets are dropped (`drops.link_backlog`), and
  keyboard and mouse never wait behind more than that after a link stall. 30-60 kbit/s instead of 768 kbit/s of PCM, no
  decoder on the primary (often the busier machine: capture, encode), and loss concealment runs
  where the loss is seen. Decoding a 20 ms mono frame is cheaper than encoding one (see
  audio.md for encode figures).
- **Jitter buffer** (`src/mic/playout.rs`): decoded samples wait in a FIFO; playback starts
  once the FIFO holds the target (`microphone.latency_ms` minus the device's two 10 ms
  periods: 30 ms by default). A packet before the expected RTP time is dropped (late or
  duplicate), also when it is seconds late (a straggler after a stall), unless its RTP sequence
  number is newer than the last one played (the sender started a new stream) or three such very
  late packets come in a row (another sender); a gap of up to 100 ms is filled by Opus loss concealment; a larger jump (the
  browser paused) plays on without filling. When the FIFO runs dry the card gets silence and
  the FIFO fills to the target again (an underrun, counted only when the stream goes on within
  200 ms: a stream that ends is not an underrun).
- **Clock drift** between the browser's clock and the USB host's: the FIFO's average level
  (about 0.5 s) is kept within ±10 ms of the target by dropping or repeating one sample per
  10 ms period (the mean of two neighbours, so the waveform stays continuous): at most about
  2000 ppm, real clocks differ by well under 200. A pile-up more than 100 ms above the target
  (after a network stall) is cut back to the target at once. Nothing grows without bound.
- **Device** (`src/mic/player.rs`, `src/audio/alsa.rs` `AlsaPlayback`): the gadget's PCM
  (`pcmC<N>D0p` of the card whose id starts with `UAC2Gadget`), S16_LE, 48 kHz, mono (stereo is
  accepted, the sample duplicated), 10 ms periods, about two periods kept in the device. Opened
  with the first packet, closed after 1 s without one; while it is closed the gadget sends
  silence to the host by itself. A short write (the device took part of a period) keeps the rest
  for the next write. No libasound (as for capture).
- **Figures**: every 10 s while in use a log line `mic: last 10 s: N packets, N concealed,
  N late; latency median X / max Y ms; N underruns; drift +N ppm; peak X dBFS; <device>`, and
  the same in `GET /api/mic` (`playout`). On a primary with a helper the figures are the
  helper's (sent in its `health` message every 5 s). Latency here is from a packet's arrival at
  the player to the host taking the sample.

### USB gadget

The gadget's microphone is **opt-in**: `[hid.otg] microphone = true`. It changes the USB
descriptor the target sees (an interface association, class 0xEF, and an isochronous endpoint),
which some BIOSes and KVM switches enumerate badly, so an install with `hid.backend = "otg"`
keeps the plain three-function HID gadget unless asked. With `hid.backend = "otg"`,
`[hid.otg] microphone = true` and the microphone played here (`[functions] microphone`
resolves to `local`), the gadget gets a UAC2 function `uac2.usb0` after the three HID functions
([gadget.md](gadget.md)):

| Attribute | Value | Why |
|---|---|---|
| `p_chmask` | 1 | one channel: a voice; mono is what every USB microphone offers and every host (macOS, iPadOS, Windows 10+, Linux) takes; half the isochronous bandwidth of stereo |
| `p_srate` | 48000 | the Opus and WebRTC rate: no resampling |
| `p_ssize` | 2 | 16-bit |
| `c_chmask` | 0 | nothing from the host to the gadget (no speaker): no OUT endpoint, no feedback endpoint |
| `*_mute_present`, `*_volume_present` | 0 | no controls: the level is the browser's |
| `function_name` | `unkvm Microphone` | the interface name hosts show |

(`p_` is "playback" from the gadget's side: what it sends to the host, a microphone for the
host.) It costs one isochronous IN endpoint: keyboard + two pointers + microphone = 4 of the
Zero 2 W's 7 IN endpoints. The device class becomes 0xEF/0x02/0x01 (interface association),
which audio needs on Windows.

The function is part of the gadget from start: enabling or disabling it (`[hid.otg]
microphone`, `[functions] microphone`) needs a restart and re-plugs the USB device once (keyboard and mouse drop for a
moment). The browser's microphone button never touches the gadget. **The keyboard is never
hostage**: when the gadget with the microphone cannot be built or bound (a kernel without
`usb_f_uac2`), unkvm builds it again without the microphone, logs why, and the helper does not
offer the microphone.

## Config

```toml
[functions]
microphone = "auto"   # auto | local | helper | off

[hid.otg]
microphone = true     # the gadget's UAC2 function; default false (see "USB gadget")

[microphone]
device = "auto"       # the gadget's UAC2 card; or /dev/snd/pcmC1D0p, "hw:1[,0]", a card id; "null"
latency_ms = 50       # arrival to host, 30..500
```

`[functions] microphone = "auto"`: `local` with the USB gadget backend and `[hid.otg]
microphone = true`, or with an explicit `microphone.device`; else `helper` when `link.accept`
is on; else `off`. On a helper, `local` (its gadget) is what it offers over the link: a USB
helper offers the microphone only with `[hid.otg] microphone = true` in its own config. A
primary without a gadget (`link.accept = true`) needs nothing new: `auto` resolves to
`helper`. `device = "null"` plays nothing, in real time
(for trying the path on a machine without a gadget).

## API

- `POST /api/webrtc/session/{id}/mic` `{"on": bool}`.
- `GET /api/mic` (login): `source` (`local`/`helper`/`off`), `why`, `ready` and `reason`
  (somewhere to play now, or why not), `holder` (the session), `packets`, `ignored`, `dropped`
  (the sum of `drops`), `drops` (`no_destination`: off, helper not connected or without a
  microphone; `link_backlog`: old audio dropped on the link to the helper to keep input moving;
  `player_queue_full`: the local player was behind), `link_backlog_bytes` (with the helper:
  microphone bytes waiting on the link now), `playout` (`state`, `device`, `error`, `target_ms`, `host_reading`, `packets`, `concealed`,
  `late`, `restarts`, `decode_errors`, `queue_full`, `underruns`, `xruns`, `drift_dropped`,
  `drift_inserted`, `drift_ppm`, `overflow_ms`, `latency_ms_p50`, `latency_ms_max`,
  `peak_dbfs`).
- Per session in `webrtc.sessions[]`: `mic_on`, `mic_packets`.
- `unkvm doctor` has a "microphone" block: the source and why, the gadget function, the
  playback device it would use, the latency target.

## CLI

`unkvm mic-test [--device ...] [--seconds 2] [--dbfs -36]` plays a quiet 1 kHz tone (at most
3 s, at most -30 dBFS) into the playback device and reports the frames the host took (none:
the target is not recording from the microphone, or the USB cable is not attached). Do not run
it while a viewer's microphone is on: the device can be opened only once.

## Tests

- `mic::playout`: placing packets (late, gaps, jumps, 32-bit wrap); steady stream at the
  target; ±800 ppm drift absorbed for 2 minutes without overflow; 25 ms of jitter without
  underruns; a stall underruns once and a burst is cut back; drift steps keep the waveform
  continuous.
- `mic::player`: Opus loopback in real time (a -20 dBFS tone, 0-15 ms jitter, one lost and one
  duplicated packet, a card clock 300 ppm slow): median latency about 50 ms, nothing dropped
  beyond the lost packet (concealed), peak level kept.
- `webrtc::tests::page_microphone_reaches_the_player_only_while_on`: a str0m "page" sends Opus
  on a sendrecv audio section; nothing is taken before `mic on`, everything after, the player
  closes after `off`.
- `link::tests::microphone_packets_reach_the_helpers_player`: through the real link (channel 3)
  into a helper's player.
- `link::tests::microphone_audio_never_holds_up_input_after_a_stall`: 80 kB/s of microphone
  data through a 1.2 s stall: the key pressed during the stall goes into SCTP at once, the
  microphone backlog stays within 4 KiB (old audio dropped and counted), the key arrives about
  0.1 s after the stall ends, the link stays up.
- `link::tests::a_helper_without_a_microphone_gets_no_microphone_packets`: dropped as "no
  destination", nothing on channel 3.
- `webrtc::tests::page_microphone_reaches_the_player_only_while_on` also: a video-only and a
  receive-only audio session are refused (`409`) and the holder keeps the microphone.
- `mic::player`: dropping the player with a full queue returns; a device that takes 100 frames
  per write gets every sample (no underruns); `mic::playout`: a straggler seconds late is
  dropped, a newer sequence number or a third very late packet restarts.
- Gadget: the UAC2 function's attributes and place; a kernel without UAC2 leaves the HID
  functions bound.
- Web (Vitest): permission, sender, `POST .../mic`, blocked and missing microphone, a connection the device refuses, views,
  the "Lowest latency" audio-only connection for the microphone alone.
