// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Finding the capture device: `video.device = "auto"`.
//!
//! Every `/dev/video*` node is classified by `VIDIOC_QUERYCAP` alone
//! ([`Capability::kind`]): the Pi's codec and ISP nodes are memory-to-memory
//! or metadata nodes and never count; a CSI bridge (`unicam`, `rp1-cfe`) is
//! preferred over a USB dongle (`uvcvideo`) when both are present; config can
//! force either with [`Want`].

use super::device::{Capability, Device, DeviceKind};
use std::path::{Path, PathBuf};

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

    #[test]
    fn auto_setting() {
        assert!(is_auto("auto") && is_auto("AUTO") && is_auto(""));
        assert!(!is_auto("/dev/video0"));
    }
}
