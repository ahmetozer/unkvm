// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Configuration: one TOML file, every key optional.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub const DEFAULT_PATH: &str = "/etc/unkvm/config.toml";

/// Written above `[hid]` by [`Config::to_toml`].
pub const HID_COMMENT: &str = "\
# MCU reset line (the \"Reset HID\" button needs it). reset_pin = -1: none.
# PiKVM v1 with the SPI HID (Pi 2/3/Zero 2 W; kvmd's values; v2+ use OTG, no MCU):
#   reset_pin = 25
#   reset_inverted = true    # idles high, a reset pulls it low for reset_delay seconds
#   reset_self = true        # Pico HID: when it asks for a reset it reboots itself
# reset_on_start: pulse the line when unkvm starts (kvmd does), reset_settle: wait after it.
";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub server: Server,
    pub tls: Tls,
    pub auth: Auth,
    pub log: Log,
    pub hid: crate::hid::HidConfig,
    pub video: Video,
    pub audio: crate::audio::AudioConfig,
    pub control: Control,
    pub webrtc: crate::webrtc::WebRtcConfig,
    pub remote: crate::remote::RemoteConfig,
    pub nat: crate::nat::NatConfig,
    /// Host name lookups: DNS servers for when the system resolver has none (docs/config.md).
    pub net: crate::resolve::NetConfig,
    /// Where keyboard, pointer, microphone and camera come from (docs/link.md).
    pub functions: crate::link::Functions,
    /// The link to a helper instance (primary) or to the primary (helper), docs/link.md.
    pub link: crate::link::LinkConfig,
    /// How the viewer's microphone is played on this host (docs/microphone.md).
    pub microphone: crate::mic::MicConfig,
    /// The USB camera the target sees (docs/camera.md).
    pub camera: crate::camera::CameraConfig,
    /// Virtual media: images from a directory shown to the target as a USB CD-ROM or disk
    /// (docs/virtual-media.md).
    pub media: crate::media::MediaConfig,
    /// The MCP server for AI clients (docs/mcp.md).
    pub mcp: crate::mcp::McpConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Server {
    /// Address and port the server listens on (HTTPS unless `tls.enabled = false`).
    pub listen: String,
    /// Optional plain-HTTP listener that only redirects to HTTPS, e.g. "0.0.0.0:80".
    /// Empty: none.
    pub redirect_listen: String,
    /// `listen` was written in the config file (a helper runs its web server only then).
    #[serde(skip)]
    pub listen_set: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Tls {
    /// false serves plain HTTP on `server.listen`. Only for use behind a reverse
    /// proxy that terminates TLS: the session cookie is marked Secure.
    pub enabled: bool,
    /// PEM certificate chain. Empty: a self-signed certificate is generated
    /// beside the config file on first start. Relative paths are relative to
    /// the config file's directory.
    pub cert: String,
    /// PEM private key for `cert`. Must be set together with `cert`.
    pub key: String,
    /// Extra DNS names and IP addresses the local CA's certificate covers
    /// (`unkvm tls init-ca`, `unkvm tls renew`), besides the defaults: the host
    /// name, `unkvm.local`, `localhost`, loopback and the addresses of this host.
    pub names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Auth {
    /// argon2id PHC string, written by `unkvm passwd` or the first-run page.
    /// Empty: no password yet; only the first-run page is reachable.
    pub password_hash: String,
    /// A login session ends after this many seconds without activity.
    pub session_idle_timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Log {
    /// Default tracing filter (overridden by RUST_LOG).
    pub level: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Video {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Highest frame rate fed to the encoder, 0 = no limit.
    pub fps_limit: u32,
    /// Keyframe interval in frames, 0 = only on request.
    pub gop: u32,
    /// Frame source: "test" (moving test pattern), "v4l2" (HDMI-CSI bridge),
    /// "uvc" (USB HDMI dongle) or "auto" (the CSI bridge if present, else a dongle).
    pub source: String,
    /// V4L2 capture device node, or "auto" to find it by what the driver reports.
    pub device: String,
    /// EDID loaded into an HDMI bridge: "builtin" (1080p), "none", or a hex file path.
    pub edid: String,
    /// Number of V4L2 capture buffers to request.
    pub buffers: u32,
    /// H.264 level (hardware encoder; the software encoder is VP8). "auto"
    /// (default): the hardware encoder is asked for 4.0 up to
    /// 1080p (5.1 above), as ustreamer does, and the SPS is relabelled to
    /// the lowest level that fits the frame size, `fps` and the bitrate (3.1
    /// for 720p30, 4.0 for 1080p30) when the stream fits it. "lowest": the hardware
    /// encoder is asked for the lowest level itself, computed for the frame
    /// interval it is given (1/60 up to 720p, so 3.2 for 720p). "encoder":
    /// the encoder's own choice, SPS untouched. A level such as "3.1": asked
    /// from the encoder. When the hardware encoder refuses to start with
    /// a level other than 4.0 ("lowest", "3.1"; f9fc39e's 3.1 at 720p did on
    /// a Pi Zero 2 W), it is retried once with 4.0, which is kept until the
    /// process exits.
    pub h264_level: String,
    /// Video encoder: "auto" (hardware H.264 if `encoder_device` is one,
    /// else software VP8), "m2m" (hardware only; "hardware" is read the same)
    /// or "software" (VP8). The choice at start; the web page can change it
    /// live (`encoder` in `PUT /api/video/settings`), which saves it here.
    pub encoder: String,
    /// V4L2 memory-to-memory H.264 encoder node (the Pi's is /dev/video11).
    pub encoder_device: String,
    /// Run the encoder at `min(bitrate_kbps, lowest viewer bandwidth estimate
    /// x 0.85)` (also settable via `PUT /api/video/settings` as `auto`).
    pub auto_bitrate: bool,
    /// With `auto_bitrate`, below this rate the frame rate is reduced too.
    pub min_bitrate_kbps: u32,
    /// Do not encode a frame identical to the previous one; still send one
    /// frame per second so the browser sees the stream is alive.
    pub drop_same_frames: bool,
    /// Threads decoding a USB dongle's MJPEG, each taking whole frames in
    /// turn: 0 = automatic (cores - 1, at most 3), 1 = on the capture thread.
    pub decode_threads: u32,
    /// MJPEG decoder for a USB dongle: "auto" (the Pi's hardware decoder at
    /// `jpeg_decoder_device` when the GPU has at least 128 MB, `gpu_mem=128`
    /// in config.txt; software otherwise), "software" or "hardware" (the
    /// hardware decoder whatever the GPU memory; on a Zero 2 W with
    /// `gpu_mem=48` it failed and took the H.264 encoder down until a
    /// reboot). If the hardware decoder fails, unkvm decodes in software
    /// until it restarts. The software decoder is libjpeg-turbo with NEON
    /// SIMD (`unkvm doctor` shows whether the SIMD routines are in use).
    pub jpeg_decoder: String,
    /// JPEG quality of the capture device's pictures, 1 to 100, where it can be set
    /// (a V4L2 control, or an MS2130 dongle over its HID interface); 0 (default): the
    /// device's own, left untouched.
    pub jpeg_quality: u32,
    /// V4L2 memory-to-memory MJPEG decoder node (the Pi's is /dev/video10).
    pub jpeg_decoder_device: String,
    /// Presets offered by the web UI (`GET /api/video/settings`).
    pub presets: Vec<Preset>,
    /// Offer the "Lowest latency (LAN)" mode: a USB dongle's MJPEG frames go
    /// to the browser as they are (`/api/video/mjpeg`), with no decode or
    /// H.264 encode on the Pi while only such viewers watch.
    pub mjpeg_passthrough: bool,
}

/// A named bitrate cap and fps limit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Preset {
    pub name: String,
    pub bitrate_kbps: u32,
    /// 0 = no limit.
    pub fps_limit: u32,
}

impl Preset {
    fn new(name: &str, bitrate_kbps: u32, fps_limit: u32) -> Self {
        Self {
            name: name.into(),
            bitrate_kbps,
            fps_limit,
        }
    }

    pub fn defaults() -> Vec<Self> {
        vec![
            Self::new("LAN", 8000, 60),
            Self::new("Wi-Fi", 4000, 30),
            Self::new("Mobile", 1000, 15),
            Self::new("Minimal", 300, 10),
        ]
    }
}

impl Default for Video {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_kbps: 4000,
            fps_limit: 0,
            gop: 60,
            source: "test".into(),
            device: "auto".into(),
            edid: "builtin".into(),
            buffers: 4,
            h264_level: "auto".into(),
            encoder: "auto".into(),
            encoder_device: "/dev/video11".into(),
            auto_bitrate: true,
            min_bitrate_kbps: 300,
            drop_same_frames: true,
            decode_threads: 0,
            jpeg_decoder: "auto".into(),
            jpeg_quality: 0,
            jpeg_decoder_device: "/dev/video10".into(),
            presets: Preset::defaults(),
            mjpeg_passthrough: true,
        }
    }
}

/// `[control]`: the input WebSocket and paste.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Control {
    /// Default delay between typed keys for `POST /api/hid/paste`, milliseconds.
    pub paste_delay_ms: u64,
}

impl Default for Control {
    fn default() -> Self {
        Self { paste_delay_ms: 10 }
    }
}

impl Default for Server {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:8080".into(),
            redirect_listen: String::new(),
            listen_set: false,
        }
    }
}

impl Default for Tls {
    fn default() -> Self {
        Self {
            enabled: true,
            cert: String::new(),
            key: String::new(),
            names: Vec::new(),
        }
    }
}

impl Default for Auth {
    fn default() -> Self {
        Self {
            password_hash: String::new(),
            session_idle_timeout_secs: 30 * 60,
        }
    }
}

impl Default for Log {
    fn default() -> Self {
        Self {
            level: "info".into(),
        }
    }
}

impl Config {
    /// Load from `path`. A missing file at the default path is not an error;
    /// a missing file at an explicitly given path is, unless its directory
    /// exists (first start with an empty config directory).
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let (p, explicit) = match path {
            Some(p) => (p, true),
            None => (Path::new(DEFAULT_PATH), false),
        };
        let parent_exists = p
            .parent()
            .is_some_and(|d| d.as_os_str().is_empty() || d.is_dir());
        match std::fs::read_to_string(p) {
            Ok(s) => {
                let mut c: Self = toml::from_str(&s)?;
                c.server.listen_set = toml::from_str::<toml::Table>(&s)
                    .ok()
                    .and_then(|t| t.get("server")?.get("listen").cloned())
                    .is_some();
                Ok(c)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && (!explicit || parent_exists) => {
                Ok(Self::default())
            }
            Err(e) => Err(anyhow::anyhow!("reading {}: {e}", p.display())),
        }
    }

    /// The config as TOML, with a comment before `[hid]` on the reset line.
    pub fn to_toml(&self) -> String {
        let plain = toml::to_string_pretty(self).expect("config serializes");
        let Ok(mut doc) = plain.parse::<toml_edit::DocumentMut>() else {
            return plain;
        };
        if let Some(t) = doc.get_mut("hid").and_then(|i| i.as_table_mut()) {
            t.decor_mut().set_prefix(format!("\n{HID_COMMENT}"));
        }
        if let Some(t) = doc.get_mut("nat").and_then(|i| i.as_table_mut()) {
            t.decor_mut()
                .set_prefix(format!("\n{}", crate::nat::NAT_COMMENT));
        }
        doc.to_string()
    }
}

/// Change keys of the TOML file at `path` in place: `edit` gets the parsed
/// document, the rest of the file (comments, order, unknown keys) is kept as
/// `toml_edit` keeps it. The file is replaced atomically (temporary file and
/// rename) and left mode 0600, since it holds the password hash. A missing
/// file is created. Writers in this process are serialised.
///
/// What is not kept: the file's owner, group and mode (the new file belongs
/// to this process, mode 0600), hard links, and a symlink at `path` (it is
/// replaced by a regular file).
pub fn update_file(
    path: &Path,
    edit: impl FnOnce(&mut toml_edit::DocumentMut),
) -> anyhow::Result<()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let old = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = old
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    edit(&mut doc);

    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config")
    ));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    f.write_all(doc.to_string().as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Set `[section] key = value`, creating the table if needed.
pub fn set_key(doc: &mut toml_edit::DocumentMut, section: &str, key: &str, value: toml_edit::Item) {
    if !doc.contains_table(section) {
        doc[section] = toml_edit::table();
    }
    doc[section][key] = value;
}

/// [`set_key`] in a sub-table, e.g. `[hid.keep_awake]`: the tables are created as needed (the
/// parent implicit, so a file without `[hid]` gets only `[hid.keep_awake]`).
pub fn set_sub_key(
    doc: &mut toml_edit::DocumentMut,
    section: &str,
    sub: &str,
    key: &str,
    value: toml_edit::Item,
) {
    if !doc.contains_table(section) {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        doc[section] = toml_edit::Item::Table(t);
    }
    let Some(parent) = doc[section].as_table_like_mut() else {
        return;
    };
    if !parent.get(sub).is_some_and(|i| i.is_table_like()) {
        parent.insert(sub, toml_edit::table());
    }
    if let Some(t) = parent.get_mut(sub).and_then(|i| i.as_table_like_mut()) {
        t.insert(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_defaults() {
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn partial_file_overrides() {
        let c: Config = toml::from_str("[server]\nlisten = \"127.0.0.1:1\"").unwrap();
        assert_eq!(c.server.listen, "127.0.0.1:1");
        assert_eq!(c.log, Log::default());
    }

    #[test]
    fn default_toml_documents_the_reset_line() {
        let t = Config::default().to_toml();
        let i = t.find("#   reset_pin = 25").expect("comment present");
        assert!(i < t.find("[hid]\n").unwrap(), "comment comes before [hid]");
        assert!(t.contains("reset_on_start = true"));
        assert!(t.contains("reset_settle = 1.0"));
    }

    #[test]
    fn listen_set_only_when_written() {
        let d = std::env::temp_dir().join(format!("unkvm-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("c.toml");
        std::fs::write(&p, "[link]\nprimary = \"h:1\"\n").unwrap();
        assert!(!Config::load(Some(&p)).unwrap().server.listen_set);
        std::fs::write(&p, "[server]\nlisten = \"0.0.0.0:1\"\n").unwrap();
        assert!(Config::load(Some(&p)).unwrap().server.listen_set);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn link_key_is_not_in_debug_output() {
        let c: Config = toml::from_str("[link]\nkey = \"ulk1.secretline\"").unwrap();
        assert!(!format!("{c:?}").contains("secretline"));
    }

    #[test]
    fn default_roundtrips() {
        let d = Config::default();
        let back: Config = toml::from_str(&d.to_toml()).unwrap();
        assert_eq!(d, back);
    }
}
