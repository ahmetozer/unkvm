// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Finding the capture device: `video.device = "auto"`.
//!
//! Every `/dev/video*` node is classified by `VIDIOC_QUERYCAP` alone
//! ([`Capability::kind`]): the Pi's codec and ISP nodes are memory-to-memory
//! or metadata nodes and never count; a CSI bridge (`unicam`, `rp1-cfe`) is
//! preferred over a USB dongle (`uvcvideo`) when both are present; config can
//! force either with [`Want`].
//!
//! [`Tracker`] follows one device across re-enumeration: when the driver is
//! unbound and bound again, or the dongle is replugged, the node often comes
//! back under another number (the old one is still held by an open fd, or a
//! metadata node took it). The tracker remembers what the device said about
//! itself (`VIDIOC_QUERYCAP` driver, card, bus) and finds it again by that.

use super::device::{Capability, Device, DeviceKind};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The device setting that asks for detection.
pub const AUTO: &str = "auto";

pub fn is_auto(device: &str) -> bool {
    device.is_empty() || device.eq_ignore_ascii_case(AUTO)
}

/// Which kind of capture device is acceptable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// CSI bridge first, else a USB dongle.
    Any,
    /// Only an HDMI-CSI bridge.
    Csi,
    /// Only a USB dongle (or, failing that, another capture node).
    Uvc,
}

/// A video node and what it said about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub path: PathBuf,
    pub cap: Capability,
}

impl Candidate {
    pub fn kind(&self) -> DeviceKind {
        self.cap.kind()
    }
}

/// Pick the device to use from `found` (in `/dev/videoN` order).
pub fn choose(found: &[Candidate], want: Want) -> Option<&Candidate> {
    let first = |k: DeviceKind| found.iter().find(|c| c.kind() == k);
    match want {
        Want::Csi => first(DeviceKind::CsiBridge),
        Want::Uvc => first(DeviceKind::Uvc).or_else(|| first(DeviceKind::OtherCapture)),
        Want::Any => first(DeviceKind::CsiBridge).or_else(|| first(DeviceKind::Uvc)),
    }
}

fn kind_name(k: DeviceKind) -> &'static str {
    match k {
        DeviceKind::CsiBridge => "csi bridge",
        DeviceKind::Uvc => "usb capture",
        DeviceKind::MemToMem => "codec/isp, ignored",
        DeviceKind::OtherCapture => "other capture",
        DeviceKind::NotCapture => "not capture, ignored",
    }
}

/// The one log line reporting what was found and what was picked.
pub fn describe(found: &[Candidate], chosen: Option<&Candidate>) -> String {
    let mut s = String::from("video: auto-detect: ");
    if found.is_empty() {
        s.push_str("no video devices");
    }
    for (i, c) in found.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        s.push_str(&format!(
            "{} {} ({})",
            c.path.display(),
            c.cap.driver,
            kind_name(c.kind())
        ));
    }
    match chosen {
        Some(c) => s.push_str(&format!(" -> using {}", c.path.display())),
        None => s.push_str(" -> no usable capture device"),
    }
    s
}

/// `/dev/videoN` paths in numeric order.
fn video_nodes(dir: &Path) -> Vec<(u32, PathBuf)> {
    let mut v: Vec<(u32, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e
                .file_name()
                .to_str()?
                .strip_prefix("video")?
                .parse()
                .ok()?;
            Some((n, e.path()))
        })
        .collect();
    v.sort();
    v
}

/// Query every video node under `dir` (normally `/dev`). Nodes that cannot be
/// opened or queried are left out.
pub fn scan_dir(dir: &Path) -> Vec<Candidate> {
    video_nodes(dir)
        .into_iter()
        .filter_map(|(_, path)| {
            let cap = Device::open(&path).ok()?.query_cap().ok()?;
            Some(Candidate { path, cap })
        })
        .collect()
}

pub fn scan() -> Vec<Candidate> {
    scan_dir(Path::new("/dev"))
}

/// Resolve `auto` to a path for `want`, or `None` if there is no such device.
pub fn resolve(want: Want) -> Option<PathBuf> {
    let found = scan();
    choose(&found, want).map(|c| c.path.clone())
}

fn is_capture(c: &Candidate) -> bool {
    is_capture_cap(&c.cap)
}

fn is_capture_cap(c: &Capability) -> bool {
    matches!(
        c.kind(),
        DeviceKind::CsiBridge | DeviceKind::Uvc | DeviceKind::OtherCapture
    )
}

/// Whether the configured node failed in a way that means the device is not
/// there (gone, renumbered, or another kind of node), rather than busy or
/// forbidden.
fn configured_is_wrong<D>(first: &io::Result<D>, cap_of: impl Fn(&D) -> &Capability) -> bool {
    match first {
        Ok(d) => !is_capture_cap(cap_of(d)),
        Err(e) => !matches!(
            e.raw_os_error(),
            Some(libc::EBUSY | libc::EACCES | libc::EPERM)
        ),
    }
}

/// The same physical device as `id`.
fn same_device(a: &Capability, id: &Capability) -> bool {
    a.driver == id.driver && a.card == id.card && a.bus_info == id.bus_info
}

/// Find the capture node of the device `id` described: same driver, card and
/// bus (the same port, after a rebind or a replug there), else the only node
/// with that driver and card (replugged elsewhere).
pub fn find_same<'a>(found: &'a [Candidate], id: &Capability) -> Option<&'a Candidate> {
    let mut nodes = found
        .iter()
        .filter(|c| is_capture(c) && c.cap.driver == id.driver);
    if let Some(c) = nodes.clone().find(|c| same_device(&c.cap, id)) {
        return Some(c);
    }
    let mut same_card = nodes.by_ref().filter(|c| c.cap.card == id.card);
    let first = same_card.next()?;
    same_card.next().is_none().then_some(first)
}

/// Remembers the device last opened, to find it again under another node
/// number. Clones share the memory (the source and its mode lister).
#[derive(Clone, Default)]
pub struct Tracker(Arc<Mutex<Option<Capability>>>);

impl Tracker {
    /// The device last opened, if any.
    pub fn last(&self) -> Option<Capability> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn remember(&self, c: &Capability) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(c.clone());
    }

    /// Open `configured` (a node, or `auto` for `want`) with `open`.
    ///
    /// When it cannot be opened, or it is now another device than the one
    /// opened last, the device last opened is looked for among the nodes
    /// `scan` gives and opened where it is now. With `auto`, the device
    /// last opened is preferred over the first one found. When nothing was
    /// opened yet and the configured node is missing or not a capture node
    /// (renumbered since the config was written), the device `auto` would
    /// pick is used instead; the config is not changed.
    pub fn open<D>(
        &self,
        configured: &Path,
        want: Want,
        open: impl Fn(&Path) -> io::Result<D>,
        cap_of: impl Fn(&D) -> &Capability,
        scan: impl Fn() -> Vec<Candidate>,
    ) -> io::Result<(D, PathBuf)> {
        let id = self.last();
        let auto = configured.to_str().is_some_and(is_auto);
        if auto {
            let found = scan();
            let pick = id
                .as_ref()
                .and_then(|i| find_same(&found, i))
                .or_else(|| choose(&found, want))
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENODEV))?;
            let d = open(&pick.path)?;
            self.remember(cap_of(&d));
            return Ok((d, pick.path.clone()));
        }
        let first = open(configured).map(|d| (d, configured.to_owned()));
        let Some(id) = id else {
            if configured_is_wrong(&first, |(d, _)| cap_of(d)) {
                if let Some(r) = self.open_instead(configured, &first, want, &open, &cap_of, scan) {
                    return Ok(r);
                }
            }
            if let Ok((d, _)) = &first {
                self.remember(cap_of(d));
            }
            return first;
        };
        if let Ok((d, _)) = &first {
            if same_device(cap_of(d), &id) {
                return first;
            }
        }
        let found = scan();
        if let Some(c) = find_same(&found, &id).filter(|c| c.path != configured) {
            match open(&c.path) {
                Ok(d) => {
                    tracing::info!(
                        "video: {}: {}; the capture device ({}, {}, {}) is now at {}",
                        configured.display(),
                        match &first {
                            Ok(_) => "another device now".to_string(),
                            Err(e) => e.to_string(),
                        },
                        id.driver,
                        id.card,
                        id.bus_info,
                        c.path.display()
                    );
                    self.remember(cap_of(&d));
                    return Ok((d, c.path.clone()));
                }
                Err(e) => tracing::debug!("video: cannot open {}: {e}", c.path.display()),
            }
        }
        if let Ok((d, _)) = &first {
            self.remember(cap_of(d));
        }
        first
    }

    /// The device `auto` would pick for `want`, opened in place of the
    /// configured node that `first` says is wrong.
    fn open_instead<D>(
        &self,
        configured: &Path,
        first: &io::Result<(D, PathBuf)>,
        want: Want,
        open: &impl Fn(&Path) -> io::Result<D>,
        cap_of: &impl Fn(&D) -> &Capability,
        scan: impl Fn() -> Vec<Candidate>,
    ) -> Option<(D, PathBuf)> {
        let found = scan();
        let c = choose(&found, want).filter(|c| c.path != configured)?;
        let d = open(&c.path)
            .inspect_err(|e| tracing::debug!("video: cannot open {}: {e}", c.path.display()))
            .ok()?;
        let cap = cap_of(&d);
        tracing::warn!(
            "video: {}: {}; using the capture device at {} ({}, {}, {}) instead (config unchanged)",
            configured.display(),
            match first {
                Ok((d, _)) => format!("not a capture device ({})", cap_of(d).driver),
                Err(e) => e.to_string(),
            },
            c.path.display(),
            cap.driver,
            cap.card,
            cap.bus_info
        );
        self.remember(cap);
        Some((d, c.path.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::v4l2::sys::*;

    fn cand(n: u32, driver: &str, caps: u32) -> Candidate {
        Candidate {
            path: format!("/dev/video{n}").into(),
            cap: Capability {
                driver: driver.into(),
                card: "x".into(),
                bus_info: String::new(),
                caps,
            },
        }
    }
    const CAP: u32 = V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING;
    const M2M: u32 = V4L2_CAP_VIDEO_M2M_MPLANE | V4L2_CAP_STREAMING;

    /// What a Pi 4 exposes besides the bridge: codec and ISP nodes.
    fn pi_noise() -> Vec<Candidate> {
        vec![
            cand(10, "bcm2835-codec", M2M),
            cand(12, "bcm2835-codec", M2M),
            cand(
                13,
                "bcm2835-isp",
                V4L2_CAP_VIDEO_CAPTURE_MPLANE | V4L2_CAP_STREAMING,
            ),
            cand(31, "rpi-hevc-dec", M2M),
        ]
    }

    fn path(f: &[Candidate], w: Want) -> Option<String> {
        choose(f, w).map(|c| c.path.display().to_string())
    }

    #[test]
    fn csi_only() {
        let mut f = vec![cand(0, "unicam", CAP)];
        f.extend(pi_noise());
        assert_eq!(path(&f, Want::Any).as_deref(), Some("/dev/video0"));
        assert_eq!(path(&f, Want::Csi).as_deref(), Some("/dev/video0"));
        assert_eq!(path(&f, Want::Uvc), None);
    }

    #[test]
    fn uvc_only_ignores_codec_nodes_and_metadata_node() {
        let mut f = pi_noise();
        // A UVC device has a capture node and a metadata node.
        f.insert(0, cand(0, "uvcvideo", CAP));
        f.insert(
            1,
            cand(1, "uvcvideo", V4L2_CAP_META_CAPTURE | V4L2_CAP_STREAMING),
        );
        assert_eq!(path(&f, Want::Any).as_deref(), Some("/dev/video0"));
        assert_eq!(path(&f, Want::Uvc).as_deref(), Some("/dev/video0"));
        assert_eq!(path(&f, Want::Csi), None);
    }

    #[test]
    fn both_prefers_csi_unless_forced() {
        let f = vec![
            cand(0, "uvcvideo", CAP),
            cand(2, "unicam", CAP),
            cand(10, "bcm2835-codec", M2M),
        ];
        assert_eq!(path(&f, Want::Any).as_deref(), Some("/dev/video2"));
        assert_eq!(path(&f, Want::Csi).as_deref(), Some("/dev/video2"));
        assert_eq!(path(&f, Want::Uvc).as_deref(), Some("/dev/video0"));
    }

    #[test]
    fn neither() {
        let f = pi_noise();
        assert_eq!(path(&f, Want::Any), None);
        assert_eq!(path(&[], Want::Any), None);
        let line = describe(&f, None);
        assert!(line.contains("no usable capture device"), "{line}");
        assert!(!line.contains('\n'));
    }

    #[test]
    fn report_is_one_line_naming_the_choice() {
        let f = vec![cand(0, "uvcvideo", CAP), cand(10, "bcm2835-codec", M2M)];
        let line = describe(&f, choose(&f, Want::Any));
        assert!(
            line.contains("/dev/video0 uvcvideo (usb capture)"),
            "{line}"
        );
        assert!(
            line.contains("bcm2835-codec (codec/isp, ignored)"),
            "{line}"
        );
        assert!(line.ends_with("-> using /dev/video0"), "{line}");
    }

    #[test]
    fn nodes_sort_numerically() {
        let d = tempfile::tempdir().unwrap();
        for n in ["video10", "video2", "video0", "videoX", "media0"] {
            std::fs::write(d.path().join(n), b"").unwrap();
        }
        let v: Vec<u32> = video_nodes(d.path()).into_iter().map(|(n, _)| n).collect();
        assert_eq!(v, [0, 2, 10]);
        // Plain files are not V4L2 nodes: nothing usable comes out of the scan.
        assert!(scan_dir(d.path()).is_empty());
    }

    fn uvc(n: u32, card: &str, bus: &str) -> Candidate {
        let mut c = cand(n, "uvcvideo", CAP);
        c.cap.card = card.into();
        c.cap.bus_info = bus.into();
        c
    }

    fn uvc_meta(n: u32, card: &str, bus: &str) -> Candidate {
        let mut c = uvc(n, card, bus);
        c.cap.caps = V4L2_CAP_META_CAPTURE | V4L2_CAP_STREAMING;
        c
    }

    #[test]
    fn the_same_device_is_found_by_bus_then_by_a_unique_card() {
        let id = uvc(2, "USB Video", "usb-xhci-1").cap;
        // Rebound: capture node now video3, its metadata node video4.
        let f = vec![
            uvc(3, "USB Video", "usb-xhci-1"),
            uvc_meta(4, "USB Video", "usb-xhci-1"),
        ];
        assert_eq!(find_same(&f, &id).unwrap().path, Path::new("/dev/video3"));
        // Replugged into another port: the only dongle of that name.
        let f = vec![uvc(5, "USB Video", "usb-xhci-2")];
        assert_eq!(find_same(&f, &id).unwrap().path, Path::new("/dev/video5"));
        // Two of that name on other ports: cannot tell which.
        let f = vec![
            uvc(5, "USB Video", "usb-xhci-2"),
            uvc(7, "USB Video", "usb-xhci-3"),
        ];
        assert!(find_same(&f, &id).is_none());
        // Same port, but still one of two of that name: the port decides.
        let f = vec![
            uvc(5, "USB Video", "usb-xhci-2"),
            uvc(7, "USB Video", "usb-xhci-1"),
        ];
        assert_eq!(find_same(&f, &id).unwrap().path, Path::new("/dev/video7"));
        // Another driver or a metadata node never counts.
        let f = vec![
            uvc_meta(4, "USB Video", "usb-xhci-1"),
            cand(0, "unicam", CAP),
        ];
        assert!(find_same(&f, &id).is_none());
    }

    /// A fake `/dev`: path -> what the node says; missing = ENOENT.
    fn fake_open(f: &[Candidate]) -> impl Fn(&Path) -> io::Result<Capability> + '_ {
        move |p: &Path| {
            let c = f
                .iter()
                .find(|c| c.path == p)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?;
            if !is_capture(c) {
                return Err(io::Error::other("not a capture device"));
            }
            Ok(c.cap.clone())
        }
    }

    fn open_in(t: &Tracker, configured: &str, f: &[Candidate]) -> io::Result<PathBuf> {
        t.open(
            Path::new(configured),
            Want::Uvc,
            fake_open(f),
            |c| c,
            || f.to_vec(),
        )
        .map(|(_, p)| p)
    }

    #[test]
    fn tracker_follows_a_device_that_comes_back_under_another_number() {
        let t = Tracker::default();
        let before = vec![
            uvc(2, "USB Video", "usb-xhci-1"),
            uvc_meta(3, "USB Video", "usb-xhci-1"),
        ];
        assert_eq!(
            open_in(&t, "/dev/video2", &before).unwrap(),
            Path::new("/dev/video2")
        );
        // Unbound and bound again while video2 was held: video2 is gone.
        let after = vec![
            uvc(3, "USB Video", "usb-xhci-1"),
            uvc_meta(4, "USB Video", "usb-xhci-1"),
        ];
        assert_eq!(
            open_in(&t, "/dev/video2", &after).unwrap(),
            Path::new("/dev/video3")
        );
        // The configured node is back but is the metadata node now.
        let meta_there = vec![
            uvc_meta(2, "USB Video", "usb-xhci-1"),
            uvc(5, "USB Video", "usb-xhci-1"),
        ];
        assert_eq!(
            open_in(&t, "/dev/video2", &meta_there).unwrap(),
            Path::new("/dev/video5")
        );
        // The configured node is a capture node of another device, and ours
        // is elsewhere: ours.
        let other = vec![
            uvc(2, "Cam", "usb-xhci-9"),
            uvc(6, "USB Video", "usb-xhci-1"),
        ];
        assert_eq!(
            open_in(&t, "/dev/video2", &other).unwrap(),
            Path::new("/dev/video6")
        );
        // Ours is nowhere: the configured node's error.
        let e = open_in(&t, "/dev/video2", &[]).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOENT));
        // Ours is nowhere but another device is at the configured node: that one.
        let only_other = vec![uvc(2, "Cam", "usb-xhci-9")];
        assert_eq!(
            open_in(&t, "/dev/video2", &only_other).unwrap(),
            Path::new("/dev/video2")
        );
        assert_eq!(t.last().unwrap().card, "Cam");
    }

    #[test]
    fn tracker_with_auto_prefers_the_device_it_had() {
        let t = Tracker::default();
        let f = vec![uvc(0, "A", "usb-1"), uvc(2, "B", "usb-2")];
        assert_eq!(open_in(&t, "auto", &f).unwrap(), Path::new("/dev/video0"));
        let t = Tracker::default();
        t.remember(&uvc(9, "B", "usb-2").cap);
        assert_eq!(open_in(&t, "auto", &f).unwrap(), Path::new("/dev/video2"));
        let e = open_in(&t, "auto", &[]).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENODEV));
    }

    #[test]
    fn tracker_at_start_uses_the_capture_device_when_the_configured_node_is_wrong() {
        let codec = Candidate {
            path: "/dev/video0".into(),
            cap: Capability {
                driver: "mtk-vcodec-dec".into(),
                card: "dec".into(),
                bus_info: String::new(),
                caps: M2M,
            },
        };
        let f = vec![codec.clone(), uvc(3, "USB Video", "usb-1.2")];
        // Missing node (renumbered after a replug).
        let t = Tracker::default();
        assert_eq!(
            open_in(&t, "/dev/video2", &f).unwrap(),
            Path::new("/dev/video3")
        );
        assert_eq!(t.last().unwrap().bus_info, "usb-1.2");
        // Followed from then on, by what it said about itself.
        assert_eq!(
            open_in(&t, "/dev/video2", &f).unwrap(),
            Path::new("/dev/video3")
        );
        // A codec node, refused by the opener.
        let t = Tracker::default();
        assert_eq!(
            open_in(&t, "/dev/video0", &f).unwrap(),
            Path::new("/dev/video3")
        );
        // A codec node that opens (the mode lister queries any node).
        let t = Tracker::default();
        let (_, p) = t
            .open(
                Path::new("/dev/video0"),
                Want::Uvc,
                |p| {
                    f.iter()
                        .find(|c| c.path == p)
                        .map(|c| c.cap.clone())
                        .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
                },
                |c| c,
                || f.to_vec(),
            )
            .unwrap();
        assert_eq!(p, Path::new("/dev/video3"));
        // No capture device anywhere: the configured node's error.
        let t = Tracker::default();
        let e = open_in(&t, "/dev/video2", &[codec]).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOENT));
        assert!(t.last().is_none());
    }

    #[test]
    fn tracker_at_start_keeps_a_busy_configured_node() {
        let t = Tracker::default();
        let f = vec![uvc(3, "USB Video", "usb-1.2")];
        let e = t
            .open(
                Path::new("/dev/video2"),
                Want::Uvc,
                |p| match p.to_str() {
                    Some("/dev/video2") => Err(io::Error::from_raw_os_error(libc::EBUSY)),
                    _ => fake_open(&f)(p),
                },
                |c| c,
                || f.to_vec(),
            )
            .map(|(_, p)| p)
            .unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EBUSY));
    }

    #[test]
    fn auto_setting() {
        assert!(is_auto("auto") && is_auto("AUTO") && is_auto(""));
        assert!(!is_auto("/dev/video0"));
    }
}
