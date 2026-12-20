// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `unkvm install`: config file, binary, service. Never touches `/boot`: it prints the
//! lines to add. With `--root DIR` every path lives under DIR (for tests and image builds)
//! and no command is run.

use crate::config::Config;
use crate::doctor::{self, Host};
use crate::hid::HidBackendKind;
use anyhow::{bail, Context};
use clap::ValueEnum;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Where the binary is installed (the service refers to this path).
pub const BIN_PATH: &str = "/usr/local/bin/unkvm";
const CONFIG: &str = "/etc/unkvm/config.toml";
const SYSTEMD_UNIT: &str = "/etc/systemd/system/unkvm.service";
const OPENRC_SCRIPT: &str = "/etc/init.d/unkvm";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Init {
    Auto,
    Systemd,
    Openrc,
}

#[derive(Debug, Clone, clap::Args)]
pub struct InstallOpts {
    /// Install under this directory instead of / (nothing is run, nothing outside it is touched)
    #[arg(long, default_value = "/")]
    pub root: PathBuf,
    /// Service manager: auto-detected by default
    #[arg(long, value_enum, default_value = "auto")]
    pub init: Init,
    /// For a new config file: the video source (test, auto, uvc, v4l2)
    #[arg(long)]
    pub video_source: Option<String>,
    /// For a new config file: the HID backend (mock, mcu-spi, mcu-serial, otg).
    /// mcu-spi writes PiKVM v1 / Zero 2 W's stock pins.
    #[arg(long)]
    pub hid: Option<String>,
    /// Write everything but do not enable the service at boot
    #[arg(long)]
    pub no_enable: bool,
    /// Enable the service although PiKVM's kvmd is enabled at boot (they cannot run together)
    #[arg(long)]
    pub allow_with_kvmd: bool,
    /// Do not copy this executable to /usr/local/bin/unkvm
    #[arg(long)]
    pub no_copy_binary: bool,
}

/// Config text for a new install: defaults plus the chosen hardware.
pub fn new_config(video: Option<&str>, hid: Option<&str>) -> anyhow::Result<Config> {
    let mut c = Config::default();
    if let Some(v) = video {
        if !["test", "test-still", "auto", "uvc", "v4l2"].contains(&v) {
            bail!("--video-source {v:?}: expected test, auto, uvc or v4l2");
        }
        c.video.source = v.into();
    }
    if let Some(h) = hid {
        c.hid.backend = match h {
            "mock" => HidBackendKind::Mock,
            "mcu-serial" => HidBackendKind::McuSerial,
            "mcu-spi" => HidBackendKind::McuSpi,
            "otg" => HidBackendKind::Otg,
            _ => bail!("--hid {h:?}: expected mock, mcu-spi, mcu-serial or otg"),
        };
        if c.hid.backend == HidBackendKind::McuSpi {
            // kvmd configs/kvmd/main/v1-hdmiusb-zero2w.yaml
            let h = &mut c.hid;
            h.reset_pin = 25;
            h.reset_inverted = true;
            h.reset_self = true;
            h.power_detect_pin = 16;
            h.power_detect_pull_down = true;
            h.spi.sw_cs_pin = 7;
            h.spi.sw_cs_per_byte = true;
        }
    }
    Ok(c)
}

pub fn systemd_unit() -> String {
    format!(
        "[Unit]\n\
Description=unkvm: KVM over IP\n\
After=network-online.target\n\
Wants=network-online.target\n\
# unkvm and PiKVM's kvmd cannot hold the capture device and the HID link together:\n\
# starting either one stops the other.\n\
Conflicts=kvmd.service\n\
\n\
[Service]\n\
ExecStart={BIN_PATH} --config {CONFIG} serve\n\
Restart=on-failure\n\
RestartSec=3\n\
\n\
[Install]\n\
WantedBy=multi-user.target\n"
    )
}

pub fn openrc_script() -> String {
    format!(
        "#!/sbin/openrc-run\n\
# unkvm and PiKVM's kvmd cannot hold the capture device and the HID link together:\n\
# stop kvmd (rc-service kvmd stop) before starting this.\n\
name=\"unkvm\"\n\
description=\"KVM over IP\"\n\
command=\"{BIN_PATH}\"\n\
command_args=\"--config {CONFIG} serve\"\n\
command_background=true\n\
pidfile=\"/run/unkvm.pid\"\n\
output_log=\"/var/log/unkvm.log\"\n\
error_log=\"/var/log/unkvm.log\"\n\
\n\
depend() {{\n\
\tneed net\n\
}}\n"
    )
}

fn detect_init(host: &Host) -> anyhow::Result<Init> {
    if host.p("run/systemd/system").is_dir() {
        Ok(Init::Systemd)
    } else if host.p("sbin/openrc-run").exists() || host.p("usr/sbin/openrc-run").exists() {
        Ok(Init::Openrc)
    } else if host.p("etc/systemd/system").is_dir() {
        Ok(Init::Systemd)
    } else {
        bail!("cannot tell whether this system uses systemd or OpenRC: pass --init systemd or --init openrc")
    }
}

/// Write `data` to `path` through a temporary file and rename, creating directories.
fn write_atomic(path: &Path, data: &[u8], mode: u32) -> anyhow::Result<()> {
    let dir = path.parent().context("path has no parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("f")
    ));
    let _ = std::fs::remove_file(&tmp);
    let res = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        std::io::Write::write_all(&mut f, data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.with_context(|| format!("writing {}", path.display()))
}

fn symlink_force(target: &str, link: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(link.parent().context("no parent")?)?;
    let _ = std::fs::remove_file(link);
    std::os::unix::fs::symlink(target, link).with_context(|| format!("linking {}", link.display()))
}

/// Do the install; returns the lines to show the user. `exe` is the file to copy.
pub fn install(o: &InstallOpts, exe: &Path) -> anyhow::Result<Vec<String>> {
    let host = Host {
        root: o.root.clone(),
    };
    let real = o.root == Path::new("/");
    let init = if o.init == Init::Auto {
        detect_init(&host)?
    } else {
        o.init
    };
    let mut out = Vec::new();

    // PiKVM guard first: nothing is written if it refuses.
    let kvmd_on = doctor::kvmd_enabled(&host);
    if kvmd_on && !o.no_enable && !o.allow_with_kvmd {
        let mut m = vec![
            "PiKVM's kvmd is enabled at boot on this system, and unkvm cannot run beside it: both \
             want the capture device and the HID link."
                .to_string(),
        ];
        m.extend(doctor::beside_pikvm_lines());
        m.push(
            "Nothing was written. Re-run with --no-enable to install without starting at boot \
             (then start it by hand for a trial), or with --allow-with-kvmd if you will disable \
             kvmd yourself."
                .into(),
        );
        bail!("{}", m.join("\n"));
    }

    // Config: an existing one is never changed.
    let cfg_path = host.p(CONFIG);
    let cfg = if cfg_path.exists() {
        out.push(format!(
            "config: {} exists, left unchanged",
            cfg_path.display()
        ));
        Config::load(Some(&cfg_path))?
    } else {
        let c = new_config(o.video_source.as_deref(), o.hid.as_deref())?;
        write_atomic(&cfg_path, c.to_toml().as_bytes(), 0o600)?;
        out.push(format!(
            "config: wrote {} (mode 0600; set the password in the browser on first visit, or `unkvm passwd`)",
            cfg_path.display()
        ));
        c
    };

    // Binary.
    let dest = host.p(BIN_PATH);
    if o.no_copy_binary {
        out.push(format!(
            "binary: not copied; the service expects {BIN_PATH}"
        ));
    } else if same_file(exe, &dest) {
        out.push(format!("binary: already at {BIN_PATH}"));
    } else {
        let data = std::fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
        write_atomic(&dest, &data, 0o755)?;
        out.push(format!(
            "binary: copied {} to {}",
            exe.display(),
            dest.display()
        ));
    }

    // Service.
    let enable_cmd: String;
    match init {
        Init::Systemd => {
            let p = host.p(SYSTEMD_UNIT);
            write_atomic(&p, systemd_unit().as_bytes(), 0o644)?;
            out.push(format!("service: wrote {}", p.display()));
            if !o.no_enable {
                symlink_force(
                    SYSTEMD_UNIT,
                    &host.p("etc/systemd/system/multi-user.target.wants/unkvm.service"),
                )?;
                out.push("service: enabled at boot".into());
            }
            enable_cmd = "systemctl daemon-reload && systemctl start unkvm".into();
            if real {
                let ok = std::process::Command::new("systemctl")
                    .arg("daemon-reload")
                    .status()
                    .is_ok_and(|s| s.success());
                if !ok {
                    out.push("service: `systemctl daemon-reload` failed; run it yourself".into());
                }
            }
        }
        Init::Openrc => {
            let p = host.p(OPENRC_SCRIPT);
            write_atomic(&p, openrc_script().as_bytes(), 0o755)?;
            out.push(format!("service: wrote {}", p.display()));
            if !o.no_enable {
                symlink_force(OPENRC_SCRIPT, &host.p("etc/runlevels/default/unkvm"))?;
                out.push("service: enabled at boot (runlevel default)".into());
            }
            enable_cmd = "rc-service unkvm start".into();
        }
        Init::Auto => unreachable!(),
    }
    if o.no_enable {
        out.push("service: not enabled at boot (--no-enable)".into());
    }

    // Boot config: print only.
    let lines = doctor::boot_lines(&cfg);
    let bc = doctor::boot_config_path(&host);
    let txt = bc
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let missing: Vec<_> = lines.iter().filter(|b| !has_line(&txt, b)).collect();
    if lines.is_empty() {
        out.push(
            "boot config: nothing to add for this configuration (a USB dongle and a serial MCU need no overlay)"
                .into(),
        );
    } else if missing.is_empty() {
        out.push("boot config: the needed overlay lines are already there".into());
    } else {
        let file = bc
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "/boot/firmware/config.txt (or /boot/config.txt)".into());
        out.push(format!(
            "boot config: unkvm does not edit it. Add these lines to {file}, then reboot:"
        ));
        for b in missing {
            out.push(format!("    {}    # {}", b.line, b.why));
        }
    }

    // Ports.
    out.push(format!(
        "ports to open: tcp {} (web UI, {}), udp {} (WebRTC){}",
        doctor::port_of(&cfg.server.listen),
        if cfg.tls.enabled { "HTTPS" } else { "HTTP" },
        cfg.webrtc.udp_port,
        if cfg.webrtc.tcp_port == 0 {
            String::new()
        } else {
            format!(
                ", tcp {} (WebRTC over TCP, for networks that block UDP)",
                cfg.webrtc.tcp_port
            )
        }
    ));
    if kvmd_on {
        out.extend(doctor::beside_pikvm_lines());
    }
    out.push(format!("next: unkvm doctor, then `{enable_cmd}`"));
    Ok(out)
}

fn has_line(config_txt: &str, b: &doctor::BootLine) -> bool {
    doctor::has_overlay(config_txt, b.overlay)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn opts(root: &Path) -> InstallOpts {
        InstallOpts {
            root: root.into(),
            init: Init::Systemd,
            video_source: None,
            hid: None,
            no_enable: false,
            allow_with_kvmd: false,
            no_copy_binary: false,
        }
    }

    fn exe(dir: &Path) -> PathBuf {
        let p = dir.join("unkvm-src");
        fs::write(&p, b"binary").unwrap();
        p
    }

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn installs_under_root_and_only_there() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        fs::create_dir(&root).unwrap();
        let out = install(&opts(&root), &exe(d.path())).unwrap().join("\n");
        let cfg = root.join("etc/unkvm/config.toml");
        assert_eq!(mode(&cfg), 0o600);
        assert_eq!(
            fs::read_to_string(&cfg).unwrap(),
            Config::default().to_toml()
        );
        assert_eq!(mode(&root.join("usr/local/bin/unkvm")), 0o755);
        assert_eq!(
            fs::read(root.join("usr/local/bin/unkvm")).unwrap(),
            b"binary"
        );
        let unit = fs::read_to_string(root.join("etc/systemd/system/unkvm.service")).unwrap();
        assert!(
            unit.contains("ExecStart=/usr/local/bin/unkvm --config /etc/unkvm/config.toml serve")
        );
        assert!(unit.contains("Conflicts=kvmd.service"));
        let link = root.join("etc/systemd/system/multi-user.target.wants/unkvm.service");
        assert_eq!(
            fs::read_link(link).unwrap(),
            Path::new("/etc/systemd/system/unkvm.service")
        );
        assert!(
            !root.join("boot").exists(),
            "/boot is never created or changed"
        );
        assert!(out.contains("tcp 8080") && out.contains("udp 8090") && out.contains("tcp 8090"));
        assert!(
            out.contains("nothing to add"),
            "default config needs no overlay: {out}"
        );
    }

    #[test]
    fn existing_config_is_kept_and_decides_the_overlay_lines() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        fs::create_dir_all(root.join("etc/unkvm")).unwrap();
        fs::write(
            root.join("etc/unkvm/config.toml"),
            "[hid]\nbackend = \"mcu-spi\"\n[auth]\npassword_hash = \"keepme\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("boot")).unwrap();
        fs::write(root.join("boot/config.txt"), "dtoverlay=disable-bt\n").unwrap();
        let before = fs::read_to_string(root.join("boot/config.txt")).unwrap();
        let out = install(&opts(&root), &exe(d.path())).unwrap().join("\n");
        assert!(fs::read_to_string(root.join("etc/unkvm/config.toml"))
            .unwrap()
            .contains("keepme"));
        assert!(out.contains("dtoverlay=spi0-1cs"));
        assert!(out.contains("boot/config.txt"));
        assert_eq!(
            fs::read_to_string(root.join("boot/config.txt")).unwrap(),
            before
        );
        // Once the line is there, it is not asked for again.
        fs::write(root.join("boot/config.txt"), "dtoverlay=spi0-1cs\n").unwrap();
        let out = install(&opts(&root), &exe(d.path())).unwrap().join("\n");
        assert!(out.contains("already there"));
    }

    #[test]
    fn hardware_flags_shape_a_new_config() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        fs::create_dir(&root).unwrap();
        let mut o = opts(&root);
        o.hid = Some("mcu-spi".into());
        o.video_source = Some("uvc".into());
        let out = install(&o, &exe(d.path())).unwrap().join("\n");
        let c = Config::load(Some(&root.join("etc/unkvm/config.toml"))).unwrap();
        assert_eq!(c.hid.backend, HidBackendKind::McuSpi);
        assert_eq!((c.hid.reset_pin, c.hid.spi.sw_cs_pin), (25, 7));
        assert_eq!(c.video.source, "uvc");
        assert!(out.contains("dtoverlay=spi0-1cs"));
        o.hid = Some("nonsense".into());
        assert!(new_config(None, Some("nonsense")).is_err());
        assert!(new_config(Some("hdmi"), None).is_err());
    }

    #[test]
    fn refuses_when_kvmd_is_enabled_and_writes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        fs::create_dir_all(root.join("etc/systemd/system/multi-user.target.wants")).unwrap();
        symlink_force(
            "/usr/lib/systemd/system/kvmd.service",
            &root.join("etc/systemd/system/multi-user.target.wants/kvmd.service"),
        )
        .unwrap();
        let err = install(&opts(&root), &exe(d.path()))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("systemctl stop kvmd") && err.contains("--no-enable"),
            "{err}"
        );
        assert!(!root.join("etc/unkvm").exists());
        assert!(!root.join("etc/systemd/system/unkvm.service").exists());

        // --no-enable: installs, does not enable.
        let mut o = opts(&root);
        o.no_enable = true;
        install(&o, &exe(d.path())).unwrap();
        assert!(root.join("etc/systemd/system/unkvm.service").exists());
        assert!(!root
            .join("etc/systemd/system/multi-user.target.wants/unkvm.service")
            .exists());

        // --allow-with-kvmd: enables.
        let mut o = opts(&root);
        o.allow_with_kvmd = true;
        install(&o, &exe(d.path())).unwrap();
        assert!(root
            .join("etc/systemd/system/multi-user.target.wants/unkvm.service")
            .is_symlink());
    }

    #[test]
    fn openrc_script_and_runlevel() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        fs::create_dir(&root).unwrap();
        let mut o = opts(&root);
        o.init = Init::Openrc;
        install(&o, &exe(d.path())).unwrap();
        let s = root.join("etc/init.d/unkvm");
        assert_eq!(mode(&s), 0o755);
        assert!(fs::read_to_string(&s)
            .unwrap()
            .starts_with("#!/sbin/openrc-run\n"));
        assert_eq!(
            fs::read_link(root.join("etc/runlevels/default/unkvm")).unwrap(),
            Path::new("/etc/init.d/unkvm")
        );
        assert!(!root.join("etc/systemd").exists());
    }

    #[test]
    fn init_detection() {
        let d = tempfile::tempdir().unwrap();
        let h = Host {
            root: d.path().into(),
        };
        assert!(detect_init(&h).is_err());
        fs::create_dir_all(h.p("sbin")).unwrap();
        fs::write(h.p("sbin/openrc-run"), "").unwrap();
        assert_eq!(detect_init(&h).unwrap(), Init::Openrc);
        fs::create_dir_all(h.p("run/systemd/system")).unwrap();
        assert_eq!(
            detect_init(&h).unwrap(),
            Init::Systemd,
            "a running systemd wins"
        );
    }

    #[test]
    fn rerun_is_idempotent_and_copy_skipped_for_same_file() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        fs::create_dir(&root).unwrap();
        let e = exe(d.path());
        install(&opts(&root), &e).unwrap();
        let out = install(&opts(&root), &root.join("usr/local/bin/unkvm"))
            .unwrap()
            .join("\n");
        assert!(out.contains("already at"));
        assert!(out.contains("exists, left unchanged"));
        let mut o = opts(&root);
        o.no_copy_binary = true;
        assert!(install(&o, &e).unwrap().join("\n").contains("not copied"));
    }
}
