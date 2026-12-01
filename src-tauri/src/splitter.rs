//! The split itself, kept free of Tauri so it can be tested on its own.
//!
//! Layout written (the Switch "split file" convention read by Atmosphère, DBI, Tinfoil, Awoo…):
//!
//! ```text
//! <dest>/Game.nsp/        <- a folder named exactly like the file, archive bit set
//!                 00      <- 0xFFFF0000 bytes (4 GiB − 64 KiB)
//!                 01
//!                 02      <- the remainder
//! ```

use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::archive::{self, ArchiveStatus};

/// 4 GiB minus 64 KiB. The size every Switch tool uses: it sits under the FAT32 limit
/// (4 GiB − 1 byte) and keeps each part aligned to 64 KiB.
pub const PART_SIZE: u64 = 0xFFFF_0000;
const BUF: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Split,
    Verify,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Outcome {
    pub out_dir: PathBuf,
    pub parts: u32,
    pub size: u64,
    pub sha256: String,
    /// `None` when the read-back check was switched off.
    pub verified: Option<bool>,
    pub archive: ArchiveStatus,
}

pub fn part_count(size: u64) -> u32 {
    size.div_ceil(PART_SIZE).max(1) as u32
}

pub fn part_name(i: u32) -> String {
    format!("{i:02}")
}

pub enum Failure {
    Cancelled,
    Error(String),
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Failure::Error(e.to_string())
    }
}

/// Split `src` into `dest_dir/<file name>/00, 01, …`.
///
/// `report(stage, bytes_done, bytes_total, part_index)` is called after every buffer.
/// If anything fails or `cancel` is raised, the half-written folder is removed (it is
/// only ever one we created: we refuse to start when the name is already taken).
pub fn split(
    src: &Path,
    dest_dir: &Path,
    verify: bool,
    cancel: &AtomicBool,
    mut report: impl FnMut(Stage, u64, u64, u32),
) -> Result<Outcome, Failure> {
    let size = fs::metadata(src)
        .map_err(|e| Failure::Error(format!("Can't read the file: {e}")))?
        .len();
    let name = src
        .file_name()
        .ok_or_else(|| Failure::Error("That path has no file name.".into()))?;
    if !dest_dir.is_dir() {
        return Err(Failure::Error("The destination folder doesn't exist any more.".into()));
    }
    let out = dest_dir.join(name);
    if out.exists() {
        return Err(Failure::Error(format!(
            "There's already something called “{}” in that folder. Move it away or pick another folder.",
            name.to_string_lossy()
        )));
    }

    fs::create_dir(&out).map_err(|e| Failure::Error(format!("Can't create the folder: {e}")))?;
    let result = write_parts(src, &out, size, verify, cancel, &mut report);
    if result.is_err() {
        let _ = fs::remove_dir_all(&out);
    }
    result
}

fn write_parts(
    src: &Path,
    out: &Path,
    size: u64,
    verify: bool,
    cancel: &AtomicBool,
    report: &mut impl FnMut(Stage, u64, u64, u32),
) -> Result<Outcome, Failure> {
    let parts = part_count(size);
    let mut input = File::open(src)?;
    let mut buf = vec![0u8; BUF];
    let mut hasher = Sha256::new();
    let mut done: u64 = 0;

    for i in 0..parts {
        let path = out.join(part_name(i));
        let mut part = File::create(&path)?;
        let mut left = PART_SIZE.min(size - done);
        while left > 0 {
            if cancel.load(Ordering::Relaxed) {
                return Err(Failure::Cancelled);
            }
            let want = (left as usize).min(BUF);
            let n = input.read(&mut buf[..want])?;
            if n == 0 {
                return Err(Failure::Error("The file got shorter while it was being read.".into()));
            }
            part.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            left -= n as u64;
            done += n as u64;
            report(Stage::Split, done, size, i);
        }
        // Make sure the bytes are on the card, not just in the OS cache, before the next part.
        part.sync_all()?;
        drop_cache(&part);
    }
    let sha256 = hex(&hasher.finalize());

    let archive = archive::set_archive_bit(out);

    let verified = if verify {
        Some(read_back(out, parts, size, &sha256, cancel, report)?)
    } else {
        None
    };

    Ok(Outcome { out_dir: out.to_path_buf(), parts, size, sha256, verified, archive })
}

/// Hash the parts as they are on disk and compare with the hash of the source.
fn read_back(
    out: &Path,
    parts: u32,
    size: u64,
    expected: &str,
    cancel: &AtomicBool,
    report: &mut impl FnMut(Stage, u64, u64, u32),
) -> Result<bool, Failure> {
    let mut buf = vec![0u8; BUF];
    let mut hasher = Sha256::new();
    let mut done = 0u64;
    for i in 0..parts {
        let path = out.join(part_name(i));
        let want = PART_SIZE.min(size - done);
        if fs::metadata(&path)?.len() != want {
            return Ok(false);
        }
        let mut f = File::open(&path)?;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Failure::Cancelled);
            }
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            done += n as u64;
            report(Stage::Verify, done, size, i);
        }
    }
    Ok(done == size && hex(&hasher.finalize()) == expected)
}

/// On Linux, evict the part from the page cache so the read-back check really reads the card.
#[cfg(target_os = "linux")]
fn drop_cache(f: &File) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}
#[cfg(not(target_os = "linux"))]
fn drop_cache(_f: &File) {}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_parts() {
        assert_eq!(part_count(0), 1);
        assert_eq!(part_count(1), 1);
        assert_eq!(part_count(PART_SIZE), 1);
        assert_eq!(part_count(PART_SIZE + 1), 2);
        assert_eq!(part_count(PART_SIZE * 3), 3);
        assert_eq!(part_name(0), "00");
        assert_eq!(part_name(12), "12");
    }

    #[test]
    fn refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.nsp");
        fs::write(&src, b"hello").unwrap();
        // dest == the file's own folder, so the output name is taken by the source itself
        let r = split(&src, dir.path(), true, &AtomicBool::new(false), |_, _, _, _| {});
        assert!(matches!(r, Err(Failure::Error(_))));
        assert_eq!(fs::read(&src).unwrap(), b"hello");
    }

    #[test]
    fn small_file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("game.nsp");
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
        fs::write(&src, &data).unwrap();
        let dest = dir.path().join("sd");
        fs::create_dir(&dest).unwrap();
        let o = match split(&src, &dest, true, &AtomicBool::new(false), |_, _, _, _| {}) {
            Ok(o) => o,
            Err(Failure::Error(e)) => panic!("{e}"),
            Err(Failure::Cancelled) => panic!("cancelled"),
        };
        assert_eq!(o.parts, 1);
        assert_eq!(o.verified, Some(true));
        assert_eq!(fs::read(dest.join("game.nsp").join("00")).unwrap(), data);
        assert_eq!(o.sha256, hex(&Sha256::digest(&data)));
    }

    #[test]
    fn cancel_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("game.nsp");
        fs::write(&src, vec![1u8; 20 * 1024 * 1024]).unwrap();
        let dest = dir.path().join("sd");
        fs::create_dir(&dest).unwrap();
        let cancel = AtomicBool::new(false);
        let r = split(&src, &dest, false, &cancel, |_, done, _, _| {
            if done >= BUF as u64 {
                cancel.store(true, Ordering::Relaxed)
            }
        });
        assert!(matches!(r, Err(Failure::Cancelled)));
        assert!(!dest.join("game.nsp").exists());
    }
    /// End-to-end on a real FAT32 volume. Run with:
    /// BUNKATSU_SRC=/big/file BUNKATSU_FAT_DIR=/media/card cargo test --release -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_fat_volume() {
        let src = PathBuf::from(std::env::var("BUNKATSU_SRC").unwrap());
        let dest = PathBuf::from(std::env::var("BUNKATSU_FAT_DIR").unwrap());
        let t = std::time::Instant::now();
        let o = match split(&src, &dest, true, &AtomicBool::new(false), |_, _, _, _| {}) {
            Ok(o) => o,
            Err(Failure::Error(e)) => panic!("{e}"),
            Err(Failure::Cancelled) => panic!("cancelled"),
        };
        println!("{o:#?}\ntook {:?}", t.elapsed());
        for d in crate::drives::candidates() {
            println!("drive: {} {} {} removable={} free={}", d.label, d.mount.display(), d.fs, d.removable, d.free);
        }
        assert_eq!(o.parts, part_count(fs::metadata(&src).unwrap().len()));
        assert_eq!(o.verified, Some(true));
        assert_eq!(o.archive.state, "set");
    }
}
