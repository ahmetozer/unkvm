// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

use super::queue::QUEUE_CAP;
use super::*;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::sync::atomic::AtomicU32;

static N: AtomicU32 = AtomicU32::new(0);

/// A fresh temporary directory, removed on drop.
struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "unkvm-otg-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cfg_in(t: &Tmp) -> OtgConfig {
    fs::create_dir_all(t.0.join("configfs")).unwrap();
    fs::create_dir_all(t.0.join("udc/3f980000.usb")).unwrap();
    fs::create_dir_all(t.0.join("udc/zzz.usb")).unwrap();
    OtgConfig {
        gadget_root: t.0.join("configfs"),
        udc_root: t.0.join("udc"),
        dev_root: t.0.join("dev"),
        // configfs would provide `dev`; a plain directory does not.
        keyboard_device: t.0.join("dev/hidg0"),
        mouse_device: t.0.join("dev/hidg1"),
        mouse_rel_device: t.0.join("dev/hidg2"),
        ..OtgConfig::default()
    }
}

/// Every regular file (content), directory and symlink (target) below `root`.
fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().into_owned();
            let ft = e.file_type().unwrap();
            if ft.is_symlink() {
                let t = fs::read_link(&p).unwrap();
                out.insert(
                    format!("{rel} -> {}", t.strip_prefix(base).unwrap().display()),
                    vec![],
                );
            } else if ft.is_dir() {
                out.insert(format!("{rel}/"), vec![]);
                walk(base, &p, out);
            } else {
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    let mut m = BTreeMap::new();
    walk(root, root, &mut m);
    m
}

// ---- descriptors ----

#[test]
fn keyboard_descriptor_is_kvmds_boot_keyboard() {
    assert_eq!(descriptors::KEYBOARD.len(), 65);
    // No report ID item (0x85) anywhere: boot protocol must parse it.
    assert!(!descriptors::KEYBOARD.windows(1).any(|w| w[0] == 0x85));
    assert_eq!(
        &descriptors::KEYBOARD[..6],
        &[0x05, 0x01, 0x09, 0x06, 0xA1, 0x01]
    );
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// kvmd `kvmd/apps/otg/hid/mouse.py` `_make_absolute_hid(horizontal_wheel=False,
/// report_id=None)`, which is also the PiKVM Pico HID's `PH_USB_MOUSE_ABS_DESC`.
const KVMD_ABS_MOUSE: &str = concat!(
    "05010902a101",
    "0901a100",
    "05091901290815002501950875018102",
    "050109300931160000",
    "26ff7f751095028102",
    "09381581257f750895018106",
    "c0c0",
);

/// kvmd `_make_relative_hid(horizontal_wheel=False, report_id=None)` / Pico
/// `PH_USB_MOUSE_REL_DESC`.
const KVMD_REL_MOUSE: &str = concat!(
    "05010902a101",
    "0901a100",
    "05091901290815002501950875018102",
    "05010930093109381581257f750895038106",
    "c0c0",
);

#[test]
fn pointer_descriptors_are_kvmds_byte_for_byte() {
    assert_eq!(hex(descriptors::POINTER_ABS), KVMD_ABS_MOUSE);
    assert_eq!(hex(descriptors::POINTER_REL), KVMD_REL_MOUSE);
    assert_eq!(descriptors::POINTER_ABS_REPORT_LEN, 6);
    assert_eq!(descriptors::POINTER_REL_REPORT_LEN, 4);
    // Absolute: not a boot device; relative: boot mouse, like kvmd.
    assert_eq!(
        (
            descriptors::POINTER_ABS_SUBCLASS,
            descriptors::POINTER_ABS_PROTOCOL
        ),
        (0, 0)
    );
    assert_eq!(
        (
            descriptors::POINTER_REL_SUBCLASS,
            descriptors::POINTER_REL_PROTOCOL
        ),
        (1, 2)
    );
}

#[test]
fn each_pointer_is_one_collection_without_report_id_and_never_mixes_axes() {
    // The cause of "moves but does not click" on iPadOS: one interface that had absolute and
    // relative X/Y gave every button to the relative pointer. Each function must hold one
    // application collection, no report ID, and only one kind of X/Y.
    for (d, x_flags) in [
        (descriptors::POINTER_ABS, 0x02u8),
        (descriptors::POINTER_REL, 0x06u8),
    ] {
        let mut i = 0;
        let (mut apps, mut inputs) = (0, Vec::new());
        while i < d.len() {
            let tag = d[i];
            let size = match tag & 3 {
                3 => 4,
                n => n as usize,
            };
            let data = &d[i + 1..i + 1 + size];
            match tag & 0xFC {
                0x84 => panic!("report ID in a pointer descriptor"),
                0xA0 if data == [1] => apps += 1,
                0x80 => inputs.push(data[0]),
                _ => {}
            }
            i += 1 + size;
        }
        assert_eq!(apps, 1);
        // Buttons are Data,Var,Abs; the X/Y item is absolute or relative, never both.
        assert_eq!(inputs[0], 0x02);
        assert_eq!(inputs[1], x_flags);
    }
}

// ---- configfs tree ----

#[test]
fn setup_writes_expected_tree_and_teardown_removes_it() {
    let t = Tmp::new();
    let cfg = cfg_in(&t);
    let mut g = Gadget::setup(&cfg).unwrap();
    assert_eq!(g.keyboard_device(), t.0.join("dev/hidg0"));
    assert_eq!(
        g.udc_state_path().unwrap(),
        t.0.join("udc/3f980000.usb/state")
    );
    assert!(
        !g.remote_wakeup(),
        "no wakeup_on_write in a plain directory"
    );

    let tree = snapshot(&cfg.gadget_root);
    let s = |v: &str| v.as_bytes().to_vec();
    let mut want: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for d in [
        "unkvm/",
        "unkvm/strings/",
        "unkvm/strings/0x409/",
        "unkvm/configs/",
        "unkvm/configs/c.1/",
        "unkvm/configs/c.1/strings/",
        "unkvm/configs/c.1/strings/0x409/",
        "unkvm/functions/",
        "unkvm/functions/hid.usb0/",
        "unkvm/functions/hid.usb1/",
        "unkvm/functions/hid.usb2/",
    ] {
        want.insert(d.into(), vec![]);
    }
    want.insert("unkvm/idVendor".into(), s("0x1D6B"));
    want.insert("unkvm/idProduct".into(), s("0x0104"));
    want.insert("unkvm/bcdUSB".into(), s("0x0200"));
    want.insert("unkvm/bcdDevice".into(), s("0x0100"));
    want.insert("unkvm/UDC".into(), s("3f980000.usb"));
    want.insert("unkvm/strings/0x409/manufacturer".into(), s("unkvm"));
    want.insert(
        "unkvm/strings/0x409/product".into(),
        s("unkvm Composite Device"),
    );
    want.insert(
        "unkvm/configs/c.1/strings/0x409/configuration".into(),
        s("unkvm"),
    );
    want.insert("unkvm/configs/c.1/MaxPower".into(), s("100"));
    // Self-powered, no remote wakeup (the attribute is missing here).
    want.insert("unkvm/configs/c.1/bmAttributes".into(), s("0xC0"));
    want.insert(
        "unkvm/configs/c.1/hid.usb0 -> unkvm/functions/hid.usb0".into(),
        vec![],
    );
    for f in ["hid.usb1", "hid.usb2"] {
        want.insert(
            format!("unkvm/configs/c.1/{f} -> unkvm/functions/{f}"),
            vec![],
        );
    }
    for (f, proto, sub, len, desc) in [
        ("hid.usb0", "1", "1", "8", descriptors::KEYBOARD),
        ("hid.usb1", "0", "0", "6", descriptors::POINTER_ABS),
        ("hid.usb2", "2", "1", "4", descriptors::POINTER_REL),
    ] {
        let b = format!("unkvm/functions/{f}/");
        want.insert(format!("{b}protocol"), s(proto));
        want.insert(format!("{b}subclass"), s(sub));
        want.insert(format!("{b}report_length"), s(len));
        want.insert(format!("{b}report_desc"), desc.to_vec());
    }
    assert_eq!(
        tree.keys().collect::<Vec<_>>(),
        want.keys().collect::<Vec<_>>()
    );
    assert_eq!(tree, want);

    g.teardown();
    assert!(snapshot(&cfg.gadget_root).is_empty());
}

/// `mkdir` as configfs does it: a gadget comes with its default groups, a configuration with
/// `strings`, a usb_f_hid function with its optional attributes. Making a directory that
/// exists fails, as on configfs.
fn kernel_mkdir(p: &Path) -> anyhow::Result<()> {
    fs::create_dir(p)?;
    let name = p.file_name().unwrap().to_str().unwrap();
    if p.parent().unwrap().file_name().unwrap() == "configfs" {
        for d in ["configs", "functions", "strings", "os_desc", "webusb"] {
            fs::create_dir(p.join(d))?;
        }
    }
    if name == "c.1" {
        fs::create_dir(p.join("strings"))?;
    }
    if name.starts_with("hid.") {
        fs::write(p.join("no_out_endpoint"), "0")?;
        fs::write(p.join("wakeup_on_write"), "0")?;
    }
    if name.starts_with("uvc.") {
        for d in [
            "control/header",
            "control/class/fs",
            "control/class/ss",
            "control/terminal/camera/default",
            "control/processing/default",
            "streaming/header",
            "streaming/mjpeg",
            "streaming/uncompressed",
            "streaming/class/fs",
            "streaming/class/hs",
            "streaming/class/ss",
        ] {
            fs::create_dir_all(p.join(d))?;
        }
        fs::write(p.join("control/terminal/camera/default/bmControls"), "2")?;
        fs::write(p.join("control/processing/default/bmControls"), "1")?;
        for (a, v) in [
            ("streaming_maxpacket", "1024"),
            ("streaming_interval", "1"),
            ("streaming_maxburst", "0"),
            ("function_name", "UVC Camera"),
        ] {
            fs::write(p.join(a), v)?;
        }
    }
    if name.starts_with("uac2.") {
        for (a, v) in [
            ("p_chmask", "3"),
            ("p_srate", "48000"),
            ("p_ssize", "2"),
            ("c_chmask", "3"),
            ("p_mute_present", "1"),
            ("p_volume_present", "1"),
            ("c_mute_present", "1"),
            ("c_volume_present", "1"),
            ("function_name", "Source/Sink"),
            ("req_number", "2"),
        ] {
            fs::write(p.join(a), v)?;
        }
    }
    Ok(())
}

#[test]
fn microphone_comes_after_the_hid_functions_capture_only() {
    let t = Tmp::new();
    let mut cfg = cfg_in(&t);
    cfg.microphone = true;
    let spec = gadget::spec(&cfg);
    let names: Vec<&str> = spec.functions.iter().map(|f| f.name()).collect();
    assert_eq!(names, ["hid.usb0", "hid.usb1", "hid.usb2", "uac2.usb0"]);
    assert_eq!(spec.device_class, Some((0xEF, 0x02, 0x01)));
    let g = Gadget::create_with(&cfg, spec, kernel_mkdir).unwrap();
    let root = cfg.gadget_root.join("unkvm");
    let read = |p: &str| fs::read_to_string(root.join(p)).unwrap();
    // To the host only: one channel at 48 kHz 16-bit, nothing from the host, no controls.
    for (a, v) in [
        ("p_chmask", "1"),
        ("p_srate", "48000"),
        ("p_ssize", "2"),
        ("c_chmask", "0"),
        ("p_mute_present", "0"),
        ("p_volume_present", "0"),
        ("c_mute_present", "0"),
        ("c_volume_present", "0"),
        ("function_name", "unkvm Microphone"),
        ("req_number", "2"),
    ] {
        assert_eq!(read(&format!("functions/uac2.usb0/{a}")), v, "{a}");
    }
    assert_eq!(read("bDeviceClass"), "0xEF");
    assert!(root.join("configs/c.1/uac2.usb0").is_symlink());
    drop(g);
    assert!(snapshot(&cfg.gadget_root).is_empty());
    // Without the microphone: no class, no UAC2.
    cfg.microphone = false;
    assert_eq!(gadget::spec(&cfg).device_class, None);
    assert_eq!(gadget::spec(&cfg).functions.len(), 3);
}

#[test]
fn a_failing_microphone_leaves_keyboard_and_pointer_working() {
    let t = Tmp::new();
    let mut cfg = cfg_in(&t);
    cfg.microphone = true;
    // A plain directory has no UAC2 attributes: like a kernel without usb_f_uac2.
    let g = Gadget::setup(&cfg).unwrap();
    let e = g.microphone().unwrap().unwrap_err();
    assert!(e.contains("not a UAC2 function"), "{e}");
    let root = cfg.gadget_root.join("unkvm");
    assert!(!root.join("functions/uac2.usb0").exists());
    assert!(root.join("functions/hid.usb0").exists());
    assert!(!root.join("bDeviceClass").exists());
    assert_eq!(
        fs::read_to_string(root.join("UDC")).unwrap(),
        "3f980000.usb"
    );
    cfg.microphone = false;
    drop(g);
    assert_eq!(Gadget::setup(&cfg).unwrap().microphone(), None);
}

#[test]
fn optional_attributes_are_written_when_the_kernel_has_them() {
    let t = Tmp::new();
    let cfg = cfg_in(&t);
    let g = Gadget::create_with(&cfg, gadget::spec(&cfg), kernel_mkdir).unwrap();
    assert!(g.remote_wakeup());
    let root = cfg.gadget_root.join("unkvm");
    let read = |p: &str| fs::read_to_string(root.join(p)).unwrap();
    for f in ["hid.usb0", "hid.usb1", "hid.usb2"] {
        assert_eq!(read(&format!("functions/{f}/no_out_endpoint")), "1");
        assert_eq!(read(&format!("functions/{f}/wakeup_on_write")), "1");
    }
    // Self-powered + remote wakeup; not bound yet (bind is a separate step).
    assert_eq!(read("configs/c.1/bmAttributes"), "0xE0");
    assert!(!cfg.gadget_root.join("unkvm/UDC").exists());
    drop(g);
    // Wakeup switched off in the config: the attribute stays 0 and bit 5 is clear.
    let mut cfg = cfg;
    cfg.remote_wakeup = false;
    let g = Gadget::create_with(&cfg, gadget::spec(&cfg), kernel_mkdir).unwrap();
    assert!(!g.remote_wakeup());
    assert_eq!(read("functions/hid.usb0/wakeup_on_write"), "0");
    assert_eq!(read("configs/c.1/bmAttributes"), "0xC0");
    drop(g);
    assert!(snapshot(&cfg.gadget_root).is_empty());
}

#[test]
fn identity_relative_default_and_bus_powered() {
    let t = Tmp::new();
    let mut cfg = cfg_in(&t);
    cfg.relative_mouse = true;
    cfg.self_powered = false;
    cfg.serial = "S1".into();
    cfg.max_power = 250;
    {
        let _g = Gadget::setup(&cfg).unwrap();
        let g = cfg.gadget_root.join("unkvm");
        // The pointer functions are the same in both modes.
        assert_eq!(
            fs::read(g.join("functions/hid.usb1/report_desc")).unwrap(),
            descriptors::POINTER_ABS
        );
        assert_eq!(
            fs::read(g.join("functions/hid.usb2/report_desc")).unwrap(),
            descriptors::POINTER_REL
        );
        assert_eq!(
            fs::read_to_string(g.join("strings/0x409/serialnumber")).unwrap(),
            "S1"
        );
        assert_eq!(
            fs::read_to_string(g.join("configs/c.1/bmAttributes")).unwrap(),
            "0x80"
        );
        assert_eq!(
            fs::read_to_string(g.join("configs/c.1/MaxPower")).unwrap(),
            "250"
        );
    }
    assert!(snapshot(&cfg.gadget_root).is_empty(), "drop removes it");
}

#[test]
fn explicit_udc_missing_udc_and_missing_configfs() {
    let t = Tmp::new();
    let mut cfg = cfg_in(&t);
    cfg.udc = "zzz.usb".into();
    let g = Gadget::setup(&cfg).unwrap();
    assert_eq!(
        fs::read_to_string(cfg.gadget_root.join("unkvm/UDC")).unwrap(),
        "zzz.usb"
    );
    drop(g);
    cfg.udc = "nope".into();
    let e = format!("{:#}", Gadget::setup(&cfg).unwrap_err());
    assert!(e.contains("zzz.usb"), "{e}");
    assert!(snapshot(&cfg.gadget_root).is_empty());
    cfg.udc = String::new();
    fs::remove_dir(t.0.join("udc/zzz.usb")).unwrap();
    fs::remove_dir(t.0.join("udc/3f980000.usb")).unwrap();
    let e = format!("{:#}", Gadget::setup(&cfg).unwrap_err());
    assert!(e.contains("dtoverlay=dwc2,dr_mode=peripheral"), "{e}");
    cfg.gadget_root = t.0.join("no-configfs");
    let e = format!("{:#}", Gadget::setup(&cfg).unwrap_err());
    assert!(e.contains("does not exist"), "{e}");
}

#[test]
fn stale_gadget_of_ours_is_replaced() {
    let t = Tmp::new();
    let cfg = cfg_in(&t);
    let g = cfg.gadget_root.join("unkvm");
    // What a crashed unkvm leaves: bound, with an extra function and our mark.
    for d in [
        "functions/hid.usb0",
        "functions/hid.old",
        "configs/c.1/strings/0x409",
        "strings/0x409",
    ] {
        fs::create_dir_all(g.join(d)).unwrap();
    }
    fs::write(g.join("configs/c.1/strings/0x409/configuration"), "unkvm\n").unwrap();
    std::os::unix::fs::symlink(g.join("functions/hid.old"), g.join("configs/c.1/hid.old")).unwrap();
    fs::write(g.join("UDC"), "3f980000.usb\n").unwrap();
    let gad = Gadget::setup(&cfg).unwrap();
    assert!(!g.join("functions/hid.old").exists());
    assert!(g.join("functions/hid.usb1/report_desc").exists());
    drop(gad);
    assert!(snapshot(&cfg.gadget_root).is_empty());
}

#[test]
fn foreign_gadgets_are_never_touched() {
    let t = Tmp::new();
    let mut cfg = cfg_in(&t);
    // PiKVM's gadget, bound to the UDC.
    let k = cfg.gadget_root.join("kvmd");
    fs::create_dir_all(k.join("functions/hid.usb0")).unwrap();
    fs::create_dir_all(k.join("configs/c.1/strings/0x409")).unwrap();
    fs::write(
        k.join("configs/c.1/strings/0x409/configuration"),
        "Config 1",
    )
    .unwrap();
    fs::write(k.join("UDC"), "3f980000.usb\n").unwrap();
    let before = snapshot(&cfg.gadget_root);

    // Our name is free, but the UDC is taken.
    let e = format!("{:#}", Gadget::setup(&cfg).unwrap_err());
    assert!(e.contains("\"kvmd\""), "{e}");
    assert_eq!(snapshot(&cfg.gadget_root), before);

    // Our name points at it: refused, untouched.
    cfg.name = "kvmd".into();
    let e = format!("{:#}", Gadget::setup(&cfg).unwrap_err());
    assert!(e.contains("not made by unkvm"), "{e}");
    assert_eq!(snapshot(&cfg.gadget_root), before);

    // Another UDC is free: ours builds beside it, and removing ours leaves kvmd's alone.
    cfg.name = "unkvm".into();
    cfg.udc = "zzz.usb".into();
    let g = Gadget::setup(&cfg).unwrap();
    drop(g);
    assert_eq!(snapshot(&cfg.gadget_root), before);
}

#[test]
fn device_nodes_from_configfs_dev_numbers() {
    let t = Tmp::new();
    let mut cfg = cfg_in(&t);
    cfg.keyboard_device = PathBuf::new();
    cfg.mouse_device = PathBuf::new();
    cfg.mouse_rel_device = PathBuf::new();
    // No `dev` attribute in a plain directory: a clear error, and nothing left behind.
    let e = format!("{:#}", Gadget::setup(&cfg).unwrap_err());
    assert!(e.contains("hid.usb0/dev"), "{e}");
    assert!(snapshot(&cfg.gadget_root).is_empty());
}

#[test]
fn doctor_lines_on_a_fake_tree() {
    let t = Tmp::new();
    let cfg = cfg_in(&t);
    fs::write(t.0.join("udc/3f980000.usb/state"), "configured\n").unwrap();
    let host = |p: &Path| p.to_path_buf();
    let lines = gadget::doctor(&cfg, &host).join("\n");
    assert!(
        lines.contains("UDC 3f980000.usb: state \"configured\""),
        "{lines}"
    );
    assert!(lines.contains("does not exist"), "{lines}");
    let _g = Gadget::setup(&cfg).unwrap();
    fs::write(
        cfg.gadget_root.join("unkvm/functions/hid.usb0/dev"),
        "240:0",
    )
    .unwrap();
    let lines = gadget::doctor(&cfg, &host).join("\n");
    assert!(
        lines.contains("gadget \"unkvm\": made by unkvm, bound to 3f980000.usb"),
        "{lines}"
    );
    assert!(lines.contains("hid.usb0 -> hidg0 (missing)"), "{lines}");
    assert!(lines.contains("remote wakeup: not available"), "{lines}");
    let empty = Tmp::new();
    let mut c2 = cfg.clone();
    c2.udc_root = empty.0.join("none");
    let lines = gadget::doctor(&c2, &host).join("\n");
    assert!(
        lines.contains("missing: no USB device controller"),
        "{lines}"
    );
}

// ---- queue ----

fn abs(buttons: u8, x: u16) -> PointerReport {
    PointerReport {
        absolute: true,
        buttons,
        x,
        y: 0,
        dx: 0,
        dy: 0,
        wheel: 0,
        keep: false,
    }
}

fn rel(buttons: u8, dx: i8) -> PointerReport {
    PointerReport {
        absolute: false,
        buttons,
        x: 0,
        y: 0,
        dx,
        dy: 0,
        wheel: 0,
        keep: false,
    }
}

#[test]
fn pointer_report_encoding() {
    let mut v = Vec::new();
    PointerReport {
        absolute: true,
        buttons: 0x11,
        x: 0x1234,
        y: 0x7FFF,
        dx: 9,
        dy: 9,
        wheel: -1,
        keep: false,
    }
    .encode(&mut v);
    // No report ID: buttons, x, y (u16 LE), wheel; to the absolute pointer.
    assert_eq!(v, vec![0x11, 0x34, 0x12, 0xFF, 0x7F, 0xFF]);
    assert_eq!(abs(0, 0).device(), queue::PTR_ABS);
    v.clear();
    PointerReport {
        absolute: false,
        buttons: 2,
        x: 5,
        y: 5,
        dx: -127,
        dy: 3,
        wheel: 1,
        keep: false,
    }
    .encode(&mut v);
    // The boot mouse report: buttons, dx, dy, wheel; to the relative pointer.
    assert_eq!(v, vec![2, 0x81, 3, 1]);
    assert_eq!(rel(0, 0).device(), queue::PTR_REL);
}

#[test]
fn queue_merges_moves_only_under_back_pressure() {
    let mut q: ReportQueue<PointerReport> = ReportQueue::new(8, 3);
    q.push(abs(0, 1));
    q.push(abs(0, 2));
    q.push(abs(0, 3));
    assert_eq!(q.len(), 3, "below the threshold every move is kept");
    q.push(abs(0, 4)); // merged into x=3
    assert_eq!(q.len(), 3);
    assert_eq!(q.items().last().unwrap().x, 4);
    q.push(abs(1, 4)); // a button change is never merged
    q.push(abs(1, 5));
    assert_eq!(
        q.items().map(|r| (r.buttons, r.x)).collect::<Vec<_>>(),
        vec![(0, 1), (0, 2), (0, 4), (1, 5)]
    );
    // Relative moves add up, within -127..=127.
    let mut q: ReportQueue<PointerReport> = ReportQueue::new(8, 2);
    q.push(rel(0, 1));
    q.push(rel(0, 100));
    q.push(rel(0, 27));
    q.push(rel(0, 1));
    assert_eq!(q.items().map(|r| r.dx).collect::<Vec<_>>(), vec![1, 127, 1]);
    assert_eq!(q.merged, 1);
    // Absolute and relative never merge.
    q.push(abs(0, 9));
    assert_eq!(q.len(), 4);
}

#[test]
fn full_queue_keeps_state_changes_and_the_newest_report() {
    // No merging here, to see the dropping alone.
    let mut q: ReportQueue<PointerReport> = ReportQueue::new(4, 100);
    q.push(abs(1, 1)); // press
    q.push(abs(1, 2)); // drag
    q.push(abs(0, 2)); // release
    q.push(rel(0, 5));
    q.push(rel(0, 6)); // full
                       // The first report whose successor holds the same state is the press (1,1) -> (1,2):
                       // dropping it loses no button change.
    assert_eq!(q.len(), 4);
    assert_eq!(q.dropped, 1);
    let v: Vec<_> = q
        .items()
        .map(|r| (r.absolute, r.buttons, r.x, r.dx))
        .collect();
    assert_eq!(
        v,
        vec![
            (true, 1, 2, 0),
            (true, 0, 2, 0),
            (false, 0, 0, 5),
            (false, 0, 0, 6)
        ]
    );
    // Overload with only state changes: the oldest goes, the newest (final) always stays.
    let mut q: ReportQueue<KeyboardReport> = ReportQueue::new(4, 4);
    for k in 1..=10u8 {
        q.push([0, 0, k, 0, 0, 0, 0, 0]);
        q.push([0; 8]);
    }
    assert_eq!(q.len(), 4);
    assert_eq!(
        *q.items().last().unwrap(),
        [0u8; 8],
        "the final release is kept"
    );
    assert_eq!(q.dropped, 16);
}

/// The release a pointer switch leaves on the old pointer is that device's last report: with
/// the queue full of the new pointer's clicks it must not be the one dropped.
#[test]
fn a_full_queue_never_drops_the_release_of_the_pointer_left() {
    let mut q: ReportQueue<PointerReport> = ReportQueue::new(4, 100);
    q.push(PointerReport {
        keep: true,
        ..abs(0, 7)
    });
    for b in [1, 0, 1, 0, 1, 0] {
        q.push(rel(b, 0));
    }
    assert_eq!(q.dropped, 3);
    let v: Vec<_> = q.items().map(|r| (r.absolute, r.buttons)).collect();
    assert_eq!(v, vec![(true, 0), (false, 0), (false, 1), (false, 0)]);
    // Nor is anything merged into it.
    let mut q: ReportQueue<PointerReport> = ReportQueue::new(8, 2);
    q.push(abs(1, 1));
    q.push(PointerReport {
        keep: true,
        ..abs(0, 2)
    });
    q.push(abs(0, 3));
    q.push(abs(0, 4));
    let v: Vec<_> = q.items().map(|r| (r.buttons, r.x, r.keep)).collect();
    assert_eq!(v, vec![(1, 1, false), (0, 2, true), (0, 4, false)]);
}

/// Under overload the switch's release still reaches the old pointer.
#[test]
fn switching_pointers_under_overload_still_releases_the_old_one() {
    let r = rig(true);
    r.ptr.blocked.store(true, Ordering::SeqCst);
    r.rel.blocked.store(true, Ordering::SeqCst);
    r.hid.mouse_abs(0, 0);
    r.hid.mouse_button(MouseButton::Left, true);
    r.hid.mouse_rel(1, 0); // released on the absolute pointer, held on the relative one
    for _ in 0..200 {
        r.hid.mouse_button(MouseButton::Left, false);
        r.hid.mouse_button(MouseButton::Left, true);
    }
    r.hid.mouse_button(MouseButton::Left, false);
    r.ptr.blocked.store(false, Ordering::SeqCst);
    r.rel.blocked.store(false, Ordering::SeqCst);
    let p = r.ptr();
    let last_abs = p
        .iter()
        .rev()
        .find(|r| r[0] == b'A')
        .expect("an absolute report");
    assert_eq!(last_abs[1], 0, "the absolute pointer ends released: {p:?}");
    assert_eq!(p.last().unwrap(), &r_(&[0, 0, 0, 0]));
}

#[test]
fn dropped_relative_moves_fold_into_the_next() {
    let mut q: ReportQueue<PointerReport> = ReportQueue::new(3, 3);
    q.push(rel(1, 10));
    q.push(rel(0, 20));
    q.push(rel(0, 30));
    // Merging into the newest is tried first, so overload needs unmergeable reports.
    q.push(rel(1, 40));
    let v: Vec<_> = q.items().map(|r| (r.buttons, r.dx)).collect();
    // (0,20) went, folded into (0,30) -> 50; the button changes stay.
    assert_eq!(v, vec![(1, 10), (0, 50), (1, 40)]);
}

// ---- backend: reports, back-pressure, release-all ----

type Log = Arc<Mutex<Vec<Vec<u8>>>>;

/// Records reports. `errors` are returned first (popped from the end); while `blocked` is
/// set every write fails with EAGAIN (a host that does not read). With a `tag`, each logged
/// report starts with it (two devices sharing one log, in write order).
#[derive(Clone, Default)]
struct Fake {
    log: Log,
    errors: Arc<Mutex<Vec<i32>>>,
    blocked: Arc<AtomicBool>,
    tag: Option<u8>,
}
impl ReportIo for Fake {
    fn write(&mut self, r: &[u8]) -> io::Result<usize> {
        if self.blocked.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(libc::EAGAIN));
        }
        if let Some(e) = self.errors.lock().unwrap().pop() {
            return Err(io::Error::from_raw_os_error(e));
        }
        let mut v: Vec<u8> = self.tag.into_iter().collect();
        v.extend_from_slice(r);
        self.log.lock().unwrap().push(v);
        Ok(r.len())
    }
}

struct Rig {
    hid: OtgHid,
    kbd: Fake,
    /// The absolute pointer; shares its log with `rel`.
    ptr: Fake,
    rel: Fake,
}

/// A report written to the absolute pointer (`/dev/hidg1`), as the rig logs it.
fn a(r: &[u8]) -> Vec<u8> {
    [b"A", r].concat()
}

/// A report written to the relative pointer (`/dev/hidg2`).
fn r_(r: &[u8]) -> Vec<u8> {
    [b"R", r].concat()
}

impl Rig {
    fn kbd(&self) -> Vec<Vec<u8>> {
        assert!(self.hid.wait_idle(Duration::from_secs(5)));
        std::mem::take(&mut *self.kbd.log.lock().unwrap())
    }
    fn ptr(&self) -> Vec<Vec<u8>> {
        assert!(self.hid.wait_idle(Duration::from_secs(5)));
        std::mem::take(&mut *self.ptr.log.lock().unwrap())
    }
}

fn rig(absolute: bool) -> Rig {
    let kbd = Fake::default();
    let ptr = Fake {
        tag: Some(b'A'),
        ..Fake::default()
    };
    let rel = Fake {
        tag: Some(b'R'),
        log: ptr.log.clone(),
        ..Fake::default()
    };
    let hid = OtgHid::from_parts(
        Box::new(kbd.clone()),
        Box::new(ptr.clone()),
        Box::new(rel.clone()),
        None,
        None,
        absolute,
        None,
    );
    Rig { hid, kbd, ptr, rel }
}

/// Waits for the writers after every call, so no report is merged (merging needs a backlog).
struct Stepped<'a>(&'a OtgHid);
impl Stepped<'_> {
    fn step(&self) {
        assert!(self.0.wait_idle(Duration::from_secs(5)));
    }
    fn mouse_abs(&self, x: i16, y: i16) {
        self.0.mouse_abs(x, y);
        self.step();
    }
    fn mouse_rel(&self, dx: i8, dy: i8) {
        self.0.mouse_rel(dx, dy);
        self.step();
    }
    fn mouse_button(&self, b: MouseButton, down: bool) {
        self.0.mouse_button(b, down);
        self.step();
    }
    fn wheel(&self, dy: i8) {
        self.0.wheel(dy);
        self.step();
    }
    fn clear(&self) {
        self.0.clear();
        self.step();
    }
    fn state(&self) -> watch::Receiver<HidState> {
        self.0.state()
    }
}

fn key(n: &str) -> Key {
    Key::from_web_name(n).unwrap()
}

#[test]
fn keyboard_reports_and_modifiers() {
    let r = rig(true);
    let h = &r.hid;
    h.key(key("ShiftLeft"), true);
    h.key(key("KeyA"), true);
    h.key(key("ControlLeft"), true);
    h.key(key("KeyA"), false);
    h.key(key("ShiftLeft"), false);
    h.key(key("ControlLeft"), false);
    assert_eq!(
        r.kbd(),
        vec![
            vec![0x02, 0, 0, 0, 0, 0, 0, 0],
            vec![0x02, 0, 0x04, 0, 0, 0, 0, 0],
            vec![0x03, 0, 0x04, 0, 0, 0, 0, 0],
            vec![0x03, 0, 0, 0, 0, 0, 0, 0],
            vec![0x01, 0, 0, 0, 0, 0, 0, 0],
            vec![0x00, 0, 0, 0, 0, 0, 0, 0],
        ]
    );
}

#[test]
fn keyboard_repress_and_slot_positions() {
    let r = rig(true);
    let h = &r.hid;
    h.key(key("KeyA"), true);
    h.key(key("KeyB"), true);
    h.key(key("KeyA"), false); // slot 0 freed, B stays in slot 1
    h.key(key("KeyC"), true); // takes slot 0
    h.key(key("KeyC"), true); // pressed again: release, then press
    assert_eq!(
        r.kbd(),
        vec![
            vec![0, 0, 4, 0, 0, 0, 0, 0],
            vec![0, 0, 4, 5, 0, 0, 0, 0],
            vec![0, 0, 0, 5, 0, 0, 0, 0],
            vec![0, 0, 6, 5, 0, 0, 0, 0],
            vec![0, 0, 0, 5, 0, 0, 0, 0],
            vec![0, 0, 6, 5, 0, 0, 0, 0],
        ]
    );
}

#[test]
fn more_than_six_keys_extra_ignored() {
    let r = rig(true);
    let h = &r.hid;
    for n in [
        "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH",
    ] {
        h.key(key(n), true);
    }
    let reports = r.kbd();
    assert_eq!(reports.len(), 6, "G and H produce no report");
    assert_eq!(reports[5], vec![0, 0, 4, 5, 6, 7, 8, 9]);
    h.key(key("KeyG"), false); // never pressed: harmless
    h.key(key("KeyA"), false);
    assert_eq!(r.kbd().last().unwrap(), &vec![0, 0, 0, 5, 6, 7, 8, 9]);
    h.clear();
    assert_eq!(r.kbd(), vec![vec![0u8; 8]]);
}

#[test]
fn absolute_pointer_reports_go_to_the_absolute_device_without_report_id() {
    let r = rig(true);
    let h = &Stepped(&r.hid);
    h.mouse_abs(-32768, 32767);
    h.mouse_abs(0, 0);
    h.mouse_button(MouseButton::Left, true);
    h.mouse_button(MouseButton::Forward, true);
    h.wheel(-128);
    h.mouse_button(MouseButton::Left, false);
    h.clear();
    let mid = 16383u16.to_le_bytes(); // (0 + 32768) * 32767 / 65535
    assert_eq!(remap_abs(0), 16383);
    let (m0, m1) = (mid[0], mid[1]);
    assert_eq!(
        r.ptr(),
        vec![
            a(&[0, 0, 0, 0xFF, 0x7F, 0]),
            a(&[0, m0, m1, m0, m1, 0]),
            a(&[1, m0, m1, m0, m1, 0]),
            a(&[0x11, m0, m1, m0, m1, 0]),
            a(&[0x11, m0, m1, m0, m1, 0x81]),
            a(&[0x10, m0, m1, m0, m1, 0]),
            a(&[0, m0, m1, m0, m1, 0]),
        ]
    );
    // Nothing was held on the keyboard: clear() sends no keyboard report.
    assert_eq!(r.kbd(), Vec::<Vec<u8>>::new());
}

/// What the browser sends on a click (web/src/lib/input: the position, then the button):
/// the press and the release each carry the current position, on the absolute device, with
/// left = bit 0, and every report is exactly the declared 6 bytes.
#[test]
fn press_and_release_carry_the_current_position() {
    let r = rig(true);
    let h = &Stepped(&r.hid);
    h.mouse_abs(1000, -2000);
    h.mouse_button(MouseButton::Left, true);
    h.mouse_button(MouseButton::Left, false);
    h.mouse_button(MouseButton::Right, true);
    h.mouse_button(MouseButton::Right, false);
    let x = remap_abs(1000).to_le_bytes();
    let y = remap_abs(-2000).to_le_bytes();
    assert_eq!((remap_abs(1000), remap_abs(-2000)), (16883, 15383));
    let at = |b: u8| a(&[b, x[0], x[1], y[0], y[1], 0]);
    assert_eq!(r.ptr(), vec![at(0), at(1), at(0), at(2), at(0)]);
    // Without any move first, a press still goes to the absolute device (at 0, 0).
    let r = rig(true);
    let h = &Stepped(&r.hid);
    h.mouse_button(MouseButton::Left, true);
    assert_eq!(r.ptr(), vec![a(&[1, 0, 0, 0, 0, 0])]);
    let c = r.hid.device_counters();
    assert_eq!((c[1].queued, c[1].written), (1, 1));
    assert_eq!(
        c[2],
        Default::default(),
        "nothing went to the relative pointer"
    );
}

#[test]
fn relative_buttons_click_on_the_relative_pointer_where_the_absolute_one_put_it() {
    let r = rig(true);
    r.hid.set_relative_buttons(true);
    let h = &Stepped(&r.hid);
    h.mouse_abs(1000, -2000);
    h.mouse_button(MouseButton::Left, true);
    // A drag: the position still goes out on the absolute pointer, without buttons.
    h.mouse_abs(0, 0);
    h.mouse_button(MouseButton::Left, false);
    h.wheel(-2);
    let x = remap_abs(1000).to_le_bytes();
    let y = remap_abs(-2000).to_le_bytes();
    let mid = 16383u16.to_le_bytes();
    assert_eq!(
        r.ptr(),
        vec![
            a(&[0, x[0], x[1], y[0], y[1], 0]),
            r_(&[1, 0, 0, 0]),
            a(&[0, mid[0], mid[1], mid[0], mid[1], 0]),
            r_(&[0, 0, 0, 0]),
            r_(&[0, 0, 0, 0xFE]),
        ]
    );
    // Held across a switch to the relative pointer: nothing to release, the same device.
    h.mouse_button(MouseButton::Right, true);
    h.mouse_rel(3, 0);
    r.hid.clear();
    assert_eq!(
        r.ptr(),
        vec![r_(&[2, 0, 0, 0]), r_(&[2, 3, 0, 0]), r_(&[0, 0, 0, 0])]
    );
}

#[test]
fn relative_pointer_and_switching_without_replug() {
    let r = rig(false);
    let h = &Stepped(&r.hid);
    let st = h.state().borrow().clone();
    assert!(!st.mouse_absolute);
    assert_eq!(st.mouse_output, Some(MouseOutput::UsbRel));
    h.mouse_rel(-128, 5);
    h.mouse_button(MouseButton::Right, true);
    h.wheel(3);
    // An absolute move while the right button is held: released on the relative one first.
    h.mouse_abs(0, 0);
    h.mouse_rel(1, 0);
    let mid = 16383u16.to_le_bytes();
    assert_eq!(
        r.ptr(),
        vec![
            r_(&[0, 0x81, 5, 0]),
            r_(&[2, 0, 0, 0]),
            r_(&[2, 0, 0, 3]),
            r_(&[0, 0, 0, 0]),
            a(&[2, mid[0], mid[1], mid[0], mid[1], 0]),
            a(&[0, mid[0], mid[1], mid[0], mid[1], 0]),
            r_(&[2, 1, 0, 0]),
        ]
    );
}

#[test]
fn release_all_only_when_something_is_held() {
    let r = rig(true);
    r.hid.clear();
    assert!(
        r.kbd().is_empty() && r.ptr().is_empty(),
        "nothing held, nothing sent"
    );
    r.hid.key(key("KeyA"), true);
    r.hid.mouse_button(MouseButton::Left, true);
    r.kbd();
    r.ptr();
    r.hid.clear();
    assert_eq!(r.kbd(), vec![vec![0u8; 8]]);
    assert_eq!(r.ptr(), vec![a(&[0, 0, 0, 0, 0, 0])]);
    r.hid.clear();
    assert!(r.kbd().is_empty() && r.ptr().is_empty());
}

#[test]
fn input_never_blocks_and_back_pressure_keeps_the_final_state() {
    let r = rig(true);
    r.kbd.blocked.store(true, Ordering::SeqCst);
    r.ptr.blocked.store(true, Ordering::SeqCst);
    r.rel.blocked.store(true, Ordering::SeqCst);
    let t0 = Instant::now();
    // Far more than the queues hold: typing and moving into a host that does not read.
    for i in 0..1000 {
        r.hid.key(key("KeyA"), true);
        r.hid.key(key("KeyA"), false);
        r.hid.mouse_abs(i as i16, 0);
    }
    r.hid.key(key("ShiftLeft"), true);
    r.hid.mouse_button(MouseButton::Left, true);
    r.hid.mouse_abs(100, 100);
    r.hid.mouse_button(MouseButton::Left, false);
    r.hid.key(key("ShiftLeft"), false);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "input calls must not wait"
    );
    assert!(!r.hid.wait_idle(Duration::from_millis(50)));
    r.kbd.blocked.store(false, Ordering::SeqCst);
    r.ptr.blocked.store(false, Ordering::SeqCst);
    r.rel.blocked.store(false, Ordering::SeqCst);
    let k = r.kbd();
    let p = r.ptr();
    assert!(k.len() <= QUEUE_CAP + 1, "{}", k.len());
    assert!(p.len() <= QUEUE_CAP + 1, "{}", p.len());
    assert_eq!(
        k.last().unwrap(),
        &vec![0u8; 8],
        "the last key release arrives"
    );
    // The final pointer state: released, at (100, 100); the click survived the overload.
    let at = remap_abs(100).to_le_bytes();
    assert_eq!(p.last().unwrap(), &a(&[0, at[0], at[1], at[0], at[1], 0]));
    assert!(p.iter().any(|r| r[1] == 1), "the press was not dropped");
    let c = r.hid.device_counters();
    assert!(c[0].busy > 0 && c[1].busy > 0, "{c:?}");
    let st = r.hid.stats();
    assert_eq!(st.ok_replies, (k.len() + p.len()) as u64);
    assert!(st.events_sent > st.ok_replies);
    assert_eq!(st.error_replies, 0);
}

#[test]
fn eshutdown_drops_stale_reports_and_marks_the_host_absent() {
    let r = rig(true);
    let mut rx = r.hid.state();
    assert!(rx.borrow().keyboard_online);
    r.kbd.errors.lock().unwrap().push(libc::ESHUTDOWN);
    r.kbd.blocked.store(true, Ordering::SeqCst);
    r.hid.key(key("KeyA"), true);
    r.hid.key(key("KeyB"), true);
    r.kbd.blocked.store(false, Ordering::SeqCst);
    assert!(r.kbd().is_empty(), "queued reports were stale");
    {
        let s = rx.borrow_and_update();
        assert!(s.online, "the gadget is there");
        assert!(!s.keyboard_online, "the host is not");
    }
    // Full reports: the next one carries the held keys, and the host is back.
    r.hid.key(key("KeyC"), true);
    assert_eq!(r.kbd(), vec![vec![0, 0, 4, 5, 6, 0, 0, 0]]);
    assert!(rx.borrow_and_update().keyboard_online);
    // Other errors are counted and reported, the report is not retried forever.
    r.ptr.errors.lock().unwrap().push(libc::EIO);
    r.hid.mouse_abs(0, 0);
    assert!(r.ptr().is_empty());
    let st = r.hid.stats();
    assert_eq!(st.error_replies, 1);
    assert!(
        st.last_error.unwrap().contains("absolute pointer write"),
        "names the device"
    );
    let c = r.hid.device_counters();
    assert_eq!((c[1].errors, c[1].last_errno), (1, Some(libc::EIO)));
    assert_eq!(
        c[0].unconfigured, 2,
        "both stale keyboard reports were counted"
    );
}

#[test]
fn udc_state_decides_host_presence() {
    let t = Tmp::new();
    let state = t.0.join("state");
    fs::write(&state, "suspended\n").unwrap();
    let hid = OtgHid::from_parts(
        Box::new(Fake::default()),
        Box::new(Fake::default()),
        Box::new(Fake::default()),
        None,
        Some(state.clone()),
        true,
        None,
    );
    let mut rx = hid.state();
    {
        let s = rx.borrow_and_update();
        assert!(s.online && !s.keyboard_online && !s.mouse_online);
        assert_eq!(s.connected, Some(true));
    }
    fs::write(&state, "configured\n").unwrap();
    wait_state(&mut rx, |s| s.keyboard_online && s.mouse_online);
    fs::write(&state, "not attached\n").unwrap();
    wait_state(&mut rx, |s| {
        !s.keyboard_online && s.connected == Some(false)
    });
    // A successful write does not override the UDC state.
    hid.key(key("KeyA"), true);
    assert!(hid.wait_idle(Duration::from_secs(5)));
    assert!(!hid.state().borrow().keyboard_online);
}

fn nonblocking_pipe() -> (File, File) {
    let mut fds = [0i32; 2];
    // SAFETY: fds has room for two ints.
    assert_eq!(
        unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) },
        0
    );
    // SAFETY: both descriptors are fresh and owned here.
    unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
}

#[test]
fn reports_through_a_full_pipe_with_real_eagain() {
    let (mut kr, kw) = nonblocking_pipe();
    let (mut mr, mw) = nonblocking_pipe();
    let hid = OtgHid::from_parts(
        Box::new(kw),
        Box::new(mw),
        Box::new(Fake::default()),
        None,
        None,
        true,
        None,
    );
    hid.key(key("KeyA"), true);
    assert!(hid.wait_idle(Duration::from_secs(5)));
    let mut b = [0u8; 8];
    kr.read_exact(&mut b).unwrap();
    assert_eq!(b, [0, 0, 4, 0, 0, 0, 0, 0]);

    // Clicks until the pipe is full: the writer then waits (poll) instead of failing.
    let mut n = 0;
    loop {
        hid.mouse_button(MouseButton::Left, n % 2 == 0);
        n += 1;
        if n % 64 == 0 && !hid.wait_idle(Duration::from_millis(50)) {
            break;
        }
        assert!(n < 200_000, "pipe never filled");
    }
    hid.mouse_button(MouseButton::Left, false);
    let mut sink = Vec::new();
    let mut buf = [0u8; 65536];
    let end = Instant::now() + Duration::from_secs(5);
    while !hid.wait_idle(Duration::from_millis(1)) || sink.len() % 6 != 0 {
        if let Ok(k) = mr.read(&mut buf) {
            sink.extend_from_slice(&buf[..k]);
        }
        assert!(Instant::now() < end);
    }
    if let Ok(k) = mr.read(&mut buf) {
        sink.extend_from_slice(&buf[..k]);
    }
    assert_eq!(sink.len() % 6, 0);
    assert_eq!(&sink[sink.len() - 6..], &[0, 0, 0, 0, 0, 0]);
    assert_eq!(hid.stats().error_replies, 0);
}

fn socketpair() -> (File, File) {
    let mut fds = [0i32; 2];
    // SAFETY: fds has room for two ints.
    let r = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK,
            0,
            fds.as_mut_ptr(),
        )
    };
    assert_eq!(r, 0);
    // SAFETY: both descriptors are fresh and owned here.
    unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
}

#[test]
fn led_report_updates_state_and_drop_releases() {
    let (ours, mut host) = socketpair();
    let (ptr, _m) = nonblocking_pipe();
    let reader = ours.try_clone().unwrap();
    let hid = OtgHid::from_parts(
        Box::new(ours),
        Box::new(ptr),
        Box::new(Fake::default()),
        Some(reader),
        None,
        true,
        None,
    );
    let mut rx = hid.state();
    host.write_all(&[0x02]).unwrap(); // caps
    wait_state(&mut rx, |s| s.leds.caps);
    assert_eq!(
        rx.borrow().leds,
        Leds {
            caps: true,
            num: false,
            scroll: false
        }
    );
    host.write_all(&[0x05]).unwrap(); // num + scroll
    wait_state(&mut rx, |s| s.leds.num);
    assert_eq!(
        rx.borrow().leds,
        Leds {
            caps: false,
            num: true,
            scroll: true
        }
    );
    hid.key(key("KeyZ"), true);
    let mut b = [0u8; 8];
    let end = Instant::now() + Duration::from_secs(5);
    while host.read_exact(&mut b).is_err() {
        assert!(Instant::now() < end);
    }
    drop(hid); // flushes the release, joins the threads
    let mut b = [0u8; 8];
    host.read_exact(&mut b).unwrap();
    assert_eq!(b, [0u8; 8]);
}

#[test]
fn drop_gives_up_on_a_host_that_never_reads() {
    let r = rig(true);
    r.hid.key(key("KeyA"), true);
    r.kbd();
    r.kbd.blocked.store(true, Ordering::SeqCst);
    let t0 = Instant::now();
    drop(r.hid);
    assert!(t0.elapsed() < Duration::from_secs(2));
}

fn wait_state(rx: &mut watch::Receiver<HidState>, f: impl Fn(&HidState) -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !f(&rx.borrow()) {
        assert!(Instant::now() < end, "state never reached");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn config_defaults_and_selector_parses() {
    let c = OtgConfig::default();
    assert_eq!((c.vendor_id, c.product_id), (0x1D6B, 0x0104));
    assert_eq!(c.name, "unkvm");
    assert_eq!(c.manufacturer, "unkvm");
    assert_eq!(c.product, "unkvm Composite Device");
    assert!(c.self_powered && c.remote_wakeup && !c.relative_mouse);
    let h: crate::hid::HidConfig =
        toml::from_str("backend = \"otg\"\n[otg]\nrelative_mouse = true\nname = \"x\"").unwrap();
    assert_eq!(h.backend, crate::hid::HidBackendKind::Otg);
    assert!(h.otg.relative_mouse);
    assert_eq!(h.otg.name, "x");
    let h: crate::hid::HidConfig = toml::from_str("backend = \"gadget\"").unwrap();
    assert_eq!(h.backend, crate::hid::HidBackendKind::Otg);
    let h: crate::hid::HidConfig = toml::from_str("backend = \"mcu-serial\"").unwrap();
    assert_eq!(h.backend, crate::hid::HidBackendKind::McuSerial);
    // An old config with kvmd's fields still parses (unknown keys are ignored).
    let h: crate::hid::HidConfig =
        toml::from_str("backend = \"otg\"\n[otg]\nconfig = \"x\"").unwrap();
    assert_eq!(h.otg.name, "unkvm");
}

#[test]
fn periodic_line_counts_per_device() {
    let r = rig(true);
    let before = r.hid.device_counters();
    assert_eq!(r.hid.shared.summary(&before, Duration::from_secs(10)), None);
    r.hid.mouse_abs(0, 0);
    r.hid.mouse_button(MouseButton::Left, true);
    r.ptr.errors.lock().unwrap().push(libc::EINVAL);
    r.hid.mouse_button(MouseButton::Left, false);
    r.ptr();
    let line = r
        .hid
        .shared
        .summary(&before, Duration::from_secs(10))
        .unwrap();
    assert_eq!(
        line,
        "hid/otg: last 10 s: absolute pointer: 3 queued, 2 written, 1 failed (last: absolute \
         pointer write: Invalid argument (os error 22))"
    );
}

fn with_camera(cfg: &mut OtgConfig) {
    cfg.camera = true;
    cfg.camera_frames = crate::camera::CameraConfig::default().frames().unwrap();
}

#[test]
fn camera_comes_last_with_one_mjpeg_format_and_no_controls() {
    let t = Tmp::new();
    let mut cfg = cfg_in(&t);
    cfg.microphone = true;
    with_camera(&mut cfg);
    let spec = gadget::spec(&cfg);
    let names: Vec<&str> = spec.functions.iter().map(|f| f.name()).collect();
    assert_eq!(
        names,
        ["hid.usb0", "hid.usb1", "hid.usb2", "uac2.usb0", "uvc.usb0"]
    );
    assert_eq!(spec.device_class, Some((0xEF, 0x02, 0x01)));
    let mut served = 0;
    let g = Gadget::setup_inner(&cfg, kernel_mkdir, &mut |g| {
        // Bound by now; the frames in the kernel's order.
        assert_eq!(g.camera_frames().len(), 2);
        served += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(served, 1);
    assert_eq!(g.camera(), Some(Ok(())));
    assert_eq!(g.microphone(), Some(Ok(())));
    let root = cfg.gadget_root.join("unkvm");
    let f = root.join("functions/uvc.usb0");
    let read = |p: &str| fs::read_to_string(f.join(p)).unwrap();
    assert_eq!(read("streaming_maxpacket"), "1024");
    assert_eq!(read("streaming_interval"), "1");
    assert_eq!(read("function_name"), "unkvm Camera");
    assert_eq!(read("control/terminal/camera/default/bmControls"), "0");
    assert_eq!(read("control/processing/default/bmControls"), "0");
    let m = "streaming/mjpeg/m/1280x720";
    for (a, v) in [
        ("wWidth", "1280"),
        ("wHeight", "720"),
        ("dwMaxVideoFrameBufferSize", "460800"),
        ("dwDefaultFrameInterval", "666666"),
        ("dwFrameInterval", "666666\n333333\n1000000"),
        ("dwMaxBitRate", "110592110"),
    ] {
        assert_eq!(read(&format!("{m}/{a}")), v, "{a}");
    }
    assert_eq!(read("streaming/mjpeg/m/640x480/wHeight"), "480");
    for l in [
        "control/class/fs/h",
        "control/class/ss/h",
        "streaming/header/h/m",
        "streaming/class/fs/h",
        "streaming/class/hs/h",
        "streaming/class/ss/h",
    ] {
        assert!(f.join(l).is_symlink(), "{l}");
    }
    assert!(root.join("configs/c.1/uvc.usb0").is_symlink());
    assert_eq!(
        fs::read_to_string(root.join("UDC")).unwrap(),
        "3f980000.usb"
    );
    drop(g);
    assert!(
        snapshot(&cfg.gadget_root).is_empty(),
        "teardown removes the UVC tree"
    );
}

/// The camera's userspace cannot start (no video node): the gadget is built again without
/// the camera, keyboard, pointer and microphone working; the error is kept.
#[test]
fn a_camera_that_cannot_be_served_leaves_the_rest_working() {
    let t = Tmp::new();
    let mut cfg = cfg_in(&t);
    cfg.microphone = true;
    with_camera(&mut cfg);
    let mut tries = 0;
    let g = Gadget::setup_inner(&cfg, kernel_mkdir, &mut |_| {
        tries += 1;
        anyhow::bail!("no video node for the UVC function")
    })
    .unwrap();
    assert_eq!(tries, 1, "served only with the camera in the gadget");
    let e = g.camera().unwrap().unwrap_err();
    assert!(e.contains("no video node"), "{e}");
    assert_eq!(g.microphone(), Some(Ok(())));
    let root = cfg.gadget_root.join("unkvm");
    assert!(!root.join("functions/uvc.usb0").exists());
    assert!(root.join("functions/uac2.usb0").exists());
    assert!(root.join("functions/hid.usb0").exists());
    assert_eq!(
        fs::read_to_string(root.join("UDC")).unwrap(),
        "3f980000.usb"
    );
    drop(g);
    assert!(snapshot(&cfg.gadget_root).is_empty());
}

/// A kernel without f_uvc (a plain directory): the camera and the microphone both fail; the
/// keyboard and pointer still come up.
#[test]
fn a_kernel_without_uvc_or_uac2_still_gets_the_keyboard() {
    let t = Tmp::new();
    let mut cfg = cfg_in(&t);
    cfg.microphone = true;
    with_camera(&mut cfg);
    let g = Gadget::setup(&cfg).unwrap();
    let e = g.camera().unwrap().unwrap_err();
    assert!(e.contains("not a UVC function"), "{e}");
    assert!(g.microphone().unwrap().is_err());
    let root = cfg.gadget_root.join("unkvm");
    assert!(root.join("functions/hid.usb0").exists());
    assert!(!root.join("functions/uvc.usb0").exists());
    assert!(!root.join("bDeviceClass").exists());
    // With only the camera asked for, the microphone stays out of it.
    drop(g);
    cfg.microphone = false;
    let g = Gadget::setup(&cfg).unwrap();
    assert!(g.camera().unwrap().is_err());
    assert_eq!(g.microphone(), None);
}

fn block_on_reset(rx: crate::hid::ResetDone) -> Result<String, ResetError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .expect("reset answered")
            .expect("sender kept")
    })
}

#[test]
fn reset_drops_the_queue_and_releases_every_device() {
    let r = rig(true);
    let h = &r.hid;
    h.key(key("ShiftLeft"), true);
    h.mouse_button(MouseButton::Left, true);
    r.kbd();
    r.ptr();
    // A host that stops reading: reports pile up behind the held ones.
    r.kbd.blocked.store(true, Ordering::SeqCst);
    for _ in 0..5 {
        h.key(key("KeyA"), true);
        h.key(key("KeyA"), false);
    }
    let st = h.stats();
    assert_eq!(
        st.reset_levels,
        vec![ResetLevel::Reset],
        "no gadget here: no re-plug"
    );
    assert!(st.can_reset && st.reset_note.is_some());
    let rx = h.reset(ResetLevel::Reset).unwrap();
    // A second one while it runs is refused.
    assert_eq!(h.reset(ResetLevel::Reset).err().unwrap().code(), "refused");
    r.kbd.blocked.store(false, Ordering::SeqCst);
    let m = block_on_reset(rx).unwrap();
    assert!(m.contains("released every key and button"), "{m}");
    assert!(m.contains("queued reports dropped"), "{m}");
    // Only the release reached the keyboard: none of the queued KeyA presses.
    assert_eq!(r.kbd(), vec![vec![0u8; 8]]);
    let p = r.ptr();
    assert!(
        p.contains(&a(&[0, 0, 0, 0, 0, 0, 0])) || p.iter().any(|x| x[0] == b'A' && x[1] == 0),
        "{p:?}"
    );
    assert!(
        p.iter()
            .any(|x| x[0] == b'R' && x[1..].iter().all(|b| *b == 0)),
        "{p:?}"
    );
    // Nothing is held afterwards: a release-all has nothing to send.
    h.clear();
    assert!(r.kbd().is_empty());
    assert_eq!(h.stats().resets, 1);
    // No gadget: re-plug is refused with the reason.
    let e = h.reset(ResetLevel::Replug).err().unwrap();
    assert_eq!(e.code(), "refused");
}

/// A keyboard whose first write stops until the test lets it go, then fails with EAGAIN: the
/// writer holds that report (taken from the queue) while the reset runs.
struct HeldWrite {
    log: Log,
    first: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
}
impl ReportIo for HeldWrite {
    fn write(&mut self, r: &[u8]) -> io::Result<usize> {
        if let Some((entered, go)) = self.first.take() {
            entered.send(()).unwrap();
            go.recv().unwrap();
            return Err(io::Error::from_raw_os_error(libc::EAGAIN));
        }
        self.log.lock().unwrap().push(r.to_vec());
        Ok(r.len())
    }
}

#[test]
fn reset_drops_the_report_the_writer_holds() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let log = Log::default();
    let kbd = HeldWrite {
        log: log.clone(),
        first: Some((entered_tx, go_rx)),
    };
    let h = OtgHid::from_parts(
        Box::new(kbd),
        Box::new(Fake::default()),
        Box::new(Fake::default()),
        None,
        None,
        true,
        None,
    );
    h.key(key("KeyA"), true);
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the writer took the press");
    let rx = h.reset(ResetLevel::Reset).unwrap();
    // The press fails with EAGAIN after the reset cleared the queue: it is not put back.
    go_tx.send(()).unwrap();
    block_on_reset(rx).unwrap();
    assert!(h.wait_idle(Duration::from_secs(5)));
    assert_eq!(*log.lock().unwrap(), vec![vec![0u8; 8]]);
}

#[test]
fn reset_with_the_host_not_reading_says_so() {
    let t = Tmp::new();
    let state = t.0.join("state");
    fs::write(&state, "suspended\n").unwrap();
    let hid = OtgHid::from_parts(
        Box::new(Fake::default()),
        Box::new(Fake::default()),
        Box::new(Fake::default()),
        None,
        Some(state),
        true,
        None,
    );
    let m = block_on_reset(hid.reset(ResetLevel::Reset).unwrap()).unwrap();
    assert!(
        m.contains("not reading") && m.contains("USB suspended"),
        "{m}"
    );
}

#[test]
fn reset_reports_a_failing_device() {
    let r = rig(true);
    r.kbd.errors.lock().unwrap().push(libc::EIO);
    let e = block_on_reset(r.hid.reset(ResetLevel::Reset).unwrap()).unwrap_err();
    assert_eq!(e.code(), "failed");
    assert!(e.to_string().contains("Input/output error"), "{e}");
}

/// A bound gadget on a fake configfs, its UDC's state file saying `configured`.
fn bound_gadget(t: &Tmp, camera: bool) -> (OtgConfig, Gadget, PathBuf) {
    let mut cfg = cfg_in(t);
    if camera {
        with_camera(&mut cfg);
    }
    let mut g = Gadget::create_with(&cfg, gadget::spec(&cfg), kernel_mkdir).unwrap();
    g.bind(&cfg.udc_root, "3f980000.usb").unwrap();
    let state = cfg.udc_root.join("3f980000.usb/state");
    fs::write(&state, "configured\n").unwrap();
    (cfg, g, state)
}

#[test]
fn replug_unbinds_and_binds_the_udc_and_waits_for_the_host() {
    let t = Tmp::new();
    let (cfg, g, state) = bound_gadget(&t, false);
    let udc_file = cfg.gadget_root.join("unkvm/UDC");
    let kbd = Fake::default();
    let hid = OtgHid::from_parts(
        Box::new(kbd.clone()),
        Box::new(Fake::default()),
        Box::new(Fake::default()),
        None,
        Some(state),
        true,
        Some(g),
    );
    let st = hid.stats();
    assert_eq!(st.reset_levels, vec![ResetLevel::Reset, ResetLevel::Replug]);
    assert_eq!(st.reset_note, None);
    let m = block_on_reset(hid.reset(ResetLevel::Replug).unwrap()).unwrap();
    assert!(
        m.contains("re-plugged") && m.contains("configured it again"),
        "{m}"
    );
    assert_eq!(fs::read_to_string(&udc_file).unwrap(), "3f980000.usb");
    assert!(kbd.log.lock().unwrap().iter().all(|r| r == &vec![0u8; 8]));
}

#[test]
fn replug_is_refused_while_the_gadget_serves_the_camera() {
    let t = Tmp::new();
    let (cfg, g, state) = bound_gadget(&t, true);
    let udc_file = cfg.gadget_root.join("unkvm/UDC");
    let mut hid = OtgHid::from_parts(
        Box::new(Fake::default()),
        Box::new(Fake::default()),
        Box::new(Fake::default()),
        None,
        Some(state),
        true,
        Some(g),
    );
    hid.camera = Some(Ok(crate::camera::CameraConfig::default()
        .null_sink()
        .unwrap()));
    let st = hid.stats();
    assert_eq!(st.reset_levels, vec![ResetLevel::Reset]);
    assert!(st.reset_note.as_deref() == Some(REPLUG_CAMERA));
    let e = hid.reset(ResetLevel::Replug).err().unwrap();
    assert_eq!(e, ResetError::Refused(REPLUG_CAMERA.into()));
    // Untouched: still bound.
    assert_eq!(fs::read_to_string(&udc_file).unwrap(), "3f980000.usb");
    // The ordinary reset still works next to the camera.
    assert!(block_on_reset(hid.reset(ResetLevel::Reset).unwrap()).is_ok());
    if let Some(Ok(s)) = &hid.camera {
        s.stop();
    }
}
