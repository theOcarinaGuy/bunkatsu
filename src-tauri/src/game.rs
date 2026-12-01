//! Working out which game a file is: its title ID, and whether it is the base game, an
//! update or DLC.
//!
//! Two sources, best first:
//! 1. the file name: dumps are usually named `Game [0100453019AA8000][v0].nsp`;
//! 2. inside an NSP/NSZ (a PFS0 archive, whose file list is not encrypted): a ticket is
//!    named after its rights ID, and a rights ID starts with the title ID.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Base,
    Update,
    Dlc,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct TitleId {
    /// 16 upper-case hex digits, as found
    pub id: String,
    /// the base game's id: covers and names are kept under this one
    pub base: String,
    pub kind: Kind,
    /// "name" or "nsp"
    pub source: &'static str,
}

impl TitleId {
    fn new(id: u64, source: &'static str) -> Self {
        // Application ids are multiples of 0x2000. An update is the id + 0x800;
        // DLC is the id + 0x1000 + n. So clearing the low 13 bits gives the base game.
        let low = id & 0x1FFF;
        let kind = match low {
            0 => Kind::Base,
            0x800 => Kind::Update,
            _ => Kind::Dlc,
        };
        Self { id: format!("{id:016X}"), base: format!("{:016X}", id & !0x1FFF), kind, source }
    }
}

/// Switch title IDs start 0100… (Switch) or 0400… (Switch 2).
fn parse_hex_id(s: &str) -> Option<u64> {
    if s.len() != 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = u64::from_str_radix(s, 16).ok()?;
    let top = v >> 48;
    (top == 0x0100 || top == 0x0400).then_some(v)
}

/// The first `[0100…]`/`[0400…]` in a file name.
pub fn from_name(name: &str) -> Option<TitleId> {
    let mut rest = name;
    while let Some(open) = rest.find('[') {
        rest = &rest[open + 1..];
        if let Some(close) = rest.find(']') {
            if let Some(v) = parse_hex_id(&rest[..close]) {
                return Some(TitleId::new(v, "name"));
            }
        }
    }
    None
}

/// File names inside a PFS0 archive (NSP and NSZ are both PFS0).
pub fn pfs0_names(path: &Path) -> Option<Vec<String>> {
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 16];
    f.read_exact(&mut head).ok()?;
    if &head[0..4] != b"PFS0" {
        return None;
    }
    let count = u32::from_le_bytes(head[4..8].try_into().ok()?) as usize;
    let strtab = u32::from_le_bytes(head[8..12].try_into().ok()?) as usize;
    if count == 0 || count > 10_000 || strtab > 4 * 1024 * 1024 {
        return None;
    }
    let mut entries = vec![0u8; count * 24];
    f.read_exact(&mut entries).ok()?;
    let mut table = vec![0u8; strtab];
    f.seek(SeekFrom::Start(16 + (count * 24) as u64)).ok()?;
    f.read_exact(&mut table).ok()?;
    let mut names = Vec::with_capacity(count);
    for e in entries.chunks_exact(24) {
        let off = u32::from_le_bytes(e[16..20].try_into().ok()?) as usize;
        let tail = table.get(off..)?;
        let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        names.push(String::from_utf8_lossy(&tail[..end]).into_owned());
    }
    Some(names)
}

/// A ticket (`<32-hex rights id>.tik`) gives the title ID as its first 16 digits.
pub fn from_pfs0(path: &Path) -> Option<TitleId> {
    pfs0_names(path)?
        .iter()
        .filter_map(|n| n.strip_suffix(".tik"))
        .filter(|r| r.len() == 32)
        .find_map(|r| parse_hex_id(&r[..16]))
        .map(|v| TitleId::new(v, "nsp"))
}

pub fn identify(path: &Path) -> Option<TitleId> {
    let name = path.file_name()?.to_string_lossy();
    if let Some(t) = from_name(&name) {
        return Some(t);
    }
    // a split folder: its first part starts with the archive's file list
    let first = if path.is_dir() { path.join("00") } else { path.to_path_buf() };
    from_pfs0(&first)
}

/// Is this folder a split game (parts 00, 01, … inside)?
pub fn is_split_folder(path: &Path) -> bool {
    path.is_dir() && path.join("00").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_the_name() {
        let t = from_name("Xenoblade X [0100453019AA8000][v0].nsp").unwrap();
        assert_eq!((t.id.as_str(), t.base.as_str(), t.kind.clone()), ("0100453019AA8000", "0100453019AA8000", Kind::Base));
        let u = from_name("Game [UPD][0100453019aa8800][v65536].nsp").unwrap();
        assert_eq!((u.base.as_str(), u.kind), ("0100453019AA8000", Kind::Update));
        let d = from_name("Game [0100453019AA9003] DLC.nsp").unwrap();
        assert_eq!((d.base.as_str(), d.kind), ("0100453019AA8000", Kind::Dlc));
        assert_eq!(from_name("Mario Kart World [0400C3F00006E000].nsp").unwrap().kind, Kind::Base);
        assert!(from_name("Game [v0] [EN].nsp").is_none());
        assert!(from_name("Game [DEADBEEFDEADBEEF].nsp").is_none()); // not a Switch id
    }

    #[test]
    fn reads_a_ticket_inside_an_nsp() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("nameless.nsp");
        let names = ["abcdef0123456789abcdef0123456789.nca", "0100453019AA80000000000000000004.tik", "x.cert"];
        let mut table = Vec::new();
        let mut entries = Vec::new();
        for n in names {
            entries.extend_from_slice(&0u64.to_le_bytes());
            entries.extend_from_slice(&0u64.to_le_bytes());
            entries.extend_from_slice(&(table.len() as u32).to_le_bytes());
            entries.extend_from_slice(&0u32.to_le_bytes());
            table.extend_from_slice(n.as_bytes());
            table.push(0);
        }
        let mut f = File::create(&p).unwrap();
        f.write_all(b"PFS0").unwrap();
        f.write_all(&(names.len() as u32).to_le_bytes()).unwrap();
        f.write_all(&(table.len() as u32).to_le_bytes()).unwrap();
        f.write_all(&0u32.to_le_bytes()).unwrap();
        f.write_all(&entries).unwrap();
        f.write_all(&table).unwrap();
        drop(f);
        let t = identify(&p).unwrap();
        assert_eq!((t.id.as_str(), t.source), ("0100453019AA8000", "nsp"));
    }
}
