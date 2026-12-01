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

const GAME_EXTS: [&str; 5] = ["nsp", "nsz", "xci", "xcz", "nup"];

#[derive(Debug, serde::Serialize)]
pub struct CardGame {
    /// what to show: the file or folder name
    pub label: String,
    pub path: PathBuf,
    pub title: Option<crate::game::TitleId>,
    /// a cover already on the card for this game
    pub cover: Option<PathBuf>,
}

fn has_game_ext(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|e| GAME_EXTS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// "Game.nup.001", "Game.nup.aa", "Game.nup.part2" → Some("Game.nup")
fn part_base(name: &str) -> Option<&str> {
    let (base, last) = name.rsplit_once('.')?;
    let numbered = !last.is_empty() && last.len() <= 3 && last.bytes().all(|b| b.is_ascii_digit());
    let lettered = last.len() == 2 && last.bytes().all(|b| b.is_ascii_lowercase());
    let part = last.strip_prefix("part").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    ((numbered || lettered || part) && has_game_ext(base)).then_some(base)
}

/// Every game nx2-flow can see on the card: files and split folders in `games/`, parts cut
/// by other tools, and the per-game folders nx2-flow makes (named by title ID). One entry
/// per game; covers are matched by the base game's ID.
pub fn scan(nx2flow: &Path) -> Vec<CardGame> {
    use crate::game;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut add = |label: String, path: PathBuf, title: Option<game::TitleId>| {
        if let Some(t) = &title {
            if !seen.insert(t.base.clone()) {
                return;
            }
        } else if !seen.insert(label.to_lowercase()) {
            return;
        }
        let cover = title.as_ref().and_then(|t| existing(nx2flow, &t.base));
        out.push(CardGame { label, path, title, cover });
    };

    let games = nx2flow.join("games");
    let mut entries: Vec<_> = fs::read_dir(&games).map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    entries.sort();
    for p in entries {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name.starts_with('.') {
            continue;
        }
        if p.is_dir() {
            if game::is_split_folder(&p) || game::from_name(&name).is_some() {
                add(name, p.clone(), game::identify(&p));
            }
        } else if has_game_ext(&name) {
            add(name, p.clone(), game::identify(&p));
        } else if let Some(base) = part_base(&name) {
            // the first part carries the archive's file list
            let t = game::from_name(base).or_else(|| game::from_pfs0(&p));
            add(base.to_string(), p.clone(), t);
        }
    }
    // folders nx2-flow made for games it has started: /nx2-flow/<title id>/
    let mut ids: Vec<_> = fs::read_dir(nx2flow).map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    ids.sort();
    for p in ids {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if p.is_dir() {
            if let Some(t) = game::from_name(&format!("[{name}]")) {
                add(name, p.clone(), Some(t));
            }
        }
    }
    out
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
    fn scans_a_card() {
        let card = tempfile::tempdir().unwrap();
        let n = card.path().join("nx2-flow");
        let g = n.join("games");
        fs::create_dir_all(g.join("Mario Kart World [0400C3F00006E000].nsp")).unwrap();
        fs::write(g.join("Mario Kart World [0400C3F00006E000].nsp").join("00"), b"x").unwrap();
        fs::write(g.join("Kirby Air Riders [040077201BE50000][v1.3.3].nup.001"), b"x").unwrap();
        fs::write(g.join("Kirby Air Riders [040077201BE50000][v1.3.3].nup.002"), b"x").unwrap();
        fs::write(g.join("Odyssey [0100000000010000].nsp"), b"x").unwrap();
        fs::write(g.join("Odyssey Update [0100000000010800].nsp"), b"x").unwrap(); // same game
        fs::write(g.join("notes.txt"), b"x").unwrap();
        fs::create_dir_all(n.join("0100453019AA8000")).unwrap(); // started by nx2-flow
        fs::create_dir_all(n.join("covers")).unwrap();
        fs::write(n.join("covers").join("0100000000010000.png"), b"x").unwrap();

        let found = scan(&n);
        let ids: Vec<_> = found.iter().map(|c| c.title.as_ref().unwrap().base.clone()).collect();
        assert_eq!(found.len(), 4, "{found:#?}");
        for id in ["0400C3F00006E000", "040077201BE50000", "0100000000010000", "0100453019AA8000"] {
            assert!(ids.contains(&id.to_string()), "{id} missing: {ids:?}");
        }
        let odyssey = found.iter().find(|c| c.title.as_ref().unwrap().base == "0100000000010000").unwrap();
        assert!(odyssey.cover.is_some());
        assert_eq!(part_base("Game.nup.aa"), Some("Game.nup"));
        assert_eq!(part_base("Game.nup.part2"), Some("Game.nup"));
        assert_eq!(part_base("notes.txt"), None);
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

#[cfg(test)]
mod real_card {
    use std::fs;
    /// A fake card, the real game list and the user's saved keys:
    /// BUNKATSU_CONFIG=~/.config/io.github.theocarinaguy.bunkatsu BUNKATSU_CACHE=~/.cache/io.github.theocarinaguy.bunkatsu
    #[test]
    #[ignore]
    fn real_whole_card() {
        let config = std::path::PathBuf::from(std::env::var("BUNKATSU_CONFIG").unwrap());
        let cache = std::path::PathBuf::from(std::env::var("BUNKATSU_CACHE").unwrap());
        let idx = crate::titledb::load(&cache).expect("game list in the cache");
        let card = tempfile::tempdir().unwrap();
        let n = card.path().join("nx2-flow");
        let g = n.join("games");
        fs::create_dir_all(g.join("Mario Kart World [0400C3F00006E000].nsp")).unwrap();
        fs::write(g.join("Mario Kart World [0400C3F00006E000].nsp/00"), b"x").unwrap();
        fs::write(g.join("Kirby Air Riders [040077201BE50000][v1.3.3].nup.001"), b"x").unwrap();
        fs::write(g.join("Kirby Air Riders [040077201BE50000][v1.3.3].nup.002"), b"x").unwrap();
        for game in super::scan(&n) {
            let t = game.title.unwrap();
            let name = idx.get(&t.base).map(|x| x.name.clone()).unwrap_or_else(|| game.label.split('[').next().unwrap().trim().to_string());
            let found = crate::artwork::find(&config, &name);
            let front = found.candidates.iter().find(|c| c.kind == "front");
            print!("{} ({}): {} covers", name, t.base, found.candidates.len());
            if let Some(c) = front {
                let bytes = crate::artwork::fetch(&cache, &c.url).unwrap();
                let p = super::save_front(&n, &t.base, &bytes, crate::artwork::ext(&bytes)).unwrap();
                println!(" -> saved {} from {} ({} KB)", p.strip_prefix(card.path()).unwrap().display(), c.source, bytes.len() / 1024);
            } else {
                println!(" -> nothing to save {:?}", found.problems);
            }
        }
        let again = super::scan(&n);
        assert!(again.iter().all(|g| g.cover.is_some()), "every game should now have a cover");
        println!("rescan: all {} games have covers", again.len());
    }
}
