//! A game dumped as folders: `exefs/` (its code: `main`, `main.npdm`…) and `romfs/` (its files),
//! as nxdumptool and the like write them. nx2-flow runs such a game from a game folder in
//! `nx2-flow/games/`: `<folder>/exefs/` plus either one `romfs.bin` image or a `romfs/` folder.
//!
//! Two ways onto the card:
//!
//! - **Pack** (the default): the `romfs/` folder is packed into one `romfs.bin` (see [`crate::romfs`])
//!   on the computer, then written to the card like any big file: in parts of 4 GB
//!   (`romfs.bin/00, 01…`) when it is bigger, each part checked. nx2-flow serves a `romfs.bin` as
//!   the game's whole RomFS, which a game of many thousands of files needs to start with all of them.
//! - **As it is**: `romfs/` is copied file by file. No image to build, but a game of 250,000 small
//!   files takes far longer to write, and nx2-flow lays them over the title's files one by one.
//!
//! The game's title id comes from `exefs/main.npdm` (nx2-flow reads it from there too).

use crate::{romfs, splitter, unpack};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

#[derive(Clone, Debug, serde::Serialize)]
pub struct DumpInfo {
    /// the folder holding exefs/ and romfs/
    pub root: PathBuf,
    pub title_id: String,
    /// the base game's id, for its name and cover
    pub base: String,
    /// the version folder's number, when the dump sits in one (131072…)
    pub version: Option<u32>,
    /// a name from the folders, until the game list says better
    pub folder_name: String,
    /// exefs/ files, or "exefs.nsp"
    pub exefs: Vec<String>,
    pub exefs_bytes: u64,
    /// "folder" (romfs/) or "image" (a romfs.bin already)
    pub romfs: &'static str,
    pub romfs_files: usize,
    pub romfs_bytes: u64,
    /// the size of romfs.bin once packed (or as it is)
    pub image_size: u64,
    /// the biggest single file in romfs/ (a FAT32 card takes none of 4 GB or more)
    pub biggest: u64,
    pub biggest_name: String,
}

fn is_root(dir: &Path) -> bool {
    let code = dir.join("exefs/main").is_file() && dir.join("exefs/main.npdm").is_file() || dir.join("exefs.nsp").is_file();
    let files = dir.join("romfs").is_dir() || dir.join("romfs.bin").is_file();
    code && files
}

/// How deep inside a chosen folder dumps are looked for ("MyDumps/Game/FEFW ROM/131072" is 3).
const DEPTH: usize = 4;

/// Every dumped game in a folder: the folder itself if it is one, else the dumps inside it, up to
/// [`DEPTH`] levels down. A dump's own exefs/ and romfs/ are never walked into (a big game has
/// tens of thousands of folders), nor hidden folders, and the walk gives up after enough folders.
pub fn find_roots(path: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if !path.is_dir() {
        return found;
    }
    let mut level = vec![path.to_path_buf()];
    let mut seen = 0usize;
    for _ in 0..=DEPTH {
        let mut next = Vec::new();
        for dir in level {
            if is_root(&dir) {
                found.push(dir);
                continue;
            }
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let name = e.file_name();
                let n = name.to_string_lossy();
                if n.starts_with('.') || n.eq_ignore_ascii_case("romfs") || n.eq_ignore_ascii_case("exefs") {
                    continue;
                }
                if e.file_type().is_ok_and(|t| t.is_dir()) || e.path().is_dir() {
                    next.push(e.path());
                    seen += 1;
                }
            }
            if seen > 5000 {
                break;
            }
        }
        if next.is_empty() || seen > 5000 {
            break;
        }
        level = next;
    }
    found.sort();
    found
}

/// The one dumped game for a path (see [`find_roots`]); `None` when there's none or several.
pub fn find_root(path: &Path) -> Option<PathBuf> {
    let mut all = find_roots(path);
    if all.len() == 1 { all.pop() } else { None }
}

/// The program id in a main.npdm (META header → ACI0 → program id).
pub fn npdm_program_id(npdm: &[u8]) -> Option<u64> {
    if npdm.get(..4)? != b"META" {
        return None;
    }
    let aci = u32::from_le_bytes(npdm.get(0x70..0x74)?.try_into().ok()?) as usize;
    if npdm.get(aci..aci + 4)? != b"ACI0" {
        return None;
    }
    Some(u64::from_le_bytes(npdm.get(aci + 0x10..aci + 0x18)?.try_into().ok()?))
}

/// main.npdm out of an exefs.nsp (a PFS0: a list of files, then their data).
fn npdm_in_pfs0(path: &Path) -> Option<Vec<u8>> {
    let mut f = File::open(path).ok()?;
    let mut h = [0u8; 16];
    f.read_exact(&mut h).ok()?;
    if &h[..4] != b"PFS0" {
        return None;
    }
    let n = u32::from_le_bytes(h[4..8].try_into().ok()?) as usize;
    let strings = u32::from_le_bytes(h[8..12].try_into().ok()?) as usize;
    if n > 4096 || strings > 1 << 20 {
        return None;
    }
    let mut table = vec![0u8; n * 0x18 + strings];
    f.read_exact(&mut table).ok()?;
    let data_at = 16 + table.len() as u64;
    for i in 0..n {
        let e = &table[i * 0x18..];
        let off = u64::from_le_bytes(e[0..8].try_into().ok()?);
        let size = u64::from_le_bytes(e[8..16].try_into().ok()?);
        let name_at = n * 0x18 + u32::from_le_bytes(e[16..20].try_into().ok()?) as usize;
        let name: Vec<u8> = table.get(name_at..)?.iter().take_while(|&&b| b != 0).copied().collect();
        if name == b"main.npdm" && size < 1 << 20 {
            let mut b = vec![0u8; size as usize];
            f.seek(SeekFrom::Start(data_at + off)).ok()?;
            f.read_exact(&mut b).ok()?;
            return Some(b);
        }
    }
    None
}

/// The game's name as the folders above the dump tell it: of the dump's folder and the three
/// above it, the one with the most real words once "ROM", "NS2", version numbers and the like are
/// left out ("Fire-Emblem-Fortunes-Weave-NS2/FEFW ROM/131072" gives "Fire Emblem Fortunes Weave").
pub fn name_hint(root: &Path) -> String {
    const NOISE: &[&str] = &[
        "rom", "roms", "dump", "dumps", "mydumps", "dumped", "ns", "ns1", "ns2", "nsw", "switch", "switch2", "nx", "exefs", "romfs",
        "game", "games", "base", "update", "us", "eu", "jp", "usa", "eur", "jpn", "home", "mnt", "media", "run", "downloads", "documents",
    ];
    let clean = |n: &str| -> Vec<String> {
        let mut out = String::new();
        let mut depth = 0;
        for c in n.chars() {
            match c {
                '[' | '(' => depth += 1,
                ']' | ')' => depth = (depth as i32 - 1).max(0) as usize,
                _ if depth == 0 => out.push(if c == '_' || c == '-' || c == '.' { ' ' } else { c }),
                _ => {}
            }
        }
        out.split_whitespace()
            .filter(|w| {
                let l = w.to_lowercase();
                !NOISE.contains(&l.as_str()) && !(l.starts_with('v') && l[1..].chars().all(|c| c.is_ascii_digit())) && !l.chars().all(|c| c.is_ascii_digit())
            })
            .map(String::from)
            .collect()
    };
    let mut best: Option<(usize, Vec<String>)> = None;
    for dir in root.ancestors().take(4) {
        let Some(n) = dir.file_name() else { break };
        let words = clean(&n.to_string_lossy());
        let score = words.iter().filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 2).count();
        if score > best.as_ref().map_or(0, |b| b.0) {
            best = Some((score, words));
        }
    }
    match best {
        Some((_, w)) => w.join(" "),
        None => root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
    }
}

/// A FAT-safe folder name: no characters FAT forbids, no trailing dots or spaces.
pub fn safe_name(s: &str) -> String {
    let t: String = s.chars().map(|c| if "<>:\"/\\|?*".contains(c) || (c as u32) < 32 { ' ' } else { c }).collect();
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    t.trim_end_matches(['.', ' ']).chars().take(120).collect()
}

/// What the dump is, without reading any file's contents but main.npdm.
pub fn inspect(path: &Path) -> Result<DumpInfo, String> {
    let root = find_root(path).ok_or("That folder isn't a dumped game (exefs/ with main and main.npdm, and romfs/).")?;
    let npdm = if root.join("exefs/main.npdm").is_file() {
        fs::read(root.join("exefs/main.npdm")).ok()
    } else {
        npdm_in_pfs0(&root.join("exefs.nsp"))
    };
    let id = npdm.as_deref().and_then(npdm_program_id).ok_or("Its main.npdm can't be read, so the game's title id isn't known.")?;
    let title_id = format!("{id:016X}");
    let base = format!("{:016X}", id & !0xFFF);
    let (exefs, exefs_bytes) = if root.join("exefs").is_dir() {
        let mut names = Vec::new();
        let mut bytes = 0;
        for e in fs::read_dir(root.join("exefs")).map_err(|e| e.to_string())?.flatten() {
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    names.push(e.file_name().to_string_lossy().into_owned());
                    bytes += m.len();
                }
            }
        }
        names.sort();
        (names, bytes)
    } else {
        (vec!["exefs.nsp".into()], fs::metadata(root.join("exefs.nsp")).map(|m| m.len()).unwrap_or(0))
    };
    let version = root.file_name().and_then(|n| n.to_str()).and_then(|n| n.parse::<u32>().ok());
    let folder_name = name_hint(&root);
    let (romfs, romfs_files, romfs_bytes, image_size, biggest, biggest_name) = if root.join("romfs").is_dir() {
        let plan = romfs::Plan::new(&root.join("romfs")).map_err(|e| e.to_string())?;
        let (b, bn) = plan.biggest().unwrap_or_default();
        ("folder", plan.file_count(), plan.data_bytes, plan.size, b, bn)
    } else {
        let s = fs::metadata(root.join("romfs.bin")).map(|m| m.len()).unwrap_or(0);
        ("image", 1, s, s, s, "romfs.bin".into())
    };
    Ok(DumpInfo { root, title_id, base, version, folder_name, exefs, exefs_bytes, romfs, romfs_files, romfs_bytes, image_size, biggest, biggest_name })
}

/* ---------- writing it to the card ---------- */

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// romfs/ packed into romfs.bin, written in parts
    Pack,
    /// romfs/ copied as it is, file by file
    Folder,
}

pub struct Job {
    pub root: PathBuf,
    /// the card's games folder (nx2-flow/games)
    pub games: PathBuf,
    /// the game folder's name on the card
    pub name: String,
    pub mode: Mode,
    /// where romfs.bin is packed (else next to the dump)
    pub work: Option<PathBuf>,
    pub keep: bool,
    pub verify: bool,
    /// whether the card is FAT32 (no file of 4 GB or more)
    pub fat: bool,
    pub free: Option<u64>,
    pub state_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Progress {
    /// "pack", "write", "check"
    pub stage: &'static str,
    pub step: u32,
    pub steps: u32,
    pub done: u64,
    pub total: u64,
    pub name: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Outcome {
    pub game_dir: PathBuf,
    pub mode: Mode,
    pub files: usize,
    pub bytes: u64,
    /// romfs.bin's parts on the card (1 = one file)
    pub parts: u32,
    /// every file was read back and matched
    pub verified: bool,
    /// the packed romfs.bin, kept on the computer
    pub kept_image: Option<PathBuf>,
    /// the packed image from an earlier run was used again
    pub reused_image: bool,
    pub archive: crate::archive::ArchiveStatus,
}

pub type Failure = splitter::Failure;

fn err(s: impl Into<String>) -> Failure {
    Failure::Error(s.into())
}

/// The stamp beside a finished romfs.bin: what it was packed from, so it is used again only for
/// the same files.
fn stamp(plan: &romfs::Plan) -> String {
    format!("romfs.bin from {} files, {} bytes of data, image {} bytes\n", plan.file_count(), plan.data_bytes, plan.size)
}

pub fn run(job: &Job, ctl: &splitter::Control, mut on: impl FnMut(Progress)) -> Result<Outcome, Failure> {
    let info = inspect(&job.root).map_err(err)?;
    let game_dir = job.games.join(&job.name);
    let image_src = job.root.join("romfs.bin");
    let packing = job.mode == Mode::Pack && info.romfs == "folder";
    if job.mode == Mode::Folder && info.romfs == "image" {
        return Err(err("This dump's files are already one romfs.bin, so it can only be copied as that."));
    }
    // a game folder holds romfs.bin or romfs/, never both
    let other = if job.mode == Mode::Pack { "romfs" } else { "romfs.bin" };
    if game_dir.join(other).exists() {
        return Err(err(format!(
            "“{}” on the card already has a {other} from the other way of copying. Delete that first (or choose that way again), so nx2-flow doesn't find both.",
            job.name
        )));
    }
    if job.fat && job.mode == Mode::Folder && info.biggest >= 0xFFFF_FFFF {
        return Err(err(format!(
            "{} is {:.1} GB, and a FAT32 card takes no file of 4 GB or more. Pack it into romfs.bin instead: that is written in parts.",
            info.biggest_name,
            info.biggest as f64 / 1e9
        )));
    }
    let needs = info.exefs_bytes + if job.mode == Mode::Pack { info.image_size } else { info.romfs_bytes + info.romfs_files as u64 * 16_384 };
    let there = dir_bytes(&game_dir);
    if let Some(free) = job.free {
        if free + there < needs {
            return Err(err(format!("Not enough space on the card: it needs {:.1} GB, there are {:.1} GB free.", needs as f64 / 1e9, free as f64 / 1e9)));
        }
    }
    let steps = if packing { 2 } else { 1 };
    let units = |n: u64| if job.verify { 2 * n } else { n };

    // 1. pack romfs/ into romfs.bin on the computer
    let mut work_dir = None;
    let mut reused_image = false;
    let image = if packing {
        let plan = romfs::Plan::new(&job.root.join("romfs")).map_err(|e| err(e.to_string()))?;
        let parent = job.work.clone().unwrap_or_else(|| job.root.parent().unwrap_or(&job.root).to_path_buf());
        let dir = unpack::own_folder(&parent, &job.name);
        let img = dir.join("romfs.bin");
        let ok = dir.join("romfs.bin.ok");
        if fs::read_to_string(&ok).ok().as_deref() == Some(stamp(&plan).as_str()) && fs::metadata(&img).is_ok_and(|m| m.len() == plan.size) {
            reused_image = true;
        } else {
            let free = crate::free_space_at(&parent);
            if let Some(f) = free {
                let had = fs::metadata(&img).map(|m| m.len()).unwrap_or(0);
                if f + had < plan.size + (64 << 20) {
                    return Err(err(format!(
                        "Not enough space to pack romfs.bin in {}: it needs {:.1} GB, there are {:.1} GB free. Choose another folder to pack it in.",
                        parent.display(),
                        plan.size as f64 / 1e9,
                        f as f64 / 1e9
                    )));
                }
            }
            fs::create_dir_all(&dir).map_err(|e| err(format!("Can't create the folder to pack in: {e}")))?;
            fs::write(dir.join(unpack::MARKER), b"Made by Bunkatsu to pack a game's romfs.bin. Safe to delete.\n")?;
            let _ = fs::remove_file(&ok);
            let packed = (|| -> Result<(), Failure> {
                let mut w = BufWriter::with_capacity(8 << 20, File::create(&img).map_err(|e| err(format!("Can't create romfs.bin: {e}")))?);
                let total = plan.size;
                plan.write(&mut w, &ctl.cancel, |done, name| {
                    on(Progress { stage: "pack", step: 1, steps, done, total, name: name.into() })
                })
                .map_err(|e| match e {
                    romfs::Failure::Cancelled => Failure::Cancelled,
                    romfs::Failure::Error(s) => err(s),
                })?;
                let f = w.into_inner().map_err(|e| err(e.to_string()))?;
                f.sync_all()?;
                Ok(())
            })();
            if let Err(e) = packed {
                let _ = fs::remove_file(&img);
                return Err(e);
            }
            fs::write(&ok, stamp(&plan))?;
        }
        work_dir = Some(dir);
        Some(img)
    } else if info.romfs == "image" {
        Some(image_src)
    } else {
        None
    };

    // 2. onto the card
    fs::create_dir_all(&game_dir).map_err(|e| err(format!("Can't create the game's folder on the card: {e}")))?;
    let step = steps;
    let mut done_units = 0u64;
    let mut all_checked = true;

    // its code: exefs/ (or exefs.nsp), each file whole and checked
    let code: Vec<(PathBuf, PathBuf)> = if job.root.join("exefs").is_dir() {
        fs::create_dir_all(game_dir.join("exefs"))?;
        info.exefs.iter().map(|n| (job.root.join("exefs").join(n), game_dir.join("exefs"))).collect()
    } else {
        vec![(job.root.join("exefs.nsp"), game_dir.clone())]
    };
    let image_size = image.as_ref().map_or(0, |i| fs::metadata(i).map(|m| m.len()).unwrap_or(0));
    let total_units = units(info.exefs_bytes) + if image.is_some() { units(image_size) } else { units(info.romfs_bytes) };
    let report = |stage: splitter::Stage, done: u64, name: &str, on: &mut dyn FnMut(Progress)| {
        let st = match stage {
            splitter::Stage::Split => "write",
            _ => "check",
        };
        on(Progress { stage: st, step, steps, done: done.min(total_units), total: total_units, name: name.into() });
    };
    for (src, dest) in &code {
        let size = fs::metadata(src)?.len();
        let name = src.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let base = done_units;
        let out = splitter::split(src, dest, &splitter::Options::whole(job.verify, None), ctl, |e| {
            if let splitter::Event::Progress { stage, done, .. } = e {
                report(stage, base + done, &name, &mut on);
            }
        })?;
        all_checked &= out.verified == Some(true);
        done_units += units(size);
    }

    // its files: romfs.bin (in parts when it is big), or romfs/ file by file
    let mut parts = 1;
    let mut archive = crate::archive::ArchiveStatus::not_needed();
    if let Some(img) = &image {
        let whole = image_size <= splitter::PART_SIZE;
        let opts = if whole { splitter::Options::whole(job.verify, None) } else { splitter::Options::new(job.verify, job.state_dir.clone()) };
        let base = done_units;
        let out = splitter::split(img, &game_dir, &opts, ctl, |e| {
            if let splitter::Event::Progress { stage, done, .. } = e {
                report(stage, base + done, "romfs.bin", &mut on);
            }
        })?;
        all_checked &= out.verified == Some(true);
        parts = out.parts;
        archive = out.archive;

    } else {
        let plan = romfs::Plan::new(&job.root.join("romfs")).map_err(|e| err(e.to_string()))?;
        let mut buf = vec![0u8; 4 << 20];
        let count = plan.file_count();
        for (k, (inner, src, size)) in plan.files().enumerate() {
            if ctl.cancel.load(Ordering::Relaxed) {
                return Err(Failure::Cancelled);
            }
            let dest = game_dir.join("romfs").join(&inner);
            let base = done_units;
            let label = format!("{inner} ({} of {count})", k + 1);
            let checked = copy_checked(src, &dest, size, job.verify && !ctl.skip_check.load(Ordering::Relaxed), &mut buf, ctl, |stage, n| {
                report(stage, base + n, &label, &mut on)
            })?;
            all_checked &= checked;
            done_units += units(size);
        }
    }
    report(splitter::Stage::Verify, total_units, "", &mut on);

    // 3. the packed image: deleted, unless it is to be kept
    let mut kept_image = None;
    if let Some(dir) = work_dir {
        if job.keep {
            kept_image = Some(dir.join("romfs.bin"));
        } else {
            let _ = unpack::remove(&dir);
        }
    }
    Ok(Outcome {
        game_dir,
        mode: job.mode,
        files: if job.mode == Mode::Pack { info.exefs.len() + 1 } else { info.exefs.len() + info.romfs_files },
        bytes: info.exefs_bytes + if image.is_some() { image_size } else { info.romfs_bytes },
        parts,
        verified: job.verify && all_checked,
        kept_image,
        reused_image,
        archive,
    })
}

fn dir_bytes(dir: &Path) -> u64 {
    let mut n = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            match e.metadata() {
                Ok(m) if m.is_dir() => stack.push(e.path()),
                Ok(m) => n += m.len(),
                Err(_) => {}
            }
        }
    }
    n
}

fn sha_file(path: &Path, buf: &mut [u8]) -> io::Result<[u8; 32]> {
    let mut f = File::open(path)?;
    splitter::drop_cache(&f);
    let mut h = Sha256::new();
    loop {
        let n = f.read(buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

/// Copy one file, then read it back from the card and compare (when `verify`). A copy of the same
/// size already there is checked and kept if it matches, so a stopped run carries on. Returns
/// whether it was checked.
fn copy_checked(
    src: &Path,
    dest: &Path,
    size: u64,
    verify: bool,
    buf: &mut [u8],
    ctl: &splitter::Control,
    mut on: impl FnMut(splitter::Stage, u64),
) -> Result<bool, Failure> {
    let there = fs::metadata(dest).ok();
    if let Some(m) = &there {
        if m.is_dir() {
            return Err(err(format!("{} is a folder on the card where a file should be.", dest.display())));
        }
    }
    let want = if verify || there.as_ref().is_some_and(|m| m.len() == size) { Some(sha_file(src, buf)?) } else { None };
    if there.as_ref().is_some_and(|m| m.len() == size) {
        // from an earlier run: keep it if it matches
        if sha_file(dest, buf)? == want.unwrap() {
            on(splitter::Stage::Verify, if verify { 2 * size } else { size });
            return Ok(verify);
        }
    }
    for attempt in 0..2 {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| err(format!("Can't create {} on the card: {e}", parent.display())))?;
        }
        {
            let mut input = File::open(src).map_err(|e| err(format!("Can't open {}: {e}", src.display())))?;
            let mut out = File::create(dest).map_err(|e| err(format!("Can't write {}: {e}", dest.display())))?;
            let mut done = 0u64;
            loop {
                if ctl.cancel.load(Ordering::Relaxed) {
                    drop(out);
                    let _ = fs::remove_file(dest);
                    return Err(Failure::Cancelled);
                }
                let n = input.read(buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|e| err(format!("Couldn't write {} on the card: {e}", dest.display())))?;
                done += n as u64;
                on(splitter::Stage::Split, done);
            }
            out.sync_all().map_err(|e| err(format!("Couldn't finish writing {}: {e}", dest.display())))?;
        }
        if !verify {
            return Ok(false);
        }
        on(splitter::Stage::Verify, size);
        if sha_file(dest, buf)? == want.unwrap() {
            on(splitter::Stage::Verify, 2 * size);
            return Ok(true);
        }
        if attempt == 1 {
            return Err(err(format!(
                "{} came back different from the card twice. The card or the reader is unreliable.",
                dest.display()
            )));
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A main.npdm with just what matters: META, and ACI0 with the program id.
    fn npdm(id: u64) -> Vec<u8> {
        let mut b = vec![0u8; 0x200];
        b[..4].copy_from_slice(b"META");
        b[0x70..0x74].copy_from_slice(&0x100u32.to_le_bytes());
        b[0x100..0x104].copy_from_slice(b"ACI0");
        b[0x110..0x118].copy_from_slice(&id.to_le_bytes());
        b
    }

    fn dump(at: &Path) -> PathBuf {
        let root = at.join("FEFW ROM").join("131072");
        fs::create_dir_all(root.join("exefs")).unwrap();
        fs::write(root.join("exefs/main"), vec![7u8; 5000]).unwrap();
        fs::write(root.join("exefs/main.npdm"), npdm(0x0400_7EF0_1F8A_E000)).unwrap();
        fs::write(root.join("exefs/sdk"), b"sdk").unwrap();
        for (p, d) in [("Map/a.bin", vec![1u8; 3000]), ("Map/b/c.bin", vec![2u8; 10]), ("Fs.bin.zst", vec![3u8; 70_000])] {
            let f = root.join("romfs").join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, d).unwrap();
        }
        root
    }

    fn job(root: &Path, games: &Path, mode: Mode, work: &Path) -> Job {
        Job {
            root: root.to_path_buf(),
            games: games.to_path_buf(),
            name: "Fire Emblem Fortunes Weave [04007EF01F8AE000]".into(),
            mode,
            work: Some(work.to_path_buf()),
            keep: false,
            verify: true,
            fat: true,
            free: None,
            state_dir: None,
        }
    }

    #[test]
    fn finds_the_dump_inside_its_version_folder() {
        let d = tempfile::tempdir().unwrap();
        let root = dump(d.path());
        let info = inspect(&d.path().join("FEFW ROM")).unwrap();
        assert_eq!(info.root, root);
        assert_eq!(info.title_id, "04007EF01F8AE000");
        assert_eq!(info.base, "04007EF01F8AE000");
        assert_eq!(info.version, Some(131072));
        assert_eq!(info.folder_name, "FEFW");
        assert_eq!(info.exefs, vec!["main", "main.npdm", "sdk"]);
        assert_eq!(info.romfs, "folder");
        assert_eq!(info.romfs_files, 3);
        assert_eq!(info.biggest, 70_000);
        assert!(inspect(d.path()).is_ok(), "two levels up still finds the one dump");
        // three levels up (MyDumps/Game/FEFW ROM/131072), and a second game beside it
        let mine = d.path().join("MyDumps");
        let g1 = dump(&mine.join("Fire-Emblem"));
        assert_eq!(find_roots(&mine), vec![g1.clone()]);
        let g2 = dump(&mine.join("Other"));
        assert_eq!(find_roots(&mine), vec![g1, g2]);
        assert!(find_root(&mine).is_none(), "several: the person picks");
        assert!(inspect(&root.join("romfs")).is_err());
    }

    #[test]
    fn names_from_the_folders_above() {
        let p = Path::new("/mnt/seagate/MyDumps/Fire-Emblem-Fortunes-Weave-NS2/FEFW ROM/131072");
        assert_eq!(name_hint(p), "Fire Emblem Fortunes Weave");
        assert_eq!(name_hint(Path::new("/home/x/Zelda_Echoes [0100F2C0115B6000]/v0")), "Zelda Echoes");
        assert_eq!(name_hint(Path::new("/d/Kirby Air Riders")), "Kirby Air Riders");
    }

    #[test]
    fn safe_names_for_fat() {
        assert_eq!(safe_name("Fire Emblem: Fortune's Weave [04007EF01F8AE000]"), "Fire Emblem Fortune's Weave [04007EF01F8AE000]");
        assert_eq!(safe_name("Dots... "), "Dots");
    }

    #[test]
    fn packs_and_writes_a_game_folder() {
        let d = tempfile::tempdir().unwrap();
        let root = dump(d.path());
        let games = d.path().join("card/nx2-flow/games");
        let work = d.path().join("work");
        fs::create_dir_all(&games).unwrap();
        fs::create_dir_all(&work).unwrap();
        let mut stages = Vec::new();
        let out = run(&job(&root, &games, Mode::Pack, &work), &splitter::Control::default(), |p| {
            if stages.last() != Some(&p.stage) {
                stages.push(p.stage)
            }
        })
        .unwrap();
        // packing first, then writing and checking each file, never packing again
        assert_eq!(stages[0], "pack");
        assert!(stages[1..].iter().all(|s| *s != "pack"));
        assert!(stages.contains(&"write") && stages.contains(&"check"));
        let g = games.join("Fire Emblem Fortunes Weave [04007EF01F8AE000]");
        assert_eq!(out.game_dir, g);
        assert!(out.verified);
        assert_eq!(fs::read(g.join("exefs/main")).unwrap(), vec![7u8; 5000]);
        assert!(g.join("exefs/main.npdm").is_file() && g.join("exefs/sdk").is_file());
        // romfs.bin is a real RomFS holding the files
        let mut im = romfs::Image::open(File::open(g.join("romfs.bin")).unwrap()).unwrap();
        let (off, size) = im.find("Map/b/c.bin").unwrap();
        let mut got = Vec::new();
        im.read(off, size, |b| got.extend_from_slice(b)).unwrap();
        assert_eq!(got, vec![2u8; 10]);
        assert!(!g.join("romfs").exists());
        // the packed copy on the computer is gone; the dump is untouched
        assert!(fs::read_dir(&work).unwrap().next().is_none(), "work folder emptied");
        assert!(root.join("romfs/Map/a.bin").is_file());

        // the other way onto the same folder is refused: nx2-flow mustn't find both
        assert!(run(&job(&root, &games, Mode::Folder, &work), &splitter::Control::default(), |_| {}).is_err());
    }

    #[test]
    fn keeps_the_packed_image_and_uses_it_again() {
        let d = tempfile::tempdir().unwrap();
        let root = dump(d.path());
        let games = d.path().join("games");
        let work = d.path().join("work");
        fs::create_dir_all(&games).unwrap();
        fs::create_dir_all(&work).unwrap();
        let mut j = job(&root, &games, Mode::Pack, &work);
        j.keep = true;
        let out = run(&j, &splitter::Control::default(), |_| {}).unwrap();
        let kept = out.kept_image.unwrap();
        assert!(kept.is_file());
        assert!(!out.reused_image);
        // again: the image is used as it is, and the card copy is checked and kept
        let mut packed = false;
        let out = run(&j, &splitter::Control::default(), |p| packed |= p.stage == "pack").unwrap();
        assert!(out.reused_image && !packed);
    }

    #[test]
    fn copies_a_game_folder_as_it_is() {
        let d = tempfile::tempdir().unwrap();
        let root = dump(d.path());
        let games = d.path().join("games");
        fs::create_dir_all(&games).unwrap();
        let j = job(&root, &games, Mode::Folder, &d.path().join("unused"));
        let out = run(&j, &splitter::Control::default(), |_| {}).unwrap();
        let g = out.game_dir;
        assert!(out.verified);
        assert_eq!(out.files, 6);
        assert_eq!(fs::read(g.join("romfs/Map/b/c.bin")).unwrap(), vec![2u8; 10]);
        assert_eq!(fs::read(g.join("romfs/Fs.bin.zst")).unwrap().len(), 70_000);
        assert!(!g.join("romfs.bin").exists());
        // a damaged file on the card is found and written again on the next run
        fs::write(g.join("romfs/Map/a.bin"), vec![9u8; 3000]).unwrap();
        run(&j, &splitter::Control::default(), |_| {}).unwrap();
        assert_eq!(fs::read(g.join("romfs/Map/a.bin")).unwrap(), vec![1u8; 3000]);
    }

    #[test]
    fn cancelling_stops_and_leaves_no_half_file() {
        let d = tempfile::tempdir().unwrap();
        let root = dump(d.path());
        let games = d.path().join("games");
        fs::create_dir_all(&games).unwrap();
        let ctl = splitter::Control::default();
        ctl.cancel.store(true, Ordering::Relaxed);
        let j = job(&root, &games, Mode::Pack, &d.path().join("work"));
        assert!(matches!(run(&j, &ctl, |_| {}), Err(Failure::Cancelled)));
        assert!(!d.path().join("work").join(&j.name).join("romfs.bin").exists());
    }
}

#[cfg(test)]
mod real {
    /// BUNKATSU_DUMP_PATHS="a:b:c" cargo test real_find_root -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_find_root() {
        for p in std::env::var("BUNKATSU_DUMP_PATHS").unwrap().split(':') {
            println!("{p} -> {:?}", super::find_root(std::path::Path::new(p)));
        }
    }
}
