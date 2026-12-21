// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Virtual media: the USB gadget's mass storage drive shows an image from `[media] isodir` to
//! the target as a CD-ROM or a removable disk (docs/virtual-media.md). The web UI lists the
//! images, inserts and ejects one, uploads (resumable) and deletes them.
//!
//! The drive is where the gadget is: a single host, or the helper. A primary whose keyboard and
//! pointer come from a helper sends these requests over the link to the helper, which runs them
//! through these same routes (`link::media`).
//!
//! Routes (login required like every `/api/*` route, CSRF-checked like every non-GET):
//!
//! - `GET /api/media`: [`Status`].
//! - `HEAD /api/media/images/{name}`: `upload-offset` = bytes of the upload in progress (or of
//!   the finished image, with `upload-complete: 1`); 404 when there is neither.
//! - `PUT /api/media/images/{name}`: the body goes to `{name}.part`, renamed to `{name}` when
//!   complete. `Content-Range: bytes START-END/TOTAL` continues an upload at `START` (which must
//!   be the `.part`'s size); without it the upload starts over and `Content-Length` is the
//!   total. The body limit is lifted on this route only; `[media] max_size_mb` and the free
//!   space are checked before and while writing.
//! - `DELETE /api/media/images/{name}`: the image and its `.part`; refused while inserted.
//! - `POST /api/media/insert` `{"name": "x.iso", "mode": "cd" | "flash"}`, `POST
//!   /api/media/eject`: answer with the new [`Status`].

pub mod lun;
pub mod store;
#[cfg(test)]
pub(crate) mod tests;

use crate::auth::{err, Session};
use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{DefaultBodyLimit, Path as UrlPath, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
pub use lun::{Lun, LunError, Mode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use store::Entry;

/// `[media]`: virtual media (docs/virtual-media.md).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MediaConfig {
    /// Directory of the images (`.iso`, `.img`), absolute. Empty (default): no virtual media,
    /// and the USB gadget is exactly as without this feature. Created at start when missing.
    pub isodir: String,
    /// Largest image an upload may make, in MiB; 0 (default): only the free space limits it.
    pub max_size_mb: u64,
}

const MIB: u64 = 1024 * 1024;
/// While uploading, the free space is checked again after this many bytes.
const SPACE_CHECK_EVERY: u64 = 8 * MIB;
/// Free space an upload of unknown length leaves at least.
const SPACE_MARGIN: u64 = MIB;
/// Unfinished uploads not written for this long are removed (at start and when listing).
pub const PART_TTL: Duration = Duration::from_secs(24 * 3600);
/// The request header carrying the client's fingerprint of the file.
pub const FINGERPRINT: &str = "upload-fingerprint";
/// A long upload keeps its login session alive this often.
const TOUCH_EVERY: Duration = Duration::from_secs(30);

/// `(free, total)` bytes of the file system holding a directory; tests replace it.
pub type SpaceFn = Arc<dyn Fn(&Path) -> io::Result<(u64, u64)> + Send + Sync>;

/// Check `[media] isodir` at start: absolute, a directory (made when missing), resolved to its
/// real path. `None` when it is not set.
pub fn prepare_dir(cfg: &MediaConfig) -> Option<Result<PathBuf, String>> {
    let d = cfg.isodir.trim();
    if d.is_empty() {
        return None;
    }
    let p = Path::new(d);
    Some((|| {
        if !p.is_absolute() {
            return Err(format!("media.isodir {d:?} must be an absolute path"));
        }
        if !p.exists() {
            std::fs::create_dir_all(p)
                .map_err(|e| format!("media.isodir {d}: cannot create it: {e}"))?;
            tracing::info!("media: created {d}");
        }
        let real = p
            .canonicalize()
            .map_err(|e| format!("media.isodir {d}: {e}"))?;
        if !real.is_dir() {
            return Err(format!("media.isodir {d} is not a directory"));
        }
        Ok(real)
    })())
}

/// Why virtual media is off, for the API and the log.
#[derive(Debug, Clone)]
struct Off {
    code: &'static str,
    reason: String,
}

struct Ready {
    dir: PathBuf,
    lun: Lun,
    /// Bytes; 0 = no limit.
    max_size: u64,
    read_only: crate::state::ReadOnlyCheck,
    space: SpaceFn,
    /// Unfinished uploads older than this are removed.
    part_ttl: Duration,
    /// Names with an upload running (until its writer is done).
    uploads: Mutex<HashSet<String>>,
    /// Insert, eject and delete one at a time.
    ops: Mutex<()>,
}

/// The virtual media service; cheap to clone.
#[derive(Clone)]
pub struct Media(Arc<Result<Ready, Off>>);

/// The image in the drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Inserted {
    /// The image's name; the full path when the file is not in `isodir` (put there by hand).
    pub name: String,
    pub mode: Mode,
    /// Not a file of `isodir`.
    pub external: bool,
}

/// `GET /api/media`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub available: bool,
    /// Why not available: `not_configured` (no `[media] isodir`), `remote` (the gadget is the
    /// helper's), `no_gadget`, `no_function` (the kernel refused the drive), `bad_dir`.
    pub code: Option<&'static str>,
    pub reason: Option<String>,
    /// `isodir` is on a read-only file system: no upload or delete.
    pub read_only: bool,
    /// Largest upload, bytes (`[media] max_size_mb`); `None`: no limit.
    pub max_size: Option<u64>,
    /// Free and total bytes of `isodir`'s file system.
    pub free: Option<u64>,
    pub total: Option<u64>,
    /// Bytes the unfinished uploads still need (counted against `free` by a new upload).
    pub reserved: u64,
    pub images: Vec<Entry>,
    /// Uploads not finished (`<name>.part`), by image name.
    pub partial: Vec<Entry>,
    pub inserted: Option<Inserted>,
    /// Names with an upload running now.
    pub uploading: Vec<String>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Releases an upload's name when the request ends, however it ends.
struct UploadGuard {
    media: Media,
    name: String,
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        if let Ok(r) = &*self.media.0 {
            lock(&r.uploads).remove(&self.name);
        }
    }
}

impl Media {
    /// Virtual media is off; `code` and `reason` say why (see [`Status::code`]).
    pub fn off(code: &'static str, reason: impl Into<String>) -> Self {
        Self(Arc::new(Err(Off {
            code,
            reason: reason.into(),
        })))
    }

    /// Images in `dir` (a real path), shown through `lun`.
    pub fn ready(dir: PathBuf, lun: Lun, max_size_mb: u64) -> Self {
        Self::ready_with(
            dir,
            lun,
            max_size_mb.saturating_mul(MIB),
            Arc::new(crate::state::fs_readonly),
            Arc::new(store::space),
            PART_TTL,
        )
    }

    /// [`Media::ready`] with the read-only and free-space checks given, `max_size` in bytes.
    pub(crate) fn ready_with(
        dir: PathBuf,
        lun: Lun,
        max_size: u64,
        read_only: crate::state::ReadOnlyCheck,
        space: SpaceFn,
        part_ttl: Duration,
    ) -> Self {
        let r = Ready {
            dir,
            lun,
            max_size,
            read_only,
            space,
            part_ttl,
            uploads: Mutex::new(HashSet::new()),
            ops: Mutex::new(()),
        };
        r.expire();
        Self(Arc::new(Ok(r)))
    }

    /// What start-up found: `dir` from [`prepare_dir`], `drive` from the local gadget
    /// (`HidBackend::usb_media`), `gadget` = `hid.backend` is "otg", `hid_remote` = keyboard and
    /// pointer come from a helper over the link.
    pub fn at_start(
        cfg: &MediaConfig,
        dir: Option<Result<PathBuf, String>>,
        drive: Option<Result<PathBuf, String>>,
        gadget: bool,
        hid_remote: bool,
    ) -> Self {
        let m = match (dir, drive) {
            (None, _) => Self::off(
                "not_configured",
                "virtual media is off: set [media] isodir (docs/virtual-media.md)",
            ),
            (Some(Err(e)), _) => Self::off("bad_dir", e),
            (Some(Ok(d)), Some(Ok(lun))) => Self::ready(d, Lun::new(lun), cfg.max_size_mb),
            (Some(Ok(_)), Some(Err(e))) => Self::off(
                "no_function",
                format!("the USB gadget has no virtual media drive: {e}"),
            ),
            (Some(Ok(_)), None) if hid_remote => Self::off(
                "remote",
                "the USB gadget is the helper's, and no helper can connect (link.accept = false)",
            ),
            (Some(Ok(_)), None) if !gadget => Self::off(
                "no_gadget",
                "virtual media needs the USB gadget (hid.backend = \"otg\")",
            ),
            (Some(Ok(_)), None) => Self::off("no_gadget", "this host has no USB gadget"),
        };
        match &*m.0 {
            Ok(r) => tracing::info!(
                "media: virtual media from {} through {}{}",
                r.dir.display(),
                r.lun.dir().display(),
                if (r.read_only)(&r.dir.join("x")) {
                    " (read-only: no upload or delete)"
                } else {
                    ""
                }
            ),
            Err(o) if o.code == "not_configured" => {}
            Err(o) => tracing::warn!("media: not offered: {}", o.reason),
        }
        m
    }

    fn get(&self) -> Result<&Ready, Response> {
        match &*self.0 {
            Ok(r) => Ok(r),
            Err(o) => Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": o.reason, "code": o.code })),
            )
                .into_response()),
        }
    }

    /// The current state (reads the directory and the drive: call off the async threads).
    pub fn status(&self) -> Status {
        let r = match &*self.0 {
            Ok(r) => r,
            Err(o) => {
                return Status {
                    code: Some(o.code),
                    reason: Some(o.reason.clone()),
                    ..Status::default()
                }
            }
        };
        r.expire();
        let (images, partial) = store::list(&r.dir).unwrap_or_else(|e| {
            tracing::warn!("media: reading {}: {e}", r.dir.display());
            Default::default()
        });
        let space = (r.space)(&r.dir).ok();
        let mut uploading: Vec<String> = lock(&r.uploads).iter().cloned().collect();
        uploading.sort();
        Status {
            available: true,
            code: None,
            reason: None,
            read_only: r.is_read_only(),
            max_size: (r.max_size > 0).then_some(r.max_size),
            free: space.map(|s| s.0),
            total: space.map(|s| s.1),
            reserved: store::reserved(&r.dir, None),
            images,
            partial,
            inserted: r.inserted(),
            uploading,
        }
    }
}

impl Ready {
    /// Remove unfinished uploads older than `part_ttl`, never one being written.
    fn expire(&self) {
        if self.is_read_only() {
            return;
        }
        let busy = lock(&self.uploads);
        for n in store::expire_parts(&self.dir, self.part_ttl, &busy) {
            tracing::info!("media: removed the unfinished upload of {n} (untouched for a day)");
        }
    }

    fn is_read_only(&self) -> bool {
        (self.read_only)(&self.dir.join("x"))
    }

    fn read_only_error(&self) -> Response {
        err(
            StatusCode::CONFLICT,
            &format!(
                "read-only: {} is on a read-only file system; images can be inserted but not \
                 uploaded or deleted",
                self.dir.display()
            ),
        )
    }

    fn inserted(&self) -> Option<Inserted> {
        let f = self.lun.file()?;
        let mode = self.lun.mode();
        let inside = f.parent() == Some(self.dir.as_path());
        Some(match f.file_name().and_then(|n| n.to_str()) {
            Some(n) if inside => Inserted {
                name: n.to_string(),
                mode,
                external: false,
            },
            _ => Inserted {
                name: f.display().to_string(),
                mode,
                external: true,
            },
        })
    }

    fn inserted_name(&self) -> Option<String> {
        self.inserted().filter(|i| !i.external).map(|i| i.name)
    }

    /// An I/O error as a response; `EROFS` is the read-only refusal.
    fn io_error(&self, what: &str, e: &io::Error) -> Response {
        match e.raw_os_error() {
            Some(libc::EROFS) => self.read_only_error(),
            Some(libc::ENOSPC) | Some(libc::EDQUOT) => err(
                StatusCode::INSUFFICIENT_STORAGE,
                &format!("{what}: no space left on the device"),
            ),
            _ => match e.kind() {
                io::ErrorKind::NotFound => {
                    err(StatusCode::NOT_FOUND, &format!("{what}: no such image"))
                }
                io::ErrorKind::InvalidInput => {
                    err(StatusCode::BAD_REQUEST, &format!("{what}: {e}"))
                }
                _ => err(StatusCode::INTERNAL_SERVER_ERROR, &format!("{what}: {e}")),
            },
        }
    }
}

/// The routes; `None` (tests, no service) answers as "not configured".
pub fn routes(media: Option<Media>) -> Router {
    let m = media.unwrap_or_else(|| {
        Media::off(
            "not_configured",
            "virtual media is off: set [media] isodir (docs/virtual-media.md)",
        )
    });
    Router::new()
        .route("/api/media", get(status))
        .route("/api/media/insert", post(insert))
        .route("/api/media/eject", post(eject))
        .route(
            "/api/media/images/{name}",
            put(upload)
                .head(upload_offset)
                .delete(delete)
                // Images are gigabytes: the limit is ours (max_size_mb, free space).
                .layer(DefaultBodyLimit::disable()),
        )
        .with_state(m)
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Response> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

async fn status(State(m): State<Media>) -> Response {
    match blocking(move || m.status()).await {
        Ok(s) => Json(s).into_response(),
        Err(r) => r,
    }
}

fn bad_name(e: String) -> Response {
    err(StatusCode::BAD_REQUEST, &format!("bad image name: {e}"))
}

#[derive(Deserialize)]
struct InsertBody {
    name: String,
    #[serde(default)]
    mode: Mode,
}

fn lun_error(e: LunError) -> Response {
    match e {
        LunError::Busy(m) => err(StatusCode::CONFLICT, &m),
        LunError::Failed(m) => err(StatusCode::INTERNAL_SERVER_ERROR, &m),
    }
}

async fn insert(State(m): State<Media>, Json(b): Json<InsertBody>) -> Response {
    if let Err(r) = m.get() {
        return r;
    }
    if let Err(e) = store::check_name(&b.name) {
        return bad_name(e);
    }
    let m2 = m.clone();
    let res = blocking(move || -> Result<Status, Response> {
        let r = m2.get()?;
        let _ops = lock(&r.ops);
        if lock(&r.uploads).contains(&b.name) {
            return Err(err(
                StatusCode::CONFLICT,
                &format!("{} is still being uploaded", b.name),
            ));
        }
        let f = store::open_image(&r.dir, &b.name).map_err(|e| r.io_error(&b.name, &e))?;
        let size = f.metadata().map(|md| md.len()).unwrap_or(0);
        if size == 0 {
            return Err(err(
                StatusCode::BAD_REQUEST,
                &format!("{} is empty", b.name),
            ));
        }
        // The kernel opens what `file` names, in this process (filp_open in the writer's
        // context): the descriptor checked above, not a path that could be swapped meanwhile.
        use std::os::fd::AsRawFd;
        let by_fd = PathBuf::from(format!("/proc/self/fd/{}", f.as_raw_fd()));
        r.lun.insert(&by_fd, b.mode).map_err(lun_error)?;
        drop(f);
        tracing::info!(
            "media: inserted {} as {}",
            b.name,
            match b.mode {
                Mode::Cd => "a CD-ROM",
                Mode::Flash => "a removable disk",
            }
        );
        Ok(m2.status())
    })
    .await;
    match res {
        Ok(Ok(s)) => Json(s).into_response(),
        Ok(Err(r)) | Err(r) => r,
    }
}

async fn eject(State(m): State<Media>) -> Response {
    if let Err(r) = m.get() {
        return r;
    }
    let m2 = m.clone();
    let res = blocking(move || -> Result<Status, Response> {
        let r = m2.get()?;
        let _ops = lock(&r.ops);
        r.lun.eject().map_err(lun_error)?;
        tracing::info!("media: ejected");
        Ok(m2.status())
    })
    .await;
    match res {
        Ok(Ok(s)) => Json(s).into_response(),
        Ok(Err(r)) | Err(r) => r,
    }
}

async fn delete(State(m): State<Media>, UrlPath(name): UrlPath<String>) -> Response {
    if let Err(r) = m.get() {
        return r;
    }
    if let Err(e) = store::check_name(&name) {
        return bad_name(e);
    }
    let m2 = m.clone();
    let res = blocking(move || -> Result<(), Response> {
        let r = m2.get()?;
        if r.is_read_only() {
            return Err(r.read_only_error());
        }
        let _ops = lock(&r.ops);
        if lock(&r.uploads).contains(&name) {
            return Err(err(
                StatusCode::CONFLICT,
                &format!("{name} is being uploaded"),
            ));
        }
        if r.inserted_name().as_deref() == Some(name.as_str()) {
            return Err(err(
                StatusCode::CONFLICT,
                &format!("{name} is in the drive: eject it first"),
            ));
        }
        let mut found = false;
        // `unlink` never follows a symlink; only regular files are ours to remove.
        for n in [name.clone(), format!("{name}{}", store::PART)] {
            found |= store::remove_regular(&r.dir.join(&n)).map_err(|e| r.io_error(&n, &e))?;
        }
        if !found {
            return Err(err(StatusCode::NOT_FOUND, &format!("no image {name}")));
        }
        let meta = store::meta_name(&name);
        let _ = store::remove_regular(&r.dir.join(meta));
        tracing::info!("media: deleted {name}");
        Ok(())
    })
    .await;
    match res {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(r)) | Err(r) => r,
    }
}

/// `HEAD`: `upload-offset`, `upload-complete`, and from the upload record `upload-total` and
/// `upload-fingerprint` (absent when unknown).
async fn upload_offset(State(m): State<Media>, UrlPath(name): UrlPath<String>) -> Response {
    if let Err(r) = m.get() {
        return r;
    }
    if let Err(e) = store::check_name(&name) {
        return bad_name(e);
    }
    let m2 = m.clone();
    let found = blocking(move || {
        let r = m2.get().ok()?;
        let at = match (
            store::part_size(&r.dir, &name),
            store::image_size(&r.dir, &name),
        ) {
            (Some(n), _) => (n, false),
            (None, Some(n)) => (n, true),
            (None, None) => return None,
        };
        Some((at, store::read_meta(&r.dir, &name)))
    })
    .await;
    let ((off, complete), meta) = match found {
        Ok(Some(x)) => x,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(r) => return r,
    };
    let mut res = StatusCode::OK.into_response();
    let h = res.headers_mut();
    h.insert("upload-offset", HeaderValue::from(off));
    if complete {
        h.insert("upload-complete", HeaderValue::from_static("1"));
    }
    if let Some(meta) = meta {
        h.insert("upload-total", HeaderValue::from(meta.total));
        if let Some(v) = meta
            .fingerprint
            .and_then(|f| HeaderValue::from_str(&f).ok())
        {
            h.insert(FINGERPRINT, v);
        }
    }
    res
}

/// `Content-Range: bytes START-END/TOTAL` (END inclusive): `(START, END + 1, TOTAL)`.
fn parse_range(h: &HeaderMap) -> Result<Option<(u64, u64, u64)>, String> {
    let Some(v) = h.get(header::CONTENT_RANGE) else {
        return Ok(None);
    };
    let bad = || "Content-Range must be \"bytes START-END/TOTAL\"".to_string();
    let s = v.to_str().map_err(|_| bad())?;
    let rest = s.trim().strip_prefix("bytes ").ok_or_else(bad)?;
    let (range, total) = rest.split_once('/').ok_or_else(bad)?;
    let (a, b) = range.split_once('-').ok_or_else(bad)?;
    let p = |x: &str| x.trim().parse::<u64>().map_err(|_| bad());
    let (start, end, total) = (p(a)?, p(b)?, p(total)?);
    if start > end || end >= total {
        return Err(bad());
    }
    Ok(Some((start, end + 1, total)))
}

fn content_length(h: &HeaderMap) -> Option<u64> {
    h.get(header::CONTENT_LENGTH)?.to_str().ok()?.parse().ok()
}

fn too_large(max: u64) -> Response {
    err(
        StatusCode::PAYLOAD_TOO_LARGE,
        &format!(
            "the image is larger than the limit of {} MiB ([media] max_size_mb)",
            max / MIB
        ),
    )
}

fn no_space(need: u64, free: u64) -> Response {
    err(
        StatusCode::INSUFFICIENT_STORAGE,
        &format!(
            "not enough free space: {} MiB needed, {} MiB free",
            need.div_ceil(MIB),
            free / MIB
        ),
    )
}

/// 409 with a code and, when known, where the upload is.
fn conflict(code: &str, msg: &str, offset: Option<u64>) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({ "error": msg, "code": code, "offset": offset })),
    )
        .into_response()
}

/// What the request side hands the writer thread.
enum Chunk {
    Data(Bytes),
    /// The body ended as announced: finish the image when it is complete.
    End,
}

/// How the writer thread stopped.
enum WriteEnd {
    Io(io::Error),
    /// The free space fell below what the rest of the upload needs.
    NoSpace {
        need: u64,
        free: u64,
    },
}

/// What the writer thread did.
struct Written {
    /// The `.part`'s size (or the image's, when finished).
    size: u64,
    /// Renamed to the image.
    finished: bool,
}

/// The writer thread: chunks to the `.part` file, the free space checked every
/// [`SPACE_CHECK_EVERY`] bytes; at [`Chunk::End`] with the image complete, renamed to it. It owns
/// the upload's guard, so the name stays busy until the file is closed (also when the request
/// was dropped).
#[allow(clippy::too_many_arguments)]
fn write_part(
    mut f: std::fs::File,
    mut rx: tokio::sync::mpsc::Receiver<Chunk>,
    dir: PathBuf,
    name: String,
    space: SpaceFn,
    total: Option<u64>,
    mut at: u64,
    _guard: UploadGuard,
) -> Result<Written, WriteEnd> {
    let mut since_check = 0u64;
    let mut ended = false;
    while let Some(c) = rx.blocking_recv() {
        let b = match c {
            Chunk::Data(b) => b,
            Chunk::End => {
                ended = true;
                break;
            }
        };
        f.write_all(&b).map_err(WriteEnd::Io)?;
        at += b.len() as u64;
        since_check += b.len() as u64;
        if since_check >= SPACE_CHECK_EVERY {
            since_check = 0;
            let need = total.map_or(SPACE_MARGIN, |t| t.saturating_sub(at));
            if let Ok((free, _)) = space(&dir) {
                if free < need {
                    let _ = f.sync_all();
                    return Err(WriteEnd::NoSpace { need, free });
                }
            }
        }
    }
    f.sync_all().map_err(WriteEnd::Io)?;
    drop(f);
    let complete = total.is_none_or(|t| at == t);
    if !ended || !complete {
        return Ok(Written {
            size: at,
            finished: false,
        });
    }
    store::rename_noreplace(&dir, &format!("{name}{}", store::PART), &name)
        .map_err(WriteEnd::Io)?;
    Ok(Written {
        size: at,
        finished: true,
    })
}

async fn upload(
    State(m): State<Media>,
    UrlPath(name): UrlPath<String>,
    session: Session,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let r = match m.get() {
        Ok(r) => r,
        Err(r) => return r,
    };
    if let Err(e) = store::check_name(&name) {
        return bad_name(e);
    }
    if r.is_read_only() {
        return r.read_only_error();
    }
    let range = match parse_range(&headers) {
        Ok(x) => x,
        Err(e) => return err(StatusCode::BAD_REQUEST, &e),
    };
    let fingerprint = match headers.get(FINGERPRINT).map(|v| v.to_str()) {
        None => None,
        Some(Ok(f)) if store::fingerprint_ok(f) => Some(f.to_string()),
        Some(_) => {
            return err(
                StatusCode::BAD_REQUEST,
                "upload-fingerprint must be 1 to 128 of [A-Za-z0-9._:-]",
            )
        }
    };
    let length = content_length(&headers);
    // `end`: where this request's body ends; `total`: the image's size, when known.
    let (start, end, total) = match range {
        Some((s, e, t)) => {
            if length.is_some_and(|l| l != e - s) {
                return err(
                    StatusCode::BAD_REQUEST,
                    "Content-Length does not match Content-Range",
                );
            }
            (s, Some(e), Some(t))
        }
        None => (0, length, length),
    };
    if r.max_size > 0 && total.is_some_and(|t| t > r.max_size) {
        return too_large(r.max_size);
    }
    // One upload per name; the writer thread holds the name until it is done.
    if !lock(&r.uploads).insert(name.clone()) {
        return conflict(
            "busy",
            &format!("an upload of {name} is already running"),
            None,
        );
    }
    let guard = UploadGuard {
        media: m.clone(),
        name: name.clone(),
    };
    let (dir, n, fp) = (r.dir.clone(), name.clone(), fingerprint.clone());
    // Opened, or why not; the guard comes back with the file.
    let opened = blocking(
        move || -> (Result<(std::fs::File, u64), Response>, UploadGuard) {
            let r = match guard.media.get() {
                Ok(r) => r,
                Err(e) => return (Err(e), guard),
            };
            let go = || -> Result<(std::fs::File, u64), Response> {
                if store::exists(&dir, &n) {
                    return Err(conflict(
                        "exists",
                        &format!("{n} exists: delete it first"),
                        None,
                    ));
                }
                let meta = store::Meta {
                    total: total.unwrap_or(0),
                    fingerprint: fp,
                };
                if start == 0 {
                    // A new upload (or one started over): the record first, then an empty .part.
                    if total.is_some() {
                        store::write_meta(&dir, &n, &meta).map_err(|e| r.io_error(&n, &e))?;
                    } else {
                        let _ = store::remove_regular(&dir.join(store::meta_name(&n)));
                    }
                } else {
                    // A resume must be of the same file: the same total and fingerprint.
                    match store::read_meta(&dir, &n) {
                        Some(old) if old == meta => {}
                        _ if store::part_size(&dir, &n).is_none() => {
                            return Err(conflict(
                                "no_upload",
                                &format!("there is no upload of {n} to continue: start it over"),
                                Some(0),
                            ))
                        }
                        _ => {
                            return Err(conflict(
                                "mismatch",
                                &format!(
                                    "the unfinished upload of {n} is of another file (size or \
                                 fingerprint differ): start it over or cancel"
                                ),
                                store::part_size(&dir, &n),
                            ))
                        }
                    }
                }
                let f = store::open_part(&dir, &n, start == 0).map_err(|e| {
                    if e.kind() == io::ErrorKind::NotFound {
                        conflict(
                            "no_upload",
                            &format!("there is no upload of {n} to continue: start it over"),
                            Some(0),
                        )
                    } else {
                        r.io_error(&n, &e)
                    }
                })?;
                let size = f.metadata().map_err(|e| r.io_error(&n, &e))?.len();
                Ok((f, size))
            };
            (go(), guard)
        },
    )
    .await;
    let (file, size, guard) = match opened {
        Ok((Ok((f, size)), g)) => (f, size, g),
        Ok((Err(resp), _)) | Err(resp) => return resp,
    };
    if size != start {
        return conflict(
            "offset",
            &format!("the upload of {name} is at byte {size}, not {start}"),
            Some(size),
        );
    }
    if let Some(t) = total {
        let need = t - start;
        let reserved = store::reserved(&r.dir, Some(&name));
        if let Ok((free, _)) = (r.space)(&r.dir) {
            let free = free.saturating_sub(reserved);
            if free < need {
                return no_space(need, free);
            }
        }
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Chunk>(8);
    let (dir, space, n) = (r.dir.clone(), r.space.clone(), name.clone());
    let writer = tokio::task::spawn_blocking(move || {
        write_part(file, rx, dir, n, space, total, start, guard)
    });
    let mut body = body;
    let mut at = start;
    let mut stopped: Option<Response> = None;
    let mut touched = Instant::now();
    loop {
        let frame = std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await;
        let data = match frame {
            None => {
                let _ = tx.send(Chunk::End).await;
                break;
            }
            Some(Err(e)) => {
                tracing::info!("media: upload of {name} interrupted at byte {at}: {e}");
                stopped = Some(err(
                    StatusCode::BAD_REQUEST,
                    &format!("the upload was interrupted at byte {at}"),
                ));
                break;
            }
            Some(Ok(f)) => match f.into_data() {
                Ok(d) => d,
                Err(_) => continue,
            },
        };
        at += data.len() as u64;
        if end.is_some_and(|e| at > e) {
            stopped = Some(err(
                StatusCode::BAD_REQUEST,
                "the body is longer than announced",
            ));
            break;
        }
        if r.max_size > 0 && at > r.max_size {
            stopped = Some(too_large(r.max_size));
            break;
        }
        if tx.send(Chunk::Data(data)).await.is_err() {
            break; // the writer stopped; its error is below
        }
        if touched.elapsed() >= TOUCH_EVERY {
            session.touch();
            touched = Instant::now();
        }
    }
    drop(tx);
    let w = match writer.await {
        Ok(Ok(w)) => w,
        Ok(Err(WriteEnd::NoSpace { need, free })) => return no_space(need, free),
        Ok(Err(WriteEnd::Io(e))) if e.kind() == io::ErrorKind::AlreadyExists => {
            return conflict("exists", &format!("{name} exists: delete it first"), None)
        }
        Ok(Err(WriteEnd::Io(e))) => return r.io_error(&name, &e),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    if let Some(resp) = stopped {
        // What arrived stays in the .part: the client continues from `HEAD`'s offset.
        return resp;
    }
    if w.finished {
        tracing::info!("media: uploaded {name} ({} bytes)", w.size);
        return (
            StatusCode::CREATED,
            Json(json!({ "complete": true, "name": name, "size": w.size })),
        )
            .into_response();
    }
    if total.is_some_and(|t| w.size > t) {
        return err(
            StatusCode::BAD_REQUEST,
            "the upload is longer than announced",
        );
    }
    Json(json!({ "complete": false, "offset": w.size })).into_response()
}

/// `unkvm doctor` lines.
pub fn doctor(cfg: &crate::config::Config, root: &Path) -> Vec<String> {
    let d = cfg.media.isodir.trim();
    if d.is_empty() {
        return vec!["off (no [media] isodir)".into()];
    }
    let mut v = vec![format!("isodir: {d}")];
    if cfg.hid.backend != crate::hid::HidBackendKind::Otg {
        v.push(
            "problem: virtual media needs hid.backend = \"otg\" (or, with a helper, runs on \
             the helper)"
                .into(),
        );
    }
    let p = root.join(d.trim_start_matches('/'));
    if !p.is_dir() {
        v.push(format!("{d} does not exist yet (unkvm makes it at start)"));
        return v;
    }
    match store::list(&p) {
        Ok((i, part)) => v.push(format!(
            "{} images, {} unfinished uploads",
            i.len(),
            part.len()
        )),
        Err(e) => v.push(format!("problem: cannot read {d}: {e}")),
    }
    if let Ok((free, total)) = store::space(&p) {
        v.push(format!("free space: {} of {} MiB", free / MIB, total / MIB));
    }
    if crate::state::fs_readonly(&p.join("x")) {
        v.push("read-only file system: images can be inserted, not uploaded or deleted".into());
    }
    let modules = root.join("sys/module/usb_f_mass_storage");
    if !modules.exists() {
        v.push(
            "usb_f_mass_storage is not loaded now (it loads when the gadget is built; a \
             kernel without it leaves the drive out)"
                .into(),
        );
    }
    v
}
