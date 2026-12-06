//! RomFS images: a game's `romfs/` folder packed into one `romfs.bin`, the form nx2-flow serves
//! a large game from ("a game of many thousands of files can then start with all of its files").
//!
//! The layout is the Switch's level-3 RomFS, as Nintendo's tools, hacPack and Atmosphère build it:
//!
//! ```text
//! 0x000  header (0x50): its size, then offset + size of the directory hash table, directory
//!        table, file hash table and file table, then where the file data starts
//! 0x200  file data, each file starting on a 16-byte boundary
//! ...    the four tables, from the next 4-byte boundary
//! ```
//!
//! Every directory and file entry is also chained into a hash table by (parent, name), which is how
//! the console finds a path without walking the tree. [`Image`] reads an image back the same way,
//! so the tests check what the console would see.
//!
//! The image is planned first (names, sizes, every offset) and then written front to back in one
//! pass, so it can go straight into a file of any size with steady progress.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const EMPTY: u32 = 0xFFFF_FFFF;
const HEADER_SIZE: u64 = 0x50;
pub const BODY_OFFSET: u64 = 0x200;
const DIR_ENTRY: u64 = 0x18;
const FILE_ENTRY: u64 = 0x20;

fn align(v: u64, a: u64) -> u64 {
    v.div_ceil(a) * a
}

/// The hash a RomFS keys an entry by: its parent directory's offset and its name.
pub fn path_hash(parent: u32, name: &[u8]) -> u32 {
    let mut h = parent ^ 123_456_789;
    for &b in name {
        h = h.rotate_right(5) ^ b as u32;
    }
    h
}

/// How many buckets a hash table of `n` entries gets (the same rule as Nintendo's tools).
fn bucket_count(n: usize) -> u32 {
    let n = n as u32;
    if n < 3 {
        3
    } else if n < 19 {
        n | 1
    } else {
        let mut c = n;
        while [2, 3, 5, 7, 11, 13, 17].iter().any(|p| c % p == 0) {
            c += 1;
        }
        c
    }
}

struct Dir {
    name: Vec<u8>,
    parent: usize,
    path: PathBuf,
    dirs: Vec<usize>,
    files: Vec<usize>,
    off: u32,
    next_in_bucket: u32,
}

struct FileEntry {
    name: Vec<u8>,
    parent: usize,
    src: PathBuf,
    size: u64,
    /// where its data starts, from the start of the file data
    data: u64,
    off: u32,
    next_in_bucket: u32,
}

/// A planned image: every offset is known before a byte is written.
pub struct Plan {
    dirs: Vec<Dir>,
    files: Vec<FileEntry>,
    header: [u8; HEADER_SIZE as usize],
    tables: Vec<u8>,
    tables_at: u64,
    /// the size of the image
    pub size: u64,
    /// the size of the files packed into it
    pub data_bytes: u64,
}

#[derive(Debug)]
pub enum Failure {
    Cancelled,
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
            Failure::Error(e) => f.write_str(e),
        }
    }
}

fn name_bytes(p: &Path) -> Result<Vec<u8>, Failure> {
    let n = p.file_name().ok_or_else(|| Failure::Error(format!("{} has no name", p.display())))?;
    n.to_str()
        .map(|s| s.as_bytes().to_vec())
        .ok_or_else(|| Failure::Error(format!("“{}” has a name that isn't valid text, which a RomFS can't hold.", n.to_string_lossy())))
}

impl Plan {
    /// Read the folder (names and sizes only) and work out the whole image.
    pub fn new(root: &Path) -> Result<Self, Failure> {
        if !root.is_dir() {
            return Err(Failure::Error(format!("{} isn't a folder.", root.display())));
        }
        let mut dirs = vec![Dir { name: Vec::new(), parent: 0, path: root.to_path_buf(), dirs: vec![], files: vec![], off: 0, next_in_bucket: EMPTY }];
        let mut files: Vec<FileEntry> = Vec::new();

        // breadth first: a directory's children are listed together, sorted by name
        let mut i = 0;
        while i < dirs.len() {
            let mut entries: Vec<(Vec<u8>, PathBuf, fs::Metadata)> = Vec::new();
            for e in fs::read_dir(&dirs[i].path).map_err(|e| Failure::Error(format!("Can't read {}: {e}", dirs[i].path.display())))? {
                let e = e?;
                let p = e.path();
                let m = fs::metadata(&p).map_err(|e| Failure::Error(format!("Can't read {}: {e}", p.display())))?;
                entries.push((name_bytes(&p)?, p, m));
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, path, m) in entries {
                if m.is_dir() {
                    let id = dirs.len();
                    dirs.push(Dir { name, parent: i, path, dirs: vec![], files: vec![], off: 0, next_in_bucket: EMPTY });
                    dirs[i].dirs.push(id);
                } else if m.is_file() {
                    let id = files.len();
                    files.push(FileEntry { name, parent: i, src: path, size: m.len(), data: 0, off: 0, next_in_bucket: EMPTY });
                    dirs[i].files.push(id);
                }
            }
            i += 1;
        }

        // where each entry sits in its table, and where each file's data goes
        let mut off = 0u64;
        for d in &mut dirs {
            d.off = off as u32;
            off += DIR_ENTRY + align(d.name.len() as u64, 4);
        }
        let dir_table = off;
        let mut off = 0u64;
        let mut data = 0u64;
        for f in &mut files {
            f.off = off as u32;
            off += FILE_ENTRY + align(f.name.len() as u64, 4);
            f.data = align(data, 0x10);
            data = f.data + f.size;
        }
        let file_table = off;
        if dir_table > u32::MAX as u64 || file_table > u32::MAX as u64 {
            return Err(Failure::Error("Too many files for one RomFS.".into()));
        }

        // the hash tables: each bucket points at a chain of entries through `next_in_bucket`
        let db = bucket_count(dirs.len());
        let mut dir_buckets = vec![EMPTY; db as usize];
        for k in 0..dirs.len() {
            let parent_off = dirs[dirs[k].parent].off;
            let b = (path_hash(parent_off, &dirs[k].name) % db) as usize;
            dirs[k].next_in_bucket = dir_buckets[b];
            dir_buckets[b] = dirs[k].off;
        }
        let fb = bucket_count(files.len());
        let mut file_buckets = vec![EMPTY; fb as usize];
        for k in 0..files.len() {
            let parent_off = dirs[files[k].parent].off;
            let b = (path_hash(parent_off, &files[k].name) % fb) as usize;
            files[k].next_in_bucket = file_buckets[b];
            file_buckets[b] = files[k].off;
        }

        // the tables, as bytes
        let mut t = Vec::with_capacity((db as u64 * 4 + dir_table + fb as u64 * 4 + file_table) as usize);
        let u32s = |t: &mut Vec<u8>, v: u32| t.extend_from_slice(&v.to_le_bytes());
        for b in &dir_buckets {
            u32s(&mut t, *b);
        }
        let first = |list: &[usize], off: &dyn Fn(usize) -> u32| list.first().map_or(EMPTY, |&x| off(x));
        let after = |list: &[usize], me: usize, off: &dyn Fn(usize) -> u32| {
            let pos = list.iter().position(|&x| x == me).unwrap();
            list.get(pos + 1).map_or(EMPTY, |&x| off(x))
        };
        let dir_off = |x: usize| dirs[x].off;
        let file_off = |x: usize| files[x].off;
        for (k, d) in dirs.iter().enumerate() {
            u32s(&mut t, dirs[d.parent].off);
            u32s(&mut t, if k == 0 { EMPTY } else { after(&dirs[d.parent].dirs, k, &dir_off) });
            u32s(&mut t, first(&d.dirs, &dir_off));
            u32s(&mut t, first(&d.files, &file_off));
            u32s(&mut t, d.next_in_bucket);
            u32s(&mut t, d.name.len() as u32);
            t.extend_from_slice(&d.name);
            t.resize(align(t.len() as u64, 4) as usize, 0);
        }
        for b in &file_buckets {
            u32s(&mut t, *b);
        }
        for (k, f) in files.iter().enumerate() {
            u32s(&mut t, dirs[f.parent].off);
            u32s(&mut t, after(&dirs[f.parent].files, k, &file_off));
            t.extend_from_slice(&f.data.to_le_bytes());
            t.extend_from_slice(&f.size.to_le_bytes());
            u32s(&mut t, f.next_in_bucket);
            u32s(&mut t, f.name.len() as u32);
            t.extend_from_slice(&f.name);
            t.resize(align(t.len() as u64, 4) as usize, 0);
        }

        let tables_at = align(BODY_OFFSET + data, 4);
        let dir_hash_at = tables_at;
        let dir_meta_at = dir_hash_at + db as u64 * 4;
        let file_hash_at = dir_meta_at + dir_table;
        let file_meta_at = file_hash_at + fb as u64 * 4;
        let size = file_meta_at + file_table;
        debug_assert_eq!(size - tables_at, t.len() as u64);

        let mut header = [0u8; HEADER_SIZE as usize];
        for (i, v) in [HEADER_SIZE, dir_hash_at, db as u64 * 4, dir_meta_at, dir_table, file_hash_at, fb as u64 * 4, file_meta_at, file_table, BODY_OFFSET]
            .iter()
            .enumerate()
        {
            header[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
        }
        let data_bytes = files.iter().map(|f| f.size).sum();
        Ok(Plan { dirs, files, header, tables: t, tables_at, size, data_bytes })
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    #[allow(dead_code)] // reading images back: used by the tests
    pub fn dir_count(&self) -> usize {
        self.dirs.len()
    }

    /// The biggest single file, and its path inside the folder.
    pub fn biggest(&self) -> Option<(u64, String)> {
        self.files.iter().max_by_key(|f| f.size).map(|f| (f.size, self.inner_path(f)))
    }

    fn inner_path(&self, f: &FileEntry) -> String {
        let mut parts = vec![String::from_utf8_lossy(&f.name).into_owned()];
        let mut d = f.parent;
        while d != 0 {
            parts.push(String::from_utf8_lossy(&self.dirs[d].name).into_owned());
            d = self.dirs[d].parent;
        }
        parts.reverse();
        parts.join("/")
    }

    /// Every file, as (its path inside the folder, its path on the computer, its size), in the
    /// order they are packed.
    pub fn files(&self) -> impl Iterator<Item = (String, &Path, u64)> + '_ {
        self.files.iter().map(|f| (self.inner_path(f), f.src.as_path(), f.size))
    }

    /// Write the image front to back. `on(done, name)` is told the bytes written so far.
    /// A file that changed size since it was planned stops the run: the image would be wrong.
    pub fn write(&self, out: &mut impl Write, cancel: &AtomicBool, mut on: impl FnMut(u64, &str)) -> Result<(), Failure> {
        let mut at = 0u64;
        let mut buf = vec![0u8; 4 << 20];
        let zeros = [0u8; 0x200];
        out.write_all(&self.header)?;
        out.write_all(&zeros[..(BODY_OFFSET - HEADER_SIZE) as usize])?;
        at += BODY_OFFSET;
        let mut shown = 0u64;
        for f in &self.files {
            if cancel.load(Ordering::Relaxed) {
                return Err(Failure::Cancelled);
            }
            let start = BODY_OFFSET + f.data;
            out.write_all(&zeros[..(start - at) as usize])?;
            at = start;
            let mut src = File::open(&f.src).map_err(|e| Failure::Error(format!("Can't open {}: {e}", f.src.display())))?;
            let mut left = f.size;
            while left > 0 {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Failure::Cancelled);
                }
                let want = left.min(buf.len() as u64) as usize;
                let n = src.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(Failure::Error(format!("{} got shorter while it was being packed.", f.src.display())));
                }
                out.write_all(&buf[..n])?;
                left -= n as u64;
                at += n as u64;
                if at - shown >= 32 << 20 {
                    shown = at;
                    on(at, &String::from_utf8_lossy(&f.name));
                }
            }
            if src.read(&mut buf[..1])? != 0 {
                return Err(Failure::Error(format!("{} got bigger while it was being packed.", f.src.display())));
            }
        }
        out.write_all(&zeros[..(self.tables_at - at) as usize])?;
        out.write_all(&self.tables)?;
        at = self.size;
        on(at, "");
        Ok(())
    }
}

/* ---------- reading an image back, the way the console finds a file ---------- */

#[allow(dead_code)] // reading images back: used by the tests
pub struct Image<R: Read + Seek> {
    src: R,
    body: u64,
    dir_buckets: Vec<u32>,
    dir_table: Vec<u8>,
    file_buckets: Vec<u32>,
    file_table: Vec<u8>,
}

#[allow(dead_code)] // reading images back: used by the tests
fn u32_at(t: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(t[o..o + 4].try_into().unwrap())
}
#[allow(dead_code)] // reading images back: used by the tests
fn u64_at(t: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(t[o..o + 8].try_into().unwrap())
}

#[allow(dead_code)] // reading images back: used by the tests
impl<R: Read + Seek> Image<R> {
    pub fn open(mut src: R) -> io::Result<Self> {
        let mut h = [0u8; HEADER_SIZE as usize];
        src.seek(SeekFrom::Start(0))?;
        src.read_exact(&mut h)?;
        let v: Vec<u64> = (0..10).map(|i| u64_at(&h, i * 8)).collect();
        if v[0] != HEADER_SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a RomFS image"));
        }
        let mut read = |at: u64, len: u64| -> io::Result<Vec<u8>> {
            let mut b = vec![0u8; len as usize];
            src.seek(SeekFrom::Start(at))?;
            src.read_exact(&mut b)?;
            Ok(b)
        };
        let buckets = |b: Vec<u8>| b.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect::<Vec<_>>();
        let dir_buckets = buckets(read(v[1], v[2])?);
        let dir_table = read(v[3], v[4])?;
        let file_buckets = buckets(read(v[5], v[6])?);
        let file_table = read(v[7], v[8])?;
        Ok(Image { src, body: v[9], dir_buckets, dir_table, file_buckets, file_table })
    }

    fn dir_name(&self, off: u32) -> &[u8] {
        let o = off as usize;
        let len = u32_at(&self.dir_table, o + 0x14) as usize;
        &self.dir_table[o + 0x18..o + 0x18 + len]
    }

    fn file_name(&self, off: u32) -> &[u8] {
        let o = off as usize;
        let len = u32_at(&self.file_table, o + 0x1c) as usize;
        &self.file_table[o + 0x20..o + 0x20 + len]
    }

    /// Find a directory by its parent and name, through the hash table.
    fn find_dir(&self, parent: u32, name: &[u8]) -> Option<u32> {
        let mut at = self.dir_buckets[(path_hash(parent, name) % self.dir_buckets.len() as u32) as usize];
        while at != EMPTY {
            if u32_at(&self.dir_table, at as usize) == parent && self.dir_name(at) == name {
                return Some(at);
            }
            at = u32_at(&self.dir_table, at as usize + 0x10);
        }
        None
    }

    /// Find a file by its path ("a/b/c.bin"), through the hash tables: (data offset, size).
    pub fn find(&self, path: &str) -> Option<(u64, u64)> {
        let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let name = parts.pop()?;
        let mut dir = self.find_dir(0, b"")?;
        for p in parts {
            dir = self.find_dir(dir, p.as_bytes())?;
        }
        let mut at = self.file_buckets[(path_hash(dir, name.as_bytes()) % self.file_buckets.len() as u32) as usize];
        while at != EMPTY {
            let o = at as usize;
            if u32_at(&self.file_table, o) == dir && self.file_name(at) == name.as_bytes() {
                return Some((u64_at(&self.file_table, o + 8), u64_at(&self.file_table, o + 0x10)));
            }
            at = u32_at(&self.file_table, o + 0x18);
        }
        None
    }

    /// Every file, walking the tree by its child and sibling links: (path, data offset, size).
    pub fn walk(&self) -> Vec<(String, u64, u64)> {
        let mut out = Vec::new();
        let mut stack = vec![(0u32, String::new())];
        while let Some((d, prefix)) = stack.pop() {
            let o = d as usize;
            let mut f = u32_at(&self.dir_table, o + 0xc);
            while f != EMPTY {
                let fo = f as usize;
                let name = String::from_utf8_lossy(self.file_name(f)).into_owned();
                out.push((format!("{prefix}{name}"), u64_at(&self.file_table, fo + 8), u64_at(&self.file_table, fo + 0x10)));
                f = u32_at(&self.file_table, fo + 4);
            }
            let mut c = u32_at(&self.dir_table, o + 8);
            while c != EMPTY {
                let name = String::from_utf8_lossy(self.dir_name(c)).into_owned();
                stack.push((c, format!("{prefix}{name}/")));
                c = u32_at(&self.dir_table, c as usize + 4);
            }
        }
        out
    }

    /// Read a file's bytes out of the image.
    pub fn read(&mut self, data: u64, size: u64, mut each: impl FnMut(&[u8])) -> io::Result<()> {
        self.src.seek(SeekFrom::Start(self.body + data))?;
        let mut buf = vec![0u8; (4 << 20).min(size.max(1) as usize)];
        let mut left = size;
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            let n = self.src.read(&mut buf[..want])?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the image ends early"));
            }
            each(&buf[..n]);
            left -= n as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn tree(root: &Path) -> Vec<(String, Vec<u8>)> {
        let files: Vec<(&str, Vec<u8>)> = vec![
            ("Fs.bin.zst", b"zstd".to_vec()),
            ("Map/Field/a.bin", (0..5000u32).map(|i| (i * 7) as u8).collect()),
            ("Map/Field/b.bin", vec![]),
            ("Map/Field/deep/er/c", vec![1, 2, 3]),
            ("Map/Other/x", vec![9; 17]),
            ("Sound/stream/V_EN/v001.bwav", vec![5; 100_000]),
            ("Sound/stream/V_JP/v001.bwav", vec![6; 33]),
            ("ÄÖü/日本語.txt", "かな".as_bytes().to_vec()),
        ];
        fs::create_dir_all(root.join("Empty/Also")).unwrap();
        for (p, d) in &files {
            let at = root.join(p);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(at, d).unwrap();
        }
        // many files in one folder, so the hash chains are long
        for i in 0..300 {
            let p = format!("Many/f{i:03}.dat");
            fs::create_dir_all(root.join("Many")).unwrap();
            fs::write(root.join(&p), format!("file {i}")).unwrap();
        }
        let mut all: Vec<(String, Vec<u8>)> = files.into_iter().map(|(p, d)| (p.to_string(), d)).collect();
        for i in 0..300 {
            all.push((format!("Many/f{i:03}.dat"), format!("file {i}").into_bytes()));
        }
        all
    }

    #[test]
    fn known_hash_and_bucket_rules() {
        assert_eq!(path_hash(0, b""), 123_456_789);
        // one step by hand: rotate right by 5, then xor the byte
        assert_eq!(path_hash(0, b"a"), 123_456_789u32.rotate_right(5) ^ b'a' as u32);
        assert_eq!(bucket_count(0), 3);
        assert_eq!(bucket_count(10), 11);
        assert_eq!(bucket_count(18), 19);
        assert_eq!(bucket_count(19), 19);
        assert_eq!(bucket_count(20), 23);
        assert_eq!(bucket_count(300), 307);
    }

    #[test]
    fn packs_a_folder_that_reads_back_by_path() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("romfs");
        let want = tree(&root);
        let plan = Plan::new(&root).unwrap();
        assert_eq!(plan.file_count(), want.len());
        let mut img = Vec::new();
        let mut last = 0;
        plan.write(&mut img, &AtomicBool::new(false), |n, _| last = n).unwrap();
        assert_eq!(img.len() as u64, plan.size);
        assert_eq!(last, plan.size);
        let mut im = Image::open(io::Cursor::new(img)).unwrap();

        // every file is found through the hash tables and holds the right bytes
        for (p, data) in &want {
            let (off, size) = im.find(p).unwrap_or_else(|| panic!("{p} not found"));
            assert_eq!(off % 0x10, 0, "{p} is 16-byte aligned");
            assert_eq!(size, data.len() as u64, "{p}");
            let mut got = Vec::new();
            im.read(off, size, |b| got.extend_from_slice(b)).unwrap();
            assert_eq!(&got, data, "{p}");
        }
        assert!(im.find("Map/Field/nothing").is_none());
        assert!(im.find("Nope/a.bin").is_none());

        // and walking the tree finds exactly the same files
        let mut walked: Vec<String> = im.walk().into_iter().map(|(p, _, _)| p).collect();
        let mut names: Vec<String> = want.iter().map(|(p, _)| p.clone()).collect();
        walked.sort();
        names.sort();
        assert_eq!(walked, names);
    }

    #[test]
    fn header_and_layout_are_the_standard_ones() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("romfs");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/x"), b"hello").unwrap();
        let plan = Plan::new(&root).unwrap();
        let mut img = Vec::new();
        plan.write(&mut img, &AtomicBool::new(false), |_, _| {}).unwrap();
        let h: Vec<u64> = (0..10).map(|i| u64_at(&img, i * 8)).collect();
        assert_eq!(h[0], 0x50);
        assert_eq!(h[9], 0x200, "file data at 0x200");
        assert_eq!(&img[0x200..0x205], b"hello");
        assert_eq!(h[1], align(0x205, 4), "tables after the data");
        assert_eq!(h[3], h[1] + h[2]);
        assert_eq!(h[5], h[3] + h[4]);
        assert_eq!(h[7], h[5] + h[6]);
        assert_eq!(h[7] + h[8], img.len() as u64);
        // the root: its own parent, no sibling, first child dir at 0x18, first file at 0
        let root_entry = &img[h[3] as usize..];
        assert_eq!(u32_at(root_entry, 0), 0);
        assert_eq!(u32_at(root_entry, 4), EMPTY);
        assert_eq!(u32_at(root_entry, 8), 0x18);
        assert_eq!(u32_at(root_entry, 0xc), EMPTY);
        assert_eq!(u32_at(root_entry, 0x14), 0);
    }

    #[test]
    fn cancelling_stops_the_write() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("romfs");
        tree(&root);
        let plan = Plan::new(&root).unwrap();
        let mut img = Vec::new();
        assert!(matches!(plan.write(&mut img, &AtomicBool::new(true), |_, _| {}), Err(Failure::Cancelled)));
    }

    /// Pack a real game's romfs/ folder and check every file through the hash tables.
    /// BUNKATSU_ROMFS=/path/to/romfs BUNKATSU_ROMFS_OUT=/where/romfs.bin cargo test --release real_romfs -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_romfs() {
        let root = PathBuf::from(std::env::var("BUNKATSU_ROMFS").expect("BUNKATSU_ROMFS"));
        let out = PathBuf::from(std::env::var("BUNKATSU_ROMFS_OUT").expect("BUNKATSU_ROMFS_OUT"));
        let t = std::time::Instant::now();
        let plan = Plan::new(&root).unwrap();
        println!("planned {} files, {} dirs, image {} bytes in {:?}", plan.file_count(), plan.dir_count(), plan.size, t.elapsed());
        let t = std::time::Instant::now();
        let mut w = io::BufWriter::with_capacity(8 << 20, File::create(&out).unwrap());
        plan.write(&mut w, &AtomicBool::new(false), |_, _| {}).unwrap();
        w.flush().unwrap();
        drop(w);
        println!("written in {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let mut im = Image::open(io::BufReader::new(File::open(&out).unwrap())).unwrap();
        assert_eq!(im.walk().len(), plan.file_count());
        let mut checked = 0;
        for (inner, src, size) in plan.files() {
            let (off, sz) = im.find(&inner).unwrap_or_else(|| panic!("{inner} not found"));
            assert_eq!(sz, size, "{inner}");
            let mut a = Sha256::new();
            im.read(off, sz, |b| a.update(b)).unwrap();
            let want = Sha256::digest(fs::read(src).unwrap());
            assert_eq!(a.finalize(), want, "{inner}");
            checked += 1;
        }
        println!("all {checked} files found by path and identical, in {:?}", t.elapsed());
    }
}

/// Read a RomFS that someone else's tools built, unpack it, rebuild it with [`Plan`] and compare.
/// BUNKATSU_ROMFS_IMAGE=/path/to/x.romfs cargo test real_image -- --ignored --nocapture
#[cfg(test)]
mod reference {
    use super::*;

    #[test]
    #[ignore]
    fn real_image() {
        let path = PathBuf::from(std::env::var("BUNKATSU_ROMFS_IMAGE").expect("BUNKATSU_ROMFS_IMAGE"));
        let bytes = fs::read(&path).unwrap();
        let mut im = Image::open(io::Cursor::new(bytes.clone())).unwrap();
        let files = im.walk();
        println!("{} files in the reference image", files.len());
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("romfs");
        fs::create_dir_all(&root).unwrap();
        for (p, off, size) in &files {
            assert_eq!(im.find(p), Some((*off, *size)), "{p}: found through the hash tables");
            let mut data = Vec::new();
            im.read(*off, *size, |b| data.extend_from_slice(b)).unwrap();
            let at = root.join(p);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(at, data).unwrap();
        }
        // empty folders too, walked by their links
        let plan = Plan::new(&root).unwrap();
        let mut mine = Vec::new();
        plan.write(&mut mine, &AtomicBool::new(false), |_, _| {}).unwrap();
        println!("reference {} bytes, rebuilt {} bytes, identical: {}", bytes.len(), mine.len(), mine == bytes);
        let mut back = Image::open(io::Cursor::new(mine.clone())).unwrap();
        for (p, _, size) in &files {
            let (off, sz) = back.find(p).unwrap();
            assert_eq!(sz, *size);
            let (mut a, mut b) = (Vec::new(), Vec::new());
            back.read(off, sz, |x| a.extend_from_slice(x)).unwrap();
            let (o2, _) = im.find(p).unwrap();
            im.read(o2, sz, |x| b.extend_from_slice(x)).unwrap();
            assert_eq!(a, b, "{p}");
        }
        if mine != bytes {
            let first = mine.iter().zip(&bytes).position(|(a, b)| a != b);
            println!("first difference at {first:?}; headers:\n ref  {:x?}\n mine {:x?}",
                (0..10).map(|i| u64_at(&bytes, i * 8)).collect::<Vec<_>>(),
                (0..10).map(|i| u64_at(&mine, i * 8)).collect::<Vec<_>>());
        }
    }
}
