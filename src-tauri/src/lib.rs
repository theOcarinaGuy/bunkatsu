mod archive;
mod drives;
mod splitter;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, State};

#[derive(Default)]
struct Job(Mutex<Option<Arc<AtomicBool>>>);

#[derive(serde::Serialize)]
struct FileInfo {
    path: PathBuf,
    name: String,
    dir: Option<PathBuf>,
    size: u64,
    parts: u32,
    part_size: u64,
    needs_split: bool,
}

#[derive(serde::Serialize)]
struct DestInfo {
    path: PathBuf,
    drive: Option<drives::Drive>,
}

#[derive(Clone, serde::Serialize)]
struct Progress {
    stage: splitter::Stage,
    done: u64,
    total: u64,
    part: u32,
}

#[tauri::command]
fn inspect_file(path: PathBuf) -> Result<FileInfo, String> {
    let meta = std::fs::metadata(&path).map_err(|e| format!("Can't open that file: {e}"))?;
    if meta.is_dir() {
        return Err("That's a folder. Drop a single file, like a .nsp or .xci.".into());
    }
    let size = meta.len();
    Ok(FileInfo {
        name: path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        dir: path.parent().map(|p| p.to_path_buf()),
        parts: splitter::part_count(size),
        part_size: splitter::PART_SIZE,
        // FAT32's own limit is 4 GiB − 1, but anything over one part size gets split
        needs_split: size > splitter::PART_SIZE,
        size,
        path,
    })
}

#[tauri::command]
fn list_drives() -> Vec<drives::Drive> {
    drives::candidates()
}

#[tauri::command]
fn dest_info(path: PathBuf) -> Result<DestInfo, String> {
    if !path.is_dir() {
        return Err("That folder doesn't exist.".into());
    }
    Ok(DestInfo { drive: drives::drive_of(&path), path })
}

#[tauri::command]
fn start_split(app: AppHandle, job: State<Job>, src: PathBuf, dest: PathBuf, verify: bool) -> Result<(), String> {
    let mut slot = job.0.lock().unwrap();
    if slot.is_some() {
        return Err("A split is already running.".into());
    }
    let cancel = Arc::new(AtomicBool::new(false));
    *slot = Some(cancel.clone());
    drop(slot);

    std::thread::spawn(move || {
        let mut last = Instant::now() - Duration::from_secs(1);
        let result = splitter::split(&src, &dest, verify, &cancel, |stage, done, total, part| {
            // ~12 updates a second is plenty for the bar
            if last.elapsed() >= Duration::from_millis(80) || done == total {
                last = Instant::now();
                let _ = app.emit("split://progress", Progress { stage, done, total, part });
            }
        });
        let state: State<Job> = app.state();
        *state.0.lock().unwrap() = None;
        match result {
            Ok(outcome) => {
                let _ = app.emit("split://done", outcome);
            }
            Err(splitter::Failure::Cancelled) => {
                let _ = app.emit("split://cancelled", ());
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
        c.store(true, Ordering::Relaxed);
    }
}

use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(Job::default())
        .invoke_handler(tauri::generate_handler![inspect_file, list_drives, dest_info, start_split, cancel_split])
        .run(tauri::generate_context!())
        .expect("error while running Bunkatsu");
}
