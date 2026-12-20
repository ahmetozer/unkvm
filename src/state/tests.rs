// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

use super::*;
use std::cell::Cell;
use std::os::unix::fs::PermissionsExt;

fn vs(b: u32) -> crate::web::video::VideoSettings {
    crate::web::video::VideoSettings {
        bitrate_kbps: b,
        fps_limit: 15,
        gop: 30,
        auto: false,
    }
}

/// A path under which nothing can be created, even by root: below a regular file.
fn blocked(d: &Path) -> std::path::PathBuf {
    let f = d.join("file");
    std::fs::write(&f, "x").unwrap();
    f.join("config.toml")
}

#[test]
fn read_only_means_no_write_attempt() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("config.toml");
    std::fs::write(&p, "# mine\n").unwrap();
    let asked = Cell::new(0);
    let ro = |_: &Path| {
        asked.set(asked.get() + 1);
        true
    };
    assert_eq!(save_video(Some(&p), &ro, &vs(1234)), Saved::ReadOnly);
    assert_eq!(asked.get(), 1);
    // Untouched: same content, and no temporary file was created beside it.
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "# mine\n");
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    // A missing file stays missing.
    let q = d.path().join("new.toml");
    assert_eq!(save_video(Some(&q), &ro, &vs(1)), Saved::ReadOnly);
    assert!(!q.exists());
}

#[test]
fn writable_saves_atomically_mode_600_and_notices_a_remount() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("config.toml");
    std::fs::write(&p, "# keep\n[video]\nsource = \"uvc\"\n").unwrap();
    let ro = Cell::new(true);
    let check = |_: &Path| ro.get();
    assert_eq!(save_video(Some(&p), &check, &vs(1)), Saved::ReadOnly);
    ro.set(false); // `mount -o remount,rw /`
    assert_eq!(save_video(Some(&p), &check, &vs(2000)), Saved::Config);
    let t = std::fs::read_to_string(&p).unwrap();
    assert!(t.contains("# keep") && t.contains("source = \"uvc\""));
    let c: crate::config::Config = toml::from_str(&t).unwrap();
    assert_eq!(
        (c.video.bitrate_kbps, c.video.fps_limit, c.video.gop),
        (2000, 15, 30)
    );
    assert_eq!(
        std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let names: Vec<_> = std::fs::read_dir(d.path()).unwrap().collect();
    assert_eq!(names.len(), 1, "no temporary file left");
}

#[test]
fn unexpected_write_failure_is_reported_not_fatal() {
    let d = tempfile::tempdir().unwrap();
    let p = blocked(d.path());
    match save_video(Some(&p), &|_| false, &vs(5)) {
        Saved::Failed(why) => assert!(!why.is_empty()),
        o => panic!("{o:?}"),
    }
    assert!(matches!(
        save_video(None, &|_| false, &vs(5)),
        Saved::Failed(_)
    ));
}

#[test]
fn warn_only_on_the_first_failure() {
    let f = AtomicBool::new(false);
    assert!(first_failure(&f, false));
    assert!(!first_failure(&f, false));
    assert!(!first_failure(&f, true));
    assert!(first_failure(&f, false));
}

#[test]
fn password_on_a_read_only_disk_fails_with_advice_and_writes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("config.toml");
    let e = store_password_with(&p, &|_| true, "$h")
        .unwrap_err()
        .to_string();
    assert!(e.contains("read-only") && e.contains("remount"), "{e}");
    assert!(!p.exists());
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    // Writable: stored, mode 600.
    store_password_with(&p, &|_| false, "$h").unwrap();
    assert_eq!(
        std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // A failing write is an error too, never a silent success.
    let e = store_password_with(&blocked(d.path()), &|_| false, "$h").unwrap_err();
    assert!(e.to_string().contains("NOT saved"));
}

#[test]
fn real_check_does_not_panic() {
    let d = tempfile::tempdir().unwrap();
    assert!(!fs_readonly(&d.path().join("a/b/config.toml")));
    let _ = fs_readonly(Path::new("/proc/x"));
}

#[test]
fn reason_for_a_read_only_disk() {
    let e: anyhow::Error = std::io::Error::from_raw_os_error(libc::EROFS).into();
    assert_eq!(short_reason(&e.context("writing x")), "read-only disk");
}
