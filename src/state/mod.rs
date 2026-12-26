// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Saving things at run time, on a system whose config file may be on a read-only disk.
//!
//! Settings changed in the web UI are always applied in memory. Saving them is a courtesy:
//! when the config file's filesystem is read-only (checked with `statvfs`, `ST_RDONLY`, on
//! every save so a later `mount -o remount,rw /` is noticed) nothing is written. The password
//! is different: it is never kept in memory only, so setting it on a read-only disk fails
//! with advice.

use crate::config;
use anyhow::Context;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Decides whether the filesystem holding a path is read-only. Injected so tests need no
/// read-only mount.
pub type ReadOnlyCheck = std::sync::Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// The real check: `statvfs` on the nearest existing directory of `path`.
pub fn fs_readonly(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let Some(existing) = dir.ancestors().find(|a| a.exists()) else {
        return false;
    };
    let Ok(c) = std::ffi::CString::new(existing.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    st.f_flag & libc::ST_RDONLY != 0
}

/// A short human reason for a failed write: "read-only disk", "permission denied", ...
pub fn short_reason(e: &anyhow::Error) -> String {
    for c in e.chain() {
        if let Some(io) = c.downcast_ref::<std::io::Error>() {
            return match io.raw_os_error() {
                Some(libc::EROFS) => "read-only disk".into(),
                Some(libc::EACCES) | Some(libc::EPERM) => "permission denied".into(),
                _ => io.to_string(),
            };
        }
    }
    e.to_string()
}

/// Where a video-settings save ended up.
#[derive(Debug, PartialEq)]
pub enum Saved {
    Config,
    /// The config file's filesystem is read-only: no write was attempted.
    ReadOnly,
    /// A write was attempted and failed (short reason). Or there is no config file.
    Failed(String),
}

/// Save the four video values into the config file unless its filesystem is read-only.
/// Never fails: the caller applies the settings regardless.
#[cfg(test)]
pub fn save_video(
    config_path: Option<&Path>,
    ro: &dyn Fn(&Path) -> bool,
    s: &crate::web::video::VideoSettings,
) -> Saved {
    save_video_full(config_path, ro, s, None, None, None, None)
}

/// [`save_video`] and, when given, the capture mode (`video.width`, `height`, `fps`) and the
/// MJPEG decoder choice (`video.jpeg_decoder`) and the JPEG quality (`video.jpeg_quality`).
pub fn save_video_full(
    config_path: Option<&Path>,
    ro: &dyn Fn(&Path) -> bool,
    s: &crate::web::video::VideoSettings,
    capture: Option<&crate::video::capture::CaptureMode>,
    jpeg_decoder: Option<&str>,
    jpeg_quality: Option<u8>,
    encoder: Option<&str>,
) -> Saved {
    use toml_edit::value;
    let Some(p) = config_path else {
        return Saved::Failed("no config file".into());
    };
    if ro(p) {
        return Saved::ReadOnly;
    }
    let r = config::update_file(p, |doc| {
        config::set_key(
            doc,
            "video",
            "bitrate_kbps",
            value(i64::from(s.bitrate_kbps)),
        );
        config::set_key(doc, "video", "fps_limit", value(i64::from(s.fps_limit)));
        config::set_key(doc, "video", "gop", value(i64::from(s.gop)));
        config::set_key(doc, "video", "auto_bitrate", value(s.auto));
        if let Some(d) = jpeg_decoder {
            config::set_key(doc, "video", "jpeg_decoder", value(d));
        }
        if let Some(q) = jpeg_quality {
            config::set_key(doc, "video", "jpeg_quality", value(i64::from(q)));
        }
        if let Some(e) = encoder {
            config::set_key(doc, "video", "encoder", value(e));
        }
        if let Some(m) = capture {
            config::set_key(doc, "video", "width", value(i64::from(m.width)));
            config::set_key(doc, "video", "height", value(i64::from(m.height)));
            config::set_key(doc, "video", "fps", value(i64::from(m.fps)));
        }
    });
    match r {
        Ok(()) => Saved::Config,
        Err(e) => Saved::Failed(short_reason(&e)),
    }
}

/// Change keys of the config file with `edit` unless its filesystem is read-only (the same rule
/// as the video settings: applied in memory regardless, saved when possible).
pub fn save_keys(
    config_path: Option<&Path>,
    ro: &dyn Fn(&Path) -> bool,
    edit: impl FnOnce(&mut toml_edit::DocumentMut),
) -> Saved {
    let Some(p) = config_path else {
        return Saved::Failed("no config file".into());
    };
    if ro(p) {
        return Saved::ReadOnly;
    }
    match config::update_file(p, edit) {
        Ok(()) => Saved::Config,
        Err(e) => Saved::Failed(short_reason(&e)),
    }
}

/// One WARN per outage: true the first time `ok` is false after a success.
pub fn first_failure(flag: &AtomicBool, ok: bool) -> bool {
    if ok {
        flag.store(false, Ordering::Relaxed);
        false
    } else {
        !flag.swap(true, Ordering::Relaxed)
    }
}

pub const READ_ONLY_ADVICE: &str = "the config file's disk is read-only. Remount it read-write \
(for example `mount -o remount,rw /`), set the password, then remount it read-only";

/// Fail with advice if the config file's filesystem is read-only.
pub fn ensure_writable(config_path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        !fs_readonly(config_path),
        "cannot save the password in {}: {READ_ONLY_ADVICE}",
        config_path.display()
    );
    Ok(())
}

/// Store the password hash in the config file (mode 0600). Fails, never falls back to memory
/// or to another place, when the disk is read-only or the write fails.
pub fn store_password(config_path: &Path, phc: &str) -> anyhow::Result<()> {
    store_password_with(config_path, &fs_readonly, phc)
}

pub fn store_password_with(
    config_path: &Path,
    ro: &dyn Fn(&Path) -> bool,
    phc: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !ro(config_path),
        "cannot save the password in {}: {READ_ONLY_ADVICE}",
        config_path.display()
    );
    crate::auth::password::store_hash(config_path, phc)
        .with_context(|| format!("the password was NOT saved ({})", config_path.display()))
}

#[cfg(test)]
mod tests;
