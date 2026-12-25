// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The USB composite gadget in configfs: declared in one place ([`spec`]), built, bound to the
//! UDC, and removed again, with plain file operations.
//!
//! Layout: gadget `[hid.otg] name` (default `unkvm`), config `c.1`, `hid.usb0` boot keyboard,
//! `hid.usb1` absolute pointer, `hid.usb2` relative (boot) pointer; optionally the microphone,
//! the camera, the virtual media drive (`mass_storage.usb0`) and the pen and touch digitizer
//! (`hid.usb3`). All paths are under
//! configurable roots so tests can use a temporary directory.
//!
//! Ownership: a gadget directory is unkvm's when its configuration string is [`CONFIG_MARK`].
//! A leftover of ours (a crashed unkvm) is removed at start; a gadget of the same name without
//! the mark, and every other gadget directory (e.g. PiKVM's `kvmd`), is never touched.
//!
//! Build and bind are separate steps ([`Gadget::create`], [`Gadget::bind`]) so that functions
//! that need userspace before the host may enumerate (UVC) can be waited for in between.

use super::descriptors as d;
use super::OtgConfig;
use anyhow::{bail, Context, Result};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const PROFILE: &str = "configs/c.1";
const LANG: &str = "strings/0x409";
pub const KEYBOARD_FUNC: &str = "hid.usb0";
pub const POINTER_ABS_FUNC: &str = "hid.usb1";
pub const POINTER_REL_FUNC: &str = "hid.usb2";
/// The pen and touch digitizer (`[hid.otg] digitizer`, docs/digitizer.md).
pub const DIGITIZER_FUNC: &str = "hid.usb3";
/// The microphone: a UAC2 function that only sends to the host (docs/microphone.md).
pub const MIC_FUNC: &str = "uac2.usb0";
/// The camera: a UVC function with one MJPEG format (docs/camera.md).
pub const CAMERA_FUNC: &str = "uvc.usb0";
/// The virtual media drive: a mass storage function with one removable LUN
/// (docs/virtual-media.md).
pub const MEDIA_FUNC: &str = "mass_storage.usb0";
/// The LUN of [`MEDIA_FUNC`] (configfs makes `lun.0` with the function).
pub const MEDIA_LUN: &str = "lun.0";
/// The configuration string of every gadget unkvm builds; it marks the gadget as ours.
pub const CONFIG_MARK: &str = "unkvm";
/// Where configfs is normally mounted; `modprobe libcomposite` is only tried below it.
const CONFIGFS: &str = "/sys/kernel/config";

/// One HID function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidFunction {
    /// configfs name, `hid.<instance>`.
    pub name: &'static str,
    pub protocol: u8,
    pub subclass: u8,
    pub report_length: usize,
    pub report_desc: std::borrow::Cow<'static, [u8]>,
}

/// A UAC2 microphone: 48 kHz, 16-bit, one channel, towards the host only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicFunction {
    pub name: &'static str,
    pub rate: u32,
    pub channels: u8,
    /// Bytes per sample.
    pub sample_size: u8,
}

/// A UVC camera: one MJPEG format with these frames, isochronous, no interrupt endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraFunction {
    pub name: &'static str,
    /// In the order they are made (the kernel numbers them in that order).
    pub frames: Vec<crate::camera::FrameSpec>,
    pub maxpacket: u32,
}

/// A mass storage function with one removable, read-only LUN, empty at start: the virtual
/// media drive. The image is inserted at run time (`crate::media`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MassStorageFunction {
    pub name: &'static str,
}

/// A function of the composite: HID, the UAC2 microphone, the UVC camera, mass storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Function {
    Hid(HidFunction),
    Mic(MicFunction),
    Camera(CameraFunction),
    MassStorage(MassStorageFunction),
}

impl Function {
    pub fn name(&self) -> &'static str {
        match self {
            Function::Hid(h) => h.name,
            Function::Mic(m) => m.name,
            Function::Camera(c) => c.name,
            Function::MassStorage(m) => m.name,
        }
    }
}

/// The SCSI INQUIRY string of the virtual drive per mode: vendor (8), product (16), revision
/// (4), as the kernel's `inquiry_string` takes it.
pub fn media_inquiry(cdrom: bool) -> String {
    let product = if cdrom {
        "Virtual CD-ROM"
    } else {
        "Virtual Flash"
    };
    format!("{:<8}{:<16}{:<4}", "unkvm", product, "0100")
}

/// UAC2 attributes, written when this kernel has them (`p_*` = from the gadget to the host,
/// what a microphone sends; `c_*` = from the host, switched off). No mute or volume controls:
/// the level is the browser's.
fn uac2_attrs(m: &MicFunction) -> Vec<(&'static str, String)> {
    let mask = (1u32 << m.channels) - 1;
    vec![
        ("p_chmask", mask.to_string()),
        ("p_srate", m.rate.to_string()),
        ("p_ssize", m.sample_size.to_string()),
        ("c_chmask", "0".into()),
        ("p_mute_present", "0".into()),
        ("p_volume_present", "0".into()),
        ("c_mute_present", "0".into()),
        ("c_volume_present", "0".into()),
        ("function_name", "unkvm Microphone".into()),
    ]
}

/// Everything the gadget will contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub functions: Vec<Function>,
    /// `bDeviceClass`, `bDeviceSubClass`, `bDeviceProtocol`; `None` leaves the kernel's 0
    /// (class per interface). Becomes `(0xEF, 0x02, 0x01)` (IAD) once audio or video is added.
    pub device_class: Option<(u8, u8, u8)>,
}

/// The functions the configuration enables, in interface order: the HID functions first (their
/// interface numbers stay 0-2), the microphone after them when `cfg.microphone`, the camera
/// when `cfg.camera`, the virtual media drive last when `cfg.mass_storage`.
pub fn spec(cfg: &OtgConfig) -> Spec {
    let mut s = hid_spec();
    if cfg.microphone {
        s.functions.push(Function::Mic(MicFunction {
            name: MIC_FUNC,
            rate: 48_000,
            channels: 1,
            sample_size: 2,
        }));
        // Audio needs an interface association: Windows wants the IAD device class then.
        s.device_class = Some((0xEF, 0x02, 0x01));
    }
    if cfg.camera && !cfg.camera_frames.is_empty() {
        s.functions.push(Function::Camera(CameraFunction {
            name: CAMERA_FUNC,
            frames: cfg.camera_frames.clone(),
            maxpacket: crate::camera::MAXPACKET,
        }));
        s.device_class = Some((0xEF, 0x02, 0x01));
    }
    // Mass storage needs no interface association: the device class stays as it is.
    if cfg.mass_storage {
        s.functions.push(Function::MassStorage(MassStorageFunction {
            name: MEDIA_FUNC,
        }));
    }
    // Last, so the other functions keep their interface numbers (a host keeps its drivers).
    if cfg.digitizer != crate::hid::DigitizerMode::Off {
        s.functions
            .push(Function::Hid(digitizer_function(cfg.digitizer)));
    }
    s
}

/// The digitizer function for `mode` (not off).
fn digitizer_function(mode: crate::hid::DigitizerMode) -> HidFunction {
    let (desc, len) = d::digitizer(mode.pen(), mode.touch());
    HidFunction {
        name: DIGITIZER_FUNC,
        protocol: d::DIGITIZER_PROTOCOL,
        subclass: d::DIGITIZER_SUBCLASS,
        report_length: len,
        report_desc: desc.into(),
    }
}

fn hid_spec() -> Spec {
    Spec {
        functions: vec![
            Function::Hid(HidFunction {
                name: KEYBOARD_FUNC,
                protocol: d::KEYBOARD_PROTOCOL,
                subclass: d::KEYBOARD_SUBCLASS,
                report_length: d::KEYBOARD_REPORT_LEN,
                report_desc: d::KEYBOARD.into(),
            }),
            Function::Hid(HidFunction {
                name: POINTER_ABS_FUNC,
                protocol: d::POINTER_ABS_PROTOCOL,
                subclass: d::POINTER_ABS_SUBCLASS,
                report_length: d::POINTER_ABS_REPORT_LEN,
                report_desc: d::POINTER_ABS.into(),
            }),
            Function::Hid(HidFunction {
                name: POINTER_REL_FUNC,
                protocol: d::POINTER_REL_PROTOCOL,
                subclass: d::POINTER_REL_SUBCLASS,
                report_length: d::POINTER_REL_REPORT_LEN,
                report_desc: d::POINTER_REL.into(),
            }),
        ],
        device_class: None,
    }
}

/// The gadget this process built. Removed on [`Gadget::teardown`] or drop.
#[derive(Debug)]
pub struct Gadget {
    path: PathBuf,
    spec: Spec,
    /// `false` once removed.
    live: bool,
    keyboard_dev: PathBuf,
    pointer_dev: PathBuf,
    pointer_rel_dev: PathBuf,
    udc_state: Option<PathBuf>,
    remote_wakeup: bool,
    /// The microphone function: bound (`Ok`), left out after it failed (`Err`), or not asked
    /// for (`None`).
    microphone: Option<Result<(), String>>,
    /// The camera function, as the microphone.
    camera: Option<Result<(), String>>,
    /// The virtual media drive, as the microphone.
    media: Option<Result<(), String>>,
    /// The pen and touch digitizer, as the microphone.
    digitizer: Option<Result<(), String>>,
    /// Its `/dev/hidgN`, once resolved.
    digitizer_dev: PathBuf,
    /// The camera's frames in the kernel's `bFrameIndex` order.
    camera_frames: Vec<crate::camera::FrameSpec>,
    /// The UDC it is bound to.
    udc: String,
    /// `mkdir`; tests replace it to emulate the attributes the kernel creates.
    mkdir: MkdirFn,
}

/// Run once a gadget with the camera is bound: open the UVC function's video node and
/// subscribe to its events (until then the host does not see the gadget at all). An error
/// makes [`Gadget::setup_with`] build the gadget again without the camera.
pub type UvcStart<'a> = &'a mut dyn FnMut(&Gadget) -> Result<()>;

/// How directories are made in the gadget tree.
pub(crate) type MkdirFn = fn(&Path) -> Result<()>;

fn write(path: &Path, value: impl AsRef<[u8]>) -> Result<()> {
    fs::write(path, value).with_context(|| format!("writing {}", path.display()))
}

fn mkdir(path: &Path) -> Result<()> {
    fs::create_dir(path).with_context(|| format!("mkdir {}", path.display()))
}

/// A configfs default group: already there on configfs, made here for a plain directory.
fn default_group(path: &Path, mkdir: MkdirFn) -> Result<()> {
    if path.is_dir() {
        Ok(())
    } else {
        mkdir(path)
    }
}

/// configfs default groups of a gadget and of a configuration: never removed by hand.
const DEFAULT_GROUPS: &[&str] = &["configs", "functions", "strings", "os_desc", "webusb"];

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// UDC names, sorted.
pub fn list_udcs(udc_root: &Path) -> Result<Vec<String>> {
    let mut names: Vec<String> = fs::read_dir(udc_root)
        .with_context(|| format!("reading {}", udc_root.display()))?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    Ok(names)
}

fn pick_udc(udc_root: &Path, wanted: &str) -> Result<String> {
    let no_udc = || {
        format!(
            "no USB device controller in {}: the USB port is not in device (peripheral) mode \
             (on a Raspberry Pi: dtoverlay=dwc2,dr_mode=peripheral in config.txt, then reboot; \
             `unkvm doctor` checks it)",
            udc_root.display()
        )
    };
    let names = list_udcs(udc_root).with_context(no_udc)?;
    if wanted.is_empty() {
        names.into_iter().next().with_context(no_udc)
    } else if names.iter().any(|n| n == wanted) {
        Ok(wanted.to_string())
    } else {
        bail!(
            "UDC {wanted:?} (hid.otg.udc) not found in {}; present: {}",
            udc_root.display(),
            if names.is_empty() {
                "none".into()
            } else {
                names.join(", ")
            }
        )
    }
}

/// Gadget directories under `root` with the UDC each is bound to (empty = unbound).
pub fn gadgets(root: &Path) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let e = e.ok()?;
            if !e.file_type().ok()?.is_dir() {
                return None;
            }
            let name = e.file_name().into_string().ok()?;
            let udc = read_trim(&e.path().join("UDC")).unwrap_or_default();
            Some((name, udc))
        })
        .collect();
    v.sort();
    v
}

/// `true` when the gadget directory carries unkvm's configuration string.
pub fn is_ours(gadget: &Path) -> bool {
    read_trim(&gadget.join(PROFILE).join(LANG).join("configuration")).as_deref()
        == Some(CONFIG_MARK)
}

/// `/dev/hidgN` for a configfs function: N is the minor number in `functions/<f>/dev` ("240:0").
fn hidg_node(dev_root: &Path, func_path: &Path) -> Result<PathBuf> {
    let p = func_path.join("dev");
    let s = fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
    let minor: u32 = s
        .trim()
        .split_once(':')
        .and_then(|(_, m)| m.parse().ok())
        .with_context(|| format!("bad device number {:?} in {}", s.trim(), p.display()))?;
    Ok(dev_root.join(format!("hidg{minor}")))
}

/// Make sure the configfs gadget root exists: load `libcomposite` when it is missing.
fn ensure_configfs(root: &Path) -> Result<()> {
    if root.is_dir() {
        return Ok(());
    }
    if !root.starts_with(CONFIGFS) {
        bail!("{} does not exist", root.display());
    }
    tracing::info!("hid/otg: loading libcomposite (modprobe libcomposite)");
    let out = std::process::Command::new("modprobe")
        .arg("libcomposite")
        .output();
    let why = match out {
        Ok(o) if o.status.success() => String::new(),
        Ok(o) => format!(
            "modprobe libcomposite failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => format!("cannot run modprobe: {e}"),
    };
    if root.is_dir() {
        return Ok(());
    }
    bail!(
        "{} is missing: configfs must be mounted at {CONFIGFS} and the kernel needs \
         libcomposite (USB gadget support){}",
        root.display(),
        if why.is_empty() {
            String::new()
        } else {
            format!("; {why}")
        }
    )
}

impl Gadget {
    /// Remove a leftover gadget of ours, build the gadget and bind it to the UDC.
    pub fn setup(cfg: &OtgConfig) -> Result<Self> {
        Self::setup_with(cfg, &mut |_| Ok(()))
    }

    /// [`Gadget::setup`], with what serves the camera function once it is bound.
    pub fn setup_with(cfg: &OtgConfig, uvc: UvcStart<'_>) -> Result<Self> {
        Self::setup_inner(cfg, mkdir, uvc)
    }

    /// [`Gadget::setup_with`] with the `mkdir` the tests emulate the kernel with.
    pub(crate) fn setup_inner(cfg: &OtgConfig, mkdir: MkdirFn, uvc: UvcStart<'_>) -> Result<Self> {
        ensure_configfs(&cfg.gadget_root)?;
        let udc = pick_udc(&cfg.udc_root, &cfg.udc)?;
        let path = cfg.gadget_root.join(&cfg.name);
        if path.exists() {
            if !is_ours(&path) {
                bail!(
                    "a USB gadget named {:?} exists in {} and was not made by unkvm (its \
                     configuration string is not {CONFIG_MARK:?}); unkvm leaves it alone. Stop \
                     what made it (PiKVM: kvmd-otg) or set hid.otg.name to another name",
                    cfg.name,
                    cfg.gadget_root.display()
                );
            }
            tracing::warn!(
                "hid/otg: removing a leftover unkvm gadget {}",
                path.display()
            );
            remove_tree(&path)?;
        }
        if let Some((other, _)) = gadgets(&cfg.gadget_root)
            .into_iter()
            .find(|(n, u)| *u == udc && *n != cfg.name)
        {
            bail!(
                "the UDC {udc} is already used by the USB gadget {other:?} (not unkvm's); stop \
                 what made it (PiKVM: `systemctl stop kvmd-otg`)"
            );
        }
        let want = spec(cfg);
        let has = |sp: &Spec, f: &str| sp.functions.iter().any(|x| x.name() == f);
        let without = |sp: &Spec, gone: &[&str]| {
            let functions: Vec<Function> = sp
                .functions
                .iter()
                .filter(|x| !gone.contains(&x.name()))
                .cloned()
                .collect();
            // The interface association class only while an audio or video function remains.
            let iad = functions
                .iter()
                .any(|x| matches!(x, Function::Mic(_) | Function::Camera(_)));
            Spec {
                functions,
                device_class: if iad { sp.device_class } else { None },
            }
        };
        let mut attempt = |sp: Spec| -> Result<Self> {
            let with_cam = has(&sp, CAMERA_FUNC);
            let mut g = Self::create_with(cfg, sp, mkdir)?;
            g.bind(&cfg.udc_root, &udc)?;
            if with_cam {
                uvc(&g)?;
            }
            Ok(g)
        };
        // The keyboard is never hostage to the optional functions (camera, microphone, virtual
        // media): when the gadget with them cannot be built, bound or (camera) served, it is
        // built again without one of them (camera first, then microphone, then media), then
        // without two, and so on down to HID only. A failed one removed itself when dropped.
        // Each function left out keeps the error of the last attempt that had it.
        let optional: Vec<&str> = [CAMERA_FUNC, MIC_FUNC, MEDIA_FUNC, DIGITIZER_FUNC]
            .into_iter()
            .filter(|f| has(&want, f))
            .collect();
        let tries = drop_orders(&optional)
            .into_iter()
            .map(|gone| without(&want, &gone))
            .collect::<Vec<_>>();
        let mut results: Vec<(&str, Option<Result<(), String>>)> =
            optional.iter().map(|f| (*f, None)).collect();
        let mut built = None;
        let mut last = None;
        for sp in tries {
            let present: Vec<&str> = optional.iter().copied().filter(|f| has(&sp, f)).collect();
            match attempt(sp) {
                Ok(g) => {
                    for (f, r) in results.iter_mut() {
                        if present.contains(f) {
                            *r = Some(Ok(()));
                        }
                    }
                    built = Some(g);
                    break;
                }
                Err(e) => {
                    let why = format!("{e:#}");
                    tracing::warn!(
                        "hid/otg: the gadget with {} failed: {why}",
                        if present.is_empty() {
                            "only keyboard and pointer".to_string()
                        } else {
                            present
                                .iter()
                                .map(|f| function_what(f))
                                .collect::<Vec<_>>()
                                .join(" and ")
                        }
                    );
                    for (f, r) in results.iter_mut() {
                        if present.contains(f) {
                            *r = Some(Err(why.clone()));
                        }
                    }
                    last = Some(e);
                }
            }
        }
        let Some(mut g) = built else {
            return Err(last.unwrap_or_else(|| anyhow::anyhow!("no gadget built")));
        };
        let result = |f: &str| results.iter().find(|x| x.0 == f).and_then(|x| x.1.clone());
        g.microphone = result(MIC_FUNC);
        g.camera = result(CAMERA_FUNC);
        g.media = result(MEDIA_FUNC);
        g.digitizer = result(DIGITIZER_FUNC);
        g.resolve(cfg)?;
        Ok(g)
    }

    /// The microphone function: bound, failed (why), or not asked for.
    pub fn microphone(&self) -> Option<Result<(), String>> {
        self.microphone.clone()
    }

    /// The camera function: bound and served, failed (why), or not asked for.
    pub fn camera(&self) -> Option<Result<(), String>> {
        self.camera.clone()
    }

    /// The virtual media drive: bound (`Ok`, its LUN directory), failed (why), or not asked
    /// for.
    pub fn media(&self) -> Option<Result<PathBuf, String>> {
        self.media
            .clone()
            .map(|r| r.map(|()| self.path.join("functions").join(MEDIA_FUNC).join(MEDIA_LUN)))
    }

    /// The pen and touch digitizer: bound (`Ok`, its device node), failed (why), or not asked
    /// for.
    pub fn digitizer(&self) -> Option<Result<PathBuf, String>> {
        self.digitizer
            .clone()
            .map(|r| r.map(|()| self.digitizer_dev.clone()))
    }

    /// The camera's frames in `bFrameIndex` order (empty without a camera function).
    pub fn camera_frames(&self) -> &[crate::camera::FrameSpec] {
        &self.camera_frames
    }

    /// The UDC the gadget is bound to (empty before [`Gadget::bind`]).
    pub fn udc(&self) -> &str {
        &self.udc
    }

    /// Build the gadget tree without binding it. On failure, what was built is removed.
    pub fn create(cfg: &OtgConfig, spec: Spec) -> Result<Self> {
        Self::create_with(cfg, spec, mkdir)
    }

    pub(crate) fn create_with(cfg: &OtgConfig, spec: Spec, mkdir: MkdirFn) -> Result<Self> {
        let mut g = Self {
            path: cfg.gadget_root.join(&cfg.name),
            spec,
            live: true,
            keyboard_dev: cfg.keyboard_device.clone(),
            pointer_dev: cfg.mouse_device.clone(),
            pointer_rel_dev: cfg.mouse_rel_device.clone(),
            udc_state: None,
            remote_wakeup: false,
            microphone: None,
            camera: None,
            media: None,
            digitizer: None,
            digitizer_dev: PathBuf::new(),
            camera_frames: Vec::new(),
            udc: String::new(),
            mkdir,
        };
        tracing::info!("hid/otg: creating gadget {}", g.path.display());
        // On failure, `g` is dropped and removes what was built.
        g.build(cfg)?;
        Ok(g)
    }

    fn build(&mut self, cfg: &OtgConfig) -> Result<()> {
        let g = self.path.clone();
        (self.mkdir)(&g)?;
        // configfs makes `strings`, `configs`, `functions` (and `os_desc`, `webusb`) with the
        // gadget, and `strings` with each configuration: default groups, which exist already
        // and cannot be made or removed. `strings/0x409` and `configs/c.1` are ours to make.
        // The configuration with our mark comes first, so a half-built gadget is still ours.
        let profile = g.join(PROFILE);
        default_group(&g.join("configs"), self.mkdir)?;
        (self.mkdir)(&profile)?;
        default_group(&profile.join("strings"), self.mkdir)?;
        (self.mkdir)(&profile.join(LANG))?;
        write(&profile.join(LANG).join("configuration"), CONFIG_MARK)?;
        write(&profile.join("MaxPower"), cfg.max_power.to_string())?;

        write(&g.join("idVendor"), format!("0x{:04X}", cfg.vendor_id))?;
        write(&g.join("idProduct"), format!("0x{:04X}", cfg.product_id))?;
        write(&g.join("bcdUSB"), format!("0x{:04X}", cfg.usb_version))?;
        write(
            &g.join("bcdDevice"),
            format!("0x{:04X}", cfg.device_version),
        )?;
        if let Some((c, s, p)) = self.spec.device_class {
            write(&g.join("bDeviceClass"), format!("0x{c:02X}"))?;
            write(&g.join("bDeviceSubClass"), format!("0x{s:02X}"))?;
            write(&g.join("bDeviceProtocol"), format!("0x{p:02X}"))?;
        }

        default_group(&g.join("strings"), self.mkdir)?;
        (self.mkdir)(&g.join(LANG))?;
        write(&g.join(LANG).join("manufacturer"), &cfg.manufacturer)?;
        write(&g.join(LANG).join("product"), &cfg.product)?;
        if !cfg.serial.is_empty() {
            write(&g.join(LANG).join("serialnumber"), &cfg.serial)?;
        }

        default_group(&g.join("functions"), self.mkdir)?;
        let mut wakeup = cfg.remote_wakeup;
        for f in self.spec.functions.clone() {
            match &f {
                Function::Hid(h) => wakeup &= self.add_hid(h, cfg.remote_wakeup)?,
                Function::Mic(m) => self.add_mic(m)?,
                Function::Camera(c) => self.camera_frames = self.add_camera(c)?,
                Function::MassStorage(m) => self.add_mass_storage(m)?,
            }
        }
        self.remote_wakeup = wakeup;
        // USB 2.0 9.6.3: bit 7 must be set; 6 = self-powered; 5 = remote wakeup.
        let attrs = 0x80 | if cfg.self_powered { 0x40 } else { 0 } | if wakeup { 0x20 } else { 0 };
        write(&profile.join("bmAttributes"), format!("0x{attrs:02X}"))?;
        for f in &self.spec.functions {
            let src = g.join("functions").join(f.name());
            std::os::unix::fs::symlink(&src, profile.join(f.name()))
                .with_context(|| format!("symlink {} into {}", f.name(), profile.display()))?;
        }
        Ok(())
    }

    /// Returns whether remote wakeup on write could be enabled for this function.
    fn add_hid(&self, h: &HidFunction, want_wakeup: bool) -> Result<bool> {
        let f = self.path.join("functions").join(h.name);
        (self.mkdir)(&f).with_context(|| {
            "the kernel has no HID gadget function (usb_f_hid) or it could not be loaded"
        })?;
        // LEDs come by SET_REPORT on the control endpoint; saves one OUT endpoint per function.
        if f.join("no_out_endpoint").exists() {
            write(&f.join("no_out_endpoint"), "1")?;
        }
        // PiKVM kernel patch: a write while the bus is suspended sends a remote wakeup.
        let wakeup = want_wakeup && f.join("wakeup_on_write").exists();
        if wakeup {
            write(&f.join("wakeup_on_write"), "1")?;
        }
        write(&f.join("protocol"), h.protocol.to_string())?;
        write(&f.join("subclass"), h.subclass.to_string())?;
        write(&f.join("report_length"), h.report_length.to_string())?;
        write(&f.join("report_desc"), &h.report_desc)?;
        Ok(wakeup)
    }

    fn add_mic(&self, m: &MicFunction) -> Result<()> {
        let f = self.path.join("functions").join(m.name);
        (self.mkdir)(&f).with_context(|| {
            "the kernel has no UAC2 gadget function (usb_f_uac2) or it could not be loaded"
        })?;
        for (attr, v) in uac2_attrs(m) {
            let p = f.join(attr);
            if p.exists() {
                write(&p, v)?;
            } else if attr.ends_with("chmask") || attr.ends_with("srate") {
                bail!("{} has no {attr}: not a UAC2 function", f.display());
            }
        }
        Ok(())
    }

    /// The mass storage function (docs/virtual-media.md): one LUN, removable, read-only, a CD-ROM
    /// until an image is inserted in another mode, no FUA, no file.
    fn add_mass_storage(&self, m: &MassStorageFunction) -> Result<()> {
        let f = self.path.join("functions").join(m.name);
        (self.mkdir)(&f).with_context(|| {
            "the kernel has no mass storage gadget function (usb_f_mass_storage) or it could not \
             be loaded"
        })?;
        let lun = f.join(MEDIA_LUN);
        for attr in ["file", "ro", "removable", "cdrom"] {
            if !lun.join(attr).exists() {
                bail!(
                    "{} has no {MEDIA_LUN}/{attr}: not a mass storage function",
                    f.display()
                );
            }
        }
        write(&lun.join("removable"), "1")?;
        write(&lun.join("cdrom"), "1")?;
        write(&lun.join("ro"), "1")?;
        for (attr, v) in [
            ("nofua", "1".to_string()),
            ("inquiry_string", media_inquiry(true)),
        ] {
            let p = lun.join(attr);
            if p.exists() {
                write(&p, v)?;
            }
        }
        Ok(())
    }

    /// The UVC function (docs/camera.md "USB gadget"): no camera terminal or processing unit
    /// controls, one MJPEG format with `c.frames`, the header linked into every speed class.
    /// Returns the frames in the order the kernel numbered them.
    fn add_camera(&self, c: &CameraFunction) -> Result<Vec<crate::camera::FrameSpec>> {
        let f = self.path.join("functions").join(c.name);
        (self.mkdir)(&f).with_context(|| {
            "the kernel has no UVC gadget function (usb_f_uvc) or it could not be loaded"
        })?;
        for d in [
            "control/header",
            "control/class/fs",
            "streaming/mjpeg",
            "streaming/header",
        ] {
            if !f.join(d).is_dir() {
                bail!("{} has no {d}: not a UVC function", f.display());
            }
        }
        write(&f.join("streaming_maxpacket"), c.maxpacket.to_string())?;
        for (attr, v) in [
            ("streaming_interval", "1"),
            ("streaming_maxburst", "0"),
            ("function_name", "unkvm Camera"),
        ] {
            let p = f.join(attr);
            if p.exists() {
                write(&p, v)?;
            }
        }
        // No controls: hosts then ask for none (kernels where these are read-only declare
        // brightness and auto exposure, which the request handler stalls).
        for p in [
            "control/terminal/camera/default/bmControls",
            "control/processing/default/bmControls",
        ] {
            let p = f.join(p);
            if p.exists() {
                if let Err(e) = fs::write(&p, "0") {
                    tracing::debug!("hid/otg: {} stays as it is: {e}", p.display());
                }
            }
        }
        let link = |src: &Path, dst: &Path| -> Result<()> {
            std::os::unix::fs::symlink(src, dst)
                .with_context(|| format!("symlink {} -> {}", dst.display(), src.display()))
        };
        let ch = f.join("control/header/h");
        (self.mkdir)(&ch)?;
        for class in ["fs", "ss"] {
            let d = f.join("control/class").join(class);
            if d.is_dir() {
                link(&ch, &d.join("h"))?;
            }
        }
        let m = f.join("streaming/mjpeg/m");
        (self.mkdir)(&m)?;
        let mut made = Vec::new();
        for fr in &c.frames {
            let name = format!("{}x{}", fr.width, fr.height);
            let d = m.join(&name);
            (self.mkdir)(&d)?;
            let fastest = fr.intervals.iter().copied().min().unwrap_or(333_333).max(1);
            let slowest = fr.intervals.iter().copied().max().unwrap_or(333_333).max(1);
            let bits = u64::from(fr.max_bytes) * 8;
            let max_rate = bits * 10_000_000 / u64::from(fastest);
            let min_rate =
                u64::from(fr.width) * u64::from(fr.height) * 10_000_000 / u64::from(slowest) / 4;
            let list: Vec<String> = fr.intervals.iter().map(u32::to_string).collect();
            for (a, v) in [
                ("wWidth", fr.width.to_string()),
                ("wHeight", fr.height.to_string()),
                (
                    "dwMinBitRate",
                    min_rate.min(u64::from(u32::MAX)).to_string(),
                ),
                (
                    "dwMaxBitRate",
                    max_rate.min(u64::from(u32::MAX)).to_string(),
                ),
                ("dwMaxVideoFrameBufferSize", fr.max_bytes.to_string()),
                (
                    "dwDefaultFrameInterval",
                    fr.intervals.first().copied().unwrap_or(fastest).to_string(),
                ),
                ("dwFrameInterval", list.join("\n")),
            ] {
                write(&d.join(a), v)?;
            }
            made.push((d, fr.clone()));
        }
        let sh = f.join("streaming/header/h");
        (self.mkdir)(&sh)?;
        link(&m, &sh.join("m"))?;
        for class in ["fs", "hs", "ss"] {
            let d = f.join("streaming/class").join(class);
            if d.is_dir() {
                link(&sh, &d.join("h"))?;
            }
        }
        // The kernel numbers the frames when the header is linked; read its numbers back.
        let mut out: Vec<(u32, crate::camera::FrameSpec)> = made
            .into_iter()
            .enumerate()
            .map(|(i, (d, fr))| {
                let n = read_trim(&d.join("bFrameIndex"))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(i as u32 + 1);
                (n, fr)
            })
            .collect();
        out.sort_by_key(|x| x.0);
        Ok(out.into_iter().map(|x| x.1).collect())
    }

    /// Bind to the UDC: the host sees the device from now on.
    pub fn bind(&mut self, udc_root: &Path, udc: &str) -> Result<()> {
        tracing::info!(
            "hid/otg: binding {} to UDC {udc} (remote wakeup {})",
            self.path.display(),
            if self.remote_wakeup { "on" } else { "off" }
        );
        if let Err(e) = fs::write(self.path.join("UDC"), udc) {
            if e.raw_os_error() == Some(libc::EBUSY) {
                bail!("binding to UDC {udc}: the UDC is busy (another gadget is bound to it)");
            }
            if e.raw_os_error() == Some(libc::ENODEV) {
                bail!("binding to UDC {udc}: no such device (is the port in device mode?)");
            }
            return Err(e).with_context(|| format!("binding to UDC {udc}"));
        }
        self.udc_state = Some(udc_root.join(udc).join("state"));
        self.udc = udc.to_owned();
        Ok(())
    }

    /// "Re-plug USB": unbind from the UDC, wait `gap`, bind again. The host sees the cable
    /// pulled and plugged; every function of the gadget is enumerated again. The functions
    /// and their `/dev/hidgN` nodes stay (they belong to the configfs functions, not to the
    /// bind). Callers must not do this while a UVC function is served (docs/gadget.md).
    pub fn rebind(&self, gap: std::time::Duration) -> Result<()> {
        if !self.live || self.udc.is_empty() {
            bail!("the gadget is not bound to a UDC");
        }
        let f = self.path.join("UDC");
        tracing::warn!(
            "hid/otg: re-plug: unbinding {} from UDC {}",
            self.path.display(),
            self.udc
        );
        fs::write(&f, "\n").with_context(|| format!("unbinding from UDC {}", self.udc))?;
        std::thread::sleep(gap);
        fs::write(&f, &self.udc).with_context(|| format!("binding to UDC {} again", self.udc))?;
        tracing::info!("hid/otg: re-plug: bound to UDC {} again", self.udc);
        Ok(())
    }

    /// Change the digitizer function at run time: unbind from the UDC, remove the function,
    /// make it again in `mode` (none for off), bind again. The other functions and their
    /// `/dev/hidgN` stay; the caller has closed the old digitizer node. The new node, or `None`
    /// for off. When the new function cannot be made the gadget is bound again without it and
    /// the error returned; it fails only when it cannot be bound again at all.
    pub fn set_digitizer(
        &mut self,
        mode: crate::hid::DigitizerMode,
        dev_root: &Path,
    ) -> Result<Option<PathBuf>> {
        if !self.live || self.udc.is_empty() {
            bail!("the gadget is not bound to a UDC");
        }
        let udc_file = self.path.join("UDC");
        tracing::warn!(
            "hid/otg: digitizer {}: unbinding {} from UDC {}",
            mode.name(),
            self.path.display(),
            self.udc
        );
        fs::write(&udc_file, "\n").with_context(|| format!("unbinding from UDC {}", self.udc))?;
        let made = self.remake_digitizer(mode, dev_root);
        if made.is_err() {
            // Leave nothing half made: the gadget goes back without the digitizer.
            let _ = self.remove_digitizer();
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        fs::write(&udc_file, &self.udc)
            .with_context(|| format!("binding to UDC {} again", self.udc))?;
        tracing::info!(
            "hid/otg: digitizer {}: bound to UDC {} again",
            mode.name(),
            self.udc
        );
        match made {
            Ok(node) => {
                self.digitizer = node.as_ref().map(|_| Ok(()));
                self.digitizer_dev = node.clone().unwrap_or_default();
                Ok(node)
            }
            Err(e) => {
                self.digitizer = Some(Err(format!("{e:#}")));
                self.digitizer_dev = PathBuf::new();
                Err(e)
            }
        }
    }

    /// The camera could not be served again after a re-plug (the whole gadget stays off the bus
    /// without it): unbind, remove the UVC function, bind again, so keyboard and mouse work.
    pub fn drop_camera(&mut self, why: &str) -> Result<()> {
        if !self.live || self.udc.is_empty() {
            bail!("the gadget is not bound to a UDC");
        }
        let udc_file = self.path.join("UDC");
        tracing::warn!("hid/otg: removing the camera function from the gadget: {why}");
        fs::write(&udc_file, "\n").with_context(|| format!("unbinding from UDC {}", self.udc))?;
        let link = self.path.join(PROFILE).join(CAMERA_FUNC);
        let removed = (|| -> Result<()> {
            if link.symlink_metadata().is_ok() {
                fs::remove_file(&link).with_context(|| format!("removing {}", link.display()))?;
            }
            let f = self.path.join("functions").join(CAMERA_FUNC);
            remove_uvc(&f)?;
            rmdir(&f)
        })();
        self.spec.functions.retain(|f| f.name() != CAMERA_FUNC);
        self.camera = Some(Err(why.to_owned()));
        std::thread::sleep(std::time::Duration::from_millis(100));
        fs::write(&udc_file, &self.udc)
            .with_context(|| format!("binding to UDC {} again", self.udc))?;
        removed
    }

    fn remove_digitizer(&mut self) -> Result<()> {
        let link = self.path.join(PROFILE).join(DIGITIZER_FUNC);
        if link.symlink_metadata().is_ok() {
            fs::remove_file(&link).with_context(|| format!("removing {}", link.display()))?;
        }
        rmdir(&self.path.join("functions").join(DIGITIZER_FUNC))?;
        self.spec.functions.retain(|f| f.name() != DIGITIZER_FUNC);
        Ok(())
    }

    fn remake_digitizer(
        &mut self,
        mode: crate::hid::DigitizerMode,
        dev_root: &Path,
    ) -> Result<Option<PathBuf>> {
        self.remove_digitizer()?;
        if mode == crate::hid::DigitizerMode::Off {
            return Ok(None);
        }
        let h = digitizer_function(mode);
        self.add_hid(&h, self.remote_wakeup)?;
        let src = self.path.join("functions").join(DIGITIZER_FUNC);
        let profile = self.path.join(PROFILE);
        std::os::unix::fs::symlink(&src, profile.join(DIGITIZER_FUNC))
            .with_context(|| format!("symlink {DIGITIZER_FUNC} into {}", profile.display()))?;
        self.spec.functions.push(Function::Hid(h));
        Ok(Some(hidg_node(dev_root, &src)?))
    }

    fn resolve(&mut self, cfg: &OtgConfig) -> Result<()> {
        let funcs = self.path.join("functions");
        if self.keyboard_dev.as_os_str().is_empty() {
            self.keyboard_dev = hidg_node(&cfg.dev_root, &funcs.join(KEYBOARD_FUNC))?;
        }
        if self.pointer_dev.as_os_str().is_empty() {
            self.pointer_dev = hidg_node(&cfg.dev_root, &funcs.join(POINTER_ABS_FUNC))?;
        }
        if self.pointer_rel_dev.as_os_str().is_empty() {
            self.pointer_rel_dev = hidg_node(&cfg.dev_root, &funcs.join(POINTER_REL_FUNC))?;
        }
        if matches!(self.digitizer, Some(Ok(()))) {
            match hidg_node(&cfg.dev_root, &funcs.join(DIGITIZER_FUNC)) {
                Ok(p) => self.digitizer_dev = p,
                Err(e) => self.digitizer = Some(Err(format!("{e:#}"))),
            }
        }
        Ok(())
    }

    pub fn keyboard_device(&self) -> &Path {
        &self.keyboard_dev
    }

    /// The absolute pointer.
    pub fn pointer_device(&self) -> &Path {
        &self.pointer_dev
    }

    /// The relative pointer.
    pub fn pointer_rel_device(&self) -> &Path {
        &self.pointer_rel_dev
    }

    /// `/sys/class/udc/<udc>/state`, once bound.
    pub fn udc_state_path(&self) -> Option<&Path> {
        self.udc_state.as_deref()
    }

    /// Remote wakeup is enabled (`wakeup_on_write` on every HID function, bmAttributes bit 5).
    pub fn remote_wakeup(&self) -> bool {
        self.remote_wakeup
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Unbind and remove the gadget. Idempotent.
    pub fn teardown(&mut self) {
        if !self.live {
            return;
        }
        self.live = false;
        tracing::info!("hid/otg: removing gadget {}", self.path.display());
        if let Err(e) = remove_tree(&self.path) {
            tracing::warn!("hid/otg: gadget teardown: {e:#}");
        }
    }
}

impl Drop for Gadget {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn subdirs(p: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(p)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let e = e.ok()?;
            e.file_type().ok()?.is_dir().then(|| e.path())
        })
        .collect();
    v.sort();
    v
}

/// Unbind and remove a gadget directory in the order configfs needs: function links out of
/// every configuration, configuration strings, configurations, functions, gadget strings,
/// the gadget. Only called on a gadget of ours.
pub fn remove_tree(g: &Path) -> Result<()> {
    if !g.exists() {
        return Ok(());
    }
    // Unbind; ENODEV (nothing bound) is fine.
    if let Err(e) = fs::write(g.join("UDC"), "\n") {
        if e.raw_os_error() != Some(libc::ENODEV) && e.kind() != ErrorKind::NotFound {
            tracing::warn!("hid/otg: unbinding UDC: {e}");
        }
    }
    for c in subdirs(&g.join("configs")) {
        for e in fs::read_dir(&c).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_symlink()) {
                fs::remove_file(e.path())
                    .with_context(|| format!("unlink {}", e.path().display()))?;
            }
        }
        for s in subdirs(&c.join("strings")) {
            rmdir(&s)?;
        }
        // `c/strings` is a default group: it goes with `c`.
        rmdir_group(&c)?;
    }
    for f in subdirs(&g.join("functions")) {
        if f.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("uvc."))
        {
            remove_uvc(&f)?;
        }
        rmdir_group(&f)?;
    }
    for s in subdirs(&g.join("strings")) {
        rmdir(&s)?;
    }
    // The default groups (configs, functions, strings, os_desc, webusb) go with the gadget.
    rmdir_group(g)
}

/// What a UVC function holds that configfs does not remove with it: the links into the speed
/// classes and the header, the frames, the format and the headers (made by
/// [`Gadget::add_camera`]).
fn remove_uvc(f: &Path) -> Result<()> {
    let unlink = |p: PathBuf| -> Result<()> {
        if p.is_symlink() {
            fs::remove_file(&p).with_context(|| format!("unlink {}", p.display()))?;
        }
        Ok(())
    };
    for class in ["fs", "hs", "ss"] {
        for part in ["streaming", "control"] {
            for l in subdirs_and_links(&f.join(part).join("class").join(class)) {
                unlink(l)?;
            }
        }
    }
    for h in subdirs(&f.join("streaming/header")) {
        for l in subdirs_and_links(&h) {
            unlink(l)?;
        }
    }
    for kind in ["mjpeg", "uncompressed"] {
        for fmt in subdirs(&f.join("streaming").join(kind)) {
            for fr in subdirs(&fmt) {
                rmdir(&fr)?;
            }
            rmdir(&fmt)?;
        }
    }
    for part in ["streaming/header", "control/header"] {
        for h in subdirs(&f.join(part)) {
            rmdir(&h)?;
        }
    }
    Ok(())
}

/// What a function is, for the log.
fn function_what(f: &str) -> &'static str {
    match f {
        CAMERA_FUNC => "the camera",
        MIC_FUNC => "the microphone",
        MEDIA_FUNC => "the virtual media drive",
        DIGITIZER_FUNC => "the pen and touch digitizer",
        _ => "a function",
    }
}

/// Which optional functions to leave out, attempt by attempt: none, then each one alone (in the
/// order given), then each pair, and so on up to all of them. With the camera and the
/// microphone: none, camera, microphone, both.
pub(crate) fn drop_orders<'a>(optional: &[&'a str]) -> Vec<Vec<&'a str>> {
    let n = optional.len();
    let mut out: Vec<Vec<&'a str>> = Vec::new();
    for k in 0..=n {
        // Subsets of size k, in lexicographic order of their indexes.
        let mut idx: Vec<usize> = (0..k).collect();
        loop {
            out.push(idx.iter().map(|&i| optional[i]).collect());
            // Next combination.
            let mut i = k;
            while i > 0 && idx[i - 1] == n - k + i - 1 {
                i -= 1;
            }
            if i == 0 {
                break;
            }
            idx[i - 1] += 1;
            for j in i..k {
                idx[j] = idx[j - 1] + 1;
            }
        }
    }
    out
}

/// Symlinks in a directory.
fn subdirs_and_links(p: &Path) -> Vec<PathBuf> {
    fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_symlink()))
        .map(|e| e.path())
        .collect()
}

/// `rmdir` of a configfs item whose remaining subdirectories are default groups. On a plain
/// directory (tests) those are emptied and removed first; on configfs `rmdir` takes them.
fn rmdir_group(p: &Path) -> Result<()> {
    match fs::remove_dir(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::ENOTEMPTY) => {
            for name in DEFAULT_GROUPS {
                let d = p.join(name);
                if d.is_dir() && !d.is_symlink() {
                    rmdir(&d)?;
                }
            }
            rmdir(p)
        }
        Err(e) => Err(e).with_context(|| format!("rmdir {}", p.display())),
    }
}

/// `rmdir`, ignoring a missing directory. configfs removes the attribute files and default
/// groups with their directory; a plain directory (tests) holds them as regular files and
/// directories, so empty it first.
fn rmdir(p: &Path) -> Result<()> {
    match fs::remove_dir(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::ENOTEMPTY) => {
            for ent in fs::read_dir(p)? {
                let ent = ent?;
                let t = ent.file_type()?;
                if t.is_dir() {
                    rmdir(&ent.path())?;
                } else {
                    fs::remove_file(ent.path())?;
                }
            }
            fs::remove_dir(p).with_context(|| format!("rmdir {}", p.display()))
        }
        Err(e) => Err(e).with_context(|| format!("rmdir {}", p.display())),
    }
}

/// `unkvm doctor` lines for the gadget backend. `host` maps an absolute path to the file tree
/// being checked (`/` in real use).
pub fn doctor(cfg: &OtgConfig, host: &dyn Fn(&Path) -> PathBuf) -> Vec<String> {
    let mut out = Vec::new();
    let udc_root = host(&cfg.udc_root);
    let udcs = list_udcs(&udc_root).unwrap_or_default();
    if udcs.is_empty() {
        out.push(
            "missing: no USB device controller (UDC): the USB port must be in device \
             (peripheral) mode. On a Raspberry Pi: dtoverlay=dwc2,dr_mode=peripheral in \
             config.txt, then reboot. This makes the USB data port a device port: it can no longer \
             host a capture dongle."
                .into(),
        );
    }
    for u in &udcs {
        let st = read_trim(&udc_root.join(u).join("state")).unwrap_or_else(|| "?".into());
        out.push(format!(
            "UDC {u}: state {st:?} ({})",
            explain_udc_state(&st)
        ));
    }
    let root = host(&cfg.gadget_root);
    if !root.is_dir() {
        let configfs_mounted = fs::read_dir(host(Path::new(CONFIGFS)))
            .map(|mut d| d.next().is_some())
            .unwrap_or(false);
        out.push(if configfs_mounted {
            format!(
                "{} is missing: libcomposite is not loaded yet. unkvm runs `modprobe \
                 libcomposite` itself when the gadget backend starts",
                cfg.gadget_root.display()
            )
        } else {
            format!(
                "missing: configfs does not look mounted at {CONFIGFS} (systemd mounts it; \
                 otherwise `mount -t configfs none {CONFIGFS}`)"
            )
        });
        return out;
    }
    let all = gadgets(&root);
    if all.is_empty() {
        out.push("no USB gadget exists right now".into());
    }
    for (name, udc) in &all {
        let gp = root.join(name);
        let ours = is_ours(&gp);
        let funcs: Vec<String> = subdirs(&gp.join("functions"))
            .iter()
            .filter_map(|p| Some(p.file_name()?.to_str()?.to_string()))
            .collect();
        out.push(format!(
            "gadget {name:?}: {}, {}, functions {}",
            if ours {
                "made by unkvm"
            } else {
                "NOT unkvm's (left alone)"
            },
            if udc.is_empty() {
                "not bound".to_string()
            } else {
                format!("bound to {udc}")
            },
            if funcs.is_empty() {
                "none".into()
            } else {
                funcs.join(", ")
            }
        ));
        if !ours && !udc.is_empty() {
            out.push(format!(
                "problem: gadget {name:?} holds the UDC; unkvm's gadget backend cannot bind \
                 until it is removed (PiKVM: kvmd-otg)"
            ));
        }
        if ours {
            let hid = gp.join("functions").join(KEYBOARD_FUNC);
            let wake = read_trim(&hid.join("wakeup_on_write"));
            out.push(format!(
                "remote wakeup: {}",
                match wake.as_deref() {
                    Some("1") => "on (wakeup_on_write)",
                    Some(_) => "off (wakeup_on_write = 0)",
                    None => "not available in this kernel (no wakeup_on_write)",
                }
            ));
            let mut devs = Vec::new();
            for f in &funcs {
                if let Some(dv) = read_trim(&gp.join("functions").join(f).join("dev")) {
                    let minor = dv.split_once(':').map(|x| x.1).unwrap_or("?");
                    let node = host(&cfg.dev_root).join(format!("hidg{minor}"));
                    devs.push(format!(
                        "{f} -> hidg{minor} ({})",
                        if node.exists() { "present" } else { "missing" }
                    ));
                }
            }
            if !devs.is_empty() {
                out.push(format!("devices: {}", devs.join(", ")));
            }
        }
    }
    if !all.iter().any(|(n, _)| *n == cfg.name) {
        out.push(format!(
            "unkvm's gadget {:?} does not exist (it exists only while `unkvm serve` runs with \
             hid.backend = \"otg\")",
            cfg.name
        ));
    }
    out
}

/// What a UDC `state` means for the HID devices.
pub fn explain_udc_state(s: &str) -> &'static str {
    match s {
        "configured" => "the host is using the device",
        "suspended" => "the host suspended the bus (asleep?)",
        "not attached" => "no host, or no gadget bound",
        "default" | "addressed" | "powered" | "attached" => "the host is enumerating",
        _ => "unknown",
    }
}
