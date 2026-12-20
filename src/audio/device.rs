// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Finding the capture PCM: the sound cards from sysfs and procfs, and which
//! of them sits on the same USB device as the video capture node (an HDMI
//! dongle is one USB device with a video and an audio interface).
//!
//! Everything reads below a root directory (`/` on a device) so the tests
//! can build a fake tree.

use std::path::{Path, PathBuf};

/// One ALSA card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    pub index: u32,
    /// Short id (`/sys/class/sound/cardN/id`), e.g. "VZ632".
    pub id: String,
    /// Name from `/proc/asound/cards`, e.g. "V-Z632".
    pub name: String,
    /// Long name, e.g. "MACROSILICON V-Z632 at usb-musb-hdrc-1.3, high speed".
    pub long_name: String,
    /// The USB device directory in sysfs (without the root), if on USB.
    pub usb: Option<PathBuf>,
    /// Capture PCM nodes, `/dev/snd/pcmC{N}D{d}c`, by device number.
    pub capture: Vec<PathBuf>,
}

impl Card {
    pub fn label(&self) -> String {
        if self.long_name.is_empty() {
            format!("card {} \"{}\"", self.index, self.id)
        } else {
            format!("card {} \"{}\" ({})", self.index, self.id, self.long_name)
        }
    }
}

/// `(card, device, capture)` from a node name such as `pcmC1D0c`.
pub fn parse_pcm_name(name: &str) -> Option<(u32, u32, bool)> {
    let rest = name.strip_prefix("pcmC")?;
    let (c, rest) = rest.split_once('D')?;
    let (d, dir) = rest.split_at(rest.len().checked_sub(1)?);
    let capture = match dir {
        "c" => true,
        "p" => false,
        _ => return None,
    };
    Some((c.parse().ok()?, d.parse().ok()?, capture))
}

/// The USB device a sysfs device path belongs to: the directory above its
/// interface directory (`.../1-1.3/1-1.3:1.2/sound/card1` gives `.../1-1.3`).
pub fn usb_device(path: &Path) -> Option<PathBuf> {
    let comps: Vec<_> = path.components().collect();
    for i in 1..comps.len() {
        let name = comps[i].as_os_str().to_str()?;
        let prev = comps[i - 1].as_os_str().to_str()?;
        if let Some((dev, conf)) = name.split_once(':') {
            let is_iface = conf
                .split_once('.')
                .is_some_and(|(a, b)| a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok());
            if is_iface && dev == prev {
                return Some(comps[..i].iter().collect());
            }
        }
    }
    None
}

/// The USB device of `/sys/class/<class>/<name>` (resolved through its symlink).
fn class_usb(root: &Path, class: &str, name: &str) -> Option<PathBuf> {
    let p = std::fs::canonicalize(root.join("sys/class").join(class).join(name)).ok()?;
    let base = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
    let p = match p.strip_prefix(&base) {
        Ok(rel) => Path::new("/").join(rel),
        Err(_) => p,
    };
    usb_device(&p)
}

/// The USB device of a video node such as `/dev/video2`.
pub fn video_usb(root: &Path, node: &Path) -> Option<PathBuf> {
    let name = node.file_name()?.to_str()?;
    class_usb(root, "video4linux", name)
}

/// `(index, id, long name)` per card from `/proc/asound/cards`:
/// ` 1 [VZ632          ]: USB-Audio - V-Z632` then the long name indented.
fn proc_cards(text: &str) -> Vec<(u32, String, String, String)> {
    let mut out: Vec<(u32, String, String, String)> = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        let head = t
            .split_once(' ')
            .and_then(|(n, rest)| Some((n.parse::<u32>().ok()?, rest)));
        if let Some((n, rest)) = head.filter(|(_, r)| r.trim_start().starts_with('[')) {
            let id = rest
                .split_once('[')
                .and_then(|(_, r)| r.split_once(']'))
                .map(|(id, _)| id.trim().to_owned())
                .unwrap_or_default();
            let name = rest
                .split_once(" - ")
                .map(|(_, n)| n.trim().to_owned())
                .unwrap_or_default();
            out.push((n, id, name, String::new()));
        } else if let Some(last) = out.last_mut() {
            if last.3.is_empty() && !t.is_empty() {
                last.3 = t.trim().to_owned();
            }
        }
    }
    out
}

/// Every card with at least one capture PCM.
pub fn scan(root: &Path) -> Vec<Card> {
    let procs = std::fs::read_to_string(root.join("proc/asound/cards"))
        .map(|t| proc_cards(&t))
        .unwrap_or_default();
    let mut nodes: Vec<(u32, u32, String)> = std::fs::read_dir(root.join("sys/class/sound"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_str()?.to_owned();
            let (c, d, cap) = parse_pcm_name(&n)?;
            cap.then_some((c, d, n))
        })
        .collect();
    nodes.sort();
    let mut cards: Vec<Card> = Vec::new();
    for (c, _, n) in nodes {
        let path = Path::new("/dev/snd").join(&n);
        if let Some(card) = cards.iter_mut().find(|k| k.index == c) {
            card.capture.push(path);
            continue;
        }
        let card = format!("card{c}");
        let id = std::fs::read_to_string(root.join("sys/class/sound").join(&card).join("id"))
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let p = procs.iter().find(|p| p.0 == c);
        cards.push(Card {
            index: c,
            id: if id.is_empty() {
                p.map(|p| p.1.clone()).unwrap_or_default()
            } else {
                id
            },
            name: p.map(|p| p.2.clone()).unwrap_or_default(),
            long_name: p.map(|p| p.3.clone()).unwrap_or_default(),
            usb: class_usb(root, "sound", &card),
            capture: vec![path],
        });
    }
    cards
}

/// What `audio.device` resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
    pub pcm: PathBuf,
    /// The card, when known from the scan.
    pub card: Option<Card>,
    /// Why this one, for logs and `doctor`.
    pub why: String,
}

pub fn is_auto(setting: &str) -> bool {
    setting.is_empty() || setting.eq_ignore_ascii_case("auto")
}

/// Resolve `audio.device`:
///
/// - `"auto"`: the card on the same USB device as a video capture node
///   (`video_usb`, most wanted first); nothing else is ever picked, so a
///   board's own codec (or a phone's) is never used by accident;
/// - a path (`/dev/snd/pcmC1D0c`): that node;
/// - `"hw:N"` or `"hw:N,D"`: card N, device D (default its first capture device);
/// - otherwise a card id or name (`"VZ632"`, `"V-Z632"`, case ignored).
pub fn choose(setting: &str, cards: &[Card], video_usb: &[PathBuf]) -> Result<Chosen, String> {
    let s = setting.trim();
    if is_auto(s) {
        for v in video_usb {
            if let Some(c) = cards.iter().find(|c| c.usb.as_deref() == Some(v.as_path())) {
                return Ok(Chosen {
                    pcm: c.capture[0].clone(),
                    card: Some(c.clone()),
                    why: format!(
                        "auto: {} is on the same USB device as the video capture",
                        c.label()
                    ),
                });
            }
        }
        return Err(if video_usb.is_empty() {
            "auto: no USB video capture device, so no sound card to match (set audio.device)".into()
        } else if cards.is_empty() {
            "auto: no sound card with a capture device".into()
        } else {
            "auto: no sound card on the video capture's USB device (the dongle has no audio, \
             or set audio.device)"
                .into()
        });
    }
    if s.starts_with('/') {
        let name = Path::new(s)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let card = parse_pcm_name(name).and_then(|(c, _, _)| cards.iter().find(|k| k.index == c));
        return Ok(Chosen {
            pcm: s.into(),
            card: card.cloned(),
            why: format!("audio.device = {s}"),
        });
    }
    if let Some(spec) = s.strip_prefix("hw:") {
        let (c, d) = match spec.split_once(',') {
            Some((c, d)) => (c, Some(d)),
            None => (spec, None),
        };
        let c: u32 = c
            .parse()
            .map_err(|_| format!("audio.device {s:?}: expected hw:CARD or hw:CARD,DEVICE"))?;
        let d: Option<u32> = match d {
            Some(d) => Some(
                d.parse()
                    .map_err(|_| format!("audio.device {s:?}: bad device number"))?,
            ),
            None => None,
        };
        let card = cards
            .iter()
            .find(|k| k.index == c)
            .ok_or_else(|| format!("audio.device {s:?}: no card {c} with a capture device"))?;
        let pcm = match d {
            Some(d) => card
                .capture
                .iter()
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .and_then(parse_pcm_name)
                        .is_some_and(|(_, dd, _)| dd == d)
                })
                .cloned()
                .ok_or_else(|| format!("audio.device {s:?}: card {c} has no capture device {d}"))?,
            None => card.capture[0].clone(),
        };
        return Ok(Chosen {
            pcm,
            card: Some(card.clone()),
            why: format!("audio.device = {s}"),
        });
    }
    let card = cards
        .iter()
        .find(|k| k.id.eq_ignore_ascii_case(s) || k.name.eq_ignore_ascii_case(s))
        .ok_or_else(|| format!("audio.device {s:?}: no capture card with that id or name"))?;
    Ok(Chosen {
        pcm: card.capture[0].clone(),
        card: Some(card.clone()),
        why: format!("audio.device = {s}: {}", card.label()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// The phone's layout: card 0 the SoC codec, card 1 the dongle on USB
    /// 1-1.3 (interface 1.2), its video node on interface 1.0.
    fn fake_root() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        let usb = "sys/devices/platform/mt_usb/musb-hdrc/usb1/1-1/1-1.3";
        let soc = "sys/devices/platform/sound/sound/card0";
        let mk = |p: &str| std::fs::create_dir_all(r.join(p)).unwrap();
        mk(&format!("{usb}/1-1.3:1.2/sound/card1/pcmC1D0c"));
        mk(&format!("{usb}/1-1.3:1.0/video4linux/video2"));
        mk(&format!("{soc}/pcmC0D4c"));
        mk(&format!("{soc}/pcmC0D0p"));
        mk("sys/devices/platform/17000000.venc_gcon/video4linux/video1");
        mk("sys/class/sound");
        mk("sys/class/video4linux");
        mk("proc/asound");
        let link = |target: &str, name: &str| symlink(r.join(target), r.join(name)).unwrap();
        link(
            &format!("{usb}/1-1.3:1.2/sound/card1"),
            "sys/class/sound/card1",
        );
        link(
            &format!("{usb}/1-1.3:1.2/sound/card1/pcmC1D0c"),
            "sys/class/sound/pcmC1D0c",
        );
        link(soc, "sys/class/sound/card0");
        link(&format!("{soc}/pcmC0D4c"), "sys/class/sound/pcmC0D4c");
        link(&format!("{soc}/pcmC0D0p"), "sys/class/sound/pcmC0D0p");
        link(
            &format!("{usb}/1-1.3:1.0/video4linux/video2"),
            "sys/class/video4linux/video2",
        );
        link(
            "sys/devices/platform/17000000.venc_gcon/video4linux/video1",
            "sys/class/video4linux/video1",
        );
        std::fs::write(r.join(format!("{usb}/1-1.3:1.2/sound/card1/id")), "VZ632\n").unwrap();
        std::fs::write(r.join(format!("{soc}/id")), "phonecodec01\n").unwrap();
        std::fs::write(
            r.join("proc/asound/cards"),
            " 0 [phonecodec01   ]: phonecodec-01 - phonecodec-01\n\
             \x20                     phonecodec-01\n\
             \x201 [VZ632          ]: USB-Audio - V-Z632\n\
             \x20                     MACROSILICON V-Z632 at usb-musb-hdrc-1.3, high speed\n",
        )
        .unwrap();
        t
    }

    #[test]
    fn pcm_names() {
        assert_eq!(parse_pcm_name("pcmC1D0c"), Some((1, 0, true)));
        assert_eq!(parse_pcm_name("pcmC0D15p"), Some((0, 15, false)));
        assert_eq!(parse_pcm_name("controlC1"), None);
        assert_eq!(parse_pcm_name("pcmC1D0"), None);
        assert_eq!(parse_pcm_name("pcmCxD0c"), None);
    }

    #[test]
    fn usb_device_is_the_directory_above_the_interface() {
        assert_eq!(
            usb_device(Path::new(
                "/sys/devices/x/usb1/1-1/1-1.3/1-1.3:1.2/sound/card1"
            )),
            Some(PathBuf::from("/sys/devices/x/usb1/1-1/1-1.3"))
        );
        assert_eq!(
            usb_device(Path::new(
                "/sys/devices/platform/soc/3f980000.usb/usb1/1-1/1-1:1.0/video4linux/video0"
            )),
            Some(PathBuf::from(
                "/sys/devices/platform/soc/3f980000.usb/usb1/1-1"
            ))
        );
        assert_eq!(
            usb_device(Path::new("/sys/devices/platform/sound/sound/card0")),
            None
        );
        // A colon that is not an interface of the directory above it.
        assert_eq!(usb_device(Path::new("/sys/devices/a/b:1.0/c")), None);
    }

    #[test]
    fn scan_reads_cards_names_and_usb_devices() {
        let t = fake_root();
        let cards = scan(t.path());
        assert_eq!(cards.len(), 2);
        let c0 = &cards[0];
        assert_eq!(
            (c0.index, c0.id.as_str(), c0.usb.is_none()),
            (0, "phonecodec01", true)
        );
        assert_eq!(c0.capture, vec![PathBuf::from("/dev/snd/pcmC0D4c")]);
        let c1 = &cards[1];
        assert_eq!(c1.id, "VZ632");
        assert_eq!(c1.name, "V-Z632");
        assert_eq!(
            c1.long_name,
            "MACROSILICON V-Z632 at usb-musb-hdrc-1.3, high speed"
        );
        assert_eq!(c1.capture, vec![PathBuf::from("/dev/snd/pcmC1D0c")]);
        assert_eq!(
            c1.usb.as_deref(),
            Some(Path::new(
                "/sys/devices/platform/mt_usb/musb-hdrc/usb1/1-1/1-1.3"
            ))
        );
    }

    #[test]
    fn auto_takes_the_card_of_the_video_dongle_and_never_another() {
        let t = fake_root();
        let cards = scan(t.path());
        let v = video_usb(t.path(), Path::new("/dev/video2")).unwrap();
        let c = choose("auto", &cards, std::slice::from_ref(&v)).unwrap();
        assert_eq!(c.pcm, PathBuf::from("/dev/snd/pcmC1D0c"));
        assert!(c.why.contains("same USB device"), "{}", c.why);
        // A platform encoder node is not on USB.
        assert_eq!(video_usb(t.path(), Path::new("/dev/video1")), None);
        // No video dongle: no card, although card 0 can capture.
        let e = choose("auto", &cards, &[]).unwrap_err();
        assert!(e.contains("no USB video capture"), "{e}");
        let e = choose("", &cards, &[PathBuf::from("/sys/devices/other/usb2/2-1")]).unwrap_err();
        assert!(
            e.contains("no sound card on the video capture's USB device"),
            "{e}"
        );
        // The dongle unplugged: its card is gone.
        let e = choose("auto", &cards[..1], &[v]).unwrap_err();
        assert!(e.contains("no sound card on"), "{e}");
    }

    #[test]
    fn explicit_settings() {
        let t = fake_root();
        let cards = scan(t.path());
        let pcm = |s: &str| choose(s, &cards, &[]).map(|c| c.pcm);
        assert_eq!(pcm("/dev/snd/pcmC1D0c"), Ok("/dev/snd/pcmC1D0c".into()));
        // A path is taken as it is (the node may appear later).
        assert_eq!(pcm("/dev/snd/pcmC7D0c"), Ok("/dev/snd/pcmC7D0c".into()));
        assert_eq!(pcm("hw:1"), Ok("/dev/snd/pcmC1D0c".into()));
        assert_eq!(pcm("hw:1,0"), Ok("/dev/snd/pcmC1D0c".into()));
        assert_eq!(pcm("hw:0"), Ok("/dev/snd/pcmC0D4c".into()));
        assert!(pcm("hw:1,3").unwrap_err().contains("no capture device 3"));
        assert!(pcm("hw:5").unwrap_err().contains("no card 5"));
        assert!(pcm("hw:x").is_err());
        assert_eq!(pcm("VZ632"), Ok("/dev/snd/pcmC1D0c".into()));
        assert_eq!(pcm("v-z632"), Ok("/dev/snd/pcmC1D0c".into()));
        assert!(pcm("nothing").unwrap_err().contains("no capture card"));
        let c = choose("/dev/snd/pcmC1D0c", &cards, &[]).unwrap();
        assert_eq!(c.card.map(|c| c.id), Some("VZ632".into()));
    }
}
