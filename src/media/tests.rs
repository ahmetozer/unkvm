// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

use super::*;
use crate::auth::{self, password, Auth};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::Request;
use http_body_util::BodyExt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tower::ServiceExt;

const PW: &str = "correct horse battery";
const HOST: &str = "kvm.test";

// ---- names ----

#[test]
fn names_are_plain_and_end_in_iso_or_img() {
    for ok in ["debian-12.iso", "WIN11.ISO", "a.img", "x_y-1.2.iso"] {
        assert!(store::check_name(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        ".hidden.iso",
        "../etc/passwd.iso",
        "a/b.iso",
        "..",
        "a b.iso",
        "a.iso.part",
        "noext",
        "a.exe",
        "a\0.iso",
        "ä.iso",
        "%2e%2e.iso",
    ] {
        assert!(store::check_name(bad).is_err(), "{bad:?}");
    }
    let long = format!("{}.iso", "a".repeat(store::MAX_NAME - 4));
    assert!(store::check_name(&long).is_ok());
    let longer = format!("{}.iso", "a".repeat(store::MAX_NAME - 3));
    assert!(store::check_name(&longer).is_err());
}

// ---- the LUN (a fake configfs) ----

/// A LUN directory with the kernel's attributes as plain files.
pub(crate) fn fake_lun(dir: &Path, forced_eject: bool) -> PathBuf {
    let lun = dir.join("lun.0");
    std::fs::create_dir_all(&lun).unwrap();
    for (a, v) in [
        ("file", ""),
        ("ro", "0"),
        ("cdrom", "0"),
        ("removable", "1"),
        ("nofua", "0"),
        ("inquiry_string", ""),
    ] {
        std::fs::write(lun.join(a), v).unwrap();
    }
    if forced_eject {
        std::fs::write(lun.join("forced_eject"), "").unwrap();
    }
    lun
}

/// What the kernel refuses: `cdrom` and `ro` while a file is attached, closing the file while
/// the host has locked the medium (`locked`), except through `forced_eject`. A newline in
/// `file` closes it; `forced_eject` closes it. A `/proc/self/fd/N` written to `file` is opened
/// as the kernel does (in the writer's process) and shown as the real path, as `d_path` does;
/// `log` gets every value written to `file`.
pub(crate) fn kernel_writer(locked: Arc<AtomicBool>) -> lun::WriteFn {
    kernel_writer_log(locked, Arc::new(Mutex::new(Vec::new())))
}

fn kernel_writer_log(locked: Arc<AtomicBool>, log: Arc<Mutex<Vec<String>>>) -> lun::WriteFn {
    Arc::new(move |p: &Path, v: &[u8]| {
        let attr = p.file_name().unwrap().to_str().unwrap().to_string();
        let lun = p.parent().unwrap();
        let open = !std::fs::read_to_string(lun.join("file"))
            .unwrap()
            .trim()
            .is_empty();
        let busy = || Err(io::Error::from_raw_os_error(libc::EBUSY));
        match attr.as_str() {
            "cdrom" | "ro" if open => busy(),
            "file" if open && locked.load(Ordering::SeqCst) => busy(),
            "file" => {
                let v = String::from_utf8_lossy(v)
                    .trim_end_matches('\n')
                    .to_string();
                log.lock().unwrap().push(v.clone());
                let real = if v.starts_with("/proc/self/fd/") {
                    std::fs::read_link(&v)?.display().to_string()
                } else {
                    v
                };
                std::fs::write(p, real)
            }
            "forced_eject" => std::fs::write(lun.join("file"), ""),
            _ => std::fs::write(p, v),
        }
    })
}

#[test]
fn insert_sets_the_mode_first_and_eject_empties_the_drive() {
    let t = tempfile::tempdir().unwrap();
    let locked = Arc::new(AtomicBool::new(false));
    let l = Lun::with_writer(fake_lun(t.path(), false), kernel_writer(locked));
    let read = |a: &str| std::fs::read_to_string(l.dir().join(a)).unwrap();
    assert_eq!(l.file(), None);
    l.insert(Path::new("/iso/a.iso"), Mode::Cd).unwrap();
    assert_eq!(l.file().unwrap(), Path::new("/iso/a.iso"));
    assert_eq!((read("cdrom"), read("ro")), ("1".into(), "1".into()));
    assert!(read("inquiry_string").contains("Virtual CD-ROM"));
    assert_eq!(l.mode(), Mode::Cd);
    // A mode switch: the kernel refuses cdrom while attached, so it is eject, set, insert.
    l.insert(Path::new("/iso/b.img"), Mode::Flash).unwrap();
    assert_eq!(l.file().unwrap(), Path::new("/iso/b.img"));
    assert_eq!(read("cdrom"), "0");
    assert_eq!(read("ro"), "1");
    assert!(read("inquiry_string").contains("Virtual Flash"));
    assert_eq!(l.mode(), Mode::Flash);
    l.eject().unwrap();
    assert_eq!(l.file(), None);
    // Ejecting an empty drive is fine.
    l.eject().unwrap();
}

#[test]
fn a_locked_medium_is_busy_unless_forced_eject_exists() {
    let t = tempfile::tempdir().unwrap();
    let locked = Arc::new(AtomicBool::new(false));
    let l = Lun::with_writer(fake_lun(t.path(), false), kernel_writer(locked.clone()));
    l.insert(Path::new("/iso/a.iso"), Mode::Cd).unwrap();
    locked.store(true, Ordering::SeqCst);
    let e = l.eject().unwrap_err();
    assert!(matches!(e, LunError::Busy(_)), "{e:?}");
    assert!(e.to_string().contains("locked"), "{e}");
    // Inserting another one needs the eject first: the same refusal, nothing changed.
    assert!(matches!(
        l.insert(Path::new("/iso/b.iso"), Mode::Flash),
        Err(LunError::Busy(_))
    ));
    assert_eq!(l.file().unwrap(), Path::new("/iso/a.iso"));
    assert_eq!(l.mode(), Mode::Cd);

    // With forced_eject the kernel takes it out anyway.
    let t2 = tempfile::tempdir().unwrap();
    let l = Lun::with_writer(fake_lun(t2.path(), true), kernel_writer(locked.clone()));
    locked.store(false, Ordering::SeqCst);
    l.insert(Path::new("/iso/a.iso"), Mode::Cd).unwrap();
    locked.store(true, Ordering::SeqCst);
    l.eject().unwrap();
    assert_eq!(l.file(), None);
}

// ---- the gadget ----

mod gadget_tests {
    use crate::hid::otg::gadget::{self, Gadget, MEDIA_FUNC};
    use crate::hid::otg::OtgConfig;
    use std::fs;
    use std::path::Path;

    fn cfg_in(t: &Path) -> OtgConfig {
        fs::create_dir_all(t.join("configfs")).unwrap();
        fs::create_dir_all(t.join("udc/3f980000.usb")).unwrap();
        OtgConfig {
            gadget_root: t.join("configfs"),
            udc_root: t.join("udc"),
            dev_root: t.join("dev"),
            keyboard_device: t.join("dev/hidg0"),
            mouse_device: t.join("dev/hidg1"),
            mouse_rel_device: t.join("dev/hidg2"),
            ..OtgConfig::default()
        }
    }

    /// configfs's `mkdir`: the gadget's default groups, and a mass storage function with its
    /// `lun.0`.
    fn kernel_mkdir(p: &Path) -> anyhow::Result<()> {
        fs::create_dir(p)?;
        let name = p.file_name().unwrap().to_str().unwrap();
        if p.parent().unwrap().file_name().unwrap() == "configfs" {
            for d in ["configs", "functions", "strings"] {
                fs::create_dir(p.join(d))?;
            }
        }
        if name == "c.1" {
            fs::create_dir(p.join("strings"))?;
        }
        if name.starts_with("mass_storage.") {
            fs::write(p.join("stall"), "1")?;
            let l = p.join("lun.0");
            fs::create_dir(&l)?;
            for (a, v) in [
                ("file", ""),
                ("ro", "0"),
                ("removable", "0"),
                ("cdrom", "0"),
                ("nofua", "0"),
                ("inquiry_string", ""),
                ("forced_eject", ""),
            ] {
                fs::write(l.join(a), v)?;
            }
        }
        Ok(())
    }

    #[test]
    fn without_isodir_the_gadget_is_unchanged() {
        let t = tempfile::tempdir().unwrap();
        let cfg = cfg_in(t.path());
        assert!(!cfg.mass_storage);
        let names: Vec<&str> = gadget::spec(&cfg)
            .functions
            .iter()
            .map(|f| f.name())
            .collect();
        assert_eq!(names, ["hid.usb0", "hid.usb1", "hid.usb2"]);
        let g = Gadget::setup_inner(&cfg, kernel_mkdir, &mut |_| Ok(())).unwrap();
        assert_eq!(g.media(), None);
        assert!(!cfg
            .gadget_root
            .join("unkvm/functions")
            .join(MEDIA_FUNC)
            .exists());
    }

    #[test]
    fn the_drive_comes_last_removable_read_only_cd() {
        let t = tempfile::tempdir().unwrap();
        let mut cfg = cfg_in(t.path());
        cfg.mass_storage = true;
        let spec = gadget::spec(&cfg);
        let names: Vec<&str> = spec.functions.iter().map(|f| f.name()).collect();
        assert_eq!(names, ["hid.usb0", "hid.usb1", "hid.usb2", MEDIA_FUNC]);
        // No interface association for mass storage.
        assert_eq!(spec.device_class, None);
        let g = Gadget::setup_inner(&cfg, kernel_mkdir, &mut |_| Ok(())).unwrap();
        let lun = g.media().unwrap().unwrap();
        assert_eq!(
            lun,
            cfg.gadget_root
                .join("unkvm/functions/mass_storage.usb0/lun.0")
        );
        let read = |a: &str| fs::read_to_string(lun.join(a)).unwrap();
        assert_eq!(read("removable"), "1");
        assert_eq!(read("ro"), "1");
        assert_eq!(read("cdrom"), "1");
        assert_eq!(read("nofua"), "1");
        assert_eq!(read("file"), "");
        assert_eq!(read("inquiry_string"), gadget::media_inquiry(true));
        assert_eq!(gadget::media_inquiry(true).len(), 28);
        assert!(cfg
            .gadget_root
            .join("unkvm/configs/c.1")
            .join(MEDIA_FUNC)
            .is_symlink());
        // stall is the kernel's default.
        assert_eq!(
            fs::read_to_string(lun.parent().unwrap().join("stall")).unwrap(),
            "1"
        );
        drop(g);
        assert!(!cfg.gadget_root.join("unkvm").exists());
    }

    #[test]
    fn a_kernel_without_mass_storage_still_gets_the_keyboard() {
        let t = tempfile::tempdir().unwrap();
        let mut cfg = cfg_in(t.path());
        cfg.mass_storage = true;
        // A plain mkdir: the function has no lun.0, like a kernel without usb_f_mass_storage.
        let g = Gadget::setup(&cfg).unwrap();
        let e = g.media().unwrap().unwrap_err();
        assert!(e.contains("not a mass storage function"), "{e}");
        let root = cfg.gadget_root.join("unkvm");
        assert!(root.join("functions/hid.usb0").exists());
        assert!(!root.join("functions").join(MEDIA_FUNC).exists());
        assert_eq!(
            fs::read_to_string(root.join("UDC")).unwrap(),
            "3f980000.usb"
        );
    }

    #[test]
    fn drop_orders_try_fewer_functions_each_time() {
        assert_eq!(gadget::drop_orders(&[]), vec![Vec::<&str>::new()]);
        assert_eq!(
            gadget::drop_orders(&["cam", "mic"]),
            vec![vec![], vec!["cam"], vec!["mic"], vec!["cam", "mic"]]
        );
        let three = gadget::drop_orders(&["a", "b", "c"]);
        assert_eq!(three.len(), 8);
        assert_eq!(three[0], Vec::<&str>::new());
        assert_eq!(three[1..4], [vec!["a"], vec!["b"], vec!["c"]]);
        assert_eq!(
            three[4..7],
            [vec!["a", "b"], vec!["a", "c"], vec!["b", "c"]]
        );
        assert_eq!(three[7], vec!["a", "b", "c"]);
    }
}

// ---- start-up ----

#[test]
fn availability_at_start() {
    let cfg = MediaConfig::default();
    let code = |m: &Media| m.status().code;
    assert_eq!(
        code(&Media::at_start(&cfg, None, None, true, false)),
        Some("not_configured")
    );
    let dir = Some(Ok(PathBuf::from("/tmp")));
    let m = Media::at_start(&cfg, dir.clone(), None, true, true);
    assert_eq!(code(&m), Some("remote"));
    assert!(m.status().reason.unwrap().contains("helper"));
    assert_eq!(
        code(&Media::at_start(&cfg, dir.clone(), None, false, false)),
        Some("no_gadget")
    );
    assert_eq!(
        code(&Media::at_start(
            &cfg,
            dir.clone(),
            Some(Err("no lun".into())),
            true,
            false
        )),
        Some("no_function")
    );
    assert_eq!(
        code(&Media::at_start(
            &cfg,
            Some(Err("bad".into())),
            None,
            true,
            false
        )),
        Some("bad_dir")
    );
    let ok = Media::at_start(&cfg, dir, Some(Ok("/nonexistent/lun.0".into())), true, true);
    assert!(ok.status().available);
}

#[test]
fn prepare_dir_makes_and_resolves_it() {
    let t = tempfile::tempdir().unwrap();
    assert!(prepare_dir(&MediaConfig::default()).is_none());
    let d = t.path().join("iso/sub");
    let cfg = MediaConfig {
        isodir: d.display().to_string(),
        ..Default::default()
    };
    assert_eq!(
        prepare_dir(&cfg).unwrap().unwrap(),
        d.canonicalize().unwrap()
    );
    let rel = MediaConfig {
        isodir: "iso".into(),
        ..Default::default()
    };
    assert!(prepare_dir(&rel).unwrap().unwrap_err().contains("absolute"));
}

// ---- the API ----

struct Rig {
    _t: tempfile::TempDir,
    dir: PathBuf,
    lun: Lun,
    app: Router,
    cookie: String,
    read_only: Arc<AtomicBool>,
    free: Arc<AtomicU64>,
    file_writes: Arc<Mutex<Vec<String>>>,
}

async fn rig_with(max_size: u64) -> Rig {
    rig_opts(max_size, PART_TTL).await
}

async fn rig_opts(max_size: u64, part_ttl: Duration) -> Rig {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("iso");
    std::fs::create_dir(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let file_writes = Arc::new(Mutex::new(Vec::new()));
    let lun = Lun::with_writer(
        fake_lun(t.path(), true),
        kernel_writer_log(Arc::new(AtomicBool::new(false)), file_writes.clone()),
    );
    let read_only = Arc::new(AtomicBool::new(false));
    let free = Arc::new(AtomicU64::new(u64::MAX / 2));
    let (ro, fr) = (read_only.clone(), free.clone());
    let media = Media::ready_with(
        dir.clone(),
        lun.clone(),
        max_size,
        Arc::new(move |_: &Path| ro.load(Ordering::SeqCst)),
        Arc::new(move |_: &Path| Ok((fr.load(Ordering::SeqCst), 1 << 40))),
        part_ttl,
    );
    let cheap = argon2::Params::new(256, 1, 1, None).unwrap();
    let auth = Auth::with_params(
        &crate::config::Auth {
            password_hash: password::hash(PW, &cheap).unwrap(),
            ..Default::default()
        },
        None,
        cheap,
    );
    let app = auth::protect(routes(Some(media)), auth)
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))));
    let r = app
        .clone()
        .oneshot(
            Request::post("/api/login")
                .header(header::HOST, HOST)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "password": PW }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let cookie = r.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    Rig {
        _t: t,
        dir,
        lun,
        app,
        cookie,
        read_only,
        free,
        file_writes,
    }
}

/// A request body fed by the test; an `Err` breaks it like a dropped connection.
pub(crate) fn chan_body() -> (tokio::sync::mpsc::Sender<io::Result<Bytes>>, Body) {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let s =
        futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|x| (x, rx)) });
    (tx, Body::from_stream(s))
}

async fn rig() -> Rig {
    rig_with(0).await
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    json: serde_json::Value,
}

impl Rig {
    fn req(&self, method: &str, uri: &str) -> axum::http::request::Builder {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, HOST)
            .header(header::COOKIE, &self.cookie)
    }

    async fn send(&self, req: Request<Body>) -> Resp {
        let r = self.app.clone().oneshot(req).await.unwrap();
        let status = r.status();
        let headers = r.headers().clone();
        let b = r.into_body().collect().await.unwrap().to_bytes();
        Resp {
            status,
            headers,
            json: serde_json::from_slice(&b).unwrap_or(serde_json::Value::Null),
        }
    }

    async fn get(&self) -> serde_json::Value {
        let r = self
            .send(self.req("GET", "/api/media").body(Body::empty()).unwrap())
            .await;
        assert_eq!(r.status, StatusCode::OK);
        r.json
    }

    async fn put(&self, name: &str, body: &[u8], range: Option<&str>) -> Resp {
        let mut b = self
            .req("PUT", &format!("/api/media/images/{name}"))
            .header(header::CONTENT_LENGTH, body.len());
        if let Some(r) = range {
            b = b.header(header::CONTENT_RANGE, r);
        }
        self.send(b.body(Body::from(body.to_vec())).unwrap()).await
    }

    async fn put_fp(&self, name: &str, body: &[u8], range: &str, fp: &str) -> Resp {
        let b = self
            .req("PUT", &format!("/api/media/images/{name}"))
            .header(header::CONTENT_LENGTH, body.len())
            .header(header::CONTENT_RANGE, range)
            .header(FINGERPRINT, fp);
        self.send(b.body(Body::from(body.to_vec())).unwrap()).await
    }

    async fn head(&self, name: &str) -> Resp {
        self.send(
            self.req("HEAD", &format!("/api/media/images/{name}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn delete(&self, name: &str) -> Resp {
        self.send(
            self.req("DELETE", &format!("/api/media/images/{name}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn post(&self, uri: &str, body: serde_json::Value) -> Resp {
        self.send(
            self.req("POST", uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }
}

#[tokio::test]
async fn every_route_needs_a_login_and_same_origin() {
    let r = rig().await;
    for (m, uri) in [
        ("GET", "/api/media"),
        ("POST", "/api/media/insert"),
        ("POST", "/api/media/eject"),
        ("PUT", "/api/media/images/a.iso"),
        ("HEAD", "/api/media/images/a.iso"),
        ("DELETE", "/api/media/images/a.iso"),
    ] {
        let res = r
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(m)
                    .uri(uri)
                    .header(header::HOST, HOST)
                    .body(Body::from("x"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{m} {uri}");
    }
    // Cross-origin state change, logged in: refused before the handler.
    let res = r
        .send(
            r.req("DELETE", "/api/media/images/a.iso")
                .header(header::ORIGIN, "https://evil.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    assert!(!r.dir.join("a.iso").exists());
}

#[tokio::test]
async fn upload_list_insert_eject_delete() {
    let r = rig().await;
    let s = r.get().await;
    assert_eq!(s["available"], true);
    assert_eq!(s["images"], json!([]));
    assert_eq!(s["inserted"], serde_json::Value::Null);

    let res = r.put("disk.iso", b"hello iso", None).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    assert_eq!(res.json["complete"], true);
    assert_eq!(std::fs::read(r.dir.join("disk.iso")).unwrap(), b"hello iso");
    assert!(!r.dir.join("disk.iso.part").exists());

    let s = r.get().await;
    assert_eq!(s["images"][0]["name"], "disk.iso");
    assert_eq!(s["images"][0]["size"], 9);
    assert!(s["images"][0]["mtime"].as_i64().unwrap() > 0);

    let res = r
        .post("/api/media/insert", json!({ "name": "disk.iso" }))
        .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    assert_eq!(res.json["inserted"]["name"], "disk.iso");
    assert_eq!(res.json["inserted"]["mode"], "cd");
    assert_eq!(r.lun.file().unwrap(), r.dir.join("disk.iso"));

    // Mode switch in place.
    let res = r
        .post(
            "/api/media/insert",
            json!({ "name": "disk.iso", "mode": "flash" }),
        )
        .await;
    assert_eq!(res.json["inserted"]["mode"], "flash");

    // Not while inserted.
    let res = r.delete("disk.iso").await;
    assert_eq!(res.status, StatusCode::CONFLICT);
    assert!(res.json["error"].as_str().unwrap().contains("eject"));
    assert!(r.dir.join("disk.iso").exists());

    let res = r.post("/api/media/eject", json!({})).await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json["inserted"], serde_json::Value::Null);
    assert_eq!(r.lun.file(), None);

    let res = r.delete("disk.iso").await;
    assert_eq!(res.status, StatusCode::NO_CONTENT);
    assert!(!r.dir.join("disk.iso").exists());
    assert_eq!(r.delete("disk.iso").await.status, StatusCode::NOT_FOUND);

    // Insert of what is not there.
    let res = r
        .post("/api/media/insert", json!({ "name": "nope.iso" }))
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bad_names_traversal_and_symlinks_are_refused() {
    let r = rig().await;
    let outside = r._t.path().join("secret.iso");
    std::fs::write(&outside, b"secret").unwrap();
    for name in ["..%2Fsecret.iso", ".x.iso", "a.exe", "a%20b.iso", "%2E%2E"] {
        let res = r.put(name, b"x", None).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{name}");
        let res = r
            .post(
                "/api/media/insert",
                json!({ "name": name.replace("%2F", "/") }),
            )
            .await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{name}");
    }
    // A path with a slash does not even reach the route.
    let res = r.put("../secret.iso", b"x", None).await;
    assert_ne!(res.status, StatusCode::CREATED);
    assert_eq!(std::fs::read(&outside).unwrap(), b"secret");

    // Symlinks in the directory: not listed, not inserted, not written through, not deleted.
    std::os::unix::fs::symlink(&outside, r.dir.join("link.iso")).unwrap();
    std::os::unix::fs::symlink(&outside, r.dir.join("up.iso.part")).unwrap();
    let s = r.get().await;
    assert_eq!(s["images"], json!([]));
    assert_eq!(s["partial"], json!([]));
    let res = r
        .post("/api/media/insert", json!({ "name": "link.iso" }))
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{:?}", res.json);
    assert_eq!(r.lun.file(), None);
    let res = r.put("up.iso", b"overwrite", None).await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{:?}", res.json);
    assert_eq!(std::fs::read(&outside).unwrap(), b"secret");
    let res = r.put("link.iso", b"overwrite", None).await;
    assert_eq!(res.status, StatusCode::CONFLICT);
    assert_eq!(r.delete("link.iso").await.status, StatusCode::BAD_REQUEST);
    assert!(outside.exists());
    assert!(r.dir.join("link.iso").is_symlink());
    // A directory named like an image: not listed, not inserted.
    std::fs::create_dir(r.dir.join("dir.iso")).unwrap();
    let res = r
        .post("/api/media/insert", json!({ "name": "dir.iso" }))
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_interrupted_upload_resumes_where_it_stopped() {
    let r = rig().await;
    let data: Vec<u8> = (0..100u8).collect();
    // First part only: 40 of 100 bytes.
    let res = r.put("big.img", &data[..40], Some("bytes 0-39/100")).await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    assert_eq!(res.json, json!({ "complete": false, "offset": 40 }));
    let res = r.head("big.img").await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.headers["upload-offset"], "40");
    assert!(res.headers.get("upload-complete").is_none());
    let s = r.get().await;
    assert_eq!(s["partial"][0]["name"], "big.img");
    assert_eq!(s["partial"][0]["size"], 40);
    assert_eq!(s["images"], json!([]));

    // A wrong offset is refused and says where it is.
    let res = r.put("big.img", &data[50..], Some("bytes 50-99/100")).await;
    assert_eq!(res.status, StatusCode::CONFLICT);
    assert_eq!(res.json["offset"], 40);

    // A connection dropped mid-body: what arrived is kept.
    let (tx, body) = chan_body();
    let req = r
        .req("PUT", "/api/media/images/big.img")
        .header(header::CONTENT_RANGE, "bytes 40-99/100")
        .body(body)
        .unwrap();
    let app = r.app.clone();
    let task = tokio::spawn(async move { app.oneshot(req).await.unwrap().status() });
    tx.send(Ok(Bytes::copy_from_slice(&data[40..70])))
        .await
        .unwrap();
    tx.send(Err(io::Error::other("connection reset")))
        .await
        .unwrap();
    assert_eq!(task.await.unwrap(), StatusCode::BAD_REQUEST);
    assert_eq!(r.head("big.img").await.headers["upload-offset"], "70");

    let res = r.put("big.img", &data[70..], Some("bytes 70-99/100")).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    assert_eq!(std::fs::read(r.dir.join("big.img")).unwrap(), data);
    let res = r.head("big.img").await;
    assert_eq!(res.headers["upload-offset"], "100");
    assert_eq!(res.headers["upload-complete"], "1");
    // A finished image is not overwritten.
    assert_eq!(
        r.put("big.img", b"x", None).await.status,
        StatusCode::CONFLICT
    );
    assert_eq!(r.head("none.iso").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn delete_removes_an_unfinished_upload() {
    let r = rig().await;
    r.put("half.iso", b"abc", Some("bytes 0-2/10")).await;
    assert!(r.dir.join("half.iso.part").exists());
    assert_eq!(r.delete("half.iso").await.status, StatusCode::NO_CONTENT);
    assert!(!r.dir.join("half.iso.part").exists());
}

#[tokio::test]
async fn max_size_and_free_space_are_enforced() {
    let r = rig_with(10).await;
    let res = r.put("a.iso", &[0u8; 11], None).await;
    assert_eq!(res.status, StatusCode::PAYLOAD_TOO_LARGE);
    let res = r.put("a.iso", &[0u8; 5], Some("bytes 0-4/11")).await;
    assert_eq!(res.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.get().await["max_size"], 10);
    assert_eq!(
        r.put("a.iso", &[0u8; 10], None).await.status,
        StatusCode::CREATED
    );

    let r = rig().await;
    r.free.store(5, Ordering::SeqCst);
    let res = r.put("b.iso", &[0u8; 6], None).await;
    assert_eq!(res.status, StatusCode::INSUFFICIENT_STORAGE);
    assert!(res.json["error"].as_str().unwrap().contains("free space"));
    assert!(!r.dir.join("b.iso").exists());
    assert_eq!(
        r.put("b.iso", &[0u8; 5], None).await.status,
        StatusCode::CREATED
    );
    assert_eq!(r.get().await["free"], 5);
}

#[tokio::test]
async fn free_space_is_checked_while_writing() {
    let r = rig().await;
    // Enough at the start, gone after the first check.
    let total = 3 * SPACE_CHECK_EVERY;
    let (tx, body) = chan_body();
    let req = r
        .req("PUT", "/api/media/images/c.iso")
        .header(header::CONTENT_LENGTH, total)
        .body(body)
        .unwrap();
    let app = r.app.clone();
    let task = tokio::spawn(async move {
        let res = app.oneshot(req).await.unwrap();
        res.status()
    });
    let chunk = Bytes::from(vec![0u8; MIB as usize]);
    for i in 0..(total / MIB) {
        if i == 2 {
            r.free.store(0, Ordering::SeqCst);
        }
        if tx.send(Ok(chunk.clone())).await.is_err() {
            break;
        }
    }
    drop(tx);
    assert_eq!(task.await.unwrap(), StatusCode::INSUFFICIENT_STORAGE);
    assert!(!r.dir.join("c.iso").exists());
    // What was written stays for a resume once there is room.
    assert!(r.dir.join("c.iso.part").exists());
}

#[tokio::test]
async fn read_only_dir_lists_and_inserts_but_refuses_changes() {
    let r = rig().await;
    std::fs::write(r.dir.join("ro.iso"), b"data").unwrap();
    r.read_only.store(true, Ordering::SeqCst);
    let s = r.get().await;
    assert_eq!(s["read_only"], true);
    assert_eq!(s["images"][0]["name"], "ro.iso");
    let res = r
        .post("/api/media/insert", json!({ "name": "ro.iso" }))
        .await;
    assert_eq!(res.status, StatusCode::OK);
    r.post("/api/media/eject", json!({})).await;
    let res = r.put("new.iso", b"x", None).await;
    assert_eq!(res.status, StatusCode::CONFLICT);
    assert!(res.json["error"].as_str().unwrap().starts_with("read-only"));
    let res = r.delete("ro.iso").await;
    assert_eq!(res.status, StatusCode::CONFLICT);
    assert!(res.json["error"].as_str().unwrap().starts_with("read-only"));
    assert!(r.dir.join("ro.iso").exists());
}

#[tokio::test]
async fn unavailable_says_why() {
    let m = Media::off("remote", "the USB gadget is the helper's");
    let app = routes(Some(m));
    let r = app
        .clone()
        .oneshot(Request::get("/api/media").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let b = r.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["available"], false);
    assert_eq!(v["code"], "remote");
    let r = app
        .oneshot(
            Request::post("/api/media/eject")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
}

// ---- resume only of the same file ----

#[tokio::test]
async fn a_resume_must_be_of_the_same_file() {
    let r = rig().await;
    let res = r
        .put_fp("a.iso", b"0123", "bytes 0-3/10", "10-1700-abc")
        .await;
    assert_eq!(res.json, json!({ "complete": false, "offset": 4 }));
    let h = r.head("a.iso").await;
    assert_eq!(h.headers["upload-offset"], "4");
    assert_eq!(h.headers["upload-total"], "10");
    assert_eq!(h.headers[FINGERPRINT], "10-1700-abc");
    // Another file of the same name: another fingerprint, or another size.
    for (range, fp) in [
        ("bytes 4-5/10", "10-1700-xyz"),
        ("bytes 4-5/12", "10-1700-abc"),
    ] {
        let res = r.put_fp("a.iso", b"45", range, fp).await;
        assert_eq!(res.status, StatusCode::CONFLICT, "{range} {fp}");
        assert_eq!(res.json["code"], "mismatch");
        assert!(res.json["error"].as_str().unwrap().contains("another file"));
    }
    // No fingerprint at all is not the same either.
    let res = r.put("a.iso", b"45", Some("bytes 4-5/10")).await;
    assert_eq!(res.json["code"], "mismatch");
    assert_eq!(std::fs::read(r.dir.join("a.iso.part")).unwrap(), b"0123");
    // The same file continues and finishes; its record stays with the image.
    let res = r
        .put_fp("a.iso", b"456789", "bytes 4-9/10", "10-1700-abc")
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
    let h = r.head("a.iso").await;
    assert_eq!(h.headers["upload-complete"], "1");
    assert_eq!(h.headers[FINGERPRINT], "10-1700-abc");
    // The record is hidden: never listed.
    let s = r.get().await;
    assert_eq!(s["images"].as_array().unwrap().len(), 1);
    // Starting over replaces the record.
    r.put_fp("b.iso", b"xx", "bytes 0-1/4", "4-1-aa").await;
    let res = r.put_fp("b.iso", b"yy", "bytes 0-1/6", "6-1-bb").await;
    assert_eq!(res.json["offset"], 2);
    assert_eq!(r.head("b.iso").await.headers["upload-total"], "6");
    // Deleting removes the record too.
    assert_eq!(r.delete("a.iso").await.status, StatusCode::NO_CONTENT);
    assert!(!r.dir.join(store::meta_name("a.iso")).exists());
    // An image copied in by hand has no record: HEAD says complete without a fingerprint.
    std::fs::write(r.dir.join("hand.iso"), b"data").unwrap();
    let h = r.head("hand.iso").await;
    assert_eq!(h.headers["upload-complete"], "1");
    assert!(h.headers.get(FINGERPRINT).is_none());
}

#[tokio::test]
async fn a_resume_without_an_upload_creates_nothing() {
    let r = rig().await;
    let res = r.put_fp("c.iso", b"45", "bytes 4-5/10", "x").await;
    assert_eq!(res.status, StatusCode::CONFLICT);
    assert_eq!(res.json["code"], "no_upload");
    assert_eq!(res.json["offset"], 0);
    assert!(!r.dir.join("c.iso.part").exists());
    assert!(!r.dir.join(store::meta_name("c.iso")).exists());
}

// ---- insert by descriptor ----

#[tokio::test]
async fn insert_hands_the_kernel_the_checked_descriptor() {
    let r = rig().await;
    std::fs::write(r.dir.join("a.iso"), b"data").unwrap();
    let res = r
        .post("/api/media/insert", json!({ "name": "a.iso" }))
        .await;
    assert_eq!(res.status, StatusCode::OK, "{:?}", res.json);
    let writes = r.file_writes.lock().unwrap().clone();
    let last = writes.last().unwrap();
    assert!(last.starts_with("/proc/self/fd/"), "{last}");
    // The kernel shows the real path, which is the image's.
    assert_eq!(r.lun.file().unwrap(), r.dir.join("a.iso"));
    assert_eq!(res.json["inserted"]["name"], "a.iso");
    // A file with another hard link is refused.
    r.post("/api/media/eject", json!({})).await;
    std::fs::hard_link(r.dir.join("a.iso"), r._t.path().join("elsewhere")).unwrap();
    let res = r
        .post("/api/media/insert", json!({ "name": "a.iso" }))
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    assert!(res.json["error"].as_str().unwrap().contains("hard link"));
    assert_eq!(r.lun.file(), None);
}

// ---- abandoned uploads ----

fn age(p: &Path, secs: u64) {
    let f = std::fs::File::options().write(true).open(p).unwrap();
    f.set_modified(std::time::SystemTime::now() - Duration::from_secs(secs))
        .unwrap();
}

#[tokio::test]
async fn old_unfinished_uploads_expire_but_not_while_written() {
    let r = rig_opts(0, Duration::from_secs(3600)).await;
    r.put_fp("old.iso", b"ab", "bytes 0-1/10", "o").await;
    r.put_fp("new.iso", b"ab", "bytes 0-1/10", "n").await;
    age(&r.dir.join("old.iso.part"), 7200);
    // One being written right now, also old.
    let (tx, body) = chan_body();
    let req = r
        .req("PUT", "/api/media/images/busy.iso")
        .header(header::CONTENT_RANGE, "bytes 0-9/10")
        .body(body)
        .unwrap();
    let app = r.app.clone();
    let task = tokio::spawn(async move { app.oneshot(req).await.unwrap().status() });
    tx.send(Ok(Bytes::from_static(b"abc"))).await.unwrap();
    while !r.dir.join("busy.iso.part").exists() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    age(&r.dir.join("busy.iso.part"), 7200);
    let s = r.get().await;
    let names: Vec<&str> = s["partial"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["busy.iso", "new.iso"]);
    assert!(!r.dir.join("old.iso.part").exists());
    assert!(!r.dir.join(store::meta_name("old.iso")).exists());
    tx.send(Ok(Bytes::from_static(b"defghij"))).await.unwrap();
    drop(tx);
    assert_eq!(task.await.unwrap(), StatusCode::CREATED);
}

#[tokio::test]
async fn unfinished_uploads_count_against_the_free_space() {
    let r = rig().await;
    r.put_fp("a.iso", &[0u8; 40], "bytes 0-39/100", "a").await;
    r.free.store(100, Ordering::SeqCst);
    assert_eq!(r.get().await["reserved"], 60);
    // 100 free, 60 promised to a.iso: 50 more does not fit, 40 does.
    let res = r.put("b.iso", &[0u8; 50], None).await;
    assert_eq!(res.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(
        r.put("b.iso", &[0u8; 40], None).await.status,
        StatusCode::CREATED
    );
    // a.iso itself may use what is promised to it.
    let res = r.put_fp("a.iso", &[0u8; 60], "bytes 40-99/100", "a").await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.json);
}

// ---- the writer holds the name ----

#[test]
fn the_writer_keeps_the_name_busy_until_it_is_done() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().canonicalize().unwrap();
    let m = Media::ready_with(
        dir.clone(),
        Lun::new(t.path().join("lun")),
        0,
        Arc::new(|_: &Path| false),
        Arc::new(|_: &Path| Ok((u64::MAX / 2, 1 << 40))),
        PART_TTL,
    );
    let busy = |m: &Media| match &*m.0 {
        Ok(r) => lock(&r.uploads).contains("w.iso"),
        Err(_) => false,
    };
    if let Ok(r) = &*m.0 {
        lock(&r.uploads).insert("w.iso".into());
    }
    let guard = UploadGuard {
        media: m.clone(),
        name: "w.iso".into(),
    };
    let f = store::open_part(&dir, "w.iso", true).unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let d = dir.clone();
    let th = std::thread::spawn(move || {
        write_part(
            f,
            rx,
            d,
            "w.iso".into(),
            Arc::new(|_: &Path| Ok((u64::MAX / 2, 1 << 40))),
            Some(4),
            0,
            guard,
        )
    });
    tx.blocking_send(Chunk::Data(Bytes::from_static(b"ab")))
        .unwrap();
    // The request side is gone (as when the client disconnects); the writer still runs.
    assert!(busy(&m));
    tx.blocking_send(Chunk::Data(Bytes::from_static(b"cd")))
        .unwrap();
    tx.blocking_send(Chunk::End).unwrap();
    drop(tx);
    let w = th.join().unwrap().ok().unwrap();
    assert!(w.finished);
    assert!(!busy(&m));
    assert_eq!(std::fs::read(dir.join("w.iso")).unwrap(), b"abcd");
}
