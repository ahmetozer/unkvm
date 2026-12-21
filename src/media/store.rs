// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The image directory (`[media] isodir`): names, listing, opening, free space. Only regular
//! files directly inside the directory are ever listed, opened, written or removed; every open
//! is `O_NOFOLLOW`, and a name can hold no `/`, so no path leaves the directory.

use serde::Serialize;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// Image extensions (case-insensitive).
pub const EXTENSIONS: [&str; 2] = ["iso", "img"];
/// Longest name: 255 (the file system's limit) minus the dot and `.meta` of the upload record
/// ([`meta_name`]); the `.part` of an upload in progress fits too.
pub const MAX_NAME: usize = 249;
/// The suffix of an upload in progress.
pub const PART: &str = ".part";

/// Whether `name` may be an image's name: `[A-Za-z0-9._-]`, no leading dot, at most
/// [`MAX_NAME`] bytes, ending in `.iso` or `.img`. The error says why not.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_NAME {
        return Err(format!("the name must be 1 to {MAX_NAME} characters"));
    }
    if name.starts_with('.') {
        return Err("the name must not start with a dot".into());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
    {
        return Err("the name may only hold letters, digits, '.', '_' and '-'".into());
    }
    let ext = name.rsplit_once('.').map(|x| x.1.to_ascii_lowercase());
    if !ext.is_some_and(|e| EXTENSIONS.contains(&e.as_str())) {
        return Err("the name must end in .iso or .img".into());
    }
    Ok(())
}

/// One file in the directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub name: String,
    /// Bytes.
    pub size: u64,
    /// Last change, Unix seconds.
    pub mtime: i64,
}

/// The images and the uploads in progress (`<name>.part`, listed under the image's name),
/// sorted by name. Symlinks, directories and other names are left out.
pub fn list(dir: &Path) -> io::Result<(Vec<Entry>, Vec<Entry>)> {
    let (mut images, mut partial) = (Vec::new(), Vec::new());
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let Ok(name) = e.file_name().into_string() else {
            continue;
        };
        // `DirEntry::metadata` does not follow symlinks.
        let Ok(md) = e.metadata() else { continue };
        if !md.file_type().is_file() {
            continue;
        }
        let (image, list) = match name.strip_suffix(PART) {
            Some(n) => (n.to_string(), &mut partial),
            None => (name, &mut images),
        };
        if check_name(&image).is_err() {
            continue;
        }
        list.push(Entry {
            name: image,
            size: md.len(),
            mtime: md.mtime(),
        });
    }
    images.sort_by(|a, b| a.name.cmp(&b.name));
    partial.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((images, partial))
}

fn not_regular(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{name} is not a regular file"),
    )
}

/// Map `ELOOP` (the name is a symlink, refused by `O_NOFOLLOW`) to a clear error.
fn nofollow_err(e: io::Error, name: &str) -> io::Error {
    if e.raw_os_error() == Some(libc::ELOOP) {
        not_regular(name)
    } else {
        e
    }
}

/// Open the image `name` (checked) in `dir` for reading: no symlink, a regular file with no
/// other hard link (a link could make a file from elsewhere look like one of `dir`).
pub fn open_image(dir: &Path, name: &str) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(dir.join(name))
        .map_err(|e| nofollow_err(e, name))?;
    let md = f.metadata()?;
    if !md.file_type().is_file() {
        return Err(not_regular(name));
    }
    if md.nlink() > 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} has other hard links; only plain files are inserted"),
        ));
    }
    Ok(f)
}

/// Open the upload `<name>.part` for writing: no symlink, a regular file. `fresh` creates it
/// (or empties it); otherwise it must exist (`NotFound`).
pub fn open_part(dir: &Path, name: &str, fresh: bool) -> io::Result<File> {
    let part = format!("{name}{PART}");
    let f = OpenOptions::new()
        .write(true)
        .create(fresh)
        .truncate(false)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(dir.join(&part))
        .map_err(|e| nofollow_err(e, &part))?;
    if !f.metadata()?.file_type().is_file() {
        return Err(not_regular(&part));
    }
    if fresh {
        f.set_len(0)?;
    }
    // Writes continue at the end of what is there.
    let mut f = f;
    io::Seek::seek(&mut f, io::SeekFrom::End(0))?;
    Ok(f)
}

/// The record of an upload, `.<name>.meta` beside the image: hidden (never listed, never a
/// valid image name), kept with the finished image so a later upload of the same name can tell
/// whether it is the same file.
pub fn meta_name(name: &str) -> String {
    format!(".{name}.meta")
}

/// What the uploader declared when the upload began.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Meta {
    /// The image's size, bytes.
    pub total: u64,
    /// The client's fingerprint of the file (opaque); `None` when it gave none.
    pub fingerprint: Option<String>,
}

/// Whether a client fingerprint is acceptable: 1 to 128 of `[A-Za-z0-9._:-]`.
pub fn fingerprint_ok(f: &str) -> bool {
    !f.is_empty()
        && f.len() <= 128
        && f.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

/// The upload record of `name`; `None` when there is none or it cannot be read.
pub fn read_meta(dir: &Path, name: &str) -> Option<Meta> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(dir.join(meta_name(name)))
        .ok()?;
    if !f.metadata().ok()?.file_type().is_file() {
        return None;
    }
    serde_json::from_reader(io::Read::take(f, 4096)).ok()
}

/// Write the upload record of `name` (replacing it).
pub fn write_meta(dir: &Path, name: &str, m: &Meta) -> io::Result<()> {
    let p = dir.join(meta_name(name));
    remove_regular(&p)?;
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&p)?;
    io::Write::write_all(&mut f, serde_json::to_string(m)?.as_bytes())
}

/// Remove `p` when it is a regular file; nothing when it is missing. Never follows a symlink;
/// a symlink or directory there is an error.
pub fn remove_regular(p: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(p) {
        Ok(md) if md.file_type().is_file() => std::fs::remove_file(p).map(|()| true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a regular file",
                p.file_name().unwrap_or_default().to_string_lossy()
            ),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Remove unfinished uploads not written for `max_age`, with their records, except those in
/// `busy`. Returns the names removed.
pub fn expire_parts(
    dir: &Path,
    max_age: std::time::Duration,
    busy: &std::collections::HashSet<String>,
) -> Vec<String> {
    let Ok((_, partial)) = list(dir) else {
        return Vec::new();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut gone = Vec::new();
    for p in partial {
        if busy.contains(&p.name) || now - p.mtime < max_age.as_secs() as i64 {
            continue;
        }
        if remove_regular(&dir.join(format!("{}{PART}", p.name))).unwrap_or(false) {
            if !exists(dir, &p.name) {
                let _ = remove_regular(&dir.join(meta_name(&p.name)));
            }
            gone.push(p.name);
        }
    }
    gone
}

/// Bytes the unfinished uploads other than `except` still need to complete (their declared
/// total minus what they have): space already promised.
pub fn reserved(dir: &Path, except: Option<&str>) -> u64 {
    let Ok((_, partial)) = list(dir) else {
        return 0;
    };
    partial
        .iter()
        .filter(|p| Some(p.name.as_str()) != except)
        .filter_map(|p| Some(read_meta(dir, &p.name)?.total.saturating_sub(p.size)))
        .sum()
}

/// Rename `from` to `to` in `dir`, failing with `AlreadyExists` when `to` exists:
/// `renameat2(RENAME_NOREPLACE)`, or a check and `rename` where the kernel or file system does
/// not have it.
pub fn rename_noreplace(dir: &Path, from: &str, to: &str) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |n: &str| {
        std::ffi::CString::new(dir.join(n).as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    };
    let (a, b) = (c(from)?, c(to)?);
    const RENAME_NOREPLACE: libc::c_uint = 1;
    // SAFETY: valid C strings; AT_FDCWD with absolute paths.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EEXIST) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{to} exists"),
        )),
        Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::EOPNOTSUPP) => {
            if exists(dir, to) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{to} exists"),
                ));
            }
            std::fs::rename(dir.join(from), dir.join(to))
        }
        _ => Err(e),
    }
}

/// Whether something (anything, a symlink too) has this name in `dir`.
pub fn exists(dir: &Path, name: &str) -> bool {
    std::fs::symlink_metadata(dir.join(name)).is_ok()
}

/// Size of the upload `<name>.part`, `None` when there is none (or it is not a regular file).
pub fn part_size(dir: &Path, name: &str) -> Option<u64> {
    let md = std::fs::symlink_metadata(dir.join(format!("{name}{PART}"))).ok()?;
    md.file_type().is_file().then_some(md.len())
}

/// Size of the image `name`, `None` when there is none (or it is not a regular file).
pub fn image_size(dir: &Path, name: &str) -> Option<u64> {
    let md = std::fs::symlink_metadata(dir.join(name)).ok()?;
    md.file_type().is_file().then_some(md.len())
}

/// `(free for unprivileged users, total)` bytes of the file system holding `dir` (`statvfs`).
// The field types differ between targets (u32 on some 32-bit ones).
#[allow(clippy::unnecessary_cast)]
pub fn space(dir: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `c` is a valid C string; `st` is plain data written by statvfs.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let frsize = st.f_frsize as u64;
    Ok((
        (st.f_bavail as u64).saturating_mul(frsize),
        (st.f_blocks as u64).saturating_mul(frsize),
    ))
}
