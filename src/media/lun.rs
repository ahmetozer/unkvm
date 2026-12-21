// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The virtual drive's LUN in configfs (`functions/mass_storage.usb0/lun.0`): insert, eject,
//! mode. Plain attribute writes; the kernel's rules (usb_f_mass_storage, `storage_common.c`):
//!
//! - `file`: the backing file's path, opened by the kernel. An empty write (a newline) closes
//!   it; `EBUSY` while the host has locked the medium (SCSI PREVENT MEDIUM REMOVAL).
//! - `forced_eject` (newer kernels): closes the file even when the host locked it.
//! - `cdrom`, `ro`: `EBUSY` while a file is open, so a mode switch is eject, set, insert.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// How the image is shown to the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// A CD-ROM drive (2048-byte sectors): ISO 9660 / UDF images, Windows installers.
    #[default]
    Cd,
    /// A removable disk (512-byte sectors): hybrid ISOs (most Linux installers) and `.img` disk
    /// images.
    Flash,
}

/// How attributes are written; tests replace it to emulate the kernel's refusals.
pub type WriteFn = Arc<dyn Fn(&Path, &[u8]) -> io::Result<()> + Send + Sync>;

/// Why a LUN operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LunError {
    /// The kernel said `EBUSY`: the host holds the medium, or (cdrom/ro) a file is attached.
    Busy(String),
    Failed(String),
}

impl std::fmt::Display for LunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LunError::Busy(m) | LunError::Failed(m) => f.write_str(m),
        }
    }
}

/// What the target was told when its OS holds the medium.
pub const LOCKED: &str = "the target has locked the virtual drive (its operating system is \
using the medium); eject or unmount it on the target first";

#[derive(Clone)]
pub struct Lun {
    dir: PathBuf,
    write: WriteFn,
}

impl std::fmt::Debug for Lun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lun").field("dir", &self.dir).finish()
    }
}

impl Lun {
    pub fn new(dir: PathBuf) -> Self {
        Self::with_writer(dir, Arc::new(|p, v| std::fs::write(p, v)))
    }

    pub fn with_writer(dir: PathBuf, write: WriteFn) -> Self {
        Self { dir, write }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn read(&self, attr: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join(attr))
            .ok()
            .map(|s| s.trim_end_matches(['\n', '\0']).trim().to_string())
    }

    /// The attached file, `None` when the drive is empty.
    pub fn file(&self) -> Option<PathBuf> {
        self.read("file")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }

    /// The mode the drive is in now (`cdrom`).
    pub fn mode(&self) -> Mode {
        match self.read("cdrom").as_deref() {
            Some("0") => Mode::Flash,
            _ => Mode::Cd,
        }
    }

    fn set(&self, attr: &str, v: &[u8], busy: &str) -> Result<(), LunError> {
        let p = self.dir.join(attr);
        (self.write)(&p, v).map_err(|e| {
            if e.raw_os_error() == Some(libc::EBUSY) {
                LunError::Busy(busy.to_string())
            } else {
                LunError::Failed(format!("writing {}: {e}", p.display()))
            }
        })
    }

    /// Take the image out. Nothing to do when the drive is empty.
    pub fn eject(&self) -> Result<(), LunError> {
        if self.file().is_none() {
            return Ok(());
        }
        if self.dir.join("forced_eject").exists() {
            self.set("forced_eject", b"1", LOCKED)?;
        } else {
            self.set("file", b"\n", LOCKED)?;
        }
        if self.file().is_some() {
            return Err(LunError::Busy(LOCKED.into()));
        }
        Ok(())
    }

    /// Attach `path` in `mode`, after taking out what is in the drive (`cdrom` and `ro` can only
    /// change while it is empty). Always read-only.
    pub fn insert(&self, path: &Path, mode: Mode) -> Result<(), LunError> {
        self.eject()?;
        let attached = "the drive still holds an image";
        let cd = mode == Mode::Cd;
        self.set("cdrom", if cd { b"1" } else { b"0" }, attached)?;
        self.set("ro", b"1", attached)?;
        if self.dir.join("inquiry_string").exists() {
            self.set(
                "inquiry_string",
                crate::hid::otg::gadget::media_inquiry(cd).as_bytes(),
                attached,
            )?;
        }
        use std::os::unix::ffi::OsStrExt;
        self.set("file", path.as_os_str().as_bytes(), LOCKED)
    }
}
