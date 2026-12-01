//! Game names and icons from blawar/titledb (the open title database Tinfoil uses).
//!
//! The region file is ~86 MB, so it is downloaded once, boiled down to a small index
//! (title id → name, publisher, icon URL) and kept in the app's cache folder. Icons are
//! fetched on demand from Nintendo's eShop CDN and cached too.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SOURCE_URL: &str = "https://raw.githubusercontent.com/blawar/titledb/master/US.en.json";
const INDEX_FILE: &str = "titledb-US.en.index.json";
/// Refresh the list when it is older than this.
pub const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Game {
    pub name: String,
    pub publisher: Option<String>,
    pub icon: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Index {
    /// unix seconds
    pub updated: u64,
    pub games: HashMap<String, Game>,
}

impl Index {
    pub fn is_stale(&self) -> bool {
        now().saturating_sub(self.updated) > MAX_AGE.as_secs()
    }
    pub fn get(&self, id: &str) -> Option<&Game> {
        self.games.get(&id.to_ascii_uppercase())
    }
}

#[derive(serde::Deserialize)]
struct Raw {
    id: Option<String>,
    name: Option<String>,
    publisher: Option<String>,
    #[serde(rename = "iconUrl")]
    icon_url: Option<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub(crate) fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .user_agent(concat!("Bunkatsu/", env!("CARGO_PKG_VERSION"), " (+https://github.com/theOcarinaGuy/bunkatsu)"))
        .build()
}

/// "Mario Kart™ World" → "Mario Kart World"
pub fn clean_name(s: &str) -> String {
    s.replace(['™', '®', '©'], "").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Several entries can share one title id (the game, its Switch 2 Edition, a demo…).
/// Prefer one with an icon, then not a demo, then the shortest name.
fn better(a: &Game, b: &Game) -> bool {
    let demo = |g: &Game| {
        let n = g.name.to_lowercase();
        n.contains("demo") || n.contains("kiosk")
    };
    let key = |g: &Game| (g.icon.is_none(), demo(g), g.name.len());
    key(a) < key(b)
}

pub fn build_index(reader: impl Read) -> Result<Index, String> {
    let raw: HashMap<String, Raw> =
        serde_json::from_reader(BufReader::with_capacity(1 << 20, reader)).map_err(|e| format!("The game list is damaged: {e}"))?;
    let mut games: HashMap<String, Game> = HashMap::new();
    for r in raw.into_values() {
        let (Some(id), Some(name)) = (r.id, r.name) else { continue };
        let g = Game {
            name: clean_name(&name),
            publisher: r.publisher.filter(|p| !p.is_empty()),
            icon: r.icon_url.filter(|u| u.starts_with("https://")),
        };
        let id = id.to_ascii_uppercase();
        match games.get(&id) {
            Some(cur) if !better(&g, cur) => {}
            _ => {
                games.insert(id, g);
            }
        }
    }
    if games.is_empty() {
        return Err("The game list came back empty.".into());
    }
    Ok(Index { updated: now(), games })
}

pub fn load(cache: &Path) -> Option<Index> {
    let f = File::open(cache.join(INDEX_FILE)).ok()?;
    serde_json::from_reader(BufReader::new(f)).ok()
}

/// Download the region file, build the index and save it. `progress(done, total)`.
pub fn refresh(cache: &Path, mut progress: impl FnMut(u64, u64)) -> Result<Index, String> {
    fs::create_dir_all(cache).map_err(|e| e.to_string())?;
    let resp = agent().get(SOURCE_URL).call().map_err(|e| format!("Couldn't download the game list: {e}"))?;
    let total: u64 = resp.header("Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let tmp = cache.join("titledb-download.tmp");
    {
        let mut out = File::create(&tmp).map_err(|e| e.to_string())?;
        let mut body = resp.into_reader();
        let mut buf = vec![0u8; 256 * 1024];
        let mut done = 0u64;
        loop {
            let n = body.read(&mut buf).map_err(|e| format!("The download stopped: {e}"))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            done += n as u64;
            progress(done, total);
        }
    }
    let index = build_index(File::open(&tmp).map_err(|e| e.to_string())?);
    let _ = fs::remove_file(&tmp);
    let index = index?;
    let path = cache.join(INDEX_FILE);
    let json = serde_json::to_vec(&index).map_err(|e| e.to_string())?;
    fs::write(&path, json).map_err(|e| e.to_string())?;
    Ok(index)
}

fn icon_cache_path(cache: &Path, url: &str) -> PathBuf {
    let name: String = url
        .rsplit('/')
        .next()
        .unwrap_or("icon.jpg")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
        .collect();
    cache.join("icons").join(name)
}

/// The icon's bytes, from the cache or the eShop CDN.
pub fn icon_bytes(cache: &Path, url: &str) -> Result<Vec<u8>, String> {
    let path = icon_cache_path(cache, url);
    if let Ok(b) = fs::read(&path) {
        return Ok(b);
    }
    let resp = agent().get(url).call().map_err(|e| format!("Couldn't fetch the icon: {e}"))?;
    let mut bytes = Vec::new();
    resp.into_reader().take(16 * 1024 * 1024).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if !(bytes.starts_with(&[0xFF, 0xD8]) || bytes.starts_with(b"\x89PNG")) {
        return Err("The icon wasn't a picture.".into());
    }
    let _ = fs::create_dir_all(path.parent().unwrap());
    let _ = fs::write(&path, &bytes);
    Ok(bytes)
}

pub fn image_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG") { "png" } else { "jpg" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_picks_the_best_entry() {
        let json = r#"{
          "1": {"id": "0100453019AA8000", "name": "Xenoblade Chronicles™ X: Definitive Edition – Nintendo Switch™ 2 Edition", "iconUrl": "https://x/a.jpg"},
          "2": {"id": "0100453019AA8000", "name": "Xenoblade Chronicles™ X: Definitive Edition", "iconUrl": "https://x/a.jpg", "publisher": "Nintendo"},
          "3": {"id": "0400C3F00006E000", "name": "Mario Kart™ World Demo"},
          "4": {"id": "0400c3f00006e000", "name": "Mario Kart™ World", "iconUrl": "https://x/b.jpg"},
          "5": {"id": null, "name": "No id"},
          "6": {"name": "Missing id", "screenshots": ["a", "b"], "rating": 3}
        }"#;
        let idx = build_index(json.as_bytes()).unwrap();
        assert_eq!(idx.games.len(), 2);
        let x = idx.get("0100453019aa8000").unwrap();
        assert_eq!(x.name, "Xenoblade Chronicles X: Definitive Edition");
        assert_eq!(x.publisher.as_deref(), Some("Nintendo"));
        assert_eq!(idx.get("0400C3F00006E000").unwrap().name, "Mario Kart World");
    }
}

#[cfg(test)]
mod real {
    /// BUNKATSU_TITLEDB=/path/US.en.json cargo test --release real_titledb -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_titledb() {
        let p = std::env::var("BUNKATSU_TITLEDB").unwrap();
        let t = std::time::Instant::now();
        let idx = super::build_index(std::fs::File::open(p).unwrap()).unwrap();
        let json = serde_json::to_vec(&idx).unwrap();
        println!("{} games, index {} KB, built in {:?}", idx.games.len(), json.len() / 1024, t.elapsed());
        for id in ["0400C3F00006E000", "0100453019AA8000", "040074A01BF12000", "0100000000010000"] {
            println!("{id} -> {:?}", idx.get(id));
        }
    }
}
