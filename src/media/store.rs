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
/// Longest name: 255 (the file system's limit) minus the `.part` of an upload in progress.
pub const MAX_NAME: usize = 250;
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

/// Open the image `name` (checked) in `dir` for reading: no symlink, a regular file.
pub fn open_image(dir: &Path, name: &str) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(dir.join(name))
        .map_err(|e| nofollow_err(e, name))?;
    if !f.metadata()?.file_type().is_file() {
        return Err(not_regular(name));
    }
    Ok(f)
}

/// Open (create) the upload `<name>.part` for writing: no symlink, a regular file. `fresh`
/// truncates it.
pub fn open_part(dir: &Path, name: &str, fresh: bool) -> io::Result<File> {
    let part = format!("{name}{PART}");
    let f = OpenOptions::new()
        .write(true)
        .create(true)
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
