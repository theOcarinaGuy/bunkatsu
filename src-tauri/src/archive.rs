//! Setting the FAT "archive" attribute on the split folder.
//!
//! The Switch only treats a folder as one big file when this bit is set on it. It lives in
//! the FAT directory entry, so it can only really be set when the folder is ON the FAT32
//! card. Each OS exposes it differently.

use std::path::Path;

#[derive(Clone, Debug, serde::Serialize)]
pub struct ArchiveStatus {
    /// `set`, `not_fat` (destination isn't a FAT volume), `failed`, or `not_needed` (a single file).
    pub state: &'static str,
    pub message: String,
}

impl ArchiveStatus {
    fn set() -> Self {
        Self { state: "set", message: "Archive bit set on the folder.".into() }
    }
    /// A single file (copied whole) needs no archive bit: only a folder of parts does.
    pub fn not_needed() -> Self {
        Self { state: "not_needed", message: "One file, not a folder of parts, so it needs no archive bit.".into() }
    }
    fn not_fat() -> Self {
        Self {
            state: "not_fat",
            message: "This folder isn't on a FAT32 drive, so the archive bit couldn't be set. \
                      After you copy the folder to the SD card, set it there (Hekate: Tools → \
                      Arch bit · RCM · Touch · Partitions → Fix Archive bit)."
                .into(),
        }
    }
    fn failed(why: impl std::fmt::Display) -> Self {
        Self {
            state: "failed",
            message: format!(
                "Couldn't set the archive bit ({why}). Set it on the console with Hekate: \
                 Tools → Arch bit · RCM · Touch · Partitions → Fix Archive bit."
            ),
        }
    }
}

#[allow(dead_code)]
const FAT_ATTR_ARCHIVE: u32 = 0x20;

#[cfg(target_os = "linux")]
pub fn set_archive_bit(dir: &Path) -> ArchiveStatus {
    use std::os::unix::io::AsRawFd;
    // From <linux/msdos_fs.h>: _IOR('r', 0x10, __u32) and _IOW('r', 0x11, __u32)
    const FAT_IOCTL_GET_ATTRIBUTES: u32 = 0x8004_7210;
    const FAT_IOCTL_SET_ATTRIBUTES: u32 = 0x4004_7211;

    let f = match std::fs::File::open(dir) {
        Ok(f) => f,
        Err(e) => return ArchiveStatus::failed(e),
    };
    let fd = f.as_raw_fd();
    let mut attr: u32 = 0;
    if unsafe { libc::ioctl(fd, FAT_IOCTL_GET_ATTRIBUTES as _, &mut attr) } != 0 {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::ENOTTY) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP) => ArchiveStatus::not_fat(),
            _ => ArchiveStatus::failed(e),
        };
    }
    attr |= FAT_ATTR_ARCHIVE;
    if unsafe { libc::ioctl(fd, FAT_IOCTL_SET_ATTRIBUTES as _, &attr) } != 0 {
        return ArchiveStatus::failed(std::io::Error::last_os_error());
    }
    ArchiveStatus::set()
}

#[cfg(target_os = "macos")]
pub fn set_archive_bit(dir: &Path) -> ArchiveStatus {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    // macOS maps the FAT archive attribute to the SF_ARCHIVED file flag on msdos volumes.
    const SF_ARCHIVED: u32 = 0x0001_0000;

    let c = match CString::new(dir.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(e) => return ArchiveStatus::failed(e),
    };
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut sfs) } != 0 {
        return ArchiveStatus::failed(std::io::Error::last_os_error());
    }
    let fstype = unsafe { CStr::from_ptr(sfs.f_fstypename.as_ptr()) }.to_string_lossy();
    if fstype != "msdos" {
        return ArchiveStatus::not_fat();
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(c.as_ptr(), &mut st) } != 0 {
        return ArchiveStatus::failed(std::io::Error::last_os_error());
    }
    if unsafe { libc::chflags(c.as_ptr(), (st.st_flags | SF_ARCHIVED) as _) } != 0 {
        return ArchiveStatus::failed(std::io::Error::last_os_error());
    }
    ArchiveStatus::set()
}

#[cfg(windows)]
pub fn set_archive_bit(dir: &Path) -> ArchiveStatus {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileAttributesW, GetVolumeInformationW, GetVolumePathNameW, SetFileAttributesW,
        FILE_ATTRIBUTE_ARCHIVE, INVALID_FILE_ATTRIBUTES,
    };
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();

    // Only meaningful on FAT: on NTFS the bit is lost when the folder is copied.
    let mut root = [0u16; 261];
    let mut fs_name = [0u16; 64];
    let on_fat = unsafe {
        GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
            && GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs_name.as_mut_ptr(),
                fs_name.len() as u32,
            ) != 0
    } && {
        let end = fs_name.iter().position(|&c| c == 0).unwrap_or(fs_name.len());
        String::from_utf16_lossy(&fs_name[..end]).to_ascii_uppercase().starts_with("FAT")
    };

    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return ArchiveStatus::failed(std::io::Error::last_os_error());
    }
    if unsafe { SetFileAttributesW(wide.as_ptr(), attrs | FILE_ATTRIBUTE_ARCHIVE) } == 0 {
        return ArchiveStatus::failed(std::io::Error::last_os_error());
    }
    if on_fat { ArchiveStatus::set() } else { ArchiveStatus::not_fat() }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn set_archive_bit(_dir: &Path) -> ArchiveStatus {
    let _ = FAT_ATTR_ARCHIVE;
    ArchiveStatus::failed("not supported on this system")
}
