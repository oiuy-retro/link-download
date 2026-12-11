//! Update yt-dlp, read link information, download, then remux without re-encoding
//! unless the user turned that on.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::classify::{self, Hit};
use crate::commands::{self, Tags};
use crate::jobs::Running;
use crate::model::{Block, Group, Options};
use crate::net;
use crate::partial;
use crate::paths;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Queued,
    Active,
    Waiting,
    Pinned,
    Failed,
    /// The finished file was already in the folder, so nothing was downloaded.
    Saved,
}

#[derive(Clone, Debug)]
pub struct WorkRow {
    pub id: u64,
    pub name: String,
    pub size: u64,
    pub copied: u64,
    pub fraction: f64,
    pub convert: f64,
    pub kind: RowKind,
    pub note: String,
}

#[derive(Clone, Debug)]
pub struct Live {
    pub status: String,
    pub rows: Vec<WorkRow>,
    pub banked_bytes: u64,
    pub current_bytes: u64,
    pub ok: u32,
    pub bad: u32,
    pub total: u32,
    pub done: bool,
    pub error: String,
    /// Pauses still to run, in the order they will be waited. Rolled once at the start.
    pub waits: Vec<u32>,
    /// Row ids that failed or were blocked during this run. Retry tries these again.
    pub misses: Vec<u64>,
}

impl Live {
    pub fn new() -> Self {
        Self {
            status: String::new(),
            rows: Vec::new(),
            banked_bytes: 0,
            current_bytes: 0,
            ok: 0,
            bad: 0,
            total: 0,
            done: false,
            error: String::new(),
            waits: Vec::new(),
            misses: Vec::new(),
        }
    }
}

pub struct Shared {
    pub live: Mutex<Live>,
    pub groups: Mutex<Option<Vec<Group>>>,
    pub child: Mutex<Option<Running>>,
    pub cancel: AtomicBool,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            live: Mutex::new(Live::new()),
            groups: Mutex::new(None),
            child: Mutex::new(None),
            cancel: AtomicBool::new(false),
        })
    }
}

struct RunOut {
    code: i32,
    log: String,
    stdout: String,
    filepath: String,
}

pub fn fetch(shared: Arc<Shared>, ytdlp: PathBuf, node: PathBuf, ffmpeg_dir: PathBuf, urls: Vec<String>) {
    let node_dir = crate::tools::node_dir(&node);
    reset(&shared);
    let mut groups = Vec::new();
    set_status(&shared, "Updating yt-dlp…");
    match run_command(&shared, &ytdlp, &commands::update_args(&node, &ffmpeg_dir), Some(&node_dir), false, |_| {}) {
        Ok(output) if output.code != 0 => {
            shared.live.lock().expect("live").error = "yt-dlp did not update. Using the current copy.".into();
        }
        Err(err) => {
            shared.live.lock().expect("live").error = format!("yt-dlp did not update ({err}). Using the current copy.");
        }
        _ => {}
    }
    if cancelled(&shared) {
        finish(&shared, groups, "");
        return;
    }
    for (index, url) in urls.iter().enumerate() {
        if cancelled(&shared) {
            break;
        }
        set_status(&shared, &format!("Reading {} of {}", index + 1, urls.len()));
        {
            let mut live = shared.live.lock().expect("live");
            live.total = urls.len() as u32;
            live.ok = index as u32;
        }
        match run_command(&shared, &ytdlp, &commands::dump_args(&node, &ffmpeg_dir, url), Some(&node_dir), true, |_| {}) {
            Ok(output) => groups.push(group_from_dump(url, &output)),
            Err(err) => groups.push(error_group(url, &err)),
        }
        shared.live.lock().expect("live").ok = (index as u32) + 1;
    }
    finish(&shared, groups, "");
}

pub fn download(shared: Arc<Shared>, ytdlp: PathBuf, node: PathBuf, ffmpeg: PathBuf, ffmpeg_dir: PathBuf, opts: Options, mut groups: Vec<Group>) {
    let node_dir = crate::tools::node_dir(&node);
    reset(&shared);
    // The Location box already makes the folder a full path. This is a second
    // guard: ffmpeg runs from the output folder, so a relative folder would be
    // read twice over (Music\\Artist\\Music\\Artist\\...).
    let mut opts = opts;
    if let Ok(full) = paths::clean_location(&opts.location) {
        opts.location = full;
    }
    journal(&format!("download into {}", opts.location));
    let jobs = job_count(&groups);
    let (rows, already_bad) = rows_for(&groups);
    {
        let mut live = shared.live.lock().expect("live");
        live.total = jobs;
        live.bad = already_bad;
        live.rows = rows;
    }
    let attempts = plan_attempts(&opts, &groups);
    let mut rng = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(1);
    {
        let mut live = shared.live.lock().expect("live");
        live.waits = commands::wait_plan(attempts.len(), opts.min_wait, opts.max_wait, &mut rng);
    }
    if !attempts.is_empty() && !read_sizes(&shared, &ytdlp, &node, &ffmpeg_dir, &opts, &attempts) {
        finish(&shared, groups, "");
        return;
    }
    // Finished-file paths that items of this run are heading for. Two items with
    // the same title in the same folder must not make the second one look
    // "Already saved" because the first one just made that file.
    let mut claimed: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for group in groups.iter_mut() {
        let source_url = group.source_url.clone();
        let dirs: Vec<PathBuf> = (0..group.items.len())
            .map(|index| paths::output_dir(Path::new(&opts.location), group, index))
            .collect();
        let track_total = if group.is_playlist {
            Some(group.items.iter().filter(|item| item.blocked.is_none()).count() as u32)
        } else {
            None
        };
        let album = group.album.clone();
        let playlist_thumb = group.playlist_thumbnail.clone();
        if group.is_playlist {
            if let Some(dir) = dirs.first() {
                let _ = fs::create_dir_all(dir);
                let _ = write_folder_cover(&shared, &ffmpeg, group, dir);
            }
        }
        for (index, item) in group.items.iter_mut().enumerate() {
            if cancelled(&shared) {
                finish(&shared, groups, "");
                return;
            }
            let row_id = row_id_url(&source_url, index);
            if item.blocked.is_some() || (item.download_url.is_empty() && item.playlist_item.is_none()) {
                continue;
            }
            let finished = paths::final_file(&dirs[index], &item.title, opts.container.extension());
            // A download from earlier in this session that still waits to be
            // converted is used as before. After a successful save that file is
            // gone, so pressing Download again finds the song already saved.
            let waiting = item.temp_path.as_ref().map(|path| Path::new(path).is_file()).unwrap_or(false);
            let mine_earlier = claimed.contains(&finished);
            // "Overwrite files already saved": download again and replace exactly
            // this file once the new one is finished. Never when the file was made
            // earlier in this run by another song with the same title.
            let replace = opts.overwrite && !mine_earlier && finished.is_file();
            if !opts.overwrite && !waiting && !mine_earlier && finished.is_file() {
                already_saved(&shared, row_id);
                journal(&format!("already saved, skipped {}", finished.display()));
                continue;
            }
            claimed.insert(finished);
            if let Some(path) = item.temp_path.clone() {
                if Path::new(&path).is_file() {
                    set_fraction(&shared, row_id, 1.0);
                    store_item(&shared, &ffmpeg, &opts, row_id, Path::new(&path), item, &dirs[index], track_total, &album, &playlist_thumb, replace);
                    continue;
                }
            }
            set_kind(&shared, row_id, RowKind::Active, "");
            set_status(&shared, &item.title);
            let mut fetched_now = false;
            let dir = &dirs[index];
            if let Err(err) = fs::create_dir_all(dir) {
                fail(&shared, row_id, &err.to_string());
                journal(&format!("could not create {}: {err}", dir.display()));
                if !end_attempt(&shared, false) {
                    finish(&shared, groups, "");
                    return;
                }
                continue;
            }
            // yt-dlp downloads into a hidden folder inside the music folder, one
            // folder per item (see partial.rs). Only the finished, tagged file is
            // moved next to your music, so a Cancel never leaves .part, .ytdl or
            // .f137 pieces there, and the move is a rename on the same drive.
            let work = partial::item_dir(Path::new(&opts.location), row_id);
            if let Err(err) = partial::prepare(Path::new(&opts.location)).and_then(|_| fs::create_dir_all(&work)) {
                fail(&shared, row_id, &err.to_string());
                journal(&format!("could not create {}: {err}", work.display()));
                if !end_attempt(&shared, false) {
                    finish(&shared, groups, "");
                    return;
                }
                continue;
            }
            let stem = paths::download_stem(&work, &item.title);
            // What was in the work folder before yt-dlp ran. Only a file that is not
            // in this list can be the new download.
            let before = folder_names(&work);
            let template = paths::output_template(&work, &stem);
            let mut saved = String::new();
            let mut outcome = DownloadOutcome::Retry;
            while outcome == DownloadOutcome::Retry {
                outcome = DownloadOutcome::Failed;
                if cancelled(&shared) {
                    finish(&shared, groups, "");
                    return;
                }
                let args = commands::download_args(&opts, &item.download_url, item.playlist_item, &template, &node, &ffmpeg_dir);
                let shared_progress = shared.clone();
                // Fresh for each attempt, so a retry counts from the start again.
                let mut tracker = commands::ItemProgress::default();
                let result = run_command(&shared, &ytdlp, &args, Some(&node_dir), false, move |line| {
                    if let Some(bytes) = commands::parse_expected_bytes(line) {
                        tracker.expect(bytes);
                        return;
                    }
                    if let Some(progress) = commands::parse_progress(line) {
                        tracker.update(&progress);
                        let copied = tracker.copied();
                        let size = tracker.size();
                        let mut live = shared_progress.live.lock().expect("live");
                        if copied > 0 {
                            live.current_bytes = copied;
                        }
                        if let Some(row) = live.rows.iter_mut().find(|row| row.id == row_id) {
                            if copied > 0 {
                                row.copied = copied;
                            }
                            if size > 0 {
                                row.size = size;
                            }
                            if let Some(fraction) = tracker.fraction() {
                                row.fraction = fraction;
                            }
                        }
                    }
                });
                match result {
                    Ok(output) if output.code == 0 => {
                        saved = output.filepath;
                        outcome = DownloadOutcome::Ok;
                    }
                    Ok(output) => {
                        let hit = classify::classify(&format!("{}\n{}", output.log, output.stdout));
                        match hit {
                            Hit::RateLimit => {
                                outcome = DownloadOutcome::Retry;
                                if !countdown(&shared, row_id, 30, "Waiting") {
                                    finish(&shared, groups, "");
                                    return;
                                }
                            }
                            Hit::Age => {
                                item.blocked = Some(Block::Age);
                                pin(&shared, row_id, "Age restricted", true);
                            }
                            Hit::Missing => {
                                item.blocked = Some(Block::Missing);
                                pin(&shared, row_id, "Unavailable", true);
                            }
                            Hit::Other(message) => fail(&shared, row_id, &message),
                        }
                    }
                    Err(err) => fail(&shared, row_id, &err),
                }
            }
            if outcome == DownloadOutcome::Ok {
                if let Some(path) = resolve_download(&work, &stem, &saved, &before) {
                    item.temp_path = Some(path.display().to_string());
                    set_fraction(&shared, row_id, 1.0);
                    store_item(&shared, &ffmpeg, &opts, row_id, &path, item, dir, track_total, &album, &playlist_thumb, replace);
                    fetched_now = true;
                } else {
                    fail(&shared, row_id, "The download finished without a file.");
                }
            }
            // The pause after this file was rolled at the start. A failed download
            // drops its pause, because nothing is waited then.
            if !end_attempt(&shared, fetched_now) {
                finish(&shared, groups, "");
                return;
            }
        }
    }
    finish(&shared, groups, "");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DownloadOutcome {
    Retry,
    Ok,
    Failed,
}

fn store_item(shared: &Arc<Shared>, ffmpeg: &Path, opts: &Options, row_id: u64, source: &Path, item: &crate::model::Item, dir: &Path, track_total: Option<u32>, album: &str, playlist_thumb: &str, replace: bool) {
    if cancelled(shared) {
        return;
    }
    let title = item.title.clone();
    let tag_title = item.meta_title.clone();
    let artists = item.artists.clone();
    let track = item.track_number;
    let duration = item.duration;
    let own_thumb = if item.thumbnail.is_empty() { playlist_thumb.to_string() } else { item.thumbnail.clone() };
    set_kind(shared, row_id, RowKind::Active, "");
    set_status(shared, &title);
    set_convert(shared, row_id, 0.02);
    if let Err(err) = fs::create_dir_all(dir) {
        fail(shared, row_id, &err.to_string());
        return;
    }
    let tags = Tags {
        title: tag_title,
        artists,
        album: album.to_string(),
        track,
        track_total,
    };
    let stem = format!("part-{row_id}");
    let tagged = dir.join(format!("{stem}.{}", opts.container.extension()));
    let covered = dir.join(format!("{stem}.covered.{}", opts.container.extension()));
    let media_args = if opts.reencode {
        commands::transcode_args(source, &tagged, &tags, opts)
    } else {
        commands::remux_args(source, &tagged, &tags, opts.audio_only, opts.container, opts.sponsorblock && !opts.audio_only, opts.strip_genre)
    };
    let shared_progress = Arc::clone(shared);
    let encoded = run_command(shared, ffmpeg, &with_progress(media_args), Some(dir), false, move |line| {
        if let Some(micros) = commands::parse_out_time_ms(line) {
            if duration > 0.0 {
                let ratio = (micros as f64 / (duration * 1_000_000.0)).clamp(0.0, 1.0);
                set_convert(&shared_progress, row_id, 0.05 + ratio * 0.7);
            }
        }
    });
    match encoded {
        Err(err) => {
            let _ = fs::remove_file(&tagged);
            fail(shared, row_id, &err);
            return;
        }
        Ok(output) if output.code != 0 || file_len(&tagged) == 0 => {
            let _ = fs::remove_file(&tagged);
            fail(shared, row_id, &tail(&output.log));
            return;
        }
        Ok(_) => {}
    }
    set_convert(shared, row_id, 0.8);
    let thumb = thumbnail_jpeg(shared, ffmpeg, &partial::item_dir(Path::new(&opts.location), row_id), &own_thumb, row_id);
    let mut ready = tagged.clone();
    if let Some(ref thumb) = thumb {
        let cover = commands::cover_args(&tagged, thumb, &covered, opts.container, opts.audio_only);
        let covered_ok = run_command(shared, ffmpeg, &cover, Some(dir), false, |_| {}).map(|output| output.code == 0 && file_len(&covered) > 0).unwrap_or(false);
        if covered_ok && covered.is_file() {
            ready = covered.clone();
        } else {
            let _ = fs::remove_file(&covered);
            journal(&format!("saved without a cover: {title}"));
        }
    }
    if let Some(thumb) = &thumb {
        let _ = fs::remove_file(thumb);
    }
    if cancelled(shared) {
        // Cancel came while the cover was being added. Remove the half-made
        // files this step created; the download itself stays in the app's temp
        // folder so pressing Download again can reuse it.
        let _ = fs::remove_file(&tagged);
        let _ = fs::remove_file(&covered);
        fail(shared, row_id, "Stopped.");
        return;
    }
    // With `replace`, the finished file takes the old file's name. The old file is
    // only replaced here, by the final move, after the new one is complete, so a
    // Cancel or a failure before this point leaves it as it was.
    let destination = final_path(dir, &title, opts.container.extension(), source, replace);
    if destination.as_path() == source {
        let _ = fs::remove_file(source);
    }
    if let Err(err) = move_file(&ready, &destination) {
        fail(shared, row_id, &err);
        journal(&format!("kept download {}: {err}", source.display()));
        return;
    }
    if source != destination.as_path() {
        let _ = fs::remove_file(source);
    }
    if tagged.as_path() != destination.as_path() {
        let _ = fs::remove_file(&tagged);
    }
    if ready.as_path() != destination.as_path() && ready != tagged {
        let _ = fs::remove_file(&ready);
    }
    // The item's folder in the hidden folder held only the download and the cover picture.
    let work = partial::item_dir(Path::new(&opts.location), row_id);
    if source.starts_with(&work) {
        let _ = fs::remove_dir_all(&work);
    }
    journal(&format!("saved {}", destination.display()));
    set_convert(shared, row_id, 1.0);
    remove_done(shared, row_id);
}

fn write_folder_cover(shared: &Shared, ffmpeg: &Path, group: &Group, dir: &Path) -> Result<(), String> {
    if group.playlist_thumbnail.is_empty() {
        return Ok(());
    }
    let bytes = net::get(&group.playlist_thumbnail)?;
    fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    let jpeg = dir.join("cover.jpg");
    write_jpeg(ffmpeg, shared, &bytes, &jpeg)?;
    Ok(())
}

fn thumbnail_jpeg(shared: &Shared, ffmpeg: &Path, dir: &Path, url: &str, id: u64) -> Option<PathBuf> {
    if url.is_empty() {
        return None;
    }
    let bytes = net::get(&url).ok()?;
    fs::create_dir_all(dir).ok()?;
    let jpeg = dir.join(format!(".cover-{id}.jpg"));
    write_jpeg(ffmpeg, shared, &bytes, &jpeg).ok()?;
    Some(jpeg)
}

fn write_jpeg(ffmpeg: &Path, shared: &Shared, bytes: &[u8], dest: &Path) -> Result<(), String> {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        fs::write(dest, bytes).map_err(|err| err.to_string())?;
        return Ok(());
    }
    let raw = dest.with_extension("bin");
    fs::write(&raw, bytes).map_err(|err| err.to_string())?;
    let output = run_command(shared, ffmpeg, &commands::jpeg_args(&raw, dest), None, false, |_| {});
    let _ = fs::remove_file(&raw);
    let output = output?;
    if output.code != 0 || !dest.is_file() {
        return Err(tail(&output.log));
    }
    Ok(())
}

fn with_progress(mut args: Vec<String>) -> Vec<String> {
    let output = args.pop().unwrap_or_default();
    args.push("-progress".into());
    args.push("pipe:1".into());
    args.push("-nostats".into());
    args.push(output);
    args
}

/// `--ignore-errors` still exits 1 when a playlist entry fails. The JSON on
/// stdout is the Names table; only fall back to the log when it is unusable.
fn group_from_dump(url: &str, output: &RunOut) -> Group {
    if let Ok(group) = crate::parse::parse_info(&output.stdout, url) {
        if !group.items.is_empty() {
            return group;
        }
        if output.code == 0 {
            return error_group(url, "That link has no videos.");
        }
    }
    error_group(url, &best_error(&output.log, ""))
}

fn error_group(url: &str, message: &str) -> Group {
    let mut group = crate::parse::parse_info("{}", url).unwrap_or_else(|_| Group {
        source_url: url.to_string(),
        is_playlist: false,
        playlist_title: String::new(),
        album: String::new(),
        original_album: String::new(),
        playlist_thumbnail: String::new(),
        error: String::new(),
        items: Vec::new(),
    });
    group.source_url = url.to_string();
    group.error = message.to_string();
    group.items.clear();
    group
}

fn best_error(log: &str, stdout: &str) -> String {
    match classify::classify(&format!("{log}\n{stdout}")) {
        Hit::Other(message) => message,
        Hit::Age => "Age restricted".into(),
        Hit::Missing => "Unavailable".into(),
        Hit::RateLimit => "Too many requests".into(),
    }
}

fn rows_for(groups: &[Group]) -> (Vec<WorkRow>, u32) {
    let mut rows = Vec::new();
    let mut bad = 0u32;
    for group in groups {
        for (index, item) in group.items.iter().enumerate() {
            let blocked = item.blocked.is_some();
            if blocked {
                bad += 1;
            }
            rows.push(WorkRow {
                id: row_id_for(group, index),
                name: item.title.clone(),
                size: 0,
                copied: 0,
                fraction: 0.0,
                convert: 0.0,
                kind: if blocked { RowKind::Pinned } else { RowKind::Queued },
                note: if blocked { "Unavailable".into() } else { String::new() },
            });
        }
    }
    rows.sort_by_key(|row| if row.kind == RowKind::Pinned { 0 } else { 1 });
    (rows, bad)
}

fn row_id_for(group: &Group, index: usize) -> u64 {
    row_id_url(&group.source_url, index)
}

fn row_id_url(source_url: &str, index: usize) -> u64 {
    // Stable for one run: hash the source and index without pulling in another crate.
    let mut value = 0xcbf2_9ce4_8422_2325u64;
    for byte in source_url.bytes() {
        value ^= byte as u64;
        value = value.wrapping_mul(0x100_0000_01b3);
    }
    value ^ (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn folder_names(dir: &Path) -> std::collections::HashSet<std::ffi::OsString> {
    fs::read_dir(dir).map(|entries| entries.flatten().map(|entry| entry.file_name()).collect()).unwrap_or_default()
}

/// Finds the file yt-dlp just made. It uses the path yt-dlp printed when there is
/// one. Otherwise it looks for exactly `stem.ext` (not "stem (Live).ext", not a
/// leftover piece like `stem.f137.mp4`). Either way the file must be new: a name
/// that was already in the folder before the download (`before`) is never used.
fn resolve_download(dir: &Path, stem: &str, printed: &str, before: &std::collections::HashSet<std::ffi::OsString>) -> Option<PathBuf> {
    let is_new = |path: &Path| {
        let in_dir = path.parent().map(|parent| parent == dir).unwrap_or(false);
        let existed = path.file_name().map(|name| before.contains(name)).unwrap_or(true);
        !(in_dir && existed)
    };
    let printed = printed.trim().trim_matches('"');
    if !printed.is_empty() {
        let path = PathBuf::from(printed);
        if path.is_file() && is_new(&path) {
            return Some(path);
        }
    }
    let mut best: Option<(u64, PathBuf)> = None;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == paths::PARTIAL_DIR || !paths::is_download_of(&name, stem) || before.contains(&entry.file_name()) {
            continue;
        }
        if !entry.file_type().map(|kind| kind.is_file()).unwrap_or(false) {
            continue;
        }
        let len = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        if best.as_ref().map(|(size, _)| len >= *size).unwrap_or(true) {
            best = Some((len, entry.path()));
        }
    }
    best.map(|(_, path)| path)
}

fn run_command<F>(shared: &Shared, exe: &Path, args: &[String], cwd: Option<&Path>, keep_stdout: bool, on_line: F) -> Result<RunOut, String>
where
    F: FnMut(&str) + Send + 'static,
{
    if cancelled(shared) {
        return Err("Stopped.".into());
    }
    let mut command = Command::new(exe);
    command
        .args(args)
        .env("PYTHONUNBUFFERED", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(|err| format!("Could not start {}: {err}", exe.display()))?;
    let stdout = child.stdout.take().ok_or_else(|| "No output pipe.".to_string())?;
    let stderr = child.stderr.take().ok_or_else(|| "No error pipe.".to_string())?;
    {
        let mut slot = shared.child.lock().expect("child");
        let mut running = Running::new(child);
        // Cancel may have been pressed between the check above and now, when
        // there was nothing to stop yet.
        if cancelled(shared) {
            running.kill_tree();
        }
        *slot = Some(running);
    }
    let log = Arc::new(Mutex::new(String::new()));
    let stdout_text = Arc::new(Mutex::new(String::new()));
    let filepath = Arc::new(Mutex::new(String::new()));
    let callback = Arc::new(Mutex::new(on_line));
    let log_err = log.clone();
    let callback_err = callback.clone();
    let stderr_thread = thread::spawn(move || {
        read_lines(stderr, move |line| {
            callback_err.lock().expect("progress")(&line);
            push_log(&log_err, &line);
        });
    });
    let log_out = log.clone();
    let stdout_keep = stdout_text.clone();
    let filepath_out = filepath.clone();
    let callback_out = callback.clone();
    let stdout_thread = thread::spawn(move || {
        read_lines(stdout, move |line| {
            if keep_stdout {
                let mut text = stdout_keep.lock().expect("stdout");
                if text.len() < 80 * 1024 * 1024 {
                    text.push_str(&line);
                    text.push('\n');
                }
                return;
            }
            if let Some(path) = commands::parse_after_move(&line) {
                *filepath_out.lock().expect("path") = path;
            }
            callback_out.lock().expect("progress")(&line);
            push_log(&log_out, &line);
        });
    });
    let status = wait_for_exit(shared);
    // Dropping the job closes it, which also ends anything the program left running.
    drop(shared.child.lock().expect("child").take());
    if cancelled(shared) {
        // After a Cancel, don't wait forever for output from a program that
        // somehow escaped the job; give the readers a moment and move on.
        let until = std::time::Instant::now() + Duration::from_secs(2);
        while !(stdout_thread.is_finished() && stderr_thread.is_finished()) && std::time::Instant::now() < until {
            thread::sleep(Duration::from_millis(20));
        }
        return Err("Stopped.".into());
    }
    let _ = stdout_thread.join();
    let _ = stderr_thread.join();
    if cancelled(shared) {
        return Err("Stopped.".into());
    }
    let code = status.and_then(|status| status.code()).unwrap_or(1);
    let log_text = log.lock().expect("log").clone();
    let stdout = stdout_text.lock().expect("stdout").clone();
    let found = filepath.lock().expect("path").clone();
    journal_command(exe, args, code, &log_text);
    Ok(RunOut { code, log: log_text, stdout, filepath: found })
}

/// Waits for the running program to end. The lock is only held for a quick check
/// every 50 ms, never while waiting, so Cancel can always get in and stop it.
/// (It used to hold the lock for the whole download, so Cancel froze the window
/// until the song finished.)
fn wait_for_exit(shared: &Shared) -> Option<std::process::ExitStatus> {
    loop {
        {
            let mut slot = shared.child.lock().expect("child");
            match slot.as_mut() {
                Some(running) => match running.child.try_wait() {
                    Ok(Some(status)) => return Some(status),
                    Ok(None) => {}
                    Err(_) => return None,
                },
                None => return None,
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn journal(text: &str) {
    use std::io::Write;
    let Some(base) = std::env::var_os("APPDATA") else {
        return;
    };
    let dir = PathBuf::from(base).join("Link Download");
    let _ = fs::create_dir_all(&dir);
    let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(dir.join("link-download.log")) else {
        return;
    };
    let _ = writeln!(file, "{text}");
}

fn journal_command(exe: &Path, args: &[String], code: i32, log: &str) {
    let tail: Vec<&str> = log.lines().rev().take(40).collect();
    let mut lines: Vec<&str> = tail.into_iter().rev().collect();
    lines.retain(|line| !line.starts_with("out_time") && !line.starts_with("progress=") && !line.starts_with("bitrate="));
    journal(&format!("\n---\n{} {}\nexit {code}\n{}", exe.display(), args.join(" "), lines.join("\n")));
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn final_path(dir: &Path, title: &str, extension: &str, source: &Path, replace: bool) -> PathBuf {
    let wanted = paths::final_file(dir, title, extension);
    if replace || wanted.as_path() == source || !wanted.exists() {
        wanted
    } else {
        paths::unique_path_except(dir, title, extension, Some(source))
    }
}

fn read_lines<R, F>(reader: R, mut on_line: F)
where
    R: Read,
    F: FnMut(String),
{
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let read = reader.read_until(b'\n', &mut buf).unwrap_or(0);
        if read == 0 {
            break;
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
        }
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        on_line(String::from_utf8_lossy(&buf).into_owned());
    }
}

fn push_log(log: &Mutex<String>, line: &str) {
    let mut text = log.lock().expect("log");
    text.push_str(line);
    text.push('\n');
    trim_log(&mut text);
}

/// Keeps only the last part of a long log. The cut is a byte position, so it
/// is moved forward to the start of the next character. Slicing a `String`
/// in the middle of a character (for example a Japanese title or an emoji)
/// would panic, and with `panic = "abort"` that closes the whole app.
fn trim_log(text: &mut String) {
    if text.len() > 64_000 {
        let mut cut = text.len() - 48_000;
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        text.drain(..cut);
    }
}

struct Attempt {
    row_id: u64,
    id: String,
    url: String,
    playlist_item: Option<u32>,
}

/// Items this run will download, in the order the loop downloads them.
/// Already saved files, and files still waiting to be converted, are left out.
/// Keep these checks in step with the download loop.
fn plan_attempts(opts: &Options, groups: &[Group]) -> Vec<Attempt> {
    let mut claimed = std::collections::HashSet::new();
    let mut attempts = Vec::new();
    for group in groups {
        let dirs: Vec<PathBuf> = (0..group.items.len())
            .map(|index| paths::output_dir(Path::new(&opts.location), group, index))
            .collect();
        for (index, item) in group.items.iter().enumerate() {
            if item.blocked.is_some() || (item.download_url.is_empty() && item.playlist_item.is_none()) {
                continue;
            }
            let finished = paths::final_file(&dirs[index], &item.title, opts.container.extension());
            let waiting = item.temp_path.as_ref().map(|path| Path::new(path).is_file()).unwrap_or(false);
            let mine_earlier = claimed.contains(&finished);
            if !opts.overwrite && !waiting && !mine_earlier && finished.is_file() {
                continue;
            }
            claimed.insert(finished);
            if item.temp_path.as_ref().map(|path| Path::new(path).is_file()).unwrap_or(false) {
                continue;
            }
            attempts.push(Attempt {
                row_id: row_id_for(group, index),
                id: item.id.clone(),
                url: item.download_url.clone(),
                playlist_item: item.playlist_item,
            });
        }
    }
    attempts
}

/// Asks yt-dlp for each file's size and stores it on the row. False means Cancel.
fn read_sizes(shared: &Shared, ytdlp: &Path, node: &Path, ffmpeg_dir: &Path, opts: &Options, attempts: &[Attempt]) -> bool {
    set_status(shared, "Reading sizes…");
    let mut sizes = std::collections::HashMap::<String, u64>::new();
    let direct = unique_in_order(attempts.iter().filter(|attempt| attempt.playlist_item.is_none()).map(|attempt| attempt.url.as_str()));
    for chunk in direct.chunks(40) {
        if !collect_sizes(shared, ytdlp, node, ffmpeg_dir, opts, chunk, None, &mut sizes) {
            return false;
        }
    }
    for (url, items) in playlist_groups(attempts) {
        if !collect_sizes(shared, ytdlp, node, ffmpeg_dir, opts, &[url.as_str()], Some(items.as_str()), &mut sizes) {
            return false;
        }
    }
    let mut matched = 0usize;
    for attempt in attempts {
        if let Some(bytes) = sizes.get(&attempt.id) {
            set_row_size(shared, attempt.row_id, *bytes);
            matched += 1;
        }
    }
    journal(&format!("sizes known for {matched} of {} downloads", attempts.len()));
    true
}

fn unique_in_order<'a>(urls: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for url in urls {
        if url.is_empty() || !seen.insert(url) {
            continue;
        }
        out.push(url);
    }
    out
}

fn playlist_groups(attempts: &[Attempt]) -> Vec<(String, String)> {
    let mut order = Vec::new();
    let mut groups = std::collections::HashMap::<String, Vec<u32>>::new();
    for attempt in attempts.iter().filter(|attempt| attempt.playlist_item.is_some()) {
        let index = attempt.playlist_item.unwrap();
        if !groups.contains_key(&attempt.url) {
            order.push(attempt.url.clone());
        }
        let items = groups.entry(attempt.url.clone()).or_default();
        if !items.contains(&index) {
            items.push(index);
        }
    }
    order
        .into_iter()
        .filter_map(|url| {
            let items = groups.remove(&url)?;
            let text = items.iter().map(|index| index.to_string()).collect::<Vec<_>>().join(",");
            Some((url, text))
        })
        .collect()
}

/// False means Cancel. Any other failure leaves those sizes unknown.
fn collect_sizes(
    shared: &Shared,
    ytdlp: &Path,
    node: &Path,
    ffmpeg_dir: &Path,
    opts: &Options,
    urls: &[&str],
    playlist_items: Option<&str>,
    sizes: &mut std::collections::HashMap<String, u64>,
) -> bool {
    if urls.is_empty() {
        return true;
    }
    let owned: Vec<String> = urls.iter().map(|url| (*url).to_string()).collect();
    let args = commands::size_args(opts, &owned, playlist_items, node, ffmpeg_dir);
    // Same folder as the download: yt-dlp resolves `node:<file name>` from its working directory.
    let node_dir = crate::tools::node_dir(node);
    match run_command(shared, ytdlp, &args, Some(&node_dir), true, |_| {}) {
        Ok(output) => {
            for line in output.stdout.lines() {
                if let Some((id, bytes)) = commands::parse_size_line(line) {
                    sizes.insert(id, bytes);
                }
            }
            true
        }
        Err(err) if err == "Stopped." => false,
        Err(err) => {
            journal(&format!("sizes were not read ({err})"));
            true
        }
    }
}

fn set_row_size(shared: &Shared, id: u64, size: u64) {
    if size == 0 {
        return;
    }
    if let Some(row) = shared.live.lock().expect("live").rows.iter_mut().find(|row| row.id == id) {
        row.size = size;
    }
}

fn pop_wait(shared: &Shared) -> Option<u32> {
    let mut live = shared.live.lock().expect("live");
    if live.waits.is_empty() { None } else { Some(live.waits.remove(0)) }
}

/// Uses the next pre-rolled pause when the download worked. A failure drops that
/// pause. False means Cancel was pressed during the pause.
fn end_attempt(shared: &Shared, fetched_now: bool) -> bool {
    let Some(seconds) = pop_wait(shared) else {
        return true;
    };
    if !fetched_now || seconds == 0 {
        return true;
    }
    countdown(shared, next_queued(shared), seconds, "Waiting")
}

fn countdown(shared: &Shared, row_id: u64, seconds: u32, label: &str) -> bool {
    if row_id != 0 {
        set_kind(shared, row_id, RowKind::Waiting, "");
    }
    for left in (1..=seconds).rev() {
        if cancelled(shared) {
            return false;
        }
        let text = format!("{label} {left} seconds");
        set_status(shared, &text);
        if row_id != 0 {
            set_note(shared, row_id, &text);
        }
        thread::sleep(Duration::from_secs(1));
    }
    if row_id != 0 {
        set_kind(shared, row_id, RowKind::Active, "");
    }
    true
}

fn next_queued(shared: &Shared) -> u64 {
    shared
        .live
        .lock()
        .expect("live")
        .rows
        .iter()
        .find(|row| row.kind == RowKind::Queued)
        .map(|row| row.id)
        .unwrap_or(0)
}

fn reset(shared: &Shared) {
    let mut live = shared.live.lock().expect("live");
    *live = Live::new();
    *shared.groups.lock().expect("groups") = None;
}

fn finish(shared: &Shared, groups: Vec<Group>, error: &str) {
    // This run's part of the hidden folder is removed, except finished downloads
    // that still wait to be converted.
    partial::clean_up(&waiting_files(&groups));
    *shared.groups.lock().expect("groups") = Some(groups);
    let mut live = shared.live.lock().expect("live");
    live.current_bytes = 0;
    if !error.is_empty() {
        live.error = error.to_string();
    }
    if live.ok == 0 && live.bad > 0 && !live.status.is_empty() && live.status != "Done." {
        // Keep the reason the download failed. "Done." hides it.
    } else if error.is_empty() {
        live.status = "Done.".into();
    }
    live.done = true;
}

/// Finished downloads that still wait to be converted. Pressing Download again
/// uses them, so their folders are kept.
fn waiting_files(groups: &[Group]) -> Vec<PathBuf> {
    groups
        .iter()
        .flat_map(|group| group.items.iter())
        .filter_map(|item| item.temp_path.as_ref())
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .collect()
}

/// When the app closes, its folders in the hidden folder are removed completely.
pub fn discard_partial() {
    partial::discard_all();
}

fn set_status(shared: &Shared, text: &str) {
    shared.live.lock().expect("live").status = text.to_string();
}

fn set_kind(shared: &Shared, id: u64, kind: RowKind, note: &str) {
    if let Some(row) = shared.live.lock().expect("live").rows.iter_mut().find(|row| row.id == id) {
        row.kind = kind;
        if !note.is_empty() {
            row.note = note.to_string();
        }
        if kind == RowKind::Active {
            row.note.clear();
        }
    }
}

fn set_note(shared: &Shared, id: u64, note: &str) {
    if let Some(row) = shared.live.lock().expect("live").rows.iter_mut().find(|row| row.id == id) {
        row.note = note.to_string();
    }
}

fn set_fraction(shared: &Shared, id: u64, fraction: f64) {
    if let Some(row) = shared.live.lock().expect("live").rows.iter_mut().find(|row| row.id == id) {
        row.fraction = fraction.clamp(0.0, 1.0);
    }
}

fn set_convert(shared: &Shared, id: u64, fraction: f64) {
    if let Some(row) = shared.live.lock().expect("live").rows.iter_mut().find(|row| row.id == id) {
        row.convert = fraction.clamp(0.0, 1.0);
    }
}

fn pin(shared: &Shared, id: u64, note: &str, missing_or_age: bool) {
    let mut live = shared.live.lock().expect("live");
    if let Some(index) = live.rows.iter().position(|row| row.id == id) {
        let mut row = live.rows.remove(index);
        row.kind = if missing_or_age { RowKind::Pinned } else { RowKind::Failed };
        row.note = note.to_string();
        row.fraction = 0.0;
        let insert = live.rows.iter().position(|row| row.kind != RowKind::Pinned).unwrap_or(live.rows.len());
        live.rows.insert(insert, row);
        live.bad += 1;
        remember_miss(&mut live, id);
    }
}

fn fail(shared: &Shared, id: u64, note: &str) {
    let mut live = shared.live.lock().expect("live");
    if let Some(row) = live.rows.iter_mut().find(|row| row.id == id) {
        row.kind = RowKind::Failed;
        row.note = note.to_string();
        live.bad += 1;
        live.status = note.to_string();
        remember_miss(&mut live, id);
    }
}

fn remember_miss(live: &mut Live, id: u64) {
    if !live.misses.contains(&id) {
        live.misses.push(id);
    }
}

/// Clears the block on items this run failed to download, so Retry can try them
/// again. A download that is still on disk, waiting to be converted, is kept.
/// Items that are not in `misses` stay as they are, including videos that were
/// already unavailable before the run.
pub fn release_for_retry(groups: &mut [Group], misses: &[u64]) {
    let missed: std::collections::HashSet<u64> = misses.iter().copied().collect();
    if missed.is_empty() {
        return;
    }
    for group in groups.iter_mut() {
        for (index, item) in group.items.iter_mut().enumerate() {
            if !missed.contains(&row_id_url(&group.source_url, index)) {
                continue;
            }
            item.blocked = None;
            let waiting = item.temp_path.as_ref().map(|path| Path::new(path).is_file()).unwrap_or(false);
            if !waiting {
                item.temp_path = None;
            }
        }
    }
}

fn already_saved(shared: &Shared, id: u64) {
    let mut live = shared.live.lock().expect("live");
    if let Some(row) = live.rows.iter_mut().find(|row| row.id == id) {
        row.kind = RowKind::Saved;
        row.note = "Already saved".into();
        row.fraction = 1.0;
        row.convert = 1.0;
        live.ok += 1;
    }
}

fn remove_done(shared: &Shared, id: u64) {
    let mut live = shared.live.lock().expect("live");
    if let Some(index) = live.rows.iter().position(|row| row.id == id) {
        // Bank what was downloaded for it, not the saved file's size. The two differ
        // after a convert, and a difference would show up as a burst of speed.
        let row = live.rows.remove(index);
        live.banked_bytes = live.banked_bytes.saturating_add(row.copied);
        live.current_bytes = 0;
        live.ok += 1;
    }
}

fn cancelled(shared: &Shared) -> bool {
    shared.cancel.load(Ordering::Relaxed)
}

fn job_count(groups: &[Group]) -> u32 {
    groups.iter().map(|group| group.items.len() as u32).sum()
}

fn move_file(from: &Path, to: &Path) -> Result<(), String> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to).map_err(|err| err.to_string())?;
    let _ = fs::remove_file(from);
    Ok(())
}

fn tail(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("out_time") && !line.starts_with("progress=") && !line.starts_with("bitrate="))
        .next_back()
        .unwrap_or("ffmpeg failed.")
        .chars()
        .take(180)
        .collect()
}

/// Cancel: stops the running program and everything it started. Returns at once;
/// the worker notices the cancel flag and winds down by itself.
pub fn kill_child(shared: &Shared) {
    shared.cancel.store(true, Ordering::Relaxed);
    if let Some(running) = shared.child.lock().expect("child").as_mut() {
        running.kill_tree();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines_of(bytes: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        read_lines(bytes, |line| lines.push(line));
        lines
    }

    #[test]
    fn saved_path_is_read_from_its_own_line() {
        // What yt-dlp writes with `--newline` and the saved-path print.
        let out = b"download:downloading|1024|185292|NA|NA\ndownload:finished|185292|185292|NA|2659031.1\nafter_move:C:\\Music\\Me at the zoo - (test).mkv\r\n";
        let lines = lines_of(out);
        assert_eq!(lines.len(), 3);
        assert!(commands::parse_progress(&lines[1]).is_some());
        let found: Vec<String> = lines.iter().filter_map(|line| commands::parse_after_move(line)).collect();
        assert_eq!(found, vec!["C:\\Music\\Me at the zoo - (test).mkv".to_string()]);
    }

    #[test]
    fn without_newline_the_saved_path_shares_a_line() {
        // What yt-dlp writes without `--newline`: one line, updates split by `\r` and an erase code.
        let out = b"\r\x1b[Kdownload:downloading|1024|185292|NA|NA\r\x1b[Kdownload:finished|185292|185292|NA|NA\r\x1b[Kafter_move:C:\\a.mkv\n";
        let lines = lines_of(out);
        assert_eq!(lines.len(), 1);
        assert_eq!(commands::parse_after_move(&lines[0]), None);
    }

    /// Starts `cmd /c cmd /c loop.bat` so the loop runs in a grandchild, like ffmpeg
    /// under yt-dlp. The loop appends a line to `file` about ten times a second.
    fn start_writer(shared: &Arc<Shared>, file: &Path) -> thread::JoinHandle<Result<RunOut, String>> {
        let shared = Arc::clone(shared);
        let script = file.with_extension("bat");
        fs::write(
            &script,
            format!("@echo off\r\nfor /l %%i in (1,1,600) do (\r\necho x>>{}\r\nping -n 1 -w 100 192.0.2.1 >nul\r\n)\r\n", file.display()),
        )
        .unwrap();
        // cmd starts a second cmd that runs the loop, so the loop is a grandchild.
        let args = vec!["/c".to_string(), "cmd".into(), "/c".into(), script.display().to_string()];
        thread::spawn(move || run_command(&shared, Path::new("cmd.exe"), &args, None, false, |_| {}))
    }

    #[test]
    fn cancel_returns_at_once_and_stops_the_whole_tree() {
        let file = std::env::temp_dir().join(format!("ld-cancel-test-{}.txt", std::process::id()));
        let _ = fs::remove_file(&file);
        let shared = Shared::new();
        let worker = start_writer(&shared, &file);
        let started = std::time::Instant::now();
        while file_len(&file) == 0 && started.elapsed() < Duration::from_secs(20) {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(file_len(&file) > 0, "the test program never started");
        let pressed = std::time::Instant::now();
        kill_child(&shared);
        assert!(pressed.elapsed() < Duration::from_millis(500), "Cancel waited {:?}", pressed.elapsed());
        let result = worker.join().unwrap();
        assert_eq!(result.err().as_deref(), Some("Stopped."));
        assert!(pressed.elapsed() < Duration::from_secs(5), "stopping took {:?}", pressed.elapsed());
        thread::sleep(Duration::from_millis(500));
        let after = file_len(&file);
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(file_len(&file), after, "the grandchild kept running after Cancel");
        let _ = fs::remove_file(&file);
        let _ = fs::remove_file(file.with_extension("bat"));
    }

    #[test]
    fn cancel_before_the_program_starts_still_stops_it() {
        let shared = Shared::new();
        shared.cancel.store(true, Ordering::Relaxed);
        let args = vec!["/c".to_string(), "ping -n 30 127.0.0.1 >nul".into()];
        let started = std::time::Instant::now();
        let result = run_command(&shared, Path::new("cmd.exe"), &args, None, false, |_| {});
        assert_eq!(result.err().as_deref(), Some("Stopped."));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ld-run-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_fallback_never_picks_a_similar_older_file() {
        let dir = scratch("similar");
        fs::write(dir.join("Song (Live).mp4"), vec![0u8; 5000]).unwrap();
        fs::write(dir.join("Songbird.mp4"), vec![0u8; 6000]).unwrap();
        let stem = paths::download_stem(&dir, "Song");
        assert_eq!(stem, "Song");
        let before = folder_names(&dir);
        fs::write(dir.join("Song.f137.mp4"), vec![0u8; 9000]).unwrap();
        fs::write(dir.join("Song.mkv"), vec![0u8; 100]).unwrap();
        // main prints a bare path with no "after_move:" label, so `saved` is empty
        assert_eq!(resolve_download(&dir, &stem, "", &before), Some(dir.join("Song.mkv")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_was_already_there_is_never_the_download() {
        let dir = scratch("existing");
        fs::write(dir.join("Song.mkv"), b"the user's own file").unwrap();
        let before = folder_names(&dir);
        assert_eq!(resolve_download(&dir, "Song", "", &before), None);
        let printed = dir.join("Song.mkv").display().to_string();
        assert_eq!(resolve_download(&dir, "Song", &printed, &before), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rerun_saves_under_the_plain_name_or_the_next_free_number() {
        let dir = scratch("rerun");
        fs::write(dir.join("Song.m4a"), b"first").unwrap();
        let stem = paths::download_stem(&dir, "Song");
        assert_eq!(stem, "Song (2)");
        let source = dir.join("Song (2).m4a");
        fs::write(&source, b"second").unwrap();
        // used to be "Song (3).m4a"
        assert_eq!(final_path(&dir, "Song", "m4a", &source, false), source);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn overwrite_replaces_only_the_same_name_and_only_at_the_final_move() {
        let dir = scratch("overwrite");
        fs::write(dir.join("Song.mp4"), b"old").unwrap();
        fs::write(dir.join("Song (Live).mp4"), b"live").unwrap();
        let stem = paths::download_stem(&dir, "Song");
        let source = dir.join(format!("{stem}.mkv"));
        fs::write(&source, b"new download").unwrap();
        // Picking the name changes nothing on disk.
        let destination = final_path(&dir, "Song", "mp4", &source, true);
        assert_eq!(destination, dir.join("Song.mp4"));
        assert_eq!(fs::read(dir.join("Song.mp4")).unwrap(), b"old");
        // Without the option, the old file keeps its name and the new one gets a number.
        assert_eq!(final_path(&dir, "Song", "mp4", &source, false), dir.join("Song (2).mp4"));
        // The final move replaces it in one step.
        let ready = dir.join("part-1.mp4");
        fs::write(&ready, b"new tagged").unwrap();
        move_file(&ready, &destination).unwrap();
        assert_eq!(fs::read(dir.join("Song.mp4")).unwrap(), b"new tagged");
        assert_eq!(fs::read(dir.join("Song (Live).mp4")).unwrap(), b"live");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn already_saved_counts_as_done_and_keeps_its_row() {
        let shared = Shared::new();
        {
            let mut live = shared.live.lock().unwrap();
            live.total = 1;
            live.rows.push(WorkRow { id: 7, name: "Song".into(), size: 0, copied: 0, fraction: 0.0, convert: 0.0, kind: RowKind::Queued, note: String::new() });
        }
        already_saved(&shared, 7);
        let live = shared.live.lock().unwrap();
        assert_eq!(live.ok, 1);
        assert_eq!(live.rows[0].kind, RowKind::Saved);
        assert_eq!(live.rows[0].note, "Already saved");
    }

    #[test]
    fn trimming_a_long_log_never_splits_a_character() {
        // The cut point moves with the padding, so some of these runs put it
        // inside a three-byte Japanese character or a four-byte emoji.
        for pad in 0..60 {
            let log = Mutex::new(String::new());
            push_log(&log, &"a".repeat(15_999 + pad));
            push_log(&log, &"日本語のタイトル 🎵".repeat(10));
            push_log(&log, &"b".repeat(pad));
            for _ in 0..2000 {
                push_log(&log, "download:downloading|1000|125000|NA|5000");
            }
            let text = log.lock().unwrap();
            assert!(text.len() <= 64_000, "pad {pad}: {} bytes", text.len());
            assert!(text.ends_with("download:downloading|1000|125000|NA|5000\n"));
        }
    }

    #[test]
    fn trim_log_keeps_the_end_and_starts_on_a_whole_character() {
        let mut text = String::new();
        while text.len() <= 64_000 {
            text.push_str("曲");
        }
        text.push_str("end");
        trim_log(&mut text);
        assert!(text.len() <= 48_000);
        assert!(text.starts_with('曲'));
        assert!(text.ends_with("end"));
    }

    fn out(code: i32, stdout: &str, log: &str) -> RunOut {
        RunOut {
            code,
            log: log.into(),
            stdout: stdout.into(),
            filepath: String::new(),
        }
    }

    #[test]
    fn dump_keeps_titles_when_yt_dlp_exits_one() {
        let json = r#"{"_type":"playlist","title":"OST","entries":[{"id":"a","title":"Song","url":"https://www.youtube.com/watch?v=a"}]}"#;
        let group = group_from_dump(
            "https://www.youtube.com/playlist?list=PL",
            &out(1, json, "ERROR: [youtube] b: Video unavailable"),
        );
        assert_eq!(group.items.len(), 1);
        assert_eq!(group.items[0].title, "Song");
        assert!(group.error.is_empty());
    }

    #[test]
    fn dump_error_uses_stderr_not_json() {
        let group = group_from_dump(
            "https://example.com/a",
            &out(
                1,
                "{not json",
                "ERROR: [youtube] a: This video is unavailable\n{\"__yt_dlp_client\":\"tv_samsung\"}",
            ),
        );
        assert_eq!(group.error, "Unavailable");
        assert!(group.items.is_empty());
        let json_only = group_from_dump(
            "https://example.com/a",
            &out(1, "{not json", r#"_yt_dlp_client": "tv_samsung"}. {"ext": "srv2", "url": "https://www.youtube.com/api/timedtext?v=x"}"#),
        );
        assert!(!json_only.error.contains("timedtext"), "{}", json_only.error);
        assert!(!json_only.error.contains("yt_dlp_client"), "{}", json_only.error);
    }

    fn queued(id: u64) -> WorkRow {
        WorkRow {
            id,
            name: "Song".into(),
            size: 0,
            copied: 0,
            fraction: 0.0,
            convert: 0.0,
            kind: RowKind::Queued,
            note: String::new(),
        }
    }

    #[test]
    fn a_failed_download_is_remembered_for_retry() {
        let shared = Shared::new();
        shared.live.lock().expect("live").rows.push(queued(7));
        fail(&shared, 7, "The download finished without a file.");
        fail(&shared, 7, "The download finished without a file.");
        let live = shared.live.lock().expect("live");
        assert_eq!(live.misses, vec![7]);
        assert_eq!(live.rows[0].kind, RowKind::Failed);
    }

    #[test]
    fn an_age_block_during_the_run_is_remembered_for_retry() {
        let shared = Shared::new();
        shared.live.lock().expect("live").rows.push(queued(4));
        pin(&shared, 4, "Age restricted", true);
        let live = shared.live.lock().expect("live");
        assert_eq!(live.misses, vec![4]);
        assert_eq!(live.rows[0].kind, RowKind::Pinned);
        assert_eq!(live.rows[0].note, "Age restricted");
    }

    fn plain_item(title: &str) -> crate::model::Item {
        crate::model::Item {
            id: title.into(),
            title: title.into(),
            meta_title: title.into(),
            original_title: title.into(),
            original_artists: Vec::new(),
            artists: Vec::new(),
            download_url: format!("https://example.test/{title}"),
            playlist_item: None,
            track_number: None,
            duration: 0.0,
            thumbnail: String::new(),
            temp_path: None,
            blocked: None,
        }
    }

    #[test]
    fn retry_clears_only_the_links_that_failed() {
        let mut kept = plain_item("Kept");
        kept.blocked = Some(Block::Missing);
        let mut failed = plain_item("Failed");
        failed.blocked = Some(Block::Age);
        failed.temp_path = Some(std::env::temp_dir().join("link-download-no-such-retry-file").display().to_string());
        let mut waiting = plain_item("Waiting");
        let dir = std::env::temp_dir().join(format!("link-download-retry-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("waiting.bin");
        fs::write(&file, b"x").unwrap();
        waiting.temp_path = Some(file.display().to_string());
        let mut groups = vec![Group {
            source_url: "https://example.test/list".into(),
            is_playlist: false,
            playlist_title: String::new(),
            album: String::new(),
            original_album: String::new(),
            playlist_thumbnail: String::new(),
            error: String::new(),
            items: vec![kept, failed, waiting],
        }];
        let failed_id = row_id_url(&groups[0].source_url, 1);
        let waiting_id = row_id_url(&groups[0].source_url, 2);
        release_for_retry(&mut groups, &[failed_id, waiting_id]);
        assert_eq!(groups[0].items[0].blocked, Some(Block::Missing));
        assert!(groups[0].items[1].blocked.is_none());
        assert!(groups[0].items[1].temp_path.is_none());
        assert!(groups[0].items[2].blocked.is_none());
        assert_eq!(groups[0].items[2].temp_path.as_deref().map(Path::new), Some(file.as_path()));
        let _ = fs::remove_file(&file);
        let _ = fs::remove_dir(&dir);
    }
}
