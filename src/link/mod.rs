// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The link between a primary unkvm and a helper unkvm (docs/link.md).
//!
//! A *helper* is an instance with `link.primary` set: it dials the primary over the primary's
//! WebRTC UDP port (the remote dial-in tunnel with its own prefix and key) and offers its local
//! functions, today the keyboard and pointer of its USB gadget. The *primary* takes it when
//! `link.accept` is on and routes the functions `[functions]` says come from the helper.
//!
//! - [`key`]: the link key line (`unkvm link key`).
//! - [`dialer`]: the dialing side of a tunnel (also the remote tests' browser).
//! - [`primary`]: the link service on the primary and [`primary::LinkHid`].
//! - [`helper`]: the helper's dial loop and its side of the channels.
//! - [`proto`]: the `link` channel's JSON messages.

pub mod dialer;
pub mod helper;
pub mod key;
pub mod media;
pub mod primary;
pub mod proto;

#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

/// Where a function comes from (`[functions]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Decided at start from what is configured (see [`Functions::resolve`]).
    #[default]
    Auto,
    /// This instance's own hardware.
    Local,
    /// The helper instance over the link.
    Helper,
    /// Not offered.
    Off,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Auto => "auto",
            Source::Local => "local",
            Source::Helper => "helper",
            Source::Off => "off",
        }
    }
}

/// `[functions]`: where each target-facing function comes from. Changing it needs a restart.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Functions {
    pub keyboard: Source,
    pub pointer: Source,
    /// Viewer microphone to the target (docs/microphone.md).
    pub microphone: Source,
    /// Viewer camera to the target (docs/camera.md).
    pub camera: Source,
}

/// A function's source after `auto` is resolved, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub source: Source,
    pub why: String,
}

/// The four functions resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub keyboard: Resolved,
    pub pointer: Resolved,
    pub microphone: Resolved,
    pub camera: Resolved,
}

impl Plan {
    /// Some HID function is local (the `[hid]` backend is built).
    pub fn hid_local(&self) -> bool {
        self.keyboard.source == Source::Local || self.pointer.source == Source::Local
    }
    /// Some function comes from the helper.
    pub fn uses_helper(&self) -> bool {
        [
            &self.keyboard,
            &self.pointer,
            &self.microphone,
            &self.camera,
        ]
        .iter()
        .any(|r| r.source == Source::Helper)
    }
    /// The functions the primary asks the helper for (the `use` of its hello).
    pub fn helper_functions(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.keyboard.source == Source::Helper {
            v.push("keyboard");
        }
        if self.pointer.source == Source::Helper {
            v.push("pointer");
        }
        if self.microphone.source == Source::Helper {
            v.push("microphone");
        }
        if self.camera.source == Source::Helper {
            v.push("camera");
        }
        v
    }
    pub fn lines(&self) -> Vec<String> {
        [
            ("keyboard", &self.keyboard),
            ("pointer", &self.pointer),
            ("microphone", &self.microphone),
            ("camera", &self.camera),
        ]
        .iter()
        .map(|(n, r)| format!("{n}: {} ({})", r.source.as_str(), r.why))
        .collect()
    }
}

impl Functions {
    /// Resolve `auto` (docs/link.md "Functions"). Keyboard and pointer: local when a HID
    /// backend is configured, else from the helper when `link.accept` is on, else local (the
    /// mock backend, as without a link). Microphone: local with the USB gadget backend and
    /// its microphone function asked for (`[hid.otg] microphone = true`, off by default) or an
    /// explicit `microphone.device`, else the helper when `link.accept` is on, else off. Camera:
    /// the same with `[hid.otg] camera = true` or `camera.device = "null"`. With the camera's
    /// default config (see [`Functions::resolve_all`]).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn resolve(
        &self,
        hid: &crate::hid::HidConfig,
        link: &LinkConfig,
        mic: &crate::mic::MicConfig,
    ) -> Plan {
        self.resolve_with(hid, link, mic, &crate::camera::CameraConfig::default())
    }

    /// Resolve with every section of the config.
    pub fn resolve_all(&self, cfg: &crate::config::Config) -> Plan {
        self.resolve_with(&cfg.hid, &cfg.link, &cfg.microphone, &cfg.camera)
    }

    pub fn resolve_with(
        &self,
        hid: &crate::hid::HidConfig,
        link: &LinkConfig,
        mic: &crate::mic::MicConfig,
        cam: &crate::camera::CameraConfig,
    ) -> Plan {
        use crate::hid::HidBackendKind as K;
        let hid_set = match hid.backend {
            K::Auto => !hid.device.is_empty(),
            _ => true,
        };
        let hid_text = match hid.backend {
            K::Auto if !hid.device.is_empty() => "hid.device is set".to_owned(),
            K::Auto => "no HID backend configured".to_owned(),
            k => format!(
                "hid.backend = \"{}\"",
                serde_json::to_value(k)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default()
            ),
        };
        let hid_fn = |s: Source| -> Resolved {
            match s {
                Source::Auto if hid_set => Resolved {
                    source: Source::Local,
                    why: format!("auto: {hid_text}"),
                },
                Source::Auto if link.accept => Resolved {
                    source: Source::Helper,
                    why: format!("auto: {hid_text}, link.accept = true"),
                },
                Source::Auto => Resolved {
                    source: Source::Local,
                    why: format!("auto: {hid_text} and no helper link: the mock backend"),
                },
                Source::Helper if !link.accept => Resolved {
                    source: Source::Helper,
                    why: "set in [functions], but link.accept = false: no helper can connect"
                        .into(),
                },
                s => Resolved {
                    source: s,
                    why: "set in [functions]".into(),
                },
            }
        };
        let otg = hid.backend == K::Otg;
        // The gadget gets a UAC2 function only when asked for: it changes the USB descriptor.
        let gadget = otg && hid.otg.microphone;
        let gadget_off = if otg {
            "the USB gadget's microphone is off ([hid.otg] microphone = false)"
        } else {
            "no USB gadget here"
        };
        let microphone = match self.microphone {
            Source::Auto if gadget => Resolved {
                source: Source::Local,
                why: "auto: the USB gadget gets a microphone function ([hid.otg] microphone = \
                      true)"
                    .into(),
            },
            Source::Auto if mic.explicit_device() => Resolved {
                source: Source::Local,
                why: format!("auto: microphone.device = {:?}", mic.device.trim()),
            },
            Source::Auto if link.accept => Resolved {
                source: Source::Helper,
                why: format!(
                    "auto: {gadget_off}, link.accept = true: the helper's, when it offers one"
                ),
            },
            Source::Auto => Resolved {
                source: Source::Off,
                why: format!("auto: {gadget_off} and no helper link"),
            },
            Source::Local if !gadget && !mic.explicit_device() => Resolved {
                source: Source::Local,
                why: "set in [functions], but the USB gadget has no microphone function \
                      (hid.backend = \"otg\" with [hid.otg] microphone = true) and there is no \
                      microphone.device: nothing to play into"
                    .into(),
            },
            Source::Helper if !link.accept => Resolved {
                source: Source::Helper,
                why: "set in [functions], but link.accept = false: no helper can connect".into(),
            },
            s => Resolved {
                source: s,
                why: "set in [functions]".into(),
            },
        };
        let gadget_cam = otg && hid.otg.camera;
        let cam_off = if otg {
            "the USB gadget's camera is off ([hid.otg] camera = false)"
        } else {
            "no USB gadget here"
        };
        let camera = match self.camera {
            Source::Auto if gadget_cam => Resolved {
                source: Source::Local,
                why: "auto: the USB gadget gets a camera function ([hid.otg] camera = true)".into(),
            },
            Source::Auto if cam.is_null() => Resolved {
                source: Source::Local,
                why: "auto: camera.device = \"null\"".into(),
            },
            Source::Auto if link.accept => Resolved {
                source: Source::Helper,
                why: format!(
                    "auto: {cam_off}, link.accept = true: the helper's, when it offers one"
                ),
            },
            Source::Auto => Resolved {
                source: Source::Off,
                why: format!("auto: {cam_off} and no helper link"),
            },
            Source::Local if !gadget_cam && !cam.is_null() => Resolved {
                source: Source::Local,
                why: "set in [functions], but the USB gadget has no camera function \
                      (hid.backend = \"otg\" with [hid.otg] camera = true): nothing to send \
                      into"
                    .into(),
            },
            Source::Helper if !link.accept => Resolved {
                source: Source::Helper,
                why: "set in [functions], but link.accept = false: no helper can connect".into(),
            },
            s => Resolved {
                source: s,
                why: "set in [functions]".into(),
            },
        };
        Plan {
            keyboard: hid_fn(self.keyboard),
            pointer: hid_fn(self.pointer),
            microphone,
            camera,
        }
    }
}

/// `[link]`: primary side (`accept`, `generation`, `watchdog_ms`) or helper side (`primary`,
/// `key`). An instance is not both.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkConfig {
    /// Primary: take one helper on the WebRTC UDP port (link dials are dropped otherwise).
    pub accept: bool,
    /// Primary: the link key's generation; a new value revokes the current key (print the new
    /// one with `unkvm link key`).
    pub generation: u32,
    /// Primary: the helper releases every key and button after this long without a message
    /// from the primary (sent to the helper in "hello").
    pub watchdog_ms: u32,
    /// Helper: the primary's "host:port" (its address and `webrtc.udp_port`). Set: this
    /// instance is a helper.
    pub primary: String,
    /// Helper: the line `unkvm link key` printed on the primary. A secret.
    pub key: String,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            accept: false,
            generation: 0,
            watchdog_ms: 1000,
            primary: String::new(),
            key: String::new(),
        }
    }
}

impl std::fmt::Debug for LinkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkConfig")
            .field("accept", &self.accept)
            .field("generation", &self.generation)
            .field("watchdog_ms", &self.watchdog_ms)
            .field("primary", &self.primary)
            .field("key", &if self.key.is_empty() { "" } else { "(set)" })
            .finish()
    }
}

impl LinkConfig {
    /// This instance is a helper.
    pub fn is_helper(&self) -> bool {
        !self.primary.trim().is_empty()
    }

    /// Refuse a config that is both primary and helper.
    pub fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !(self.is_helper() && self.accept),
            "link.primary and link.accept are both set: an instance is either a helper (it dials \
             link.primary) or a primary (it accepts a helper), not both"
        );
        anyhow::ensure!(
            (100..=60_000).contains(&self.watchdog_ms),
            "link.watchdog_ms must be between 100 and 60000"
        );
        Ok(())
    }
}

/// The link protocol's major version (`"link": 1` in hello).
pub const VERSION: u32 = 1;

/// `unkvm link key`: the key line on stdout, hints on stderr.
pub fn print_key(cfg: &crate::config::Config, config_path: &std::path::Path) -> anyhow::Result<()> {
    let dir = config_path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let file = crate::web::tls::key_on_disk(&cfg.tls, dir).ok_or_else(|| {
        anyhow::anyhow!(
            "no TLS private key on disk: the link key is derived from it. Start unkvm once with \
             a writable config directory (the key pair is generated beside config.toml) or set \
             tls.cert and tls.key"
        )
    })?;
    let id = crate::remote::identity::Identity::from_key_file(&file)?;
    println!("{}", key::LinkKey::of(&id, cfg.link.generation).encode());
    let port = cfg.webrtc.udp_port;
    let ips: Vec<String> = if cfg.webrtc.addresses.is_empty() {
        crate::webrtc::system_ips()
    } else {
        cfg.webrtc.addresses.clone()
    }
    .iter()
    .filter(|ip| !ip.is_loopback())
    .map(|ip| match ip {
        std::net::IpAddr::V6(_) => format!("[{ip}]:{port}"),
        std::net::IpAddr::V4(_) => format!("{ip}:{port}"),
    })
    .collect();
    let primary = if ips.is_empty() {
        format!("<this host's address>:{port}")
    } else {
        format!("<one of: {}>", ips.join(", "))
    };
    eprintln!(
        "\nThe line above is the link key (generation {}). It is a secret: put it into the \
         helper's config file as\n  [link]\n  key = \"<the line>\"\n  primary = \"{primary}\"",
        cfg.link.generation,
    );
    if !cfg.link.accept {
        eprintln!("This instance does not take a helper yet: set link.accept = true in its [link] section and restart it.");
    }
    eprintln!(
        "To revoke this key, raise link.generation, restart, and give the helper the new line."
    );
    Ok(())
}

/// Lines for `unkvm doctor` (docs/link.md "doctor").
pub fn doctor(cfg: &crate::config::Config, config_path: &std::path::Path) -> Vec<String> {
    let mut v = Vec::new();
    if let Err(e) = cfg.link.check() {
        v.push(format!("REFUSED at start: {e}"));
    }
    if cfg.link.is_helper() {
        v.push(format!(
            "this instance is a helper: it dials link.primary = \"{}\"; web server {}",
            cfg.link.primary.trim(),
            if cfg.server.listen_set {
                format!("on {} (server.listen is set)", cfg.server.listen)
            } else {
                "off (set server.listen to run one)".into()
            }
        ));
        match key::LinkKey::parse(&cfg.link.key) {
            Ok(k) => v.push(format!(
                "link.key: well formed; pins the primary's DTLS fingerprint {} (must equal the \
                 primary's `unkvm doctor` remote line). Its generation is the primary's \
                 link.generation when it was printed: a newer one there makes the primary \
                 silent to this key",
                crate::remote::identity::fingerprint_text(&k.fingerprint)
            )),
            Err(e) => v.push(format!("link.key: {e}")),
        }
        let resolved = crate::resolve::block_on(helper::resolve(cfg.link.primary.trim()))
            .unwrap_or_else(|| Err("lookup skipped: needs a multi-threaded runtime".into()));
        match resolved {
            Ok(a) => v.push(match crate::webrtc::tunnel::route_source(a) {
                Some(src) => format!("link.primary resolves to {a}; this host sends from {src}"),
                None => format!("link.primary resolves to {a}, but there is no route to it"),
            }),
            Err(e) => v.push(format!(
                "link.primary does not resolve: {e} (write \"host:port\", the port is the \
                 primary's webrtc.udp_port)"
            )),
        }
        v.push(format!(
            "USB host state of the gadget: {} (the hid section above has the gadget)",
            helper::usb_state(&cfg.hid.otg.udc_root, &cfg.hid.otg.udc)
        ));
        match helper::wifi() {
            Some((iface, rssi)) => {
                let ps = helper::power_save(&iface);
                v.push(format!(
                    "Wi-Fi {iface}: signal {rssi} dBm, power save {}",
                    match ps {
                        Some(true) =>
                            "ON: expect latency spikes on the link (`iw dev <if> set \
                                       power_save off`; unkvm does not change it)",
                        Some(false) => "off",
                        None => "unknown (no `iw`)",
                    }
                ));
            }
            None => v.push("Wi-Fi: no wireless interface in /proc/net/wireless".into()),
        }
        v.push(match crate::remote::dial::clock_synchronized() {
            Some(true) => "clock synchronised".into(),
            Some(false) => "clock NOT synchronised (no NTP yet): fine for the link (the primary \
                            does not check a helper's dial time)"
                .into(),
            None => "clock state unknown".into(),
        });
        return v;
    }
    let plan = cfg.functions.resolve_all(cfg);
    v.push("[functions] resolved:".into());
    v.extend(plan.lines().into_iter().map(|l| format!("  {l}")));
    if cfg.link.accept {
        v.push(format!(
            "link.accept = true: one helper is admitted on udp port {} (the WebRTC port; the \
             gate runs also while remote access is off), link.generation = {}, watchdog {} ms",
            cfg.webrtc.udp_port, cfg.link.generation, cfg.link.watchdog_ms
        ));
    } else {
        v.push("link.accept = false: helper dials are dropped".into());
    }
    if plan.uses_helper() && !cfg.link.accept {
        v.push(
            "WARNING: a function comes from the helper but link.accept = false: it will show \
             \"USB helper not connected\""
                .into(),
        );
    }
    let dir = config_path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    match crate::web::tls::key_on_disk(&cfg.tls, dir) {
        Some(k) => match crate::remote::identity::Identity::from_key_file(&k) {
            Ok(id) => v.push(format!(
                "`unkvm link key` can derive the link key from {}; DTLS fingerprint {} (a \
                 helper's doctor shows the one its key pins)",
                k.display(),
                crate::remote::identity::fingerprint_text(&id.fingerprint)
            )),
            Err(e) => v.push(format!("`unkvm link key` would fail: {e:#}")),
        },
        None => v.push(
            "`unkvm link key` would fail: no TLS private key on disk (start once with a \
             writable config directory)"
                .into(),
        ),
    }
    v
}

#[cfg(test)]
mod plan_tests {
    use super::*;
    use crate::hid::{HidBackendKind, HidConfig};

    fn hid(kind: HidBackendKind) -> HidConfig {
        HidConfig {
            backend: kind,
            ..Default::default()
        }
    }

    #[test]
    fn auto_resolution() {
        let accept = LinkConfig {
            accept: true,
            ..Default::default()
        };
        let none = LinkConfig::default();
        let mic = crate::mic::MicConfig::default();
        let f = Functions::default();
        // A configured backend is local whatever the link.
        let p = f.resolve(&hid(HidBackendKind::Otg), &accept, &mic);
        assert_eq!(p.keyboard.source, Source::Local);
        assert!(p.hid_local());
        // The gadget's microphone is opt-in: without [hid.otg] microphone = true there is no
        // local microphone (the helper's with link.accept, else none).
        assert_eq!(p.microphone.source, Source::Helper);
        let p = f.resolve(&hid(HidBackendKind::Otg), &none, &mic);
        assert_eq!(p.microphone.source, Source::Off);
        assert!(p.microphone.why.contains("microphone = false"), "{p:?}");
        let mut with_mic = hid(HidBackendKind::Otg);
        with_mic.otg.microphone = true;
        let p = f.resolve(&with_mic, &accept, &mic);
        assert_eq!(p.microphone.source, Source::Local);
        // The camera is opt-in the same way: the helper's here.
        assert_eq!(p.camera.source, Source::Helper);
        let mut with_both = with_mic.clone();
        with_both.otg.camera = true;
        let p = f.resolve(&with_both, &accept, &mic);
        assert_eq!(p.camera.source, Source::Local);
        assert!(p.hid_local() && !p.uses_helper());
        let p = Functions {
            microphone: Source::Local,
            ..Default::default()
        }
        .resolve(&hid(HidBackendKind::Otg), &none, &mic);
        assert!(p.microphone.why.contains("nothing to play into"), "{p:?}");
        // No backend: the helper when one is accepted, else the mock as before.
        let p = f.resolve(&hid(HidBackendKind::Auto), &accept, &mic);
        assert_eq!(p.pointer.source, Source::Helper);
        assert_eq!(
            p.helper_functions(),
            vec!["keyboard", "pointer", "microphone", "camera"]
        );
        assert!(!p.hid_local());
        let p = f.resolve(&hid(HidBackendKind::Auto), &none, &mic);
        assert_eq!(p.keyboard.source, Source::Local);
        assert!(p.keyboard.why.contains("mock"));
        assert_eq!(p.microphone.source, Source::Off);
        let null = crate::mic::MicConfig {
            device: "null".into(),
            ..Default::default()
        };
        let p = f.resolve(&hid(HidBackendKind::Auto), &none, &null);
        assert_eq!(p.microphone.source, Source::Local);
        assert_eq!(p.camera.source, Source::Off);
        assert!(p.camera.why.contains("no USB gadget"), "{p:?}");
        // camera.device = "null": local without a gadget.
        let null_cam = crate::camera::CameraConfig {
            device: "null".into(),
            ..Default::default()
        };
        let p = f.resolve_with(&hid(HidBackendKind::Auto), &none, &mic, &null_cam);
        assert_eq!(p.camera.source, Source::Local);
        // Asked for locally without a camera function: local, and why it has nowhere to go.
        let p = Functions {
            camera: Source::Local,
            ..Default::default()
        }
        .resolve(&hid(HidBackendKind::Otg), &none, &mic);
        assert_eq!(p.camera.source, Source::Local);
        assert!(p.camera.why.contains("nothing to send"), "{p:?}");
        // Explicit choices stay.
        let f = Functions {
            keyboard: Source::Helper,
            pointer: Source::Off,
            microphone: Source::Helper,
            camera: Source::Auto,
        };
        let p = f.resolve(&hid(HidBackendKind::Otg), &none, &mic);
        assert_eq!(p.keyboard.source, Source::Helper);
        assert!(p.keyboard.why.contains("link.accept = false"));
        assert_eq!(p.pointer.source, Source::Off);
        assert_eq!(p.microphone.source, Source::Helper);
        assert!(p.microphone.why.contains("link.accept = false"));
        assert_eq!(p.camera.source, Source::Off);
        assert!(p.camera.why.contains("camera = false"), "{p:?}");
    }

    #[test]
    fn primary_and_helper_at_once_is_refused() {
        let c = LinkConfig {
            accept: true,
            primary: "h:1".into(),
            ..Default::default()
        };
        assert!(c.check().is_err());
        assert!(LinkConfig::default().check().is_ok());
        let c: crate::config::Config =
            toml::from_str("[functions]\nkeyboard = \"helper\"\n[link]\naccept = true\n").unwrap();
        assert_eq!(c.functions.keyboard, Source::Helper);
        assert!(c.link.accept);
        assert_eq!(c.link.watchdog_ms, 1000);
    }

    #[test]
    fn the_gadget_microphone_is_a_config_key_off_by_default() {
        let c: crate::config::Config = toml::from_str("[hid]\nbackend = \"otg\"\n").unwrap();
        assert!(!c.hid.otg.microphone);
        let c: crate::config::Config =
            toml::from_str("[hid]\nbackend = \"otg\"\n[hid.otg]\nmicrophone = true\n").unwrap();
        assert!(c.hid.otg.microphone);
        let p = c.functions.resolve(&c.hid, &c.link, &c.microphone);
        assert_eq!(p.microphone.source, Source::Local);
    }
}
