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
//!
//! Built for slow, flaky card readers:
//! - every part is checked right after it is written, against that part's own SHA-256, and
//!   rewritten once by itself if it comes back different;
//! - progress is kept in a small file on the computer (never on the card), so a run that is
//!   interrupted (a reader dropping out, the app being killed) carries on where it stopped;
//! - pointing it at an existing copy of the same file checks the parts that are there and
//!   only writes what is missing or wrong.
//!
//! A file that fits whole (under one part size) can be *copied* instead: `Options::whole` writes it
//! as `<dest>/Game.nsp`, one file, with the same checks, carrying on and repairing.

use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::archive::{self, ArchiveStatus};

/// 4 GiB minus 64 KiB. The size every Switch tool uses: it sits under the FAT32 limit
/// (4 GiB − 1 byte) and keeps each part aligned to 64 KiB.
pub const PART_SIZE: u64 = 0xFFFF_0000;
const BUF: usize = 8 * 1024 * 1024;
/// Push the written bytes to the card every this many bytes. Without it the OS soaks up
/// gigabytes in memory, the progress bar races ahead then freezes for minutes, and a
/// low-memory guard can kill the app while the cache drains to a slow card.
const FLUSH: u64 = 32 * 1024 * 1024;
/// Below this the card or reader is slow enough to be worth saying so (bytes/s).
const SLOW: f64 = 15.0 * 1_000_000.0;
/// Measure the speed over this much writing before judging it.
const SLOW_AFTER: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// writing a part
    Split,
    /// reading a part back from the card
    Verify,
    /// reading the original only, for a part that is already on the card
    Source,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PartStatus {
    /// written and read back: matches the original
    Checked,
    /// written (the check is off or was skipped)
    Written,
    /// already on the card from an earlier run, and still good
    Kept,
    /// came back different: writing it again
    Rewriting,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Event {
    Progress { stage: Stage, done: u64, total: u64, part: u32, part_done: u64, part_len: u64 },
    Part { part: u32, status: PartStatus },
    /// the card is being written slowly; MB/s
    Slow { mbps: f64 },
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Outcome {
    pub out_dir: PathBuf,
    pub parts: u32,
    pub size: u64,
    pub sha256: String,
    /// `None` when the check was switched off or skipped.
    pub verified: Option<bool>,
    /// The person skipped the check part way: every part was written, not all compared.
    pub check_stopped: bool,
    /// parts found already on the card and kept
    pub kept: u32,
    /// parts that came back different once and were written again
    pub rewritten: Vec<u32>,
    pub archive: ArchiveStatus,
}

pub struct Options {
    pub verify: bool,
    /// where unfinished runs are remembered; `None` = don't remember
    pub state_dir: Option<PathBuf>,
    pub part_size: u64,
    /// copy the file whole, as one file of the same name, instead of a folder of parts
    pub whole: bool,
}

impl Options {
    pub fn new(verify: bool, state_dir: Option<PathBuf>) -> Self {
        Self { verify, state_dir, part_size: PART_SIZE, whole: false }
    }

    /// Copy a file that fits whole (one file, not a folder of parts).
    pub fn whole(verify: bool, state_dir: Option<PathBuf>) -> Self {
        Self { whole: true, ..Self::new(verify, state_dir) }
    }
}

#[derive(Default)]
pub struct Control {
    pub cancel: AtomicBool,
    /// stop checking from now on, keep writing
    pub skip_check: AtomicBool,
    /// tests: make this many checks fail, as a reader that changes data would
    #[cfg(test)]
    flaky: std::sync::atomic::AtomicU32,
}

pub fn part_count(size: u64) -> u32 {
    count(size, PART_SIZE)
}

fn count(size: u64, part: u64) -> u32 {
    size.div_ceil(part).max(1) as u32
}

pub fn part_name(i: u32) -> String {
    format!("{i:02}")
}

fn part_len(i: u32, size: u64, part: u64) -> u64 {
    part.min(size - i as u64 * part)
}

#[derive(Debug)]
pub enum Failure {
    Cancelled,
    Error(String),
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Failure::Error(e.to_string())
    }
}

/* ---------- what is already there ---------- */

/// Progress remembered between runs, kept on the computer.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Saved {
    src: String,
    size: u64,
    mtime: u64,
    /// parts written and read back OK
    checked: Vec<u32>,
    /// parts written and flushed, not compared
    written: Vec<u32>,
}

fn mtime(src: &Path) -> u64 {
    fs::metadata(src)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

fn state_file(dir: &Path, out: &Path) -> PathBuf {
    let key = hex(&Sha256::digest(out.to_string_lossy().as_bytes()));
    dir.join(format!("{}.json", &key[..16]))
}

fn load(dir: Option<&Path>, out: &Path, src: &Path, size: u64) -> Saved {
    let fresh = Saved { src: src.to_string_lossy().into(), size, mtime: mtime(src), ..Default::default() };
    let Some(dir) = dir else { return fresh };
    let s: Option<Saved> = fs::read(state_file(dir, out)).ok().and_then(|b| serde_json::from_slice(&b).ok());
    match s {
        // only trust it for the very same file, unchanged
        Some(s) if s.src == fresh.src && s.size == size && s.mtime == fresh.mtime => s,
        _ => fresh,
    }
}

fn save(dir: Option<&Path>, out: &Path, s: &Saved) {
    if let Some(dir) = dir {
        let _ = fs::create_dir_all(dir);
        if let Ok(b) = serde_json::to_vec(s) {
            let _ = fs::write(state_file(dir, out), b);
        }
    }
}

fn forget(dir: Option<&Path>, out: &Path) {
    if let Some(dir) = dir {
        let _ = fs::remove_file(state_file(dir, out));
    }
}

/// What a split of `src` into `dest_dir` would find there already.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Existing {
    /// a folder with the output name is there
    pub exists: bool,
    /// it holds only parts of this file, so carrying on is safe
    pub resumable: bool,
    /// parts present at their full size
    pub complete: u32,
    /// of those, how many an earlier run already checked
    pub checked: u32,
    pub parts: u32,
}

pub fn existing(src: &Path, dest_dir: &Path, state_dir: Option<&Path>, whole: bool) -> Existing {
    if whole {
        return existing_whole(src, dest_dir);
    }
    existing_with(src, dest_dir, state_dir, PART_SIZE)
}

/// A whole copy: the file is there at full size (to check), or shorter (an unfinished copy).
fn existing_whole(src: &Path, dest_dir: &Path) -> Existing {
    let size = fs::metadata(src).map(|m| m.len()).unwrap_or(0);
    let none = Existing { exists: false, resumable: false, complete: 0, checked: 0, parts: 1 };
    let Some(n) = src.file_name() else { return none };
    let out = dest_dir.join(n);
    if !out.exists() {
        return none;
    }
    let len = fs::metadata(&out).ok().filter(|m| m.is_file()).map(|m| m.len());
    Existing {
        exists: true,
        resumable: len.is_some_and(|l| l <= size),
        complete: (len == Some(size)) as u32,
        checked: 0,
        parts: 1,
    }
}

fn existing_with(src: &Path, dest_dir: &Path, state_dir: Option<&Path>, part: u64) -> Existing {
    let size = fs::metadata(src).map(|m| m.len()).unwrap_or(0);
    let parts = count(size, part);
    let out = match src.file_name() {
        Some(n) => dest_dir.join(n),
        None => return Existing { exists: false, resumable: false, complete: 0, checked: 0, parts },
    };
    if !out.exists() {
        return Existing { exists: false, resumable: false, complete: 0, checked: 0, parts };
    }
    let resumable = only_parts_of(&out, size, part);
    let saved = load(state_dir, &out, src, size);
    let full = |i: u32| fs::metadata(out.join(part_name(i))).map(|m| m.len() == part_len(i, size, part)).unwrap_or(false);
    let complete = (0..parts).filter(|&i| full(i)).count() as u32;
    let checked = saved.checked.iter().filter(|&&i| i < parts && full(i)).count() as u32;
    Existing { exists: true, resumable, complete, checked, parts }
}

/// The folder holds nothing but part files of a file this size (none of them too big).
fn only_parts_of(out: &Path, size: u64, part: u64) -> bool {
    let parts = count(size, part);
    let Ok(rd) = fs::read_dir(out) else { return false };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ok = name.len() == 2
            && name.bytes().all(|b| b.is_ascii_digit())
            && name.parse::<u32>().is_ok_and(|i| {
                i < parts && e.metadata().is_ok_and(|m| m.is_file() && m.len() <= part_len(i, size, part))
            });
        if !ok {
            return false;
        }
    }
    true
}

/* ---------- the split ---------- */

/// Split `src` into `dest_dir/<file name>/00, 01, …`, or finish/repair an earlier copy there.
///
/// Cancelling keeps the parts that are finished (so the next run carries on) and removes the
/// one being written; a folder that ends up empty is removed.
pub fn split(
    src: &Path,
    dest_dir: &Path,
    opts: &Options,
    ctl: &Control,
    mut on: impl FnMut(Event),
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
    if opts.whole {
        return copy_whole(src, &out, size, opts, ctl, &mut on);
    }
    let created = !out.exists();
    if created {
        fs::create_dir(&out).map_err(|e| Failure::Error(format!("Can't create the folder: {e}")))?;
    } else if !out.is_dir() || !only_parts_of(&out, size, opts.part_size) {
        return Err(Failure::Error(format!(
            "There's already something called “{}” in that folder, and it isn't an unfinished copy of this file. Move it away or pick another folder.",
            name.to_string_lossy()
        )));
    }

    let mut run = Run::new(src, &out, size, opts, ctl);
    let result = run.go(&mut on);
    match &result {
        Ok(_) => forget(opts.state_dir.as_deref(), &out),
        Err(_) => {
            if let Some(p) = run.current.take() {
                if matches!(result, Err(Failure::Cancelled)) {
                    let _ = fs::remove_file(p);
                }
            }
            save(opts.state_dir.as_deref(), &out, &run.saved);
            // nothing worth keeping: leave no trace
            if fs::read_dir(&out).is_ok_and(|mut d| d.next().is_none()) {
                let _ = fs::remove_dir(&out);
                forget(opts.state_dir.as_deref(), &out);
            }
        }
    }
    result
}

/// Copy `src` whole to `out` (one file). A shorter file of that name there is an unfinished
/// copy and is written again; one of the full size is checked, and rewritten only if it differs.
fn copy_whole(
    src: &Path,
    out: &Path,
    size: u64,
    opts: &Options,
    ctl: &Control,
    on: &mut impl FnMut(Event),
) -> Result<Outcome, Failure> {
    if let Some(m) = fs::metadata(out).ok() {
        if !m.is_file() || m.len() > size {
            return Err(Failure::Error(format!(
                "There's already something called “{}” in that folder, and it isn't a copy of this file. Move it away or pick another folder.",
                out.file_name().unwrap_or_default().to_string_lossy()
            )));
        }
    }
    let one = Options { verify: opts.verify, state_dir: None, part_size: size.max(1), whole: true };
    let mut run = Run::new(src, out, size, &one, ctl);
    let result = run.go(on);
    if let Err(Failure::Cancelled) = &result {
        // a half-written copy is worth nothing: leave no trace
        if let Some(p) = run.current.take() {
            let _ = fs::remove_file(p);
        }
    }
    result
}

struct Run<'a> {
    src: &'a Path,
    out: &'a Path,
    size: u64,
    part: u64,
    opts: &'a Options,
    ctl: &'a Control,
    saved: Saved,
    verify: bool,
    /// the part written by this run that isn't settled yet (removed if cancelled)
    current: Option<PathBuf>,
    /// work units finished: each part is its length once to write, once more to check
    base: u64,
    written_bytes: u64,
    started: Option<Instant>,
    warned: bool,
    buf: Vec<u8>,
}

impl<'a> Run<'a> {
    fn new(src: &'a Path, out: &'a Path, size: u64, opts: &'a Options, ctl: &'a Control) -> Self {
        let saved = load(opts.state_dir.as_deref(), out, src, size);
        Self {
            src, out, size, part: opts.part_size, opts, ctl, saved,
            verify: opts.verify,
            current: None, base: 0, written_bytes: 0, started: None, warned: false,
            buf: vec![0u8; BUF],
        }
    }

    fn total(&self, part_start: u64) -> u64 {
        self.base + (self.size - part_start) * if self.verify { 2 } else { 1 }
    }

    fn progress(&self, on: &mut impl FnMut(Event), stage: Stage, i: u32, offset: u64, part_done: u64, part_len: u64) {
        let start = i as u64 * self.part;
        on(Event::Progress {
            stage,
            done: self.base + offset + part_done,
            total: self.total(start),
            part: i,
            part_done,
            part_len,
        });
    }

    fn skip_pressed(&mut self) -> bool {
        if self.verify && self.ctl.skip_check.load(Ordering::Relaxed) {
            self.verify = false;
        }
        !self.verify
    }

    fn go(&mut self, on: &mut impl FnMut(Event)) -> Result<Outcome, Failure> {
        let parts = count(self.size, self.part);
        let mut input = File::open(self.src)?;
        let mut total = Sha256::new();
        let mut kept = 0u32;
        let mut rewritten = Vec::new();
        let mut checked_all = true;

        for i in 0..parts {
            let len = part_len(i, self.size, self.part);
            let start = i as u64 * self.part;
            let path = self.part_path(i);
            let units = if self.verify { 2 * len } else { len };
            let full = fs::metadata(&path).is_ok_and(|m| m.len() == len);
            let trusted = full
                && (self.saved.checked.contains(&i) || (!self.verify && self.saved.written.contains(&i)));

            // the original's bytes for this part: hashed once, for the part and the whole file
            input.seek(SeekFrom::Start(start))?;
            let mut want = None;

            if full {
                // already on the card: hash the original, then trust it or compare it
                let h = self.hash_source(&mut input, len, &mut total, on, i, trusted)?;
                want = Some(h);
                if trusted {
                    kept += 1;
                    self.base += units;
                    if !self.saved.checked.contains(&i) {
                        checked_all = false;
                    }
                    on(Event::Part { part: i, status: PartStatus::Kept });
                    continue;
                }
                if self.verify {
                    match self.check(&path, len, want.as_deref().unwrap(), on, i)? {
                        Some(true) => {
                            kept += 1;
                            self.mark(i, true);
                            self.base += 2 * len;
                            on(Event::Part { part: i, status: PartStatus::Kept });
                            continue;
                        }
                        Some(false) => {}
                        None => {} // check skipped: write it again, we don't know it's good
                    }
                }
                input.seek(SeekFrom::Start(start))?;
            }

            let mut attempt = 0;
            loop {
                let h = self.write_part(&mut input, &path, len, if want.is_none() { Some(&mut total) } else { None }, on, i)?;
                let h = want.get_or_insert(h).clone();
                if self.skip_pressed() {
                    checked_all = false;
                    self.mark(i, false);
                    on(Event::Part { part: i, status: PartStatus::Written });
                    break;
                }
                match self.check(&path, len, &h, on, i)? {
                    Some(true) => {
                        self.mark(i, true);
                        on(Event::Part { part: i, status: PartStatus::Checked });
                        break;
                    }
                    None => {
                        checked_all = false;
                        self.mark(i, false);
                        on(Event::Part { part: i, status: PartStatus::Written });
                        break;
                    }
                    Some(false) if attempt == 0 => {
                        attempt += 1;
                        rewritten.push(i);
                        on(Event::Part { part: i, status: PartStatus::Rewriting });
                        input.seek(SeekFrom::Start(start))?;
                    }
                    Some(false) => {
                        let _ = fs::remove_file(&path);
                        if self.opts.whole {
                            return Err(Failure::Error(
                                "The copy came back different from the original twice, so the card or the reader is changing data. \
                                 Try another reader or card."
                                    .into(),
                            ));
                        }
                        return Err(Failure::Error(format!(
                            "Part {} came back different from the original twice, so the card or the reader is changing data. \
                             The other parts are kept. Try another reader or card, then press Split it again to carry on.",
                            part_name(i)
                        )));
                    }
                }
            }
            // the part counts as finished work, whatever the check did
            self.base += if self.saved.checked.contains(&i) { 2 * len } else { len };
        }

        let sha256 = hex(&total.finalize());
        // one file needs no archive bit: only a folder of parts does
        let archive = if self.opts.whole { ArchiveStatus::not_needed() } else { archive::set_archive_bit(self.out) };
        let (verified, check_stopped) = if !self.opts.verify {
            (None, false)
        } else if checked_all {
            (Some(true), false)
        } else {
            (None, true)
        };
        Ok(Outcome { out_dir: self.out.to_path_buf(), parts, size: self.size, sha256, verified, check_stopped, kept, rewritten, archive })
    }

    /// where part `i` goes: `out/00`… or, copying whole, `out` itself
    fn part_path(&self, i: u32) -> PathBuf {
        if self.opts.whole { self.out.to_path_buf() } else { self.out.join(part_name(i)) }
    }

    fn mark(&mut self, i: u32, checked: bool) {
        self.current = None;
        let list = if checked { &mut self.saved.checked } else { &mut self.saved.written };
        if !list.contains(&i) {
            list.push(i);
        }
        save(self.opts.state_dir.as_deref(), self.out, &self.saved);
    }

    fn cancelled(&self) -> Result<(), Failure> {
        if self.ctl.cancel.load(Ordering::Relaxed) {
            Err(Failure::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Read the original for part `i`; with `whole` the progress covers the whole part's work.
    fn hash_source(
        &mut self,
        input: &mut File,
        len: u64,
        total: &mut Sha256,
        on: &mut impl FnMut(Event),
        i: u32,
        whole: bool,
    ) -> Result<String, Failure> {
        let mut h = Sha256::new();
        let mut left = len;
        while left > 0 {
            self.cancelled()?;
            let n = input.read(&mut self.buf[..(left as usize).min(BUF)])?;
            if n == 0 {
                return Err(Failure::Error("The file got shorter while it was being read.".into()));
            }
            h.update(&self.buf[..n]);
            total.update(&self.buf[..n]);
            left -= n as u64;
            let done = len - left;
            let shown = if whole && self.verify { 2 * done } else if whole { done } else { 0 };
            self.progress(on, Stage::Source, i, 0, shown, len);
        }
        Ok(hex(&h.finalize()))
    }

    /// Write part `i` from the original, pushing it to the card as it goes. Returns its SHA-256.
    fn write_part(
        &mut self,
        input: &mut File,
        path: &Path,
        len: u64,
        mut total: Option<&mut Sha256>,
        on: &mut impl FnMut(Event),
        i: u32,
    ) -> Result<String, Failure> {
        self.current = Some(path.to_path_buf());
        let whole = self.opts.whole;
        let mut part = File::create(path)?;
        let mut h = Sha256::new();
        // where the unflushed run starts, and the run handed to the card last time
        let (mut off, mut from, mut prev) = (0u64, 0u64, None::<(u64, u64)>);
        let started = *self.started.get_or_insert_with(Instant::now);
        while off < len {
            self.cancelled()?;
            let n = input.read(&mut self.buf[..((len - off) as usize).min(BUF)])?;
            if n == 0 {
                return Err(Failure::Error("The file got shorter while it was being read.".into()));
            }
            part.write_all(&self.buf[..n]).map_err(|e| card_error(e, i, whole))?;
            h.update(&self.buf[..n]);
            if let Some(t) = total.as_deref_mut() {
                t.update(&self.buf[..n]);
            }
            off += n as u64;
            if off - from >= FLUSH || off == len {
                flush::start(&part, from, off - from);
                if let Some((o, l)) = prev {
                    flush::wait(&part, o, l).map_err(|e| card_error(e, i, whole))?;
                }
                self.written_bytes += off - from;
                prev = Some((from, off - from));
                from = off;
                if !self.warned && self.written_bytes >= SLOW_AFTER {
                    let rate = self.written_bytes as f64 / started.elapsed().as_secs_f64();
                    self.warned = true;
                    if rate < SLOW {
                        on(Event::Slow { mbps: (rate / 1e5).round() / 10.0 });
                    }
                }
            }
            self.progress(on, Stage::Split, i, 0, off, len);
        }
        // the bytes are on the card, not just in the OS cache, before it counts
        part.sync_all().map_err(|e| card_error(e, i, whole))?;
        drop_cache(&part);
        Ok(hex(&h.finalize()))
    }

    /// Read part `i` back from the card and compare. `None` when the check was skipped.
    fn check(&mut self, path: &Path, len: u64, want: &str, on: &mut impl FnMut(Event), i: u32) -> Result<Option<bool>, Failure> {
        if self.skip_pressed() {
            return Ok(None);
        }
        let whole = self.opts.whole;
        let mut f = File::open(path).map_err(|e| card_error(e, i, whole))?;
        drop_cache(&f);
        let mut h = Sha256::new();
        let mut done = 0u64;
        loop {
            self.cancelled()?;
            if self.skip_pressed() {
                return Ok(None);
            }
            let n = f.read(&mut self.buf).map_err(|e| card_error(e, i, whole))?;
            if n == 0 {
                break;
            }
            h.update(&self.buf[..n]);
            done += n as u64;
            self.progress(on, Stage::Verify, i, len, done, len);
        }
        #[cfg(test)]
        if self.ctl.flaky.load(Ordering::Relaxed) > 0 {
            self.ctl.flaky.fetch_sub(1, Ordering::Relaxed);
            return Ok(Some(false));
        }
        Ok(Some(done == len && hex(&h.finalize()) == want))
    }
}

fn card_error(e: std::io::Error, i: u32, whole: bool) -> Failure {
    if whole {
        return Failure::Error(format!(
            "The card stopped working during the copy ({e}). The reader may have dropped out. \
             Plug the card back in and press Copy it again."
        ));
    }
    Failure::Error(format!(
        "The card stopped working while on part {} ({e}). The reader may have dropped out. \
         The finished parts are kept: plug the card back in and press Split it again to carry on.",
        part_name(i)
    ))
}

/// On Linux, evict a file from the page cache so the check really reads the card.
#[cfg(target_os = "linux")]
pub(crate) fn drop_cache(f: &File) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}
#[cfg(not(target_os = "linux"))]
pub(crate) fn drop_cache(_f: &File) {}

/// Steady write-back to the card, so progress follows the card's real speed.
/// One run is always in flight while the next is being read, so the source and the
/// card keep working at the same time.
#[cfg(target_os = "linux")]
mod flush {
    use std::fs::File;
    use std::os::unix::io::AsRawFd;

    /// Ask the kernel to start writing this range out, without waiting.
    pub fn start(f: &File, off: u64, len: u64) {
        unsafe {
            libc::sync_file_range(f.as_raw_fd(), off as i64, len as i64, libc::SYNC_FILE_RANGE_WRITE);
        }
    }

    /// Wait until this range is on the card, then let go of it in memory.
    pub fn wait(f: &File, off: u64, len: u64) -> std::io::Result<()> {
        let flags = libc::SYNC_FILE_RANGE_WAIT_BEFORE | libc::SYNC_FILE_RANGE_WRITE | libc::SYNC_FILE_RANGE_WAIT_AFTER;
        if unsafe { libc::sync_file_range(f.as_raw_fd(), off as i64, len as i64, flags) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        unsafe {
            libc::posix_fadvise(f.as_raw_fd(), off as i64, len as i64, libc::POSIX_FADV_DONTNEED);
        }
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
mod flush {
    use std::fs::File;

    pub fn start(_f: &File, _off: u64, _len: u64) {}

    /// macOS and Windows have no ranged flush; flushing the file's data is close enough.
    pub fn wait(f: &File, _off: u64, _len: u64) -> std::io::Result<()> {
        f.sync_data()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    fn data(n: u64) -> Vec<u8> {
        (0..n as u32).map(|i| (i.wrapping_mul(7) % 251) as u8).collect()
    }

    /// a game of `n` bytes cut into 1 MiB parts, with progress remembered in `state`
    fn setup(n: u64) -> (tempfile::TempDir, PathBuf, PathBuf, Options) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("game.nsp");
        fs::write(&src, data(n)).unwrap();
        let dest = dir.path().join("sd");
        fs::create_dir(&dest).unwrap();
        let opts = Options { verify: true, state_dir: Some(dir.path().join("state")), part_size: MB, whole: false };
        (dir, src, dest, opts)
    }

    fn ok(r: Result<Outcome, Failure>) -> Outcome {
        match r {
            Ok(o) => o,
            Err(Failure::Error(e)) => panic!("{e}"),
            Err(Failure::Cancelled) => panic!("cancelled"),
        }
    }

    /// a file copied whole: one file of the same name, checked, no archive bit needed
    #[test]
    fn copies_a_small_file_whole() {
        let (_d, src, dest, _) = setup(3 * MB + 5);
        let o = ok(split(&src, &dest, &Options::whole(true, None), &Control::default(), |_| {}));
        let out = dest.join("game.nsp");
        assert!(out.is_file(), "a file, not a folder of parts");
        assert_eq!(fs::read(&out).unwrap(), fs::read(&src).unwrap());
        assert_eq!(o.parts, 1);
        assert_eq!(o.verified, Some(true));
        assert_eq!(o.archive.state, "not_needed");
        assert_eq!(o.out_dir, out);
    }

    #[test]
    fn whole_copy_checks_a_finished_copy_and_repairs_a_damaged_one() {
        let (_d, src, dest, _) = setup(2 * MB);
        let out = dest.join("game.nsp");
        fs::copy(&src, &out).unwrap();
        let ex = existing(&src, &dest, None, true);
        assert!(ex.exists && ex.resumable && ex.complete == 1);
        let o = ok(split(&src, &dest, &Options::whole(true, None), &Control::default(), |_| {}));
        assert_eq!(o.kept, 1, "a good copy is kept, not rewritten");
        // damage one byte: the check finds it and writes the file again
        let mut b = fs::read(&out).unwrap();
        b[1234] ^= 0xFF;
        fs::write(&out, &b).unwrap();
        let o = ok(split(&src, &dest, &Options::whole(true, None), &Control::default(), |_| {}));
        assert_eq!(o.kept, 0);
        assert_eq!(fs::read(&out).unwrap(), fs::read(&src).unwrap());
    }

    #[test]
    fn whole_copy_finishes_a_short_copy() {
        let (_d, src, dest, _) = setup(2 * MB);
        let out = dest.join("game.nsp");
        fs::write(&out, &fs::read(&src).unwrap()[..1000]).unwrap();
        let ex = existing(&src, &dest, None, true);
        assert!(ex.exists && ex.resumable && ex.complete == 0);
        ok(split(&src, &dest, &Options::whole(true, None), &Control::default(), |_| {}));
        assert_eq!(fs::read(&out).unwrap(), fs::read(&src).unwrap());
    }

    #[test]
    fn whole_copy_refuses_a_bigger_file_or_a_folder() {
        let (_d, src, dest, _) = setup(MB);
        let out = dest.join("game.nsp");
        fs::write(&out, vec![0u8; 2 * MB as usize]).unwrap();
        assert!(!existing(&src, &dest, None, true).resumable);
        assert!(matches!(split(&src, &dest, &Options::whole(true, None), &Control::default(), |_| {}), Err(Failure::Error(_))));
        assert_eq!(fs::metadata(&out).unwrap().len(), 2 * MB, "left as it was");
        fs::remove_file(&out).unwrap();
        fs::create_dir(&out).unwrap();
        assert!(matches!(split(&src, &dest, &Options::whole(true, None), &Control::default(), |_| {}), Err(Failure::Error(_))));
    }

    #[test]
    fn cancelling_a_whole_copy_leaves_nothing() {
        let (_d, src, dest, _) = setup(20 * MB);
        let ctl = Control::default();
        let r = split(&src, &dest, &Options::whole(false, None), &ctl, |e| {
            if let Event::Progress { done, .. } = e {
                if done > 4 * MB {
                    ctl.cancel.store(true, Ordering::Relaxed);
                }
            }
        });
        assert!(matches!(r, Err(Failure::Cancelled)));
        assert!(!dest.join("game.nsp").exists());
    }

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
    fn refuses_to_overwrite_something_else() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.nsp");
        fs::write(&src, b"hello").unwrap();
        // dest == the file's own folder, so the output name is taken by the source itself
        let r = split(&src, dir.path(), &Options::new(true, None), &Control::default(), |_| {});
        assert!(matches!(r, Err(Failure::Error(_))));
        assert_eq!(fs::read(&src).unwrap(), b"hello");

        // a folder with the right name but other things in it is left alone
        let (_d, src, dest, opts) = setup(3 * MB);
        fs::create_dir(dest.join("game.nsp")).unwrap();
        fs::write(dest.join("game.nsp").join("notes.txt"), b"mine").unwrap();
        assert!(matches!(split(&src, &dest, &opts, &Control::default(), |_| {}), Err(Failure::Error(_))));
        assert_eq!(fs::read(dest.join("game.nsp").join("notes.txt")).unwrap(), b"mine");
    }

    #[test]
    fn writes_and_checks_every_part() {
        let (_d, src, dest, opts) = setup(3 * MB + 5);
        let mut checked = vec![];
        let o = ok(split(&src, &dest, &opts, &Control::default(), |e| {
            if let Event::Part { part, status: PartStatus::Checked } = e {
                checked.push(part)
            }
        }));
        assert_eq!((o.parts, o.verified, o.kept), (4, Some(true), 0));
        assert_eq!(checked, vec![0, 1, 2, 3]);
        let mut joined = vec![];
        for i in 0..4 {
            joined.extend(fs::read(dest.join("game.nsp").join(part_name(i))).unwrap());
        }
        assert_eq!(joined, data(3 * MB + 5));
        assert_eq!(o.sha256, hex(&Sha256::digest(data(3 * MB + 5))));
        // finished: nothing remembered any more
        assert!(fs::read_dir(opts.state_dir.unwrap()).map_or(true, |mut d| d.next().is_none()));
    }

    #[test]
    fn real_size_single_part_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("game.nsp");
        fs::write(&src, data(3_000_000)).unwrap();
        let dest = dir.path().join("sd");
        fs::create_dir(&dest).unwrap();
        let o = ok(split(&src, &dest, &Options::new(true, None), &Control::default(), |_| {}));
        assert_eq!((o.parts, o.verified), (1, Some(true)));
        assert_eq!(fs::read(dest.join("game.nsp").join("00")).unwrap(), data(3_000_000));
    }

    #[test]
    fn cancel_keeps_finished_parts_and_carries_on() {
        let (_d, src, dest, opts) = setup(4 * MB);
        let ctl = Control::default();
        let r = split(&src, &dest, &opts, &ctl, |e| {
            if let Event::Progress { stage: Stage::Split, part: 2, .. } = e {
                ctl.cancel.store(true, Ordering::Relaxed)
            }
        });
        assert!(matches!(r, Err(Failure::Cancelled)));
        let folder = dest.join("game.nsp");
        assert!(folder.join("00").exists() && folder.join("01").exists());
        assert!(!folder.join("02").exists(), "the half-written part is removed");

        let ex = existing_with(&src, &dest, None, MB);
        assert!(ex.exists && ex.resumable && ex.complete == 2);

        // the next run keeps 00 and 01 (checked last time) and writes the rest
        let mut wrote = vec![];
        let o = ok(split(&src, &dest, &opts, &Control::default(), |e| {
            if let Event::Progress { stage: Stage::Split, part, .. } = e {
                if !wrote.contains(&part) {
                    wrote.push(part)
                }
            }
        }));
        assert_eq!((o.kept, o.verified), (2, Some(true)));
        assert_eq!(wrote, vec![2, 3]);
        assert_eq!(o.sha256, hex(&Sha256::digest(data(4 * MB))));
    }

    #[test]
    fn cancel_before_anything_is_finished_leaves_no_folder() {
        let (_d, src, dest, opts) = setup(3 * MB);
        let ctl = Control::default();
        let r = split(&src, &dest, &opts, &ctl, |e| {
            if let Event::Progress { stage: Stage::Split, .. } = e {
                ctl.cancel.store(true, Ordering::Relaxed)
            }
        });
        assert!(matches!(r, Err(Failure::Cancelled)));
        assert!(!dest.join("game.nsp").exists());
    }

    #[test]
    fn repairs_a_damaged_copy() {
        let (_d, src, dest, opts) = setup(3 * MB);
        ok(split(&src, &dest, &opts, &Control::default(), |_| {}));
        // part 01 gets corrupted on the card, part 02 goes missing
        let folder = dest.join("game.nsp");
        let mut bad = fs::read(folder.join("01")).unwrap();
        bad[1000] ^= 0xFF;
        fs::write(folder.join("01"), bad).unwrap();
        fs::remove_file(folder.join("02")).unwrap();

        let mut wrote = vec![];
        let o = ok(split(&src, &dest, &opts, &Control::default(), |e| {
            if let Event::Progress { stage: Stage::Split, part, .. } = e {
                if !wrote.contains(&part) {
                    wrote.push(part)
                }
            }
        }));
        assert_eq!(wrote, vec![1, 2], "only the bad and the missing part are written");
        assert_eq!((o.kept, o.verified), (1, Some(true)));
        assert_eq!(fs::read(folder.join("01")).unwrap(), data(3 * MB)[MB as usize..2 * MB as usize]);
    }

    #[test]
    fn a_part_that_comes_back_different_is_written_again() {
        let (_d, src, dest, opts) = setup(3 * MB);
        let ctl = Control::default();
        ctl.flaky.store(1, Ordering::Relaxed);
        let mut events = vec![];
        let o = ok(split(&src, &dest, &opts, &ctl, |e| {
            if let Event::Part { part, status } = e {
                events.push((part, status))
            }
        }));
        assert_eq!(o.rewritten, vec![0]);
        assert_eq!(o.verified, Some(true));
        assert_eq!(events[0], (0, PartStatus::Rewriting));
        assert_eq!(events[1], (0, PartStatus::Checked));
    }

    #[test]
    fn twice_different_stops_and_keeps_the_good_parts() {
        let (_d, src, dest, opts) = setup(3 * MB);
        let ctl = Control::default();
        // part 00 and 01 pass; then 02 fails both times
        let mut seen = 0;
        let r = split(&src, &dest, &opts, &ctl, |e| {
            if let Event::Part { status: PartStatus::Checked, .. } = e {
                seen += 1;
                if seen == 2 {
                    ctl.flaky.store(2, Ordering::Relaxed)
                }
            }
        });
        let Err(Failure::Error(msg)) = r else { panic!("should stop") };
        assert!(msg.contains("Part 02"), "{msg}");
        let folder = dest.join("game.nsp");
        assert!(folder.join("00").exists() && folder.join("01").exists() && !folder.join("02").exists());
        // and a later run with a good reader only writes 02
        let o = ok(split(&src, &dest, &opts, &Control::default(), |_| {}));
        assert_eq!((o.kept, o.verified), (2, Some(true)));
    }

    #[test]
    fn skipping_the_check_keeps_writing() {
        let (_d, src, dest, opts) = setup(3 * MB);
        let ctl = Control::default();
        let o = ok(split(&src, &dest, &opts, &ctl, |e| {
            if let Event::Progress { stage: Stage::Verify, .. } = e {
                ctl.skip_check.store(true, Ordering::Relaxed)
            }
        }));
        assert!(o.check_stopped && o.verified.is_none());
        for i in 0..3 {
            assert_eq!(fs::metadata(dest.join("game.nsp").join(part_name(i))).unwrap().len(), MB);
        }
    }

    #[test]
    fn check_off_still_writes_everything() {
        let (_d, src, dest, mut opts) = setup(2 * MB + 1);
        opts.verify = false;
        let o = ok(split(&src, &dest, &opts, &Control::default(), |_| {}));
        assert_eq!((o.parts, o.verified, o.check_stopped), (3, None, false));
    }

    /// End-to-end on a real FAT32 volume. Run with:
    /// BUNKATSU_SRC=/big/file BUNKATSU_FAT_DIR=/media/card cargo test --release -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_fat_volume() {
        let src = PathBuf::from(std::env::var("BUNKATSU_SRC").unwrap());
        let dest = PathBuf::from(std::env::var("BUNKATSU_FAT_DIR").unwrap());
        let t = std::time::Instant::now();
        let o = ok(split(&src, &dest, &Options::new(true, None), &Control::default(), |e| {
            if let Event::Slow { mbps } = e {
                println!("slow: {mbps} MB/s")
            }
        }));
        println!("{o:#?}\ntook {:?}", t.elapsed());
        assert_eq!(o.parts, part_count(fs::metadata(&src).unwrap().len()));
        assert_eq!(o.verified, Some(true));
        assert_eq!(o.archive.state, "set");
    }
}
