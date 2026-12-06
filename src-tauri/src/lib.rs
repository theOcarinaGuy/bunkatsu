mod archive;
mod artwork;
mod covers;
mod drives;
mod dump;
mod game;
mod splitter;
mod romfs;
mod titledb;
mod unpack;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};

#[derive(Default)]
struct Job(Mutex<Option<Arc<splitter::Control>>>);

#[derive(Default)]
struct Unpacking(Mutex<Option<Arc<unpack::Control>>>);

#[derive(Default)]
struct Dumping(Mutex<Option<Arc<splitter::Control>>>);

/// Whether a path is (or holds) a dumped game's folder; quick, before the full look.
#[tauri::command]
async fn is_dump(path: PathBuf) -> Result<bool, String> {
    off_main(move || !dump::find_roots(&path).is_empty()).await
}

/// The dumped games in a folder (it, or up to 4 levels inside it).
#[tauri::command]
async fn find_dumps(path: PathBuf) -> Result<Vec<PathBuf>, String> {
    off_main(move || dump::find_roots(&path)).await
}

/// A dumped game's folder (exefs/ + romfs/), or nothing when the path isn't one.
#[tauri::command]
async fn inspect_dump(path: PathBuf) -> Result<Option<dump::DumpInfo>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if dump::find_root(&path).is_none() {
            return Ok(None);
        }
        dump::inspect(&path).map(Some)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Write a dumped game to the card as an nx2-flow game folder, `games/<name>/`.
/// Events: dump://progress, dump://done (the outcome), dump://failed ({state, message}).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn start_dump(
    app: AppHandle,
    job: State<Dumping>,
    root: PathBuf,
    dest: PathBuf,
    name: String,
    mode: dump::Mode,
    into: Option<PathBuf>,
    keep: bool,
    verify: bool,
) -> Result<(), String> {
    let name = dump::safe_name(&name);
    if name.is_empty() {
        return Err("The game folder needs a name.".into());
    }
    let mut slot = job.0.lock().unwrap();
    if slot.is_some() {
        return Err("A game is already being written.".into());
    }
    let ctl = Arc::new(splitter::Control::default());
    *slot = Some(ctl.clone());
    drop(slot);
    std::thread::spawn(move || {
        let drive = drives::drive_of(&dest);
        let job = dump::Job {
            root,
            games: dest,
            name,
            mode,
            work: into,
            keep,
            verify,
            fat: drive.as_ref().is_some_and(|d| d.fat),
            free: drive.map(|d| d.free),
            state_dir: jobs_dir(&app),
        };
        let mut last = Instant::now() - Duration::from_secs(1);
        let result = dump::run(&job, &ctl, |p| {
            if last.elapsed() >= Duration::from_millis(100) || p.done == p.total {
                last = Instant::now();
                let _ = app.emit("dump://progress", p);
            }
        });
        let state: State<Dumping> = app.state();
        *state.0.lock().unwrap() = None;
        let _ = match result {
            Ok(o) => app.emit("dump://done", o),
            Err(splitter::Failure::Cancelled) => app.emit("dump://failed", serde_json::json!({ "state": "cancelled", "message": "Stopped." })),
            Err(splitter::Failure::Error(e)) => app.emit("dump://failed", serde_json::json!({ "state": "error", "message": e })),
        };
    });
    Ok(())
}

#[tauri::command]
fn cancel_dump(job: State<Dumping>) {
    if let Some(c) = job.0.lock().unwrap().as_ref() {
        c.cancel.store(true, Ordering::Relaxed);
    }
}

#[tauri::command]
fn skip_dump_check(job: State<Dumping>) {
    if let Some(c) = job.0.lock().unwrap().as_ref() {
        c.skip_check.store(true, Ordering::Relaxed);
    }
}

#[derive(serde::Serialize)]
struct ArchiveView {
    #[serde(flatten)]
    info: unpack::ArchiveInfo,
    /// free space where it will be unpacked
    free: Option<u64>,
    /// the folder is there already, from an earlier run
    out_exists: bool,
}

#[derive(serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum ListResult {
    Ok(ArchiveView),
    NeedPassword,
    BadPassword,
    Error { message: String },
}

pub(crate) fn free_space_at(dir: &std::path::Path) -> Option<u64> {
    let mut p = dir.to_path_buf();
    while !p.exists() {
        p = p.parent()?.to_path_buf();
    }
    drives::drive_of(&p).map(|d| d.free)
}

/// Whether a path is an archive Bunkatsu can open (RAR, ZIP, 7z, or one of their parts).
fn is_archive_now(path: PathBuf) -> bool {
    path.is_file() && unpack::kind_of(&path).is_some()
}

#[tauri::command]
async fn list_archive(path: PathBuf, password: Option<String>, into: Option<PathBuf>) -> ListResult {
    tauri::async_runtime::spawn_blocking(move || match unpack::list_into(&path, password.as_deref(), into.as_deref()) {
        Ok(info) => ListResult::Ok(ArchiveView { free: free_space_at(&info.out_dir), out_exists: info.out_dir.exists(), info }),
        Err(unpack::Failure::NeedPassword) => ListResult::NeedPassword,
        Err(unpack::Failure::BadPassword) => ListResult::BadPassword,
        Err(e) => ListResult::Error { message: e.to_string() },
    })
    .await
    .unwrap_or_else(|e| ListResult::Error { message: e.to_string() })
}

/// Unpack an archive's game files beside it. Events: unpack://progress, unpack://done (the files),
/// unpack://failed ({state: cancelled | need_password | bad_password | error, message}).
#[tauri::command]
fn start_unpack(app: AppHandle, job: State<Unpacking>, path: PathBuf, password: Option<String>, into: Option<PathBuf>) -> Result<(), String> {
    if let Some(i) = into.as_deref() {
        if i.exists() && !i.is_dir() {
            return Err("The place to unpack into isn't a folder.".into());
        }
    }
    let mut slot = job.0.lock().unwrap();
    if slot.is_some() {
        return Err("An archive is already being unpacked.".into());
    }
    let ctl = Arc::new(unpack::Control::default());
    *slot = Some(ctl.clone());
    drop(slot);
    std::thread::spawn(move || {
        let result = unpack::list_into(&path, password.as_deref(), into.as_deref()).and_then(|info| {
            if let Some(free) = free_space_at(&info.out_dir) {
                // what's already there from an earlier run gets rewritten, so it doesn't count
                if free < info.game_bytes + (64 << 20) {
                    return Err(unpack::Failure::Error(format!(
                        "Not enough space to unpack it there: it needs {:.1} GB, there are {:.1} GB free.",
                        info.game_bytes as f64 / 1e9,
                        free as f64 / 1e9
                    )));
                }
            }
            if info.game_bytes == 0 {
                return Err(unpack::Failure::Error("There's no game file (.nsp, .xci, .nsz, .xcz, .nup) in this archive.".into()));
            }
            let mut last = Instant::now() - Duration::from_secs(1);
            let files = unpack::extract(&info, password.as_deref(), &ctl, |p| {
                if last.elapsed() >= Duration::from_millis(80) || p.done == p.total {
                    last = Instant::now();
                    let _ = app.emit("unpack://progress", p);
                }
            })?;
            Ok((info.out_dir, files))
        });
        let state: State<Unpacking> = app.state();
        *state.0.lock().unwrap() = None;
        let fail = |state: &str, message: String| serde_json::json!({ "state": state, "message": message });
        let _ = match result {
            Ok((dir, files)) => app.emit("unpack://done", serde_json::json!({ "dir": dir, "files": files })),
            Err(unpack::Failure::Cancelled) => app.emit("unpack://failed", fail("cancelled", "Stopped.".into())),
            Err(unpack::Failure::NeedPassword) => app.emit("unpack://failed", fail("need_password", unpack::Failure::NeedPassword.to_string())),
            Err(unpack::Failure::BadPassword) => app.emit("unpack://failed", fail("bad_password", unpack::Failure::BadPassword.to_string())),
            Err(unpack::Failure::Error(e)) => app.emit("unpack://failed", fail("error", e)),
        };
    });
    Ok(())
}

#[tauri::command]
fn cancel_unpack(job: State<Unpacking>) {
    if let Some(c) = job.0.lock().unwrap().as_ref() {
        c.cancel.store(true, Ordering::Relaxed);
    }
}

/// Delete a folder Bunkatsu unpacked into (only one with its marker inside).
#[tauri::command]
async fn remove_unpacked(dir: PathBuf) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || unpack::remove(&dir)).await.map_err(|e| e.to_string())?
}

#[derive(serde::Serialize)]
struct FileInfo {
    path: PathBuf,
    name: String,
    dir: Option<PathBuf>,
    size: u64,
    parts: u32,
    part_size: u64,
    needs_split: bool,
    /// a folder of parts that's already split
    already_split: bool,
}

#[derive(serde::Serialize)]
struct DestInfo {
    path: PathBuf,
    drive: Option<drives::Drive>,
}


fn inspect_file_now(path: PathBuf) -> Result<FileInfo, String> {
    let meta = std::fs::metadata(&path).map_err(|e| format!("Can't open that file: {e}"))?;
    if meta.is_dir() {
        if !game::is_split_folder(&path) {
            return Err("Nothing Bunkatsu can use was found in that folder. It looks for a game you dumped yourself (its exefs and romfs folders, up to 4 folders deep) or a game that's already split (parts 00, 01…). For a .nsp, .xci or archive, choose the file itself.".into());
        }
        // already split: count the parts and their size, nothing to split
        let mut parts = 0u32;
        let mut size = 0u64;
        while let Ok(m) = std::fs::metadata(path.join(format!("{parts:02}"))) {
            parts += 1;
            size += m.len();
        }
        return Ok(FileInfo {
            name: path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            dir: path.parent().map(|p| p.to_path_buf()),
            parts,
            part_size: splitter::PART_SIZE,
            needs_split: false,
            already_split: true,
            size,
            path,
        });
    }
    let size = meta.len();
    Ok(FileInfo {
        name: path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        dir: path.parent().map(|p| p.to_path_buf()),
        parts: splitter::part_count(size),
        part_size: splitter::PART_SIZE,
        // FAT32's own limit is 4 GiB − 1, but anything over one part size gets split
        needs_split: size > splitter::PART_SIZE,
        already_split: false,
        size,
        path,
    })
}

fn list_drives_now() -> Vec<drives::Drive> {
    drives::candidates()
}

fn dest_info_now(path: PathBuf) -> Result<DestInfo, String> {
    if !path.is_dir() {
        return Err("That folder doesn't exist.".into());
    }
    Ok(DestInfo { drive: drives::drive_of(&path), path })
}

/// Where unfinished splits are remembered (on the computer, never on the card).
fn jobs_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|d| d.join("jobs"))
}

/// Is there already a copy of this file (finished or not) in that folder?
fn existing_split_now(app: AppHandle, src: PathBuf, dest: PathBuf, whole: bool) -> splitter::Existing {
    splitter::existing(&src, &dest, jobs_dir(&app).as_deref(), whole)
}

/// An update's game on an nx2-flow card: nx2-flow pairs an update NSP only with its game's NSP
/// beside it in `games/` (not with a NUP or an unpacked folder).
#[derive(serde::Serialize, Default)]
struct UpdateBase {
    /// the game's NSP in nx2-flow/games (a file, or a split folder of one)
    nsp: Option<String>,
    /// the game is there, but not as an NSP (NUP, XCI, a game folder…)
    other: Option<String>,
}

fn update_base_now(dest: PathBuf, base: String) -> UpdateBase {
    let mut found = UpdateBase::default();
    let Some(n) = covers::nx2flow_dir(&dest) else { return found };
    let Ok(rd) = std::fs::read_dir(n.join("games")) else { return found };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(t) = game::identify(&p) else { continue };
        if t.base != base || !matches!(t.kind, game::Kind::Base) {
            continue;
        }
        let is_nsp = std::path::Path::new(&name)
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("nsp") || x.eq_ignore_ascii_case("nsz"));
        if is_nsp && found.nsp.is_none() {
            found.nsp = Some(name);
        } else if !is_nsp && found.other.is_none() {
            found.other = Some(name);
        }
    }
    found
}

#[tauri::command]
fn start_split(app: AppHandle, job: State<Job>, src: PathBuf, dest: PathBuf, verify: bool, whole: bool) -> Result<(), String> {
    let mut slot = job.0.lock().unwrap();
    if slot.is_some() {
        return Err("A split is already running.".into());
    }
    let ctl = Arc::new(splitter::Control::default());
    *slot = Some(ctl.clone());
    drop(slot);

    std::thread::spawn(move || {
        let opts = if whole {
            splitter::Options::whole(verify, jobs_dir(&app))
        } else {
            splitter::Options::new(verify, jobs_dir(&app))
        };
        let mut last = Instant::now() - Duration::from_secs(1);
        let result = splitter::split(&src, &dest, &opts, &ctl, |e| match e {
            splitter::Event::Progress { done, total, part_done, part_len, .. } => {
                // ~12 updates a second is plenty for the bar
                if last.elapsed() >= Duration::from_millis(80) || done == total || part_done == part_len {
                    last = Instant::now();
                    let _ = app.emit("split://progress", e);
                }
            }
            splitter::Event::Part { .. } => {
                let _ = app.emit("split://part", e);
            }
            splitter::Event::Slow { .. } => {
                let _ = app.emit("split://slow", e);
            }
        });
        let state: State<Job> = app.state();
        *state.0.lock().unwrap() = None;
        match result {
            Ok(outcome) => {
                let _ = app.emit("split://done", outcome);
            }
            Err(splitter::Failure::Cancelled) => {
                let left = splitter::existing(&src, &dest, None, whole);
                let _ = app.emit("split://cancelled", left);
            }
            Err(splitter::Failure::Error(e)) => {
                let _ = app.emit("split://error", e);
            }
        }
    });
    Ok(())
}

#[tauri::command]
fn cancel_split(job: State<Job>) {
    if let Some(c) = job.0.lock().unwrap().as_ref() {
        c.cancel.store(true, Ordering::Relaxed);
    }
}

/// Stop checking from now on; keep writing.
#[tauri::command]
fn skip_check(job: State<Job>) {
    if let Some(c) = job.0.lock().unwrap().as_ref() {
        c.skip_check.store(true, Ordering::Relaxed);
    }
}


/* ---------- which game is this: title id, name, icon (titledb) ---------- */

#[derive(Default)]
struct TitleDb {
    index: Mutex<Option<Arc<titledb::Index>>>,
    /// held while the list downloads, so two lookups don't fetch it twice
    refreshing: Mutex<()>,
}

#[derive(serde::Serialize)]
struct GameInfo {
    title: Option<game::TitleId>,
    name: Option<String>,
    publisher: Option<String>,
    icon_url: Option<String>,
    /// the icon as a data: URL, ready for an <img>
    icon: Option<String>,
    /// why the name or icon is missing, when it's worth saying
    note: Option<String>,
}

#[derive(Clone, serde::Serialize)]
struct ListInfo {
    updated: Option<u64>,
    count: usize,
}

fn cache_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path().app_cache_dir().map_err(|e| e.to_string())
}

fn list_info(idx: Option<&titledb::Index>) -> ListInfo {
    ListInfo { updated: idx.map(|i| i.updated), count: idx.map_or(0, |i| i.games.len()) }
}

fn download_list(app: &AppHandle) -> Result<Arc<titledb::Index>, String> {
    let state = app.state::<TitleDb>();
    let _guard = state.refreshing.lock().unwrap();
    let mut last = Instant::now() - Duration::from_secs(1);
    let idx = Arc::new(titledb::refresh(&cache_dir(app)?, |done, total| {
        if last.elapsed() >= Duration::from_millis(120) {
            last = Instant::now();
            let _ = app.emit("titledb://progress", (done, total));
        }
    })?);
    *state.index.lock().unwrap() = Some(idx.clone());
    let _ = app.emit("titledb://ready", list_info(Some(&idx)));
    Ok(idx)
}

/// The list in memory, else on disk, else downloaded now (once). A stale list is used
/// as it is and refreshed in the background.
fn ensure_list(app: &AppHandle) -> Result<Arc<titledb::Index>, String> {
    let state = app.state::<TitleDb>();
    if let Some(i) = state.index.lock().unwrap().clone() {
        return Ok(i);
    }
    if let Some(i) = titledb::load(&cache_dir(app)?) {
        let i = Arc::new(i);
        *state.index.lock().unwrap() = Some(i.clone());
        if i.is_stale() {
            let app = app.clone();
            std::thread::spawn(move || {
                let _ = download_list(&app);
            });
        }
        return Ok(i);
    }
    // another lookup may have downloaded it while we waited for the lock
    let _wait = state.refreshing.lock().unwrap();
    drop(_wait);
    if let Some(i) = state.index.lock().unwrap().clone() {
        return Ok(i);
    }
    download_list(app)
}

fn data_url(bytes: &[u8]) -> String {
    use base64::Engine;
    let mime = if titledb::image_ext(bytes) == "png" { "image/png" } else { "image/jpeg" };
    format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

#[tauri::command]
async fn identify_game(app: AppHandle, path: PathBuf) -> Result<GameInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut info = GameInfo { title: game::identify(&path), name: None, publisher: None, icon_url: None, icon: None, note: None };
        let Some(t) = info.title.clone() else {
            info.note = Some("No title ID in the file name or the file, so the game can't be looked up.".into());
            return info;
        };
        let idx = match ensure_list(&app) {
            Ok(i) => i,
            Err(e) => {
                info.note = Some(e);
                return info;
            }
        };
        match idx.get(&t.base) {
            None => info.note = Some("This game isn't in the game list yet.".into()),
            Some(g) => {
                info.name = Some(g.name.clone());
                info.publisher = g.publisher.clone();
                info.icon_url = g.icon.clone();
                if let Some(url) = &g.icon {
                    match titledb::icon_bytes(&cache_dir(&app).unwrap_or_default(), url) {
                        Ok(b) => info.icon = Some(data_url(&b)),
                        Err(e) => info.note = Some(e),
                    }
                }
            }
        }
        info
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn titledb_info(app: AppHandle) -> ListInfo {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<TitleDb>();
        if let Some(i) = state.index.lock().unwrap().as_deref() {
            return list_info(Some(i));
        }
        let loaded = cache_dir(&app).ok().and_then(|c| titledb::load(&c));
        let info = list_info(loaded.as_ref());
        if let Some(i) = loaded {
            *state.index.lock().unwrap() = Some(Arc::new(i));
        }
        info
    })
    .await
    .unwrap_or(ListInfo { updated: None, count: 0 })
}

#[tauri::command]
async fn refresh_titledb(app: AppHandle) -> Result<ListInfo, String> {
    tauri::async_runtime::spawn_blocking(move || download_list(&app).map(|i| list_info(Some(&i))))
        .await
        .map_err(|e| e.to_string())?
}

/* ---------- nx2-flow covers ---------- */

#[derive(serde::Serialize)]
struct CoverTarget {
    /// the card's nx2-flow folder, when the destination is on such a card
    nx2flow: Option<PathBuf>,
    /// a cover that's already there for this game
    existing: Option<PathBuf>,
    /// where covers go: the card's nx2-flow folder, else the chosen folder itself (same
    /// covers/ layout, to copy onto the card later)
    root: PathBuf,
}

fn cover_target_now(dest: PathBuf, title_id: Option<String>) -> CoverTarget {
    let nx2flow = covers::nx2flow_dir(&dest);
    let root = nx2flow.clone().unwrap_or_else(|| dest.clone());
    let existing = title_id.as_deref().and_then(|t| covers::existing(&root, t));
    CoverTarget { nx2flow, existing, root }
}

#[tauri::command]
async fn save_cover(app: AppHandle, dest: PathBuf, title_id: String, url: String, kind: String) -> Result<PathBuf, String> {
    tauri::async_runtime::spawn_blocking(move || {
        // no nx2-flow here: same layout inside the chosen folder, to copy onto the card later
        let n = covers::nx2flow_dir(&dest).unwrap_or(dest);
        let bytes = artwork::fetch(&cache_dir(&app)?, &url)?;
        let ext = artwork::ext(&bytes);
        if kind == "wrap" { covers::save_wrap(&n, &title_id, &bytes, ext) } else { covers::save_front(&n, &title_id, &bytes, ext) }
    })
    .await
    .map_err(|e| e.to_string())?
}

fn scan_card_now(dest: PathBuf) -> Result<Vec<covers::CardGame>, String> {
    let n = covers::nx2flow_dir(&dest).ok_or("There's no nx2-flow folder on that drive.")?;
    Ok(covers::scan(&n))
}

#[derive(serde::Serialize)]
struct TitleInfo {
    name: Option<String>,
    icon_url: Option<String>,
    icon: Option<String>,
}

/// Name and icon for a title ID (the card scan knows IDs, not files to open).
#[tauri::command]
async fn lookup_title(app: AppHandle, id: String) -> Result<TitleInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let idx = ensure_list(&app)?;
        let Some(g) = idx.get(&id) else { return Ok(TitleInfo { name: None, icon_url: None, icon: None }) };
        let icon = g.icon.as_ref().and_then(|u| titledb::icon_bytes(&cache_dir(&app).ok()?, u).ok()).map(|b| data_url(&b));
        Ok(TitleInfo { name: Some(g.name.clone()), icon_url: g.icon.clone(), icon })
    })
    .await
    .map_err(|e| e.to_string())?
}

/* ---------- box art sources (IGDB, SteamGridDB, ScreenScraper) ---------- */

fn config_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path().app_config_dir().map_err(|e| e.to_string())
}

#[tauri::command]
fn art_settings(app: AppHandle) -> Result<artwork::Public, String> {
    Ok(artwork::public(&artwork::load(&config_dir(&app)?)))
}

/// Fields left out (null) are kept; an empty string clears one.
#[derive(serde::Deserialize)]
struct ArtPatch {
    igdb_client_id: Option<String>,
    igdb_client_secret: Option<String>,
    sgdb_key: Option<String>,
    ss_user: Option<String>,
    ss_password: Option<String>,
    ss_devid: Option<String>,
    ss_devpassword: Option<String>,
}

#[tauri::command]
fn save_art_settings(app: AppHandle, patch: ArtPatch) -> Result<artwork::Public, String> {
    let dir = config_dir(&app)?;
    let mut s = artwork::load(&dir);
    let set = |field: &mut String, v: Option<String>| {
        if let Some(v) = v {
            *field = v.trim().to_string();
        }
    };
    let igdb_before = (s.igdb_client_id.clone(), s.igdb_client_secret.clone());
    set(&mut s.igdb_client_id, patch.igdb_client_id);
    set(&mut s.igdb_client_secret, patch.igdb_client_secret);
    set(&mut s.sgdb_key, patch.sgdb_key);
    set(&mut s.ss_user, patch.ss_user);
    set(&mut s.ss_password, patch.ss_password);
    set(&mut s.ss_devid, patch.ss_devid);
    set(&mut s.ss_devpassword, patch.ss_devpassword);
    if igdb_before != (s.igdb_client_id.clone(), s.igdb_client_secret.clone()) {
        s.igdb_token.clear();
    }
    artwork::save(&dir, &s)?;
    Ok(artwork::public(&s))
}

#[tauri::command]
async fn test_art(app: AppHandle, source: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || artwork::test(&config_dir(&app)?, &source))
        .await
        .map_err(|e| e.to_string())?
}

#[derive(serde::Serialize)]
struct ArtChoice {
    #[serde(flatten)]
    c: artwork::Candidate,
    /// the thumbnail as a data: URL (the page may only show pictures it was handed)
    preview: Option<String>,
}

#[derive(serde::Serialize)]
struct ArtResults {
    choices: Vec<ArtChoice>,
    problems: Vec<String>,
    any_source: bool,
}

#[tauri::command]
async fn find_art(app: AppHandle, name: String) -> Result<ArtResults, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let config = config_dir(&app)?;
        let cache = cache_dir(&app)?;
        let s = artwork::load(&config);
        let any_source = s.igdb_ready() || s.sgdb_ready() || s.ss_ready();
        if !any_source {
            return Ok(ArtResults { choices: vec![], problems: vec![], any_source });
        }
        let found = artwork::find(&config, &name);
        // fetch the thumbnails side by side
        let previews: Vec<Option<String>> = std::thread::scope(|sc| {
            let hs: Vec<_> = found
                .candidates
                .iter()
                .map(|c| {
                    let cache = &cache;
                    sc.spawn(move || artwork::fetch(cache, &c.thumb).ok().map(|b| data_url(&b)))
                })
                .collect();
            hs.into_iter().map(|h| h.join().ok().flatten()).collect()
        });
        let choices = found
            .candidates
            .into_iter()
            .zip(previews)
            .filter(|(_, p)| p.is_some()) // a picture we can't show, we don't offer
            .map(|(c, preview)| ArtChoice { c, preview })
            .collect();
        Ok(ArtResults { choices, problems: found.problems, any_source })
    })
    .await
    .map_err(|e| e.to_string())?
}

/* ---------- the commands that touch disks run off the main thread ----------
   A sync Tauri command runs on the main thread, so a slow disk (a USB drive waking up, a network
   mount that stalls) would freeze the whole window until it answered. */

async fn off_main<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn is_archive(path: PathBuf) -> Result<bool, String> {
    off_main(move || is_archive_now(path)).await
}

#[tauri::command]
async fn inspect_file(path: PathBuf) -> Result<FileInfo, String> {
    off_main(move || inspect_file_now(path)).await?
}

#[tauri::command]
async fn list_drives() -> Result<Vec<drives::Drive>, String> {
    off_main(list_drives_now).await
}

#[tauri::command]
async fn dest_info(path: PathBuf) -> Result<DestInfo, String> {
    off_main(move || dest_info_now(path)).await?
}

#[tauri::command]
async fn existing_split(app: AppHandle, src: PathBuf, dest: PathBuf, whole: bool) -> Result<splitter::Existing, String> {
    off_main(move || existing_split_now(app, src, dest, whole)).await
}

#[tauri::command]
async fn update_base(dest: PathBuf, base: String) -> Result<UpdateBase, String> {
    off_main(move || update_base_now(dest, base)).await
}

#[tauri::command]
async fn cover_target(dest: PathBuf, title_id: Option<String>) -> Result<CoverTarget, String> {
    off_main(move || cover_target_now(dest, title_id)).await
}

#[tauri::command]
async fn scan_card(dest: PathBuf) -> Result<Vec<covers::CardGame>, String> {
    off_main(move || scan_card_now(dest)).await?
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(Job::default())
        .manage(Unpacking::default())
        .manage(Dumping::default())
        .manage(TitleDb::default())
        .invoke_handler(tauri::generate_handler![
            inspect_file, list_drives, dest_info, existing_split, start_split, cancel_split, skip_check,
            identify_game, titledb_info, refresh_titledb, cover_target, save_cover,
            art_settings, save_art_settings, test_art, find_art, scan_card, lookup_title, update_base,
            is_archive, list_archive, start_unpack, cancel_unpack, remove_unpacked,
            is_dump, find_dumps, inspect_dump, start_dump, cancel_dump, skip_dump_check
        ])
        .run(tauri::generate_context!())
        .expect("error while running Bunkatsu");
}
