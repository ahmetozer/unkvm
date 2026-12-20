# Sound

unkvm can play the target computer's sound in the browser. The sound comes from the USB audio
interface that most USB HDMI capture dongles have beside their video node (the dongle takes the
HDMI audio and offers it as a USB sound card). HDMI-CSI bridges (TC358743) have no audio path
here.

Sound is **off by default** in the page. The speaker button in the toolbar turns it on and off;
Settings > Sound has the same switch, a volume slider and what the device reports. The choice
and the volume are remembered per browser (`localStorage["unkvm.sound"]`).

## Path

```
dongle USB audio -> ALSA PCM (kernel ioctls) -> 20 ms frames -> Opus (libopus) -> WebRTC audio track
```

- **Capture** (`src/audio/alsa.rs`): the kernel's PCM interface (`/dev/snd/pcmCxDyc`) is driven
  with its ioctls directly (`HW_PARAMS`, `PREPARE`, `START`, `DELAY`, `DROP`, `HW_FREE`, plain
  non-blocking `read()` and `poll()`). No libasound: unkvm is one static musl binary without
  dynamic libraries, libasound's static build would need its configuration tree
  (`/usr/share/alsa`) at run time, and capture from one hardware device needs only a handful
  of ioctls. 48000 Hz, S16_LE, 2 channels (1 is accepted and duplicated), 10 ms periods,
  a buffer of up to 200 ms. The struct layouts and ioctl numbers are checked by unit tests for
  64-bit and 32-bit (`armv7`) builds.
- **Lazy**: the device is opened only while at least one page has sound on; the last one turning
  it off (or closing) closes the device. With nobody listening nothing runs.
- **Errors**: an overrun (xrun, `EPIPE`) is counted and capture restarts at once (the RTP clock
  jumps over the gap). A device that goes away (`ENODEV`, unplug) or stops delivering for 1 s is
  closed and looked up again every second; on replug sound resumes by itself. None of it touches
  video or the server.
- **Encode** (`src/audio/opus.rs`): libopus 1.6 through `opusic-sys` (C source vendored in the
  crate, built with cmake and linked statically like libjpeg-turbo; on armv7 NEON is chosen at
  run time, on aarch64 always on). Settings: `OPUS_APPLICATION_RESTRICTED_LOWDELAY` (CELT only:
  2.5 ms algorithmic delay, no speech/music analysis, cheapest mode), 48 kHz stereo,
  constrained VBR at `audio.bitrate_kbps` (default 64), complexity `audio.complexity`
  (default 5), in-band FEC off (CELT has none).
- **Frame size: 20 ms.** 10 ms would save 10 ms of delay but doubles the packet rate (100/s):
  with SRTP+RTP+UDP+IP overhead of about 60 bytes per packet that is ~48 kbit/s of headers
  instead of ~24, and twice the per-packet work in the engine and in the browser. Video reaches
  the page 50-150 ms after capture anyway, so audio would only have to wait for it; 20 ms is
  also what browsers send by default.
- **Transport** (`src/webrtc/engine.rs`): the page's offer has an `m=audio` section (recvonly,
  or sendrecv when the page can send its microphone, [microphone.md](microphone.md))
  beside `m=video`; the answer has Opus (`111`, `stereo=1; sprop-stereo=1`). Same
  PeerConnection, same ICE/DTLS, so it works through the remote tunnel unchanged (the offer
  goes over the `api` data channel like every request). A separate task forwards packets from
  the capture thread to the WebRTC thread; it exists only while some session has sound on,
  and only those sessions get packets. Audio packets are small and never wait for video;
  video never waits for audio (separate queue, no shared lock in the send path, and the video
  rate control ignores audio-only sessions).

## A/V sync

Both tracks carry the same media stream id (`a=msid:unkvm ...`, written into the offer by the
server), so the browser treats them as one stream and lines them up by the RTCP sender reports.
The sender reports of both tracks use the same clock: a frame's or packet's **capture time** on
the server's monotonic clock (`video::now_us`). For audio this is the time of the first sample,
taken from the kernel's buffered-frames count (`SNDRV_PCM_IOCTL_DELAY`) when the period is read.
The RTP timestamp advances 960 per packet and is re-aligned to the capture clock after a gap
(xrun, reopen), never backwards.

Measured: capture to packet (first sample captured to the Opus packet handed to the engine) is
20.3 ms median, 20.8 ms max on the test phone (one 20 ms frame is inherent). Not measured: the
offset between sound and picture in a browser (needs a real browser with H.264 and a sound/light
source on the target).

## "Lowest latency" (MJPEG) mode

That mode has no PeerConnection: pictures come over a WebSocket (LAN) or the tunnel's `mjpeg`
data channel. While sound is on, the page opens a small **audio-only PeerConnection** to the same
`/api/webrtc/offer` (`client_id` = page id + `-audio`, so it does not replace the page's own
sessions). The server accepts audio-only offers and never starts the video pipeline for them.
Sound in this mode is not synchronised with the pictures (they do not share a clock in the
browser); the picture is already faster than the audio jitter buffer here, so sound trails it
by some tens of milliseconds. The settings panel says so.

## Browser

- An `<audio>` element (hidden, `playsinline`) plays the track; the `<video>` stays muted.
- Playback starts only from the speaker button's tap (autoplay rules). A remembered "on" after
  a reload tries to play; when the browser refuses, the button turns into "Tap to start sound".
- The receiver's jitter buffer target is set to 0 (`jitterBufferTarget`, or `playoutDelayHint`
  in older Chrome) so the browser keeps it as small as the network allows.
- Volume: `audio.volume`. iOS ignores it (the hardware buttons set the volume); the page detects
  that and hides the slider.
- The page asks for stereo (`stereo=1` in its offer's Opus fmtp; browsers offer mono reception
  by default).
- Status: `GET /api/audio` every 5 s. No source on the device: the speaker is shown crossed out
  and dimmed; a tap opens Settings > Sound, which says why.

## Config

```toml
[audio]
enabled = "auto"     # "auto" (default): sound when `device` finds a sound card; true; false
device = "auto"      # see below
bitrate_kbps = 64    # Opus bitrate, 6..510
complexity = 5       # Opus encoder complexity, 0..10
```

`device`:

- `"auto"`: the sound card on the **same USB device** as the video capture node
  (`video.device`, else any USB video node): `/sys/class/sound/cardN` and
  `/sys/class/video4linux/videoN` are followed to their USB device directory. A phone's or
  Pi's own codec (not on USB, or on another USB device) is never picked.
- `"/dev/snd/pcmC1D0c"`: that PCM capture node.
- `"hw:1"` or `"hw:1,0"`: card 1 (device 0).
- a card id or name as in `/proc/asound/cards` (`"VZ632"`).
- `"test"`: a generated tone (440 Hz left, 660 Hz right, a 1 kHz beep every second), for tests.

## API

- `GET /api/audio` (login): the source's state (`enabled`, `state`: `off`, `idle`, `no_device`,
  `starting`, `running`, `error`; `device`, `card`, `error`, `listeners`, `packets`, `bytes`,
  `kbps`, `xruns`, `reopens`, `peak_dbfs`, `rms_dbfs`, `encode_us_avg`/`max`,
  `capture_to_packet_ms`/`max_ms`, `thread_cpu_percent`). Also in `GET /api/video/stats` as
  `audio`; per session `audio`, `audio_on`, `audio_packets_sent`, `audio_kbps` in
  `webrtc.sessions[]`.
- `POST /api/webrtc/session/{id}/audio` `{"on": bool}`: this session wants sound or not
 .
- The 10 s latency log line has the audio state, capture-to-packet delay, encode time, peak
  level and xruns while someone listens.

## CLI

- `unkvm doctor` lists the sound cards, which one would be used and why, and the Opus version.
- `unkvm audio-dump [--seconds 5] [--device ...] [--bitrate-kbps N] [--complexity N] [--wav raw.wav] out.opus`
  captures and encodes like the server and writes an Ogg Opus file (playable with any player;
  `--wav` also keeps the raw capture). Each second it prints packets, kbit/s, peak/RMS level,
  xruns, encode time and capture-to-packet delay. Do not run it while a viewer listens: the
  device can be opened only once.

## Measurements

On an Android phone (kernel 4.14) with a MACROSILICON V-Z632 dongle, `audio-dump`,
pinned to one Cortex-A55 core at 1.8 GHz (`taskset 01`) while the phone was busy (load average
about 25), 64 kbit/s stereo, the test tone as input (non-silent):

| Build | complexity 0 | 5 (default) | 10 |
|---|---|---|---|
| aarch64, encode per 20 ms frame | 0.46 ms | 0.80 ms | 0.98 ms |
| armv7 (32-bit, NEON), encode per 20 ms frame | 0.57 ms | 0.95 ms | 1.35 ms |
| armv7, whole capture thread CPU (of one core) | 6.0 % | 7.9 % | 9.7 % |

(The thread CPU includes generating the tone.) A Pi Zero 2 W's Cortex-A53 at 1 GHz is not
measured; from the clock and core alone expect roughly twice the armv7 numbers, about 2 ms per
frame or 10 % of one core at the default.

- Capture to packet: 20.3-20.4 ms median, 21-22 ms max (the 20 ms frame is inherent); from the
  real dongle and from the test tone.
- Bitrate: 64.4 kbit/s Opus for the tone at the default; 1.2 kbit/s for digital silence
  (Opus's own discontinuous coding of silence is not used; constrained VBR just shrinks).
  On the wire add about 24 kbit/s of RTP/SRTP/UDP/IP headers at 50 packets/s.
- Dongle: 48000 Hz, 2 ch, 10 ms periods, 200 ms buffer; no xruns in the dumps, also with the
  32-bit build (the kernel's 32-bit compat path for `HW_PARAMS`).
- Browser (headless Chromium, local server, test tone, "Lowest latency" mode): audio arrives as
  Opus 2 ch, 50 packets/s, no loss, no concealment, jitter buffer delay about 31 ms, audio level
  0.26 (-11.6 dBFS, the tone's peak is -12 dBFS).

## Microphone

The other direction, the viewer's microphone to the target as a USB microphone, uses the same
`m=audio` section as `sendrecv`: see [microphone.md](microphone.md).
