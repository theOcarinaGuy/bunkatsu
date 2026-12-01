//! Covers for nx2-flow (github.com/Olmectron/nx2-flow), the Switch 2 game shelf.
//!
//! nx2-flow looks for `/nx2-flow/covers/<title id>.(jpg|jpeg|png)` (the box front) and
//! `/nx2-flow/covers/full/<title id>.…` (the whole wrap, which wins when both exist).

use std::fs;
use std::path::{Path, PathBuf};

const EXTS: [&str; 3] = ["jpg", "jpeg", "png"];

/// The card's `nx2-flow` folder, if the destination is on a card that has one: the
/// destination itself or any folder above it is `nx2-flow`, or has `nx2-flow` inside it.
pub fn nx2flow_dir(dest: &Path) -> Option<PathBuf> {
    for dir in dest.ancestors() {
        if dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case("nx2-flow")) && dir.is_dir() {
            return Some(dir.to_path_buf());
        }
        let inside = dir.join("nx2-flow");
        if inside.is_dir() {
            return Some(inside);
        }
    }
    None
}

/// An existing cover for this title (front or full wrap), so we never overwrite one.
pub fn existing(nx2flow: &Path, title_id: &str) -> Option<PathBuf> {
    let covers = nx2flow.join("covers");
    for dir in [covers.clone(), covers.join("full")] {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            let (Some(stem), Some(ext)) = (p.file_stem(), p.extension()) else { continue };
            // FAT and exFAT ignore case, so match the same way
            if stem.eq_ignore_ascii_case(title_id)
                && EXTS.iter().any(|x| ext.eq_ignore_ascii_case(x))
            {
                return Some(p);
            }
        }
    }
    None
}

/// Write `bytes` as `<nx2-flow>/covers/<title id>.<ext>`. Refuses to replace a cover.
pub fn save_front(nx2flow: &Path, title_id: &str, bytes: &[u8], ext: &str) -> Result<PathBuf, String> {
    save_in(&nx2flow.join("covers"), title_id, bytes, ext)
}

/// Write the whole box wrap as `<nx2-flow>/covers/full/<title id>.<ext>`.
pub fn save_wrap(nx2flow: &Path, title_id: &str, bytes: &[u8], ext: &str) -> Result<PathBuf, String> {
    save_in(&nx2flow.join("covers").join("full"), title_id, bytes, ext)
}

fn save_in(dir: &Path, title_id: &str, bytes: &[u8], ext: &str) -> Result<PathBuf, String> {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.file_stem().is_some_and(|s| s.eq_ignore_ascii_case(title_id))
                && p.extension().is_some_and(|x| EXTS.iter().any(|y| x.eq_ignore_ascii_case(y)))
            {
                return Err(format!("There's already a cover: {}", p.display()));
            }
        }
    }
    fs::create_dir_all(dir).map_err(|e| format!("Can't make the covers folder: {e}"))?;
    let path = dir.join(format!("{}.{ext}", title_id.to_ascii_uppercase()));
    fs::write(&path, bytes).map_err(|e| format!("Can't write the cover: {e}"))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_folder_and_respects_existing_covers() {
        let card = tempfile::tempdir().unwrap();
        let games = card.path().join("nx2-flow").join("games");
        fs::create_dir_all(&games).unwrap();
        // from the games folder, from the card root, and from an unrelated folder on the card
        assert_eq!(nx2flow_dir(&games).unwrap(), card.path().join("nx2-flow"));
        assert_eq!(nx2flow_dir(card.path()).unwrap(), card.path().join("nx2-flow"));
        let other = card.path().join("roms");
        fs::create_dir(&other).unwrap();
        assert_eq!(nx2flow_dir(&other).unwrap(), card.path().join("nx2-flow"));

        let n = nx2flow_dir(&games).unwrap();
        assert!(existing(&n, "0100453019AA8000").is_none());
        let p = save_front(&n, "0100453019aa8000", b"\xFF\xD8jpeg", "jpg").unwrap();
        assert!(p.ends_with("covers/0100453019AA8000.jpg"));
        assert!(existing(&n, "0100453019aa8000").is_some());
        assert!(save_front(&n, "0100453019AA8000", b"x", "jpg").is_err());
        assert_eq!(fs::read(p).unwrap(), b"\xFF\xD8jpeg");
    }

    #[test]
    fn no_nx2flow_no_folder() {
        let d = tempfile::tempdir().unwrap();
        // tempdirs live under /tmp, which has no nx2-flow above it
        assert!(nx2flow_dir(d.path()).is_none());
    }
}

#[cfg(test)]
mod real {
    /// Downloads titledb (~86 MB) and an icon. cargo test --release real_cover_pipeline -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_cover_pipeline() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let t = std::time::Instant::now();
        let mut last = 0;
        let idx = crate::titledb::refresh(&cache, |d, total| {
            if d - last > 20 << 20 { last = d; println!("  {} / {} MB", d >> 20, total >> 20); }
        })
        .unwrap();
        println!("list: {} games in {:?}", idx.games.len(), t.elapsed());
        let again = crate::titledb::load(&cache).unwrap();
        assert_eq!(again.games.len(), idx.games.len());

        let id = crate::game::from_name("Mario Kart World [0400C3F00006E000][v0].nsp").unwrap();
        let g = idx.get(&id.base).unwrap();
        println!("game: {} by {:?}", g.name, g.publisher);
        let bytes = crate::titledb::icon_bytes(&cache, g.icon.as_ref().unwrap()).unwrap();
        let card = tmp.path().join("card");
        std::fs::create_dir_all(card.join("nx2-flow/games")).unwrap();
        let n = super::nx2flow_dir(&card.join("nx2-flow/games")).unwrap();
        let p = super::save_front(&n, &id.base, &bytes, crate::titledb::image_ext(&bytes)).unwrap();
        println!("saved {} ({} KB)", p.display(), bytes.len() / 1024);
        assert!(p.ends_with("nx2-flow/covers/0400C3F00006E000.jpg"));
    }
}
