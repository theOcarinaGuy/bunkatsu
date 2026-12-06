//! Archives fed to Bunkatsu: RAR (RARLAB's own UnRAR), ZIP and 7z.
//!
//! An archive is listed first, then only its game files (`.nsp`, `.xci`, `.nsz`, `.xcz`, `.nup`) are
//! unpacked, flat, into a folder on the computer beside the archive. From there the usual
//! split/copy takes over, and the folder is removed when that is done.
//!
//! - **Parts.** A RAR in parts (`.part1.rar`, `.part01.rar`, `.r00`…) is opened from its first part,
//!   whichever part was chosen. A 7z or ZIP cut into raw pieces (`.7z.001`, `.zip.001`…) is read as
//!   one file across its pieces.
//! - **Checked.** All three formats carry a checksum (CRC) of every file, and each library checks it
//!   while unpacking: a damaged archive fails instead of handing on a damaged game.
//! - **Passwords.** Asked for when the archive needs one; a wrong one is said as such.
//! - **Progress and cancel** while unpacking, also inside one big file: RAR data is taken through
//!   UnRAR's callback rather than its "extract this file" call, so a 40 GB game can be stopped.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub const GAME_EXTS: [&str; 5] = ["nsp", "nsz", "xci", "xcz", "nup"];
/// The file Bunkatsu leaves in a folder it unpacked into, so it only ever deletes its own folders.
pub const MARKER: &str = ".bunkatsu-unpacked";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Rar,
    Zip,
    #[serde(rename = "7z")]
    SevenZ,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Entry {
    /// its path inside the archive
    pub name: String,
    pub size: u64,
    /// a game file, which is unpacked; the rest (.nfo, .txt…) is left in the archive
    pub game: bool,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ArchiveInfo {
    /// the part to open it from (the first one)
    pub path: PathBuf,
    pub kind: Kind,
    /// how many files the archive is spread over
    pub parts: u32,
    pub entries: Vec<Entry>,
    /// the size of the game files, unpacked
    pub game_bytes: u64,
    /// where its game files will be unpacked
    pub out_dir: PathBuf,
}

#[derive(Debug)]
pub enum Failure {
    Cancelled,
    /// the archive is locked with a password and none (or an empty one) was given
    NeedPassword,
    BadPassword,
    Error(String),
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Failure::Error(e.to_string())
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Cancelled => f.write_str("Stopped."),
            Failure::NeedPassword => f.write_str("This archive is locked with a password."),
            Failure::BadPassword => f.write_str("That password isn't the right one for this archive."),
            Failure::Error(e) => f.write_str(e),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// tests on sample archives that hold no games: take every file
    static TAKE_ALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn is_game_name(name: &str) -> bool {
    #[cfg(test)]
    if TAKE_ALL.with(|t| t.get()) {
        return true;
    }
    let n = name.to_ascii_lowercase();
    GAME_EXTS.iter().any(|e| n.ends_with(&format!(".{e}")))
}

/* ---------- which archive, and its parts ---------- */

/// "Game.part2.rar" → ("Game", 2, width 1); "Game.part02.rar" → width 2.
fn rar_part(name: &str) -> Option<(&str, u32, usize)> {
    let stem = name.strip_suffix(".rar").or_else(|| name.strip_suffix(".RAR"))?;
    let i = stem.to_ascii_lowercase().rfind(".part")?;
    let digits = &stem[i + 5..];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((&stem[..i], digits.parse().ok()?, digits.len()))
}

/// "Game.r00" → "Game" (the old naming: Game.rar, Game.r00, Game.r01…)
fn rar_old_part(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    let e = ext.to_ascii_lowercase();
    (e.len() == 3 && e.starts_with('r') && e[1..].bytes().all(|b| b.is_ascii_digit())).then_some(stem)
}

/// "Game.7z.001" → ("Game.7z", 1, width 3)
fn raw_piece(name: &str) -> Option<(&str, u32, usize)> {
    let (stem, ext) = name.rsplit_once('.')?;
    if ext.len() < 3 || !ext.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let lower = stem.to_ascii_lowercase();
    (lower.ends_with(".7z") || lower.ends_with(".zip")).then(|| (stem, ext.parse().unwrap_or(0), ext.len()))
}

/// The kind of archive a file is, by its name (parts included).
pub fn kind_of(path: &Path) -> Option<Kind> {
    let name = path.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".rar") || rar_old_part(name).is_some() {
        return Some(Kind::Rar);
    }
    if let Some((stem, _, _)) = raw_piece(name) {
        return Some(if stem.to_ascii_lowercase().ends_with(".7z") { Kind::SevenZ } else { Kind::Zip });
    }
    if lower.ends_with(".zip") {
        return Some(Kind::Zip);
    }
    if lower.ends_with(".7z") {
        return Some(Kind::SevenZ);
    }
    None
}

/// The part an archive is read from, and every part it has, in order.
fn parts_of(path: &Path, kind: Kind) -> (PathBuf, Vec<PathBuf>) {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let collect = |make: &dyn Fn(u32) -> PathBuf, from: u32| -> Vec<PathBuf> {
        (from..).map(make).take_while(|p| p.is_file()).collect()
    };
    match kind {
        Kind::Rar => {
            if let Some((stem, _, width)) = rar_part(name) {
                let make = |i: u32| dir.join(format!("{stem}.part{i:0width$}.rar"));
                let all = collect(&make, 1);
                return (make(1), all);
            }
            let stem = rar_old_part(name).unwrap_or_else(|| name.strip_suffix(".rar").or_else(|| name.strip_suffix(".RAR")).unwrap_or(name));
            let first = [dir.join(format!("{stem}.rar")), dir.join(format!("{stem}.RAR"))]
                .into_iter()
                .find(|p| p.is_file())
                .unwrap_or_else(|| path.to_path_buf());
            let mut all = vec![first.clone()];
            all.extend(collect(&|i| dir.join(format!("{stem}.r{i:02}")), 0));
            (first, all)
        }
        Kind::Zip | Kind::SevenZ => {
            if let Some((stem, _, width)) = raw_piece(name) {
                let make = |i: u32| dir.join(format!("{stem}.{i:0width$}"));
                let all = collect(&make, 1);
                return (make(1), all);
            }
            (path.to_path_buf(), vec![path.to_path_buf()])
        }
    }
}

/// The archive's name without its extensions and part numbers: "Kirby.part01.rar" → "Kirby".
fn archive_stem(first: &Path) -> String {
    let name = first.file_name().and_then(|n| n.to_str()).unwrap_or("archive");
    if let Some((s, _, _)) = rar_part(name) {
        return s.to_string();
    }
    let mut stem = name.to_string();
    for cut in [".001", ".rar", ".RAR", ".zip", ".ZIP", ".7z", ".7Z"] {
        if let Some(s) = stem.strip_suffix(cut) {
            stem = s.to_string();
        }
    }
    stem
}

/// Where an archive's game files go: a folder named after it, in `into` (the folder the user
/// chose) or else next to the archive. A folder of that name that Bunkatsu didn't make is never
/// written into: the next free "Name (2)", "Name (3)"… is used instead.
fn out_dir_for(first: &Path, into: Option<&Path>) -> PathBuf {
    let parent = into.map(Path::to_path_buf).unwrap_or_else(|| first.parent().unwrap_or(Path::new(".")).to_path_buf());
    own_folder(&parent, &archive_stem(first))
}

/// A folder called `name` in `parent` that Bunkatsu may write into: that one if it is free or
/// Bunkatsu's own (it holds the marker), else the next free "name (2)", "name (3)"…
pub(crate) fn own_folder(parent: &Path, name: &str) -> PathBuf {
    let mut dir = parent.join(name);
    let mut n = 2;
    while dir.exists() && !dir.join(MARKER).is_file() {
        dir = parent.join(format!("{name} ({n})"));
        n += 1;
    }
    dir
}

/// Pieces cut with a plain splitter (`.7z.001`, `.002`…) read as the one file they were.
struct Pieces {
    files: Vec<File>,
    sizes: Vec<u64>,
    pos: u64,
}

impl Pieces {
    fn open(paths: &[PathBuf]) -> io::Result<Self> {
        let files = paths.iter().map(File::open).collect::<io::Result<Vec<_>>>()?;
        let sizes = files.iter().map(|f| f.metadata().map(|m| m.len())).collect::<io::Result<Vec<_>>>()?;
        Ok(Self { files, sizes, pos: 0 })
    }
    fn len(&self) -> u64 {
        self.sizes.iter().sum()
    }
}

impl Read for Pieces {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut start = 0;
        for (i, &size) in self.sizes.iter().enumerate() {
            if self.pos < start + size {
                let f = &mut self.files[i];
                f.seek(SeekFrom::Start(self.pos - start))?;
                let want = buf.len().min((start + size - self.pos) as usize);
                let n = f.read(&mut buf[..want])?;
                self.pos += n as u64;
                return Ok(n);
            }
            start += size;
        }
        Ok(0)
    }
}

impl Seek for Pieces {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let len = self.len() as i128;
        let p = match to {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::End(n) => len + n as i128,
            SeekFrom::Current(n) => self.pos as i128 + n as i128,
        };
        if p < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

/* ---------- listing ---------- */

/// What is in the archive. `password` only matters for archives whose list is locked too.
#[cfg(test)]
pub fn list(path: &Path, password: Option<&str>) -> Result<ArchiveInfo, Failure> {
    list_into(path, password, None)
}

/// As [`list`], with the game files to be unpacked in a folder inside `into`.
pub fn list_into(path: &Path, password: Option<&str>, into: Option<&Path>) -> Result<ArchiveInfo, Failure> {
    let kind = kind_of(path).ok_or_else(|| Failure::Error("That isn't a RAR, ZIP or 7z archive.".into()))?;
    let (first, all) = parts_of(path, kind);
    if !first.is_file() {
        return Err(Failure::Error(format!(
            "The first part of this archive isn't there: {}. Put every part in the same folder.",
            first.file_name().unwrap_or_default().to_string_lossy()
        )));
    }
    let entries = match kind {
        Kind::Rar => rar::list(&first, password)?,
        Kind::Zip => {
            let z = zip::ZipArchive::new(Pieces::open(&all)?).map_err(zip_error)?;
            let mut z = z;
            let mut out = Vec::new();
            for i in 0..z.len() {
                let f = z.by_index_raw(i).map_err(zip_error)?;
                if !f.is_dir() {
                    out.push(Entry { name: f.name().to_string(), size: f.size(), game: is_game_name(f.name()) });
                }
            }
            out
        }
        Kind::SevenZ => {
            let pw = password.map(sevenz_rust2::Password::from).unwrap_or_else(sevenz_rust2::Password::empty);
            let r = sevenz_rust2::ArchiveReader::new(Pieces::open(&all)?, pw).map_err(sevenz_error)?;
            r.archive()
                .files
                .iter()
                .filter(|e| !e.is_directory && e.has_stream)
                .map(|e| Entry { name: e.name.clone(), size: e.size, game: is_game_name(&e.name) })
                .collect()
        }
    };
    let game_bytes = entries.iter().filter(|e| e.game).map(|e| e.size).sum();
    Ok(ArchiveInfo { out_dir: out_dir_for(&first, into), path: first, kind, parts: all.len().max(1) as u32, entries, game_bytes })
}

/* ---------- unpacking ---------- */

#[derive(Default)]
pub struct Control {
    pub cancel: AtomicBool,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
    /// the file being unpacked
    pub name: String,
}

/// Where one game file of the archive goes: its own name, flat in `out`, never over another.
fn target(out: &Path, inner: &str, taken: &mut Vec<PathBuf>) -> PathBuf {
    let base = inner.rsplit(['/', '\\']).next().unwrap_or(inner).to_string();
    let mut p = out.join(&base);
    let mut n = 2;
    while taken.contains(&p) {
        let (stem, ext) = base.rsplit_once('.').unwrap_or((&base, ""));
        p = out.join(format!("{stem} ({n}).{ext}"));
        n += 1;
    }
    taken.push(p.clone());
    p
}

/// Writes one unpacked file, counting it and watching for cancel. Removes it unless finished.
struct Sink<'a, F: FnMut(Progress)> {
    out: Option<(File, PathBuf)>,
    done: u64,
    total: u64,
    name: String,
    ctl: &'a Control,
    on: &'a mut F,
    shown: u64,
}

impl<'a, F: FnMut(Progress)> Sink<'a, F> {
    fn start(&mut self, path: PathBuf, name: &str) -> io::Result<()> {
        self.out = Some((File::create(&path)?, path));
        self.name = name.to_string();
        Ok(())
    }
    fn write(&mut self, data: &[u8]) -> Result<(), Failure> {
        if self.ctl.cancel.load(Ordering::Relaxed) {
            return Err(Failure::Cancelled);
        }
        if let Some((f, _)) = self.out.as_mut() {
            f.write_all(data).map_err(|e| Failure::Error(format!("Couldn't write the unpacked file: {e}")))?;
        }
        self.done += data.len() as u64;
        if self.done - self.shown >= 16 << 20 || self.done == self.total {
            self.shown = self.done;
            (self.on)(Progress { done: self.done, total: self.total, name: self.name.clone() });
        }
        Ok(())
    }
    /// The file is whole: keep it.
    fn finish(&mut self) -> Result<PathBuf, Failure> {
        let (f, p) = self.out.take().ok_or_else(|| Failure::Error("nothing was being unpacked".into()))?;
        f.sync_all()?;
        Ok(p)
    }
    /// Something went wrong: a half-written file is worth nothing.
    fn drop_partial(&mut self) {
        if let Some((_, p)) = self.out.take() {
            let _ = fs::remove_file(p);
        }
    }
}

/// Unpack the archive's game files into `info.out_dir`. Returns them, in the archive's order.
///
/// The folder gets a marker file, so that [`remove`] only ever deletes a folder Bunkatsu made.
/// Cancelling or failing removes what this run wrote.
pub fn extract(
    info: &ArchiveInfo,
    password: Option<&str>,
    ctl: &Control,
    mut on: impl FnMut(Progress),
) -> Result<Vec<PathBuf>, Failure> {
    let out = &info.out_dir;
    let made = !out.exists();
    fs::create_dir_all(out).map_err(|e| Failure::Error(format!("Can't create the folder to unpack into: {e}")))?;
    fs::write(out.join(MARKER), b"Made by Bunkatsu to unpack an archive. Safe to delete.\n")?;
    let mut sink = Sink { out: None, done: 0, total: info.game_bytes, name: String::new(), ctl, on: &mut on, shown: 0 };
    let mut taken = Vec::new();
    let (_, all) = parts_of(&info.path, info.kind);
    let result = match info.kind {
        Kind::Rar => rar::extract(&info.path, password, out, &mut sink, &mut taken),
        Kind::Zip => extract_zip(&all, password, out, &mut sink, &mut taken),
        Kind::SevenZ => extract_7z(&all, password, out, &mut sink, &mut taken),
    };
    if result.is_err() {
        sink.drop_partial();
        for p in &taken {
            let _ = fs::remove_file(p);
        }
        if made {
            let _ = remove(out);
        }
    }
    result
}

fn extract_zip<F: FnMut(Progress)>(
    all: &[PathBuf],
    password: Option<&str>,
    out: &Path,
    sink: &mut Sink<'_, F>,
    taken: &mut Vec<PathBuf>,
) -> Result<Vec<PathBuf>, Failure> {
    let mut z = zip::ZipArchive::new(Pieces::open(all)?).map_err(zip_error)?;
    let mut done = Vec::new();
    let mut buf = vec![0u8; 4 << 20];
    for i in 0..z.len() {
        let (name, game, locked) = {
            let f = z.by_index_raw(i).map_err(zip_error)?;
            (f.name().to_string(), !f.is_dir() && is_game_name(f.name()), f.encrypted())
        };
        if !game {
            continue;
        }
        let mut f = match (locked, password) {
            (true, None) | (true, Some("")) => return Err(Failure::NeedPassword),
            (true, Some(pw)) => z.by_index_decrypt(i, pw.as_bytes()).map_err(zip_error)?,
            (false, _) => z.by_index(i).map_err(zip_error)?,
        };
        sink.start(target(out, &name, taken), &name)?;
        loop {
            // the zip reader checks the CRC as it reaches the end, and fails if it doesn't match
            let n = f.read(&mut buf).map_err(|e| damaged(&name, e))?;
            if n == 0 {
                break;
            }
            sink.write(&buf[..n])?;
        }
        done.push(sink.finish()?);
    }
    Ok(done)
}

fn extract_7z<F: FnMut(Progress)>(
    all: &[PathBuf],
    password: Option<&str>,
    out: &Path,
    sink: &mut Sink<'_, F>,
    taken: &mut Vec<PathBuf>,
) -> Result<Vec<PathBuf>, Failure> {
    let pw = password.map(sevenz_rust2::Password::from).unwrap_or_else(sevenz_rust2::Password::empty);
    let mut r = sevenz_rust2::ArchiveReader::new(Pieces::open(all)?, pw).map_err(sevenz_error)?;
    let mut done = Vec::new();
    let mut stop: Option<Failure> = None;
    let mut buf = vec![0u8; 4 << 20];
    // a solid 7z can only be read front to back: the other files are read through and dropped
    let res = r.for_each_entries(|e, rd| {
        if e.is_directory || !is_game_name(&e.name) {
            io::copy(rd, &mut io::sink())?;
            return Ok(true);
        }
        if let Err(err) = sink.start(target(out, &e.name, taken), &e.name) {
            stop = Some(err.into());
            return Ok(false);
        }
        loop {
            let n = rd.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if let Err(f) = sink.write(&buf[..n]) {
                stop = Some(f);
                return Ok(false);
            }
        }
        match sink.finish() {
            Ok(p) => done.push(p),
            Err(f) => {
                stop = Some(f);
                return Ok(false);
            }
        }
        Ok(true)
    });
    if let Some(f) = stop {
        return Err(f);
    }
    res.map_err(sevenz_error)?;
    Ok(done)
}

/// Delete a folder Bunkatsu unpacked into (it holds the marker file), and nothing else.
pub fn remove(dir: &Path) -> Result<(), String> {
    if !dir.join(MARKER).is_file() {
        return Err("That folder wasn't made by Bunkatsu, so it is left alone.".into());
    }
    fs::remove_dir_all(dir).map_err(|e| format!("Couldn't delete the unpacked files: {e}"))
}

fn damaged(name: &str, e: io::Error) -> Failure {
    Failure::Error(format!("“{name}” is damaged in the archive ({e}). Download it again."))
}

fn zip_error(e: zip::result::ZipError) -> Failure {
    use zip::result::ZipError as Z;
    match e {
        Z::InvalidPassword => Failure::BadPassword,
        Z::UnsupportedArchive(m) if m == Z::PASSWORD_REQUIRED => Failure::NeedPassword,
        Z::Io(e) => Failure::Error(format!("Couldn't read the ZIP: {e}")),
        e => Failure::Error(format!("Couldn't read the ZIP: {e}")),
    }
}

fn sevenz_error(e: sevenz_rust2::Error) -> Failure {
    use sevenz_rust2::Error as E;
    match e {
        E::PasswordRequired => Failure::NeedPassword,
        E::MaybeBadPassword(_) => Failure::BadPassword,
        E::ChecksumVerificationFailed => Failure::Error("A file in the 7z is damaged (its checksum doesn't match). Download it again.".into()),
        e => Failure::Error(format!("Couldn't read the 7z: {e}")),
    }
}

/* ---------- RAR, through RARLAB's UnRAR ---------- */

mod rar {
    use super::{is_game_name, target, Entry, Failure, Progress, Sink};
    use std::cell::RefCell;
    use std::ffi::CString;
    use std::os::raw::c_int;
    use std::path::{Path, PathBuf};
    use unrar_sys as native;

    /// What the callback works with, for the run on this thread. UnRAR calls back on the thread
    /// that called it, so a thread-local is enough; it keeps a pointer out of UnRAR's `LPARAM`,
    /// which is 32 bits on 64-bit Windows.
    struct Ctx {
        /// where UCM_PROCESSDATA goes; `None` while listing
        /// valid only while `extract` runs, on its own stack
        write: Option<*mut (dyn FnMut(&[u8]) -> Result<(), Failure> + 'static)>,
        failure: Option<Failure>,
        missing_part: Option<String>,
        asked_password: bool,
        /// given to UnRAR when it asks (it asks while opening when the names are locked too)
        password: Option<String>,
        times_asked: u32,
    }

    thread_local! {
        static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    }

    extern "C" fn callback(msg: native::UINT, _user: native::LPARAM, p1: native::LPARAM, p2: native::LPARAM) -> c_int {
        CTX.with(|c| {
            let mut c = c.borrow_mut();
            let Some(ctx) = c.as_mut() else { return -1 };
            match msg {
                native::UCM_CHANGEVOLUMEW | native::UCM_CHANGEVOLUME => {
                    if p2 == native::RAR_VOL_ASK {
                        // the next part isn't there: say which, and stop
                        let name = if msg == native::UCM_CHANGEVOLUMEW {
                            unsafe { widestring::WideCStr::from_ptr_truncate(p1 as *const _, 2048) }
                                .map(|s| s.to_string_lossy())
                                .unwrap_or_default()
                        } else {
                            unsafe { std::ffi::CStr::from_ptr(p1 as *const _) }.to_string_lossy().into_owned()
                        };
                        ctx.missing_part = Some(name);
                        -1
                    } else {
                        0
                    }
                }
                native::UCM_PROCESSDATA => {
                    let data = unsafe { std::slice::from_raw_parts(p1 as *const u8, p2 as usize) };
                    if let Some(w) = ctx.write {
                        if let Err(f) = unsafe { (*w)(data) } {
                            ctx.failure = Some(f);
                            return -1;
                        }
                    }
                    0
                }
                native::UCM_NEEDPASSWORD | native::UCM_NEEDPASSWORDW => {
                    ctx.asked_password = true;
                    ctx.times_asked += 1;
                    let Some(pw) = ctx.password.as_deref().filter(|_| ctx.times_asked <= 4) else { return -1 };
                    let room = (p2 as usize).saturating_sub(1);
                    if msg == native::UCM_NEEDPASSWORDW {
                        #[cfg(windows)]
                        let units: Vec<native::WCHAR> = pw.encode_utf16().map(|u| u as native::WCHAR).collect();
                        #[cfg(not(windows))]
                        let units: Vec<native::WCHAR> = pw.chars().map(|c| c as u32 as native::WCHAR).collect();
                        if units.len() > room {
                            return -1;
                        }
                        let buf = p1 as *mut native::WCHAR;
                        unsafe {
                            std::ptr::copy_nonoverlapping(units.as_ptr(), buf, units.len());
                            *buf.add(units.len()) = 0;
                        }
                    } else {
                        let bytes = pw.as_bytes();
                        if bytes.len() > room {
                            return -1;
                        }
                        let buf = p1 as *mut u8;
                        unsafe {
                            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
                            *buf.add(bytes.len()) = 0;
                        }
                    }
                    1
                }
                _ => 0,
            }
        })
    }

    struct Handle(*const native::Handle);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { native::RARCloseArchive(self.0) };
            CTX.with(|c| c.borrow_mut().take());
        }
    }

    fn open(path: &Path, mode: u32, password: Option<&str>) -> Result<Handle, Failure> {
        let given = password.filter(|p| !p.is_empty()).map(str::to_string);
        CTX.with(|c| *c.borrow_mut() = Some(Ctx { write: None, failure: None, missing_part: None, asked_password: false, password: given, times_asked: 0 }));
        #[cfg(any(target_os = "linux", target_os = "netbsd"))]
        let name = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| Failure::Error("Odd file name.".into()))?;
        #[cfg(not(any(target_os = "linux", target_os = "netbsd")))]
        let name = widestring::WideCString::from_os_str(path).map_err(|_| Failure::Error("Odd file name.".into()))?;
        let mut data = native::OpenArchiveDataEx::new(name.as_ptr() as *const _, mode);
        data.callback = Some(callback);
        let h = unsafe { native::RAROpenArchiveEx(&mut data as *mut _) };
        if h.is_null() || data.open_result != 0 {
            if !h.is_null() {
                unsafe { native::RARCloseArchive(h) };
            }
            return Err(code_failure(data.open_result as c_int, None));
        }
        let h = Handle(h);
        if let Some(pw) = password.filter(|p| !p.is_empty()) {
            let pw = CString::new(pw).map_err(|_| Failure::BadPassword)?;
            unsafe { native::RARSetPassword(h.0, pw.as_ptr() as *const _) };
        }
        Ok(h)
    }

    /// What went wrong, from UnRAR's code and what the callback saw.
    fn code_failure(code: c_int, name: Option<&str>) -> Failure {
        let (failure, missing, asked) = CTX.with(|c| {
            c.borrow_mut().as_mut().map_or((None, None, false), |x| (x.failure.take(), x.missing_part.take(), x.asked_password))
        });
        if let Some(f) = failure {
            return f;
        }
        if let Some(p) = missing {
            let p = Path::new(&p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(p);
            return Failure::Error(format!("A part of this archive is missing: {p}. Put every part in the same folder."));
        }
        match code {
            native::ERAR_MISSING_PASSWORD => Failure::NeedPassword,
            native::ERAR_BAD_PASSWORD => Failure::BadPassword,
            _ if asked => Failure::NeedPassword,
            native::ERAR_BAD_DATA => Failure::Error(match name {
                Some(n) => format!("“{n}” is damaged in the archive (its checksum doesn't match), or the password is wrong. Download it again."),
                None => "The archive is damaged. Download it again.".into(),
            }),
            native::ERAR_BAD_ARCHIVE | native::ERAR_UNKNOWN_FORMAT => Failure::Error("That file isn't a RAR archive UnRAR can read.".into()),
            native::ERAR_EOPEN => Failure::Error("Couldn't open the archive (or one of its parts).".into()),
            native::ERAR_EREAD => Failure::Error("Couldn't read the archive: the disk gave an error.".into()),
            native::ERAR_NO_MEMORY => Failure::Error("Not enough memory to unpack this archive.".into()),
            c => Failure::Error(format!("UnRAR stopped with error {c}.")),
        }
    }

    fn header_name(h: &native::HeaderDataEx) -> String {
        let units = h.filename_w.iter().take_while(|&&c| c != 0);
        // wchar_t is UTF-16 on Windows, UTF-32 elsewhere
        #[cfg(windows)]
        let name: String = char::decode_utf16(units.map(|&c| c as u16)).map(|c| c.unwrap_or('\u{FFFD}')).collect();
        #[cfg(not(windows))]
        let name: String = units.map(|&c| char::from_u32(c as u32).unwrap_or('\u{FFFD}')).collect();
        name
    }

    fn header_size(h: &native::HeaderDataEx) -> u64 {
        (h.unp_size as u64) | ((h.unp_size_high as u64) << 32)
    }

    /// Walk the archive: `each(name, size, is_dir)` says whether to take the file's data.
    fn walk(
        h: &Handle,
        mut each: impl FnMut(&str, u64, bool) -> Result<bool, Failure>,
        mut after: impl FnMut(&str) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        loop {
            let mut header = Box::new(native::HeaderDataEx::default());
            let r = unsafe { native::RARReadHeaderEx(h.0, &mut *header as *mut _) };
            if r == native::ERAR_END_ARCHIVE {
                return Ok(());
            }
            if r != native::ERAR_SUCCESS {
                return Err(code_failure(r, None));
            }
            let name = header_name(&header);
            let is_dir = header.flags & native::RHDF_DIRECTORY != 0;
            let take = each(&name, header_size(&header), is_dir)?;
            let op = if take { native::RAR_TEST } else { native::RAR_SKIP };
            let r = unsafe { native::RARProcessFile(h.0, op, std::ptr::null(), std::ptr::null()) };
            if r != native::ERAR_SUCCESS {
                return Err(code_failure(r, Some(&name)));
            }
            if take {
                after(&name)?;
            }
        }
    }

    pub fn list(first: &Path, password: Option<&str>) -> Result<Vec<Entry>, Failure> {
        let h = open(first, native::RAR_OM_LIST, password)?;
        let mut out = Vec::new();
        walk(
            &h,
            |name, size, is_dir| {
                if !is_dir {
                    out.push(Entry { name: name.to_string(), size, game: is_game_name(name) });
                }
                Ok(false)
            },
            |_| Ok(()),
        )?;
        Ok(out)
    }

    pub fn extract<F: FnMut(Progress)>(
        first: &Path,
        password: Option<&str>,
        out: &Path,
        sink: &mut Sink<'_, F>,
        taken: &mut Vec<PathBuf>,
    ) -> Result<Vec<PathBuf>, Failure> {
        let h = open(first, native::RAR_OM_EXTRACT, password)?;
        // the callback writes through this pointer while RARProcessFile runs on this thread
        let sink_ptr: *mut Sink<'_, F> = sink;
        let mut write = |data: &[u8]| unsafe { (*sink_ptr).write(data) };
        let write: &mut (dyn FnMut(&[u8]) -> Result<(), Failure> + '_) = &mut write;
        // the lifetime is erased; the pointer is cleared below before `write` goes out of scope
        let write: *mut (dyn FnMut(&[u8]) -> Result<(), Failure> + 'static) = unsafe { std::mem::transmute(write) };
        CTX.with(|c| {
            if let Some(ctx) = c.borrow_mut().as_mut() {
                ctx.write = Some(write);
            }
        });
        let mut done = Vec::new();
        let r = walk(
            &h,
            |name, _size, is_dir| {
                if is_dir || !is_game_name(name) {
                    return Ok(false);
                }
                unsafe { (*sink_ptr).start(target(out, name, taken), name)? };
                Ok(true)
            },
            |_| {
                done.push(unsafe { (*sink_ptr).finish()? });
                Ok(())
            },
        );
        CTX.with(|c| {
            if let Some(ctx) = c.borrow_mut().as_mut() {
                ctx.write = None;
            }
        });
        drop(h);
        r.map(|_| done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_archives_and_their_parts() {
        assert_eq!(kind_of(Path::new("/a/Game.rar")), Some(Kind::Rar));
        assert_eq!(kind_of(Path::new("/a/Game.part2.rar")), Some(Kind::Rar));
        assert_eq!(kind_of(Path::new("/a/Game.r00")), Some(Kind::Rar));
        assert_eq!(kind_of(Path::new("/a/Game.zip")), Some(Kind::Zip));
        assert_eq!(kind_of(Path::new("/a/Game.7z")), Some(Kind::SevenZ));
        assert_eq!(kind_of(Path::new("/a/Game.7z.002")), Some(Kind::SevenZ));
        assert_eq!(kind_of(Path::new("/a/Game.zip.001")), Some(Kind::Zip));
        assert_eq!(kind_of(Path::new("/a/Game.nsp")), None);
        assert_eq!(kind_of(Path::new("/a/Game.nup.001")), None);
        assert_eq!(rar_part("G.part02.rar"), Some(("G", 2, 2)));
        assert_eq!(out_dir_for(Path::new("/nowhere/Kirby [0100].part01.rar"), None), PathBuf::from("/nowhere/Kirby [0100]"));
        assert_eq!(out_dir_for(Path::new("/nowhere/Game.7z.001"), None), PathBuf::from("/nowhere/Game"));
        assert_eq!(out_dir_for(Path::new("/nowhere/Game.zip"), Some(Path::new("/games"))), PathBuf::from("/games/Game"));
    }

    #[test]
    fn never_writes_into_a_folder_it_did_not_make() {
        let d = tempfile::tempdir().unwrap();
        let arc = d.path().join("Game.rar");
        fs::create_dir(d.path().join("Game")).unwrap(); // the user's own folder
        assert_eq!(out_dir_for(&arc, None), d.path().join("Game (2)"));
        fs::create_dir(d.path().join("Game (2)")).unwrap();
        fs::write(d.path().join("Game (2)").join(MARKER), b"").unwrap(); // Bunkatsu's, from last time
        assert_eq!(out_dir_for(&arc, None), d.path().join("Game (2)"));
    }

    #[test]
    fn reads_pieces_as_one_file() {
        let d = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let paths: Vec<PathBuf> = data
            .chunks(3000)
            .enumerate()
            .map(|(i, c)| {
                let p = d.path().join(format!("x.7z.{:03}", i + 1));
                fs::write(&p, c).unwrap();
                p
            })
            .collect();
        let mut r = Pieces::open(&paths).unwrap();
        let mut all = Vec::new();
        r.read_to_end(&mut all).unwrap();
        assert_eq!(all, data);
        r.seek(SeekFrom::Start(2990)).unwrap();
        let mut b = [0u8; 20];
        r.read_exact(&mut b).unwrap();
        assert_eq!(&b[..], &data[2990..3010]);
        r.seek(SeekFrom::End(-5)).unwrap();
        let mut t = Vec::new();
        r.read_to_end(&mut t).unwrap();
        assert_eq!(t, &data[9995..]);
        let (first, all) = parts_of(&paths[2], Kind::SevenZ);
        assert_eq!(first, paths[0]);
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn remove_leaves_other_folders_alone() {
        let d = tempfile::tempdir().unwrap();
        let mine = d.path().join("mine");
        fs::create_dir(&mine).unwrap();
        fs::write(mine.join(MARKER), b"").unwrap();
        let theirs = d.path().join("theirs");
        fs::create_dir(&theirs).unwrap();
        assert!(remove(&theirs).is_err());
        assert!(theirs.exists());
        remove(&mine).unwrap();
        assert!(!mine.exists());
    }
}

/// RAR, on the sample archives the unrar crate ships (made with RARLAB's rar).
#[cfg(test)]
mod rar_samples {
    use super::*;

    fn samples() -> PathBuf {
        let reg = PathBuf::from(std::env::var("CARGO_HOME").unwrap_or_else(|_| format!("{}/.cargo", std::env::var("HOME").unwrap())));
        let src = reg.join("registry/src");
        for idx in fs::read_dir(&src).unwrap().flatten() {
            let d = idx.path().join("unrar-0.5.8/data");
            if d.is_dir() {
                return d;
            }
        }
        panic!("unrar sample data not found");
    }

    /// a copy in a temp folder, so unpacking beside it touches nothing real
    fn copy(names: &[&str]) -> (tempfile::TempDir, Vec<PathBuf>) {
        let d = tempfile::tempdir().unwrap();
        let s = samples();
        let out = names.iter().map(|n| {
            let to = d.path().join(n);
            fs::copy(s.join(n), &to).unwrap();
            to
        }).collect();
        (d, out)
    }

    #[test]
    fn rar_with_a_password() {
        TAKE_ALL.with(|t| t.set(true));
        let (_d, p) = copy(&["crypted.rar"]);
        let info = list(&p[0], None).unwrap();
        assert_eq!(info.kind, Kind::Rar);
        assert_eq!(info.entries.len(), 1, "{:?}", info.entries);
        assert!(matches!(extract(&info, None, &Control::default(), |_| {}), Err(Failure::NeedPassword)));
        assert!(!info.out_dir.exists(), "nothing left behind");
        let bad = extract(&info, Some("wrong"), &Control::default(), |_| {});
        assert!(matches!(bad, Err(Failure::BadPassword) | Err(Failure::Error(_))), "{bad:?}");
        let mut seen = 0;
        let files = extract(&info, Some("unrar"), &Control::default(), |pr| seen = pr.done).unwrap();
        assert_eq!(fs::read_to_string(&files[0]).unwrap(), "target\nCargo.lock\n");
        assert_eq!(seen, info.game_bytes);
        remove(&info.out_dir).unwrap();
    }

    #[test]
    fn rar_whose_list_is_locked_too() {
        TAKE_ALL.with(|t| t.set(true));
        let (_d, p) = copy(&["comment-hpw-password.rar"]);
        assert!(matches!(list(&p[0], None), Err(Failure::NeedPassword)), "{:?}", list(&p[0], None).err());
        let info = list(&p[0], Some("password")).unwrap();
        let files = extract(&info, Some("password"), &Control::default(), |_| {}).unwrap();
        assert_eq!(fs::read_to_string(&files[0]).unwrap(), "target\nCargo.lock\n");
    }

    #[test]
    fn rar_with_a_missing_part_says_so() {
        TAKE_ALL.with(|t| t.set(true));
        let (_d, p) = copy(&["archive.part1.rar"]);
        let err = match list(&p[0], None) {
            Ok(info) => extract(&info, None, &Control::default(), |_| {}).unwrap_err(),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(msg.contains("missing") && msg.contains("archive.part2.rar"), "{msg}");
    }

    #[test]
    fn rar_part_chosen_from_the_middle_opens_from_the_first() {
        let (_d, p) = copy(&["archive.part1.rar"]);
        let two = p[0].with_file_name("archive.part2.rar");
        fs::write(&two, b"x").unwrap();
        let (first, all) = parts_of(&two, Kind::Rar);
        assert_eq!(first, p[0]);
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn rar_cancel_leaves_nothing() {
        TAKE_ALL.with(|t| t.set(true));
        let (_d, p) = copy(&["solid.rar"]);
        let info = list(&p[0], None).unwrap();
        let ctl = Control::default();
        ctl.cancel.store(true, Ordering::Relaxed);
        let r = extract(&info, None, &ctl, |_| {});
        // an empty file never writes data, so nothing to cancel in it; otherwise it must be Cancelled
        if info.game_bytes > 0 {
            assert!(matches!(r, Err(Failure::Cancelled)), "{r:?}");
            assert!(!info.out_dir.exists());
        }
    }
}

/// Tests on real archives made with the tools installed (7z; `rar` when it is there).
/// Run with `cargo test -- --ignored real_archives --nocapture`.
#[cfg(test)]
mod real {
    use super::*;
    use std::process::Command;

    fn have(tool: &str) -> bool {
        Command::new(tool).arg("--help").output().is_ok()
    }

    fn game_files(dir: &Path) -> (PathBuf, Vec<u8>, PathBuf, Vec<u8>) {
        let a: Vec<u8> = (0..5_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        let b: Vec<u8> = (0..300_000u32).map(|i| (i % 7) as u8).collect();
        let pa = dir.join("Game [0100AAAA00000000][v0].nsp");
        let pb = dir.join("Game [0100AAAA00000800][v65536].nsp");
        fs::write(&pa, &a).unwrap();
        fs::write(&pb, &b).unwrap();
        fs::write(dir.join("readme.nfo"), b"not a game").unwrap();
        (pa, a, pb, b)
    }

    fn check(archive: &Path, password: Option<&str>, a: &[u8], b: &[u8]) {
        let info = list(archive, password).unwrap();
        assert_eq!(info.entries.iter().filter(|e| e.game).count(), 2, "{:?}", info.entries);
        assert_eq!(info.entries.len(), 3);
        assert_eq!(info.game_bytes, (a.len() + b.len()) as u64);
        let mut seen = 0;
        let files = extract(&info, password, &Control::default(), |p| seen = p.done).unwrap();
        assert_eq!(seen, info.game_bytes);
        assert_eq!(files.len(), 2);
        let got: Vec<Vec<u8>> = files.iter().map(|f| fs::read(f).unwrap()).collect();
        assert!(got.contains(&a.to_vec()) && got.contains(&b.to_vec()));
        assert!(!info.out_dir.join("readme.nfo").exists(), "only the games are unpacked");
        remove(&info.out_dir).unwrap();
    }

    #[test]
    #[ignore]
    fn real_archives() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        fs::create_dir(&src).unwrap();
        let (_, a, _, b) = game_files(&src);
        let arc = d.path().join("arc");
        fs::create_dir(&arc).unwrap();
        let sevenz = |args: &[&str]| {
            let ok = Command::new("7z").args(args).current_dir(&src).output().unwrap();
            assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
        };
        let at = |n: &str| arc.join(n).to_string_lossy().into_owned();

        // plain 7z, 7z in pieces, locked 7z, zip, locked zip (AES)
        sevenz(&["a", "-t7z", &at("plain.7z"), "."]);
        check(&arc.join("plain.7z"), None, &a, &b);
        sevenz(&["a", "-t7z", "-v1m", &at("cut.7z"), "."]);
        check(&arc.join("cut.7z.003"), None, &a, &b);
        sevenz(&["a", "-t7z", "-psecret", "-mhe=on", &at("locked.7z"), "."]);
        assert!(matches!(list(&arc.join("locked.7z"), None), Err(Failure::NeedPassword)));
        check(&arc.join("locked.7z"), Some("secret"), &a, &b);
        sevenz(&["a", "-tzip", &at("plain.zip"), "."]);
        check(&arc.join("plain.zip"), None, &a, &b);
        sevenz(&["a", "-tzip", "-psecret", "-mem=AES256", &at("locked.zip"), "."]);
        let info = list(&arc.join("locked.zip"), None).unwrap();
        assert!(matches!(extract(&info, None, &Control::default(), |_| {}), Err(Failure::NeedPassword)));
        assert!(!info.out_dir.exists(), "nothing left behind");
        assert!(matches!(extract(&info, Some("nope"), &Control::default(), |_| {}), Err(Failure::BadPassword)));
        check(&arc.join("locked.zip"), Some("secret"), &a, &b);

        // a damaged 7z fails instead of handing on a damaged game
        let mut bytes = fs::read(arc.join("plain.zip")).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        fs::write(arc.join("broken.zip"), &bytes).unwrap();
        let info = list(&arc.join("broken.zip"), None).unwrap();
        assert!(extract(&info, None, &Control::default(), |_| {}).is_err());

        // cancelling leaves nothing behind
        let info = list(&arc.join("plain.7z"), None).unwrap();
        let ctl = Control::default();
        ctl.cancel.store(true, Ordering::Relaxed);
        assert!(matches!(extract(&info, None, &ctl, |_| {}), Err(Failure::Cancelled)));
        assert!(!info.out_dir.exists());

        // RAR: made with `rar` when installed, else any RAR files in BUNKATSU_RAR_DIR
        if have("rar") {
            let rar = |args: &[&str]| {
                let ok = Command::new("rar").args(args).current_dir(&src).output().unwrap();
                assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stdout));
            };
            rar(&["a", "-ep", "-ma5", &at("plain.rar"), "."]);
            check(&arc.join("plain.rar"), None, &a, &b);
            rar(&["a", "-ep", "-v1m", &at("cut.rar"), "."]);
            check(&arc.join("cut.part3.rar"), None, &a, &b);
            fs::remove_file(arc.join("cut.part2.rar")).unwrap();
            let info = list(&arc.join("cut.part1.rar"), None);
            let err = match info {
                Ok(i) => extract(&i, None, &Control::default(), |_| {}).unwrap_err(),
                Err(e) => e,
            };
            assert!(format!("{err}").contains("missing"), "{err}");
            rar(&["a", "-ep", "-hpsecret", &at("locked.rar"), "."]);
            assert!(matches!(list(&arc.join("locked.rar"), None), Err(Failure::NeedPassword)));
            check(&arc.join("locked.rar"), Some("secret"), &a, &b);
            println!("RAR: made and checked with rar");
        } else {
            println!("RAR: `rar` isn't installed; set BUNKATSU_RAR to a .rar holding two .nsp files to test it");
        }
        if let Ok(p) = std::env::var("BUNKATSU_RAR") {
            let info = list(Path::new(&p), None).unwrap();
            println!("{} parts, {:?}", info.parts, info.entries);
            let files = extract(&info, None, &Control::default(), |_| {}).unwrap();
            println!("unpacked {files:?}");
            remove(&info.out_dir).unwrap();
        }
    }
}
