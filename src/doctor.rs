// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `unkvm doctor`: what this machine has, what unkvm would use, what is missing.
//!
//! Everything reads through a [`Host`] whose root is `/` in real use, so the tests can
//! point it at a fake tree. Nothing here opens a device for streaming or writes anything.

use crate::config::Config;
use crate::hid::HidBackendKind;
use std::path::{Path, PathBuf};

/// The file tree the checks read (`/` normally).
#[derive(Debug, Clone)]
pub struct Host {
    pub root: PathBuf,
}

impl Host {
    pub fn real() -> Self {
        Self { root: "/".into() }
    }

    pub fn p(&self, rel: &str) -> PathBuf {
        self.root.join(rel.trim_start_matches('/'))
    }
}

/// One `config.txt` line unkvm needs for the chosen hardware.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootLine {
    /// Exact line to add.
    pub line: &'static str,
    /// Overlay name, to look for an existing line.
    pub overlay: &'static str,
    pub why: &'static str,
}

/// Overlay lines the configuration needs. Names and parameters checked against
/// Raspberry Pi's `overlays/README` and PiKVM's `configs/os/boot-config/*.txt`
/// (`dwc2,dr_mode=peripheral` is what PiKVM uses on every OTG board).
/// A USB dongle and the serial MCU need no overlay.
pub fn boot_lines(cfg: &Config) -> Vec<BootLine> {
    let mut v = Vec::new();
    if cfg.hid.backend == HidBackendKind::Otg {
        v.push(BootLine {
            line: "dtoverlay=dwc2,dr_mode=peripheral",
            overlay: "dwc2",
            why: "USB OTG port as a device (hid.backend = \"otg\")",
        });
    }
    if cfg.hid.backend == HidBackendKind::McuSpi {
        v.push(BootLine {
            line: "dtoverlay=spi0-1cs",
            overlay: "spi0-1cs",
            why: "SPI link to the HID microcontroller (hid.backend = \"mcu-spi\")",
        });
    }
    if cfg.video.source == "v4l2" {
        v.push(BootLine {
            line: "dtoverlay=tc358743",
            overlay: "tc358743",
            why: "HDMI-CSI bridge (video.source = \"v4l2\"); PiKVM's Zero 2 W / Pi 3 configs add \
                  parameters (i2c_pins_28_29=1, cma overlay): copy them from PiKVM's config.txt",
        });
    }
    v
}

/// The Pi's firmware config: `/boot/firmware/config.txt` (Raspberry Pi OS, Bookworm) or
/// `/boot/config.txt` (PiKVM OS, older images).
pub fn boot_config_path(host: &Host) -> Option<PathBuf> {
    ["boot/firmware/config.txt", "boot/config.txt"]
        .iter()
        .map(|p| host.p(p))
        .find(|p| p.is_file())
}

/// Does `config.txt` text already have an active `dtoverlay=<overlay>` line (with or without
/// parameters)?
pub fn has_overlay(config_txt: &str, overlay: &str) -> bool {
    config_txt.lines().any(|l| {
        let l = l.trim();
        l.strip_prefix("dtoverlay=").is_some_and(|rest| {
            let name = rest.split(',').next().unwrap_or("");
            name == overlay
        })
    })
}

/// What is known about PiKVM's own software on this host.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pikvm {
    /// `/etc/kvmd` or `/usr/bin/kvmd` exists.
    pub installed: bool,
    /// kvmd is enabled at boot (systemd `*.wants/kvmd.service` or an OpenRC runlevel entry).
    pub enabled: bool,
    /// Running processes that belong to it: (pid, name).
    pub running: Vec<(u32, String)>,
    /// Separate helper processes of PiKVM (kvmd-pst, ttyd, nginx, ...): (pid, name). They can
    /// stay up while kvmd is stopped, so they do not count as "kvmd running".
    pub helpers: Vec<(u32, String)>,
}

/// What a process is, as far as PiKVM is concerned.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    /// The kvmd daemon itself, or ustreamer.
    Main,
    /// Another process of the PiKVM stack.
    Helper,
    Other,
}

fn basename(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

/// Classify a process by its `comm` and the NUL-separated `argv` of its command line.
fn classify(comm: &str, argv: &[&str]) -> Kind {
    if comm.starts_with("unkvm") {
        return Kind::Other;
    }
    // The kvmd daemon is `kvmd` itself or an interpreter running the `kvmd` script.
    let script = match argv.first().map(|a| basename(a)) {
        Some(a) if a.starts_with("python") || a == "env" => argv.get(1).map(|a| basename(a)),
        a => a,
    };
    // kvmd may retitle itself ("kvmd: main"), but never to "kvmd-<helper>".
    let titled = |s: &str| s == "kvmd" || s.starts_with("kvmd:") || s.starts_with("kvmd/");
    if titled(comm)
        || argv.first().is_some_and(|a| titled(a))
        || script == Some("kvmd")
        || comm.starts_with("ustreamer")
    {
        return Kind::Main;
    }
    if comm.starts_with("kvmd-")
        || argv.iter().any(|a| a.contains("kvmd")) && matches!(comm, "ttyd" | "nginx" | "janus")
    {
        return Kind::Helper;
    }
    Kind::Other
}

fn dir_entries(p: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect()
}

/// Is kvmd enabled at boot under `host` (systemd or OpenRC)?
pub fn kvmd_enabled(host: &Host) -> bool {
    for d in ["etc/systemd/system", "usr/lib/systemd/system"] {
        let hit = dir_entries(&host.p(d)).iter().any(|w| {
            w.extension().is_some_and(|e| e == "wants")
                && (w.join("kvmd.service").exists() || w.join("kvmd.service").is_symlink())
        });
        if hit {
            return true;
        }
    }
    dir_entries(&host.p("etc/runlevels"))
        .iter()
        .any(|r| r.join("kvmd").exists() || r.join("kvmd").is_symlink())
}

/// Look for PiKVM's processes (`kvmd`, `ustreamer`, its nginx, janus) in `/proc`.
pub fn pikvm(host: &Host) -> Pikvm {
    let own = std::process::id();
    let mut running = Vec::new();
    let mut helpers = Vec::new();
    for e in dir_entries(&host.p("proc")) {
        let Some(pid) = e
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own {
            continue;
        }
        let comm = std::fs::read_to_string(e.join("comm"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let raw = std::fs::read(e.join("cmdline")).unwrap_or_default();
        let argv: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        match classify(&comm, &argv) {
            Kind::Main => running.push((pid, comm)),
            Kind::Helper => helpers.push((pid, comm)),
            Kind::Other => {}
        }
    }
    running.sort();
    helpers.sort();
    Pikvm {
        installed: host.p("etc/kvmd").is_dir() || host.p("usr/bin/kvmd").exists(),
        enabled: kvmd_enabled(host),
        running,
        helpers,
    }
}

/// Which processes have `paths` open: (pid, process name, path). Needs root to see other
/// users' processes; `None` when `/proc` could not be read at all.
pub fn holders(host: &Host, paths: &[PathBuf]) -> Option<Vec<(u32, String, PathBuf)>> {
    let procs = dir_entries(&host.p("proc"));
    let mut out = Vec::new();
    let mut readable = false;
    for e in procs {
        let Some(pid) = e
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(e.join("fd")) else {
            continue;
        };
        readable = true;
        for fd in fds.flatten() {
            if let Ok(t) = std::fs::read_link(fd.path()) {
                if paths.contains(&t) {
                    let comm = std::fs::read_to_string(e.join("comm"))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if !out.iter().any(|(p, _, q)| *p == pid && *q == t) {
                        out.push((pid, comm, t));
                    }
                }
            }
        }
    }
    readable.then_some(out)
}

/// Board model from the device tree, e.g. "Raspberry Pi Zero 2 W Rev 1.0".
pub fn pi_model(host: &Host) -> Option<String> {
    let s = std::fs::read(host.p("proc/device-tree/model")).ok()?;
    let s = String::from_utf8_lossy(&s);
    let s = s.trim_matches(['\0', '\n', ' ']);
    (!s.is_empty()).then(|| s.to_string())
}

fn kernel_machine() -> String {
    // SAFETY: uname fills a plain struct of byte arrays.
    unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut u) != 0 {
            return "unknown".into();
        }
        std::ffi::CStr::from_ptr(u.machine.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

/// UDC names in `/sys/class/udc`.
pub fn udcs(host: &Host) -> Vec<String> {
    let mut v: Vec<String> = dir_entries(&host.p("sys/class/udc"))
        .iter()
        .filter_map(|p| Some(p.file_name()?.to_str()?.to_string()))
        .collect();
    v.sort();
    v
}

/// The commands that stop PiKVM for a trial and bring it back.
pub const STOP_PIKVM: &str = "systemctl stop kvmd";
pub const START_PIKVM: &str = "systemctl start kvmd";

/// The "beside PiKVM" explanation, shared by `doctor` and `install`.
pub fn beside_pikvm_lines() -> Vec<String> {
    vec![
        "unkvm and PiKVM's kvmd (with its ustreamer) cannot use the capture device and the HID \
         link at the same time: whichever starts second fails or fights for them."
            .into(),
        format!(
            "to try unkvm without changing PiKVM: `{STOP_PIKVM}`, run unkvm, then `{START_PIKVM}`."
        ),
        "PiKVM's web server (kvmd-nginx, ports 80/443) can stay up: unkvm listens on its own \
         ports (default 8080 HTTPS), but the PiKVM page shows an error while kvmd is stopped."
            .into(),
    ]
}

/// Print the report. `cfg_path` is only used in messages.
/// Whether the config file's filesystem is read-only, and what that means. Checks with
/// `statvfs`; nothing is written.
pub fn storage_lines(cfg_path: &Path) -> Vec<String> {
    storage_lines_with(cfg_path, &crate::state::fs_readonly)
}

pub fn storage_lines_with(cfg_path: &Path, ro: &dyn Fn(&Path) -> bool) -> Vec<String> {
    vec![if ro(cfg_path) {
        format!(
            "config storage: the filesystem of {} is READ-ONLY. Settings changed in the web UI \
             are kept in memory only (lost at restart); the password cannot be set until you \
             remount it read-write (`mount -o remount,rw /`); a generated TLS certificate is \
             not kept (set tls.cert and tls.key)",
            cfg_path.display()
        )
    } else {
        format!(
            "config storage: the filesystem of {} is writable; settings changed in the web UI \
             are saved there",
            cfg_path.display()
        )
    }]
}

pub fn run(cfg: &Config, cfg_path: &Path) {
    run_on(&Host::real(), cfg, cfg_path, true)
}

pub fn run_on(host: &Host, cfg: &Config, cfg_path: &Path, probe_devices: bool) {
    println!("unkvm {} doctor", env!("CARGO_PKG_VERSION"));
    println!("config: {}", cfg_path.display());
    for l in storage_lines(cfg_path) {
        println!("{l}");
    }

    // System
    println!("system:");
    let bits = if cfg!(target_pointer_width = "32") {
        "32-bit"
    } else {
        "64-bit"
    };
    println!(
        "  {}; kernel {}; this unkvm is a {bits} build",
        pi_model(host).unwrap_or_else(|| "not a Raspberry Pi (no device-tree model)".into()),
        kernel_machine()
    );

    // Video capture
    println!("video capture:");
    println!(
        "  configured: video.source = \"{}\", video.device = \"{}\"",
        cfg.video.source, cfg.video.device
    );
    let found = if probe_devices {
        crate::video::v4l2::detect::scan_dir(&host.p("dev"))
    } else {
        Vec::new()
    };
    let chosen = crate::video::v4l2::detect::choose(&found, crate::video::v4l2::detect::Want::Any);
    println!(
        "  {}",
        crate::video::v4l2::detect::describe(&found, chosen)
            .trim_start_matches("video: auto-detect: ")
    );
    println!(
        "  MJPEG software decoder: {}",
        crate::video::jpeg::decoder_description()
    );
    match &cfg.video.source[..] {
        "test" | "test-still" => println!(
            "  note: video.source is \"{}\": the browser will show a moving test pattern, not the \
             target. Set video.source = \"auto\" (or \"uvc\" for a USB dongle, \"v4l2\" for a CSI \
             bridge).",
            cfg.video.source
        ),
        _ if probe_devices && chosen.is_none() => println!(
            "  missing: no usable capture device. A USB HDMI dongle needs no overlay (check the \
             cable and `unkvm video-formats`); a CSI bridge needs dtoverlay=tc358743. If PiKVM is \
             running, it may be holding the device (see below)."
        ),
        _ => {}
    }
    if probe_devices {
        match crate::video::probe_m2m(Path::new(&cfg.video.encoder_device)) {
            Ok(d) => println!("  encoder: hardware H.264 at {d}"),
            Err(e) => println!(
                "  encoder: no hardware H.264 encoder ({e}); the software encoder is used{}",
                if cfg!(feature = "sw-encoder") {
                    ""
                } else {
                    " -- but this build has none, so there will be no video"
                }
            ),
        }
    }

    // Audio
    println!("audio:");
    for l in crate::audio::doctor(&cfg.audio, &cfg.video.device, &host.root) {
        println!("  {l}");
    }

    println!("microphone (viewer to target):");
    for l in crate::mic::doctor(cfg, &host.root) {
        println!("  {l}");
    }

    println!("camera (viewer to target):");
    for l in crate::camera::doctor(cfg, &host.root) {
        println!("  {l}");
    }

    println!("virtual media (docs/virtual-media.md):");
    for l in crate::media::doctor(cfg, &host.root) {
        println!("  {l}");
    }

    // HID
    println!("hid:");
    println!("  configured: hid.backend = {:?}", cfg.hid.backend);
    match cfg.hid.backend {
        HidBackendKind::Mock | HidBackendKind::Auto if cfg.hid.device.is_empty() => println!(
            "  note: no HID backend is configured, so keyboard and mouse input goes nowhere (mock). \
             Set hid.backend to \"mcu-spi\", \"mcu-serial\" (with hid.device) or \"otg\"."
        ),
        _ => {}
    }
    let udc = udcs(host);
    println!(
        "  USB device controller (UDC): {}",
        if udc.is_empty() {
            "none".to_string()
        } else {
            udc.join(", ")
        }
    );
    if cfg.hid.backend == HidBackendKind::Otg && udc.is_empty() {
        println!(
            "  missing: hid.backend = \"otg\" needs a UDC; add dtoverlay=dwc2,dr_mode=peripheral \
             to config.txt and reboot (a Zero 2 W's only USB port cannot be both the OTG HID and \
             a dongle's host port)"
        );
    }
    if cfg.hid.backend == HidBackendKind::Otg || !udc.is_empty() {
        println!("  usb gadget (hid.backend = \"otg\", docs/gadget.md):");
        let map = |p: &Path| host.p(&p.to_string_lossy());
        for l in crate::hid::otg::gadget::doctor(&cfg.hid.otg, &map) {
            println!("    {l}");
        }
    }
    if !cfg.hid.device.is_empty() {
        let p = host.p(&cfg.hid.device);
        println!(
            "  serial HID device {}: {}",
            cfg.hid.device,
            if p.exists() { "present" } else { "missing" }
        );
    } else {
        let present: Vec<&str> = [
            "/dev/kvmd-hid",
            "/dev/ttyAMA0",
            "/dev/ttyACM0",
            "/dev/ttyUSB0",
        ]
        .into_iter()
        .filter(|d| host.p(d).exists())
        .collect();
        println!(
            "  serial devices that could be an MCU HID: {}",
            if present.is_empty() {
                "none".to_string()
            } else {
                present.join(", ")
            }
        );
    }
    println!("  spi:");
    for l in crate::hid::mcu::spi::doctor(&cfg.hid.spi) {
        println!("    {l}");
    }
    if matches!(
        cfg.hid.backend,
        HidBackendKind::McuSpi | HidBackendKind::McuSerial
    ) || (cfg.hid.backend == HidBackendKind::Auto && !cfg.hid.device.is_empty())
    {
        let kvmd_yaml: String = ["etc/kvmd/main.yaml", "etc/kvmd/override.yaml"]
            .iter()
            .filter_map(|f| std::fs::read_to_string(host.p(f)).ok())
            .collect::<Vec<_>>()
            .join("\n");
        let chip_present = host.p(&cfg.hid.gpio_device).exists();
        for l in reset_line_report(
            &cfg.hid,
            chip_present,
            host.p("etc/kvmd").is_dir(),
            &kvmd_yaml,
        ) {
            println!("  {l}");
        }
    }

    // Boot config
    let lines = boot_lines(cfg);
    println!("boot config:");
    match boot_config_path(host) {
        None => println!("  no config.txt found under /boot (not a Raspberry Pi image?)"),
        Some(p) => {
            let txt = std::fs::read_to_string(&p).unwrap_or_default();
            if lines.is_empty() {
                println!(
                    "  {}: nothing needed for the configured hardware",
                    p.display()
                );
            }
            for b in &lines {
                if has_overlay(&txt, b.overlay) {
                    println!("  ok: {} has {} ({})", p.display(), b.overlay, b.why);
                } else {
                    println!(
                        "  missing: add `{}` to {} and reboot ({})",
                        b.line,
                        p.display(),
                        b.why
                    );
                }
            }
        }
    }

    // PiKVM
    println!("PiKVM:");
    let pk = pikvm(host);
    if !pk.installed && pk.running.is_empty() && pk.helpers.is_empty() {
        println!("  PiKVM software not found");
    } else {
        println!(
            "  PiKVM is installed; kvmd is {} at boot and {} now",
            if pk.enabled { "enabled" } else { "not enabled" },
            if pk.running.is_empty() {
                "not running".to_string()
            } else {
                format!(
                    "running ({})",
                    pk.running
                        .iter()
                        .map(|(p, n)| format!("{n} pid {p}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        );
        if !pk.helpers.is_empty() {
            println!(
                "  PiKVM helpers still up: {}",
                pk.helpers
                    .iter()
                    .map(|(p, n)| format!("{n} pid {p}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if !pk.running.is_empty() || pk.enabled {
            for l in beside_pikvm_lines() {
                println!("  {l}");
            }
        }
    }
    if probe_devices {
        let mut watch: Vec<PathBuf> = found.iter().map(|c| c.path.clone()).collect();
        watch.push(host.p(&cfg.hid.spi.device_path()));
        if !cfg.hid.device.is_empty() {
            watch.push(host.p(&cfg.hid.device));
        }
        match holders(host, &watch) {
            None => println!(
                "  could not read /proc/*/fd: run doctor as root to see who holds the devices"
            ),
            Some(h) if h.is_empty() => println!("  no process has the video or HID devices open"),
            Some(h) => {
                for (pid, name, path) in h {
                    println!("  {} is held open by {name} (pid {pid})", path.display());
                }
            }
        }
    }

    // Network
    println!("network:");
    println!(
        "  web UI: {} ({}); to open in the firewall: tcp {}, udp {}{}",
        cfg.server.listen,
        if cfg.tls.enabled {
            "HTTPS"
        } else {
            "plain HTTP"
        },
        port_of(&cfg.server.listen),
        cfg.webrtc.udp_port,
        if cfg.webrtc.tcp_port == 0 {
            String::new()
        } else {
            format!(", tcp {}", cfg.webrtc.tcp_port)
        }
    );
    println!("tls:");
    if !cfg.tls.enabled {
        println!("  TLS disabled (plain HTTP)");
    } else if !cfg.tls.cert.is_empty() {
        println!("  certificate from tls.cert (the local CA is not used)");
    } else {
        let dir = cfg_path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        let s = crate::web::localca::status(dir, crate::web::localca::now_unix());
        for line in crate::web::localca::report(&s) {
            println!("  {line}");
        }
    }
    println!("webrtc:");
    for line in crate::webrtc::doctor(&cfg.webrtc) {
        println!("  {line}");
    }
    println!("remote:");
    for line in crate::remote::doctor(cfg, cfg_path) {
        println!("  {line}");
    }
    println!("dns:");
    for line in
        crate::resolve::block_on(crate::resolve::global().doctor_lines()).unwrap_or_default()
    {
        println!("  {line}");
    }
    println!("nat:");
    for line in crate::nat::doctor_lines(
        &crate::nat::effective(cfg),
        cfg.webrtc.udp_port,
        cfg.webrtc.tcp_port,
    ) {
        println!("  {line}");
    }
    println!("link:");
    for line in crate::link::doctor(cfg, cfg_path) {
        println!("  {line}");
    }
}

/// Doctor lines about the MCU reset line. Without one: say so and print the config lines to
/// add (PiKVM's values when PiKVM is installed). `kvmd_yaml` is the text of kvmd's own config
/// overrides, only quoted back to the user (unkvm never reads kvmd's config when running).
pub fn reset_line_report(
    h: &crate::hid::HidConfig,
    chip_present: bool,
    pikvm_installed: bool,
    kvmd_yaml: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    if h.reset_pin < 0 {
        out.push(
            "missing: no reset line configured (hid.reset_pin = -1): the \"Reset HID\" button \
             cannot work and the MCU is not reset when unkvm starts (kvmd resets it)."
                .to_string(),
        );
        out.push(format!(
            "  {}add to the [hid] section of the config file:",
            if pikvm_installed {
                "PiKVM is installed here. For PiKVM v1 with the SPI HID (Pi 2/3/Zero 2 W; kvmd's values), "
            } else {
                "For PiKVM v1 hardware with the SPI HID (Pi 2/3/Zero 2 W; kvmd's values), "
            }
        ));
        for l in [
            "reset_pin = 25",
            "reset_inverted = true",
            "reset_self = true",
        ] {
            out.push(format!("    {l}"));
        }
        let kv: Vec<&str> = kvmd_yaml
            .lines()
            .map(str::trim)
            .filter(|l| {
                [
                    "reset_pin:",
                    "reset_inverted:",
                    "reset_self:",
                    "reset_delay:",
                ]
                .iter()
                .any(|k| l.starts_with(k))
            })
            .collect();
        if !kv.is_empty() {
            out.push(format!(
                "  kvmd's config (/etc/kvmd) sets: {}; use the same values",
                kv.join(", ")
            ));
        }
        return out;
    }
    out.push(format!(
        "reset line: {} line {}, idles {}, pulse {} ms, then wait {} ms; at start: {}; when \
         the MCU asks for a reset: {}",
        h.gpio_device,
        h.reset_pin,
        if h.reset_inverted {
            "high, reset pulls it low"
        } else {
            "low, reset drives it high"
        },
        (h.reset_delay * 1000.0).round(),
        (h.reset_settle * 1000.0).round(),
        if h.reset_on_start {
            "reset"
        } else {
            "no reset"
        },
        if h.reset_self {
            "it reboots itself (reset_self = true)"
        } else {
            "unkvm pulses the line"
        }
    ));
    if !chip_present {
        out.push(format!(
            "missing: GPIO chip {} does not exist (hid.gpio_device)",
            h.gpio_device
        ));
    }
    out
}

/// The port of a "host:port" listen address.
pub fn port_of(listen: &str) -> String {
    listen.rsplit(':').next().unwrap_or(listen).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fake() -> (tempfile::TempDir, Host) {
        let d = tempfile::tempdir().unwrap();
        let h = Host {
            root: d.path().into(),
        };
        (d, h)
    }

    fn proc(h: &Host, pid: u32, comm: &str, cmdline: &str) {
        let d = h.p(&format!("proc/{pid}"));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
        fs::write(d.join("cmdline"), cmdline.replace(' ', "\0")).unwrap();
    }

    #[test]
    fn helpers_alone_do_not_mean_kvmd_runs() {
        let (_d, h) = fake();
        proc(
            &h,
            407,
            "kvmd-pst",
            "/usr/bin/python3 /usr/bin/kvmd-pst --run",
        );
        proc(
            &h,
            412,
            "ttyd",
            "ttyd --interface=/run/kvmd/ttyd.sock login",
        );
        proc(
            &h,
            435,
            "nginx",
            "nginx -p /etc/kvmd/nginx -c /run/kvmd/nginx.conf",
        );
        proc(&h, 500, "sh", "sh -c sleep 5; systemctl start kvmd");
        proc(&h, 501, "systemctl", "systemctl start kvmd");
        let p = pikvm(&h);
        assert!(p.running.is_empty(), "{:?}", p.running);
        let pids: Vec<u32> = p.helpers.iter().map(|r| r.0).collect();
        assert_eq!(pids, [407, 412, 435]);
    }

    #[test]
    fn kvmd_daemon_forms() {
        assert_eq!(classify("kvmd", &["kvmd"]), Kind::Main);
        assert_eq!(
            classify("python3", &["/usr/bin/python3", "/usr/bin/kvmd", "--run"]),
            Kind::Main
        );
        assert_eq!(
            classify("python3", &["/usr/bin/python3", "/usr/bin/kvmd-pst"]),
            Kind::Other
        );
        assert_eq!(classify("vim", &["vim", "kvmd.conf"]), Kind::Other);
    }

    #[test]
    fn overlay_matching() {
        let t = "# c\ndtoverlay=dwc2,dr_mode=peripheral\n#dtoverlay=spi0-1cs\ndtoverlay=spi0-2cs\n";
        assert!(has_overlay(t, "dwc2"));
        assert!(!has_overlay(t, "spi0-1cs"), "commented out");
        assert!(!has_overlay(t, "spi0"), "prefix is not a match");
        assert!(!has_overlay(t, "tc358743"));
    }

    #[test]
    fn boot_lines_follow_the_hardware() {
        let mut c = Config::default();
        assert!(boot_lines(&c).is_empty(), "test pattern, mock hid: nothing");
        c.hid.backend = HidBackendKind::McuSpi;
        c.video.source = "uvc".into();
        let l = boot_lines(&c);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].line, "dtoverlay=spi0-1cs");
        c.hid.backend = HidBackendKind::Otg;
        c.video.source = "v4l2".into();
        let l: Vec<_> = boot_lines(&c).iter().map(|b| b.line).collect();
        assert_eq!(
            l,
            ["dtoverlay=dwc2,dr_mode=peripheral", "dtoverlay=tc358743"]
        );
        c.hid.backend = HidBackendKind::McuSerial;
        c.video.source = "auto".into();
        assert!(
            boot_lines(&c).is_empty(),
            "serial MCU and a dongle need no overlay"
        );
    }

    #[test]
    fn boot_config_prefers_firmware_dir() {
        let (_d, h) = fake();
        assert_eq!(boot_config_path(&h), None);
        fs::create_dir_all(h.p("boot/firmware")).unwrap();
        fs::write(h.p("boot/config.txt"), "").unwrap();
        assert_eq!(boot_config_path(&h), Some(h.p("boot/config.txt")));
        fs::write(h.p("boot/firmware/config.txt"), "").unwrap();
        assert_eq!(boot_config_path(&h), Some(h.p("boot/firmware/config.txt")));
    }

    #[test]
    fn finds_pikvm_processes_and_not_itself_or_others() {
        let (_d, h) = fake();
        proc(&h, 100, "kvmd", "/usr/bin/python3 /usr/bin/kvmd --run");
        proc(&h, 101, "ustreamer", "ustreamer --device=/dev/kvmd-video");
        proc(
            &h,
            102,
            "nginx",
            "nginx -p /etc/kvmd/nginx -c /run/kvmd/nginx.conf",
        );
        proc(&h, 103, "sshd", "sshd");
        proc(&h, 104, "unkvm", "/usr/local/bin/unkvm serve");
        proc(&h, std::process::id(), "kvmd", "kvmd");
        let p = pikvm(&h);
        let pids: Vec<u32> = p.running.iter().map(|r| r.0).collect();
        assert_eq!(pids, [100, 101]);
        assert_eq!(p.helpers.iter().map(|r| r.0).collect::<Vec<_>>(), [102]);
        assert!(!p.installed && !p.enabled);
    }

    #[test]
    fn kvmd_enabled_systemd_and_openrc() {
        let (_d, h) = fake();
        assert!(!kvmd_enabled(&h));
        fs::create_dir_all(h.p("etc/systemd/system/multi-user.target.wants")).unwrap();
        fs::write(
            h.p("etc/systemd/system/multi-user.target.wants/other.service"),
            "",
        )
        .unwrap();
        assert!(!kvmd_enabled(&h));
        std::os::unix::fs::symlink(
            "/usr/lib/systemd/system/kvmd.service",
            h.p("etc/systemd/system/multi-user.target.wants/kvmd.service"),
        )
        .unwrap();
        assert!(
            kvmd_enabled(&h),
            "a dangling symlink still counts as enabled"
        );
        let (_d2, h2) = fake();
        fs::create_dir_all(h2.p("etc/runlevels/default")).unwrap();
        std::os::unix::fs::symlink("/etc/init.d/kvmd", h2.p("etc/runlevels/default/kvmd")).unwrap();
        assert!(kvmd_enabled(&h2));
    }

    #[test]
    fn holders_reads_fd_links() {
        let (_d, h) = fake();
        proc(&h, 200, "ustreamer", "ustreamer");
        fs::create_dir_all(h.p("proc/200/fd")).unwrap();
        std::os::unix::fs::symlink("/dev/video0", h.p("proc/200/fd/5")).unwrap();
        std::os::unix::fs::symlink("/dev/null", h.p("proc/200/fd/6")).unwrap();
        let got = holders(&h, &[PathBuf::from("/dev/video0")]).unwrap();
        assert_eq!(
            got,
            [(200, "ustreamer".into(), PathBuf::from("/dev/video0"))]
        );
        let (_d2, h2) = fake();
        assert_eq!(holders(&h2, &[]), None, "no readable /proc");
    }

    #[test]
    fn model_and_udc() {
        let (_d, h) = fake();
        assert_eq!(pi_model(&h), None);
        fs::create_dir_all(h.p("proc/device-tree")).unwrap();
        fs::write(
            h.p("proc/device-tree/model"),
            "Raspberry Pi Zero 2 W Rev 1.0\0",
        )
        .unwrap();
        assert_eq!(pi_model(&h).unwrap(), "Raspberry Pi Zero 2 W Rev 1.0");
        fs::create_dir_all(h.p("sys/class/udc/fe980000.usb")).unwrap();
        assert_eq!(udcs(&h), ["fe980000.usb"]);
    }

    #[test]
    fn reset_line_advice() {
        let mut h = crate::hid::HidConfig::default();
        let l = reset_line_report(
            &h,
            true,
            true,
            "  hid:\n    reset_pin: 25\n    reset_inverted: true\n",
        );
        assert!(l[0].starts_with("missing: no reset line configured"));
        assert!(l[1].contains("PiKVM is installed"));
        assert_eq!(
            &l[2..5],
            [
                "    reset_pin = 25",
                "    reset_inverted = true",
                "    reset_self = true"
            ]
        );
        assert!(l[5].contains("reset_pin: 25, reset_inverted: true"));
        let l = reset_line_report(&h, true, false, "");
        assert_eq!(l.len(), 5, "no kvmd line without kvmd config: {l:?}");
        h.reset_pin = 25;
        h.reset_inverted = true;
        h.reset_self = true;
        let l = reset_line_report(&h, false, false, "");
        assert!(l[0].contains("line 25, idles high"), "{}", l[0]);
        assert!(l[0].contains("pulse 100 ms, then wait 1000 ms; at start: reset"));
        assert!(l[1].starts_with("missing: GPIO chip"));
    }

    #[test]
    fn port_extraction() {
        assert_eq!(port_of("0.0.0.0:8080"), "8080");
        assert_eq!(port_of("[::]:443"), "443");
    }

    #[test]
    fn report_runs_on_an_empty_tree() {
        let (_d, h) = fake();
        run_on(&h, &Config::default(), Path::new("/x/config.toml"), false);
    }
}

#[cfg(test)]
mod storage_tests {
    use super::*;

    #[test]
    fn says_whether_the_config_disk_is_read_only() {
        let p = Path::new("/etc/unkvm/config.toml");
        let t = storage_lines_with(p, &|_| true).join("\n");
        assert!(t.contains("READ-ONLY") && t.contains("memory only"), "{t}");
        let t = storage_lines_with(p, &|_| false).join("\n");
        assert!(t.contains("writable"), "{t}");
        assert!(!storage_lines(Path::new("/nonexistent/x/config.toml")).is_empty());
    }
}
