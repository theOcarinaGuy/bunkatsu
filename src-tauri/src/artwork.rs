//! Box art from three optional online sources, each using the user's own keys:
//!
//! - **IGDB** (Twitch): official covers. Client ID + Client Secret from dev.twitch.tv.
//! - **SteamGridDB**: 600×900 shelf covers. An API key from the user's profile.
//! - **ScreenScraper**: box fronts and full wraps. The user's login AND a developer ID
//!   (ScreenScraper refuses every search without one).
//!
//! Keys live in `<config dir>/artwork.json`, readable only by the user, never anywhere else.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::titledb::{agent, image_ext};

const SETTINGS_FILE: &str = "artwork.json";
const IGDB_SWITCH: u64 = 130;
const IGDB_SWITCH2: u64 = 508;
const SS_SWITCH: u32 = 225;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    pub igdb_client_id: String,
    pub igdb_client_secret: String,
    pub sgdb_key: String,
    pub ss_user: String,
    pub ss_password: String,
    pub ss_devid: String,
    pub ss_devpassword: String,
    // cached IGDB token, so we don't ask Twitch for a new one on every lookup
    pub igdb_token: String,
    pub igdb_token_expires: u64,
}

impl Settings {
    pub fn igdb_ready(&self) -> bool {
        !self.igdb_client_id.is_empty() && !self.igdb_client_secret.is_empty()
    }
    pub fn sgdb_ready(&self) -> bool {
        !self.sgdb_key.is_empty()
    }
    pub fn ss_ready(&self) -> bool {
        !self.ss_devid.is_empty() && !self.ss_devpassword.is_empty()
    }
}

/// What the settings screen is told: which sources are set up, never the secrets.
#[derive(serde::Serialize)]
pub struct Public {
    igdb_client_id: String,
    igdb: bool,
    sgdb: bool,
    ss_user: String,
    ss_devid: String,
    ss: bool,
}

pub fn public(s: &Settings) -> Public {
    Public {
        igdb_client_id: s.igdb_client_id.clone(),
        igdb: s.igdb_ready(),
        sgdb: s.sgdb_ready(),
        ss_user: s.ss_user.clone(),
        ss_devid: s.ss_devid.clone(),
        ss: s.ss_ready(),
    }
}

pub fn load(config: &Path) -> Settings {
    fs::read(config.join(SETTINGS_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save(config: &Path, s: &Settings) -> Result<(), String> {
    fs::create_dir_all(config).map_err(|e| e.to_string())?;
    let path = config.join(SETTINGS_FILE);
    let json = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
    fs::write(&path, json).map_err(|e| format!("Couldn't save the keys: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Candidate {
    /// "igdb", "sgdb", "screenscraper"
    pub source: &'static str,
    /// "front" or "wrap"
    pub kind: &'static str,
    /// what the source called the game, to spot a wrong match
    pub title: String,
    pub url: String,
    /// a smaller picture for the chooser, when the source has one
    pub thumb: String,
}

#[derive(serde::Serialize)]
pub struct Found {
    pub candidates: Vec<Candidate>,
    /// one line per source that failed, e.g. "IGDB: login refused"
    pub problems: Vec<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// "Pokémon Legends: Z-A – Nintendo Switch 2 Edition" → "Pokémon Legends: Z-A"
pub fn search_name(name: &str) -> String {
    let mut n = name.replace(['™', '®', '©'], "");
    for cut in [" – Nintendo Switch 2 Edition", " - Nintendo Switch 2 Edition", " Nintendo Switch 2 Edition"] {
        if let Some(i) = n.find(cut) {
            n.truncate(i);
        }
    }
    n.trim().to_string()
}

fn http_err(source: &str, e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(401 | 403, _) => format!("{source}: the key or login was refused"),
        ureq::Error::Status(code, r) => {
            let body = r.into_string().unwrap_or_default();
            let body = body.trim();
            if body.is_empty() || body.starts_with('<') { format!("{source}: error {code}") } else { format!("{source}: {}", body.chars().take(160).collect::<String>()) }
        }
        ureq::Error::Transport(t) => format!("{source}: couldn't connect ({t})"),
    }
}

/* ---------- IGDB ---------- */

fn igdb_token(s: &mut Settings) -> Result<String, String> {
    if !s.igdb_token.is_empty() && s.igdb_token_expires > now() + 3600 {
        return Ok(s.igdb_token.clone());
    }
    let resp: serde_json::Value = agent()
        .post("https://id.twitch.tv/oauth2/token")
        .send_form(&[
            ("client_id", s.igdb_client_id.as_str()),
            ("client_secret", s.igdb_client_secret.as_str()),
            ("grant_type", "client_credentials"),
        ])
        .map_err(|e| match e {
            ureq::Error::Status(400 | 401 | 403, _) => "IGDB: Twitch didn't accept that Client ID and Secret".to_string(),
            e => http_err("IGDB", e),
        })?
        .into_json()
        .map_err(|e| format!("IGDB: {e}"))?;
    let token = resp["access_token"].as_str().ok_or("IGDB: Twitch gave no token")?.to_string();
    s.igdb_token = token.clone();
    s.igdb_token_expires = now() + resp["expires_in"].as_u64().unwrap_or(3600);
    Ok(token)
}

pub fn igdb(s: &mut Settings, name: &str) -> Result<Vec<Candidate>, String> {
    let token = igdb_token(s)?;
    let q = name.replace('"', "");
    let body = format!("search \"{q}\"; fields name,cover.image_id,platforms; limit 12;");
    let games: serde_json::Value = agent()
        .post("https://api.igdb.com/v4/games")
        .set("Client-ID", &s.igdb_client_id)
        .set("Authorization", &format!("Bearer {token}"))
        .send_string(&body)
        .map_err(|e| {
            if matches!(e, ureq::Error::Status(401, _)) {
                s.igdb_token.clear(); // stale token: get a fresh one next time
            }
            http_err("IGDB", e)
        })?
        .into_json()
        .map_err(|e| format!("IGDB: {e}"))?;
    let mut list: Vec<(bool, Candidate)> = games
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| {
            let id = g["cover"]["image_id"].as_str()?;
            let on_switch = g["platforms"]
                .as_array()
                .is_some_and(|p| p.iter().any(|x| matches!(x.as_u64(), Some(IGDB_SWITCH | IGDB_SWITCH2))));
            Some((
                on_switch,
                Candidate {
                    source: "igdb",
                    kind: "front",
                    title: g["name"].as_str().unwrap_or("").to_string(),
                    url: format!("https://images.igdb.com/igdb/image/upload/t_cover_big_2x/{id}.jpg"),
                    thumb: format!("https://images.igdb.com/igdb/image/upload/t_cover_big/{id}.jpg"),
                },
            ))
        })
        .collect();
    // Switch / Switch 2 releases first, otherwise keep IGDB's relevance order
    list.sort_by_key(|(sw, _)| !*sw);
    Ok(list.into_iter().map(|(_, c)| c).take(4).collect())
}

/* ---------- SteamGridDB ---------- */

pub fn sgdb(s: &Settings, name: &str) -> Result<Vec<Candidate>, String> {
    let auth = format!("Bearer {}", s.sgdb_key);
    let term: String = name.chars().filter(|c| *c != '/' && *c != '?' && *c != '#').collect();
    let found: serde_json::Value = agent()
        .get(&format!("https://www.steamgriddb.com/api/v2/search/autocomplete/{}", urlencode(&term)))
        .set("Authorization", &auth)
        .call()
        .map_err(|e| http_err("SteamGridDB", e))?
        .into_json()
        .map_err(|e| format!("SteamGridDB: {e}"))?;
    let mut out = Vec::new();
    let games: Vec<&serde_json::Value> = found["data"].as_array().into_iter().flatten().collect();
    // an exact name match is the game; only when there's none, offer the top two guesses
    let wanted = simplify(name);
    let exact = games.iter().copied().find(|g| g["name"].as_str().is_some_and(|n| simplify(n) == wanted));
    let picked: Vec<&serde_json::Value> = match exact {
        Some(g) => vec![g],
        None => games.into_iter().take(2).collect(),
    };
    for g in picked {
        let Some(id) = g["id"].as_u64() else { continue };
        let title = g["name"].as_str().unwrap_or("").to_string();
        let grids: serde_json::Value = agent()
            .get(&format!("https://www.steamgriddb.com/api/v2/grids/game/{id}"))
            .query("dimensions", "600x900")
            .query("mimes", "image/png,image/jpeg")
            .query("types", "static")
            .query("nsfw", "false")
            .query("humor", "false")
            .set("Authorization", &auth)
            .call()
            .map_err(|e| http_err("SteamGridDB", e))?
            .into_json()
            .map_err(|e| format!("SteamGridDB: {e}"))?;
        for gr in grids["data"].as_array().into_iter().flatten().take(3) {
            let (Some(url), thumb) = (gr["url"].as_str(), gr["thumb"].as_str()) else { continue };
            out.push(Candidate {
                source: "sgdb",
                kind: "front",
                title: title.clone(),
                url: url.to_string(),
                thumb: thumb.unwrap_or(url).to_string(),
            });
        }
    }
    Ok(out)
}

/// Lowercase letters and digits only: "Kirby™ Air Riders!" == "kirby air riders"
fn simplify(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

/* ---------- ScreenScraper ---------- */

fn ss_base(s: &Settings) -> Vec<(&'static str, String)> {
    let mut q = vec![
        ("devid", s.ss_devid.clone()),
        ("devpassword", s.ss_devpassword.clone()),
        ("softname", format!("bunkatsu-{}", env!("CARGO_PKG_VERSION"))),
        ("output", "json".into()),
    ];
    if !s.ss_user.is_empty() {
        q.push(("ssid", s.ss_user.clone()));
        q.push(("sspassword", s.ss_password.clone()));
    }
    q
}

/// Best region of a media type: world, then US, Europe, then anything.
fn ss_media<'a>(medias: &'a [serde_json::Value], kind: &str) -> Option<&'a serde_json::Value> {
    let of_kind: Vec<_> = medias.iter().filter(|m| m["type"].as_str() == Some(kind)).collect();
    for region in ["wor", "us", "eu", "ss", "jp"] {
        if let Some(m) = of_kind.iter().find(|m| m["region"].as_str() == Some(region)) {
            return Some(m);
        }
    }
    of_kind.first().copied()
}

fn ss_error(body: &str) -> String {
    let b = body.trim();
    let l = b.to_lowercase();
    let what = if l.contains("développeur") || l.contains("developpeur") {
        "the developer ID or developer password is wrong".to_string()
    } else if l.contains("utilisateur") {
        "the username or password is wrong".to_string()
    } else if l.contains("quota") || l.contains("maximum") {
        "today's request limit is used up; try again tomorrow".to_string()
    } else if l.contains("ferm") || l.contains("closed") {
        "the API is closed for now (it often is when the site is busy); try later".to_string()
    } else if l.contains("aucun") || l.is_empty() {
        return "ScreenScraper: no match".into();
    } else {
        b.chars().take(160).collect()
    };
    format!("ScreenScraper: {what}")
}

pub fn screenscraper(s: &Settings, name: &str) -> Result<Vec<Candidate>, String> {
    let mut req = agent().get("https://api.screenscraper.fr/api2/jeuRecherche.php");
    for (k, v) in ss_base(s) {
        req = req.query(k, &v);
    }
    let resp = req
        .query("systemeid", &SS_SWITCH.to_string())
        .query("recherche", name)
        .call()
        .map_err(|e| http_err("ScreenScraper", e))?
        .into_string()
        .map_err(|e| format!("ScreenScraper: {e}"))?;
    // errors come back as plain French text, not JSON
    let json: serde_json::Value = serde_json::from_str(&resp).map_err(|_| ss_error(&resp))?;
    let mut out = Vec::new();
    for g in json["response"]["jeux"].as_array().into_iter().flatten().take(2) {
        let title = g["noms"]
            .as_array()
            .and_then(|n| n.first())
            .and_then(|n| n["text"].as_str())
            .unwrap_or("")
            .to_string();
        let medias = g["medias"].as_array().map(|v| v.as_slice()).unwrap_or(&[]);
        for (kind, ss_kind) in [("front", "box-2D"), ("wrap", "box-texture")] {
            if let Some(url) = ss_media(medias, ss_kind).and_then(|m| m["url"].as_str()) {
                out.push(Candidate {
                    source: "screenscraper",
                    kind,
                    title: title.clone(),
                    url: url.to_string(),
                    thumb: format!("{url}&maxwidth=300"),
                });
            }
        }
    }
    Ok(out)
}

/* ---------- all of them ---------- */

pub fn find(config: &Path, name: &str) -> Found {
    let mut s = load(config);
    let name = search_name(name);
    let mut candidates = Vec::new();
    let mut problems = Vec::new();
    if s.ss_ready() {
        match screenscraper(&s, &name) {
            Ok(c) => candidates.extend(c),
            Err(e) => problems.push(e),
        }
    }
    if s.igdb_ready() {
        let token_before = s.igdb_token.clone();
        match igdb(&mut s, &name) {
            Ok(c) => candidates.extend(c),
            Err(e) => problems.push(e),
        }
        if s.igdb_token != token_before {
            let _ = save(config, &s);
        }
    }
    if s.sgdb_ready() {
        match sgdb(&s, &name) {
            Ok(c) => candidates.extend(c),
            Err(e) => problems.push(e),
        }
    }
    Found { candidates, problems }
}

/// Try one source with a well-known game. Returns a short "it works" line.
pub fn test(config: &Path, source: &str) -> Result<String, String> {
    let mut s = load(config);
    let probe = "Super Mario Odyssey";
    let n = match source {
        "igdb" if s.igdb_ready() => {
            let r = igdb(&mut s, probe);
            let _ = save(config, &s);
            r?.len()
        }
        "sgdb" if s.sgdb_ready() => sgdb(&s, probe)?.len(),
        "screenscraper" if s.ss_ready() => screenscraper(&s, probe)?.len(),
        _ => return Err("Fill in and save the keys first.".into()),
    };
    if n == 0 {
        Ok("Connected, but it found no covers for Super Mario Odyssey.".into())
    } else {
        Ok(format!("Works: found {n} cover{} for Super Mario Odyssey.", if n == 1 { "" } else { "s" }))
    }
}

/* ---------- pictures ---------- */

fn cache_path(cache: &Path, url: &str) -> PathBuf {
    let h = Sha256::digest(url.as_bytes());
    let name: String = h.iter().take(16).map(|b| format!("{b:02x}")).collect();
    cache.join("art").join(name)
}

/// Any picture by URL, cached. Only JPEG and PNG, because that's what nx2-flow reads.
pub fn fetch(cache: &Path, url: &str) -> Result<Vec<u8>, String> {
    if !url.starts_with("https://") {
        return Err("Only https pictures are fetched.".into());
    }
    let path = cache_path(cache, url);
    if let Ok(b) = fs::read(&path) {
        return Ok(b);
    }
    let resp = agent().get(url).call().map_err(|e| http_err("Picture", e))?;
    let mut bytes = Vec::new();
    resp.into_reader().take(32 * 1024 * 1024).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if !(bytes.starts_with(&[0xFF, 0xD8]) || bytes.starts_with(b"\x89PNG")) {
        return Err("That picture isn't a JPEG or PNG, which nx2-flow needs.".into());
    }
    let _ = fs::create_dir_all(path.parent().unwrap());
    let _ = fs::write(&path, &bytes);
    Ok(bytes)
}

pub fn ext(bytes: &[u8]) -> &'static str {
    image_ext(bytes)
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_search_names() {
        assert_eq!(search_name("Pokémon™ Legends: Z-A – Nintendo Switch™ 2 Edition"), "Pokémon Legends: Z-A");
        assert_eq!(search_name("Kirby Air Riders"), "Kirby Air Riders");
        assert_eq!(urlencode("Kirby Air: Riders"), "Kirby%20Air%3A%20Riders");
        assert_eq!(simplify("Kirby™ Air Riders!"), simplify("kirby air riders"));
        assert_ne!(simplify("Kirby Air Ride"), simplify("Kirby Air Riders"));
    }

    #[test]
    fn picks_screenscraper_regions() {
        let m: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{"type":"box-2D","region":"jp","url":"j"},{"type":"box-2D","region":"eu","url":"e"},
                {"type":"box-texture","region":"jp","url":"tj"},{"type":"wheel","region":"wor","url":"w"}]"#,
        )
        .unwrap();
        assert_eq!(ss_media(&m, "box-2D").unwrap()["url"], "e");
        assert_eq!(ss_media(&m, "box-texture").unwrap()["url"], "tj");
        assert!(ss_media(&m, "box-3D").is_none());
    }

    #[test]
    fn settings_round_trip_privately() {
        let d = tempfile::tempdir().unwrap();
        let mut s = load(d.path());
        assert!(!s.igdb_ready() && !s.sgdb_ready() && !s.ss_ready());
        s.sgdb_key = "k".into();
        save(d.path(), &s).unwrap();
        assert!(load(d.path()).sgdb_ready());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(d.path().join(SETTINGS_FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}

#[cfg(test)]
mod real {
    use super::*;
    /// Talks to the real services with made-up keys: checks the error messages read well.
    #[test]
    #[ignore]
    fn real_bad_keys() {
        let mut s = Settings {
            igdb_client_id: "bogus".into(), igdb_client_secret: "bogus".into(), sgdb_key: "bogus".into(),
            ss_user: "bogus".into(), ss_password: "bogus".into(), ss_devid: "bogus".into(), ss_devpassword: "bogus".into(),
            ..Default::default()
        };
        println!("IGDB          -> {:?}", igdb(&mut s, "Super Mario Odyssey").map(|v| v.len()));
        println!("SteamGridDB   -> {:?}", sgdb(&s, "Super Mario Odyssey").map(|v| v.len()));
        println!("ScreenScraper -> {:?}", screenscraper(&s, "Super Mario Odyssey").map(|v| v.len()));
    }
}

#[cfg(test)]
mod real_user {
    /// Uses the keys saved by the installed app. BUNKATSU_CONFIG=~/.config/io.github.theocarinaguy.bunkatsu
    #[test]
    #[ignore]
    fn real_find_with_saved_keys() {
        let dir = std::path::PathBuf::from(std::env::var("BUNKATSU_CONFIG").unwrap());
        let name = std::env::var("BUNKATSU_GAME").unwrap_or("Kirby Air Riders".into());
        let f = super::find(&dir, &name);
        println!("problems: {:?}", f.problems);
        for c in &f.candidates {
            println!("{} {} '{}' {}", c.source, c.kind, c.title, c.thumb.rsplit('/').next().unwrap_or(""));
        }
        let cache = tempfile::tempdir().unwrap();
        let ok = f.candidates.iter().filter(|c| super::fetch(cache.path(), &c.thumb).is_ok()).count();
        println!("thumbnails fetched: {ok}/{}", f.candidates.len());
    }
}
