//! Finding SD cards / USB sticks to offer as destinations, and describing any chosen folder.

use std::path::{Path, PathBuf};
use sysinfo::{DiskRefreshKind, Disks};

#[derive(Debug, serde::Serialize)]
pub struct Drive {
    pub label: String,
    pub mount: PathBuf,
    /// Normalised: "FAT32", "exFAT", "NTFS", "ext4", "APFS"…
    pub fs: String,
    pub fat: bool,
    pub removable: bool,
    pub total: u64,
    pub free: u64,
}

fn normalise_fs(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "vfat" | "msdos" | "fat32" | "fat" | "fat16" | "fat12" => "FAT32".into(),
        "exfat" => "exFAT".into(),
        "ntfs" | "ntfs3" | "fuseblk" => "NTFS".into(),
        "apfs" => "APFS".into(),
        "hfs" => "HFS+".into(),
        other => other.to_string(),
    }
}

fn label_for(name: &str, mount: &Path) -> String {
    let base = mount
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Windows gives the volume label as the name; elsewhere the name is a device like /dev/sdb1.
    if cfg!(windows) {
        let m = mount.to_string_lossy().trim_end_matches('\\').to_string();
        if name.is_empty() { m } else { format!("{name} ({m})") }
    } else if base.is_empty() {
        mount.to_string_lossy().into_owned()
    } else {
        base
    }
}

/// Mounts nobody would pick as a destination.
fn is_noise(mount: &Path) -> bool {
    let m = mount.to_string_lossy();
    ["/snap", "/boot", "/var/", "/run/user", "/System/Volumes", "/private/var", "/dev", "/proc", "/sys"]
        .iter()
        .any(|p| m.starts_with(p))
}

/// Network and virtual filesystems: never a card, and asking them for their size can hang for as
/// long as the network does (sshfs, SMB, NFS, gvfs, rclone…).
fn is_remote_or_virtual(fs: &str) -> bool {
    let f = fs.to_ascii_lowercase();
    if let Some(kind) = f.strip_prefix("fuse.") {
        // FUSE drivers for real disks are fine; everything else under FUSE is not a card
        return !(kind.contains("exfat") || kind.contains("ntfs") || kind.contains("fat"));
    }
    matches!(
        f.as_str(),
        "cifs" | "smb3" | "smbfs" | "nfs" | "nfs4" | "afpfs" | "webdav" | "davfs" | "9p" | "sshfs" | "overlay" | "autofs" | "fusectl"
    )
}

fn all() -> Vec<Drive> {
    // list the mounts without touching them, then ask only the local ones for their size
    let mut disks = Disks::new_with_refreshed_list_specifics(DiskRefreshKind::nothing());
    for d in disks.list_mut() {
        if !is_noise(d.mount_point()) && !is_remote_or_virtual(&d.file_system().to_string_lossy()) {
            d.refresh_specifics(DiskRefreshKind::nothing().with_storage());
        }
    }
    disks
        .list()
        .iter()
        .filter(|d| d.total_space() > 0 && !is_noise(d.mount_point()) && !is_remote_or_virtual(&d.file_system().to_string_lossy()))
        .map(|d| {
            let fs = normalise_fs(&d.file_system().to_string_lossy());
            Drive {
                label: label_for(&d.name().to_string_lossy(), d.mount_point()),
                mount: d.mount_point().to_path_buf(),
                fat: fs == "FAT32",
                fs,
                removable: d.is_removable(),
                total: d.total_space(),
                free: d.available_space(),
            }
        })
        .collect()
}

/// Removable drives plus anything formatted FAT/exFAT (built-in card readers often don't
/// report themselves as removable). Removable and FAT32 first.
pub fn candidates() -> Vec<Drive> {
    let mut v: Vec<Drive> = all()
        .into_iter()
        .filter(|d| d.removable || d.fat || d.fs == "exFAT")
        .collect();
    v.sort_by_key(|d| (!d.fat, !d.removable, d.label.to_lowercase()));
    v.dedup_by(|a, b| a.mount == b.mount);
    v
}

/// The drive holding `path` (longest matching mount point).
pub fn drive_of(path: &Path) -> Option<Drive> {
    let p = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    all()
        .into_iter()
        .filter(|d| p.starts_with(&d.mount))
        .max_by_key(|d| d.mount.as_os_str().len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_network_mounts_alone() {
        for fs in ["fuse.sshfs", "fuse.gvfsd-fuse", "fuse.rclone", "cifs", "nfs4", "smbfs"] {
            assert!(is_remote_or_virtual(fs), "{fs}");
        }
        for fs in ["vfat", "exfat", "fuseblk", "fuse.exfat", "ntfs3", "ext4", "msdos", "apfs"] {
            assert!(!is_remote_or_virtual(fs), "{fs}");
        }
    }

    #[test]
    fn lists_local_drives_quickly() {
        let t = std::time::Instant::now();
        let d = all();
        println!("{} drives in {:?}: {:?}", d.len(), t.elapsed(), d.iter().map(|x| (&x.mount, &x.fs)).collect::<Vec<_>>());
        assert!(d.iter().all(|x| !x.mount.starts_with("/mnt/library")));
    }
}
