use cursive::theme::{BaseColor, BorderStyle, Color, PaletteColor, Theme};
use cursive::traits::{Nameable, Resizable};
use cursive::views::{
    Dialog, EditView, LinearLayout, RadioGroup, SelectView, TextView,
};
use cursive::Cursive;
use reqwest::blocking::Client;
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use std::env::args;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use serde::{Deserialize, Serialize};

const DOWNLOAD_DIR: &str = "downloads";
const STATE_FILE: &str = "state.json";

#[derive(Clone, Debug)]
enum DownloadStatus {
    Queued,
    Downloading,
    Paused,
    Completed,
    Failed(String),
    Canceled,
}

#[derive(Clone, Copy, Debug)]
enum AddMode {
    StartNow,
    Queued,
    Paused,
}

#[derive(Clone, Debug)]
struct DownloadItem {
    id: u64,
    url: String,
    dest_path: PathBuf,
    temp_path: PathBuf,
    status: DownloadStatus,
    downloaded: u64,
    total: Option<u64>,
    started_at: Option<Instant>,
    last_progress_at: Option<Instant>,
    last_progress_bytes: u64,
    speed_bps: u64,
    command: Option<Arc<AtomicU8>>,
}

#[derive(Debug)]
struct AppState {
    next_id: u64,
    max_concurrent: usize,
    downloads: Vec<DownloadItem>,
}

impl AppState {
    fn new() -> Self {
        Self {
            next_id: 1,
            max_concurrent: 3,
            downloads: Vec::new(),
        }
    }

    fn active_count(&self) -> usize {
        self.downloads
            .iter()
            .filter(|d| matches!(d.status, DownloadStatus::Downloading))
            .count()
    }

    fn get_mut(&mut self, id: u64) -> Option<&mut DownloadItem> {
        self.downloads.iter_mut().find(|d| d.id == id)
    }

    fn get(&self, id: u64) -> Option<&DownloadItem> {
        self.downloads.iter().find(|d| d.id == id)
    }
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut unit = 0usize;
    let mut val = n as f64;
    while val >= 1024.0 && unit + 1 < UNITS.len() {
        val /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} {}", UNITS[unit])
    } else if val >= 100.0 {
        format!("{val:.0} {}", UNITS[unit])
    } else if val >= 10.0 {
        format!("{val:.1} {}", UNITS[unit])
    } else {
        format!("{val:.2} {}", UNITS[unit])
    }
}

fn format_speed(speed_bps: u64) -> String {
    if speed_bps == 0 {
        "-".to_string()
    } else {
        format!("{}/s", human_bytes(speed_bps))
    }
}

fn format_eta(remaining_bytes: u64, speed_bps: u64) -> String {
    if speed_bps == 0 || remaining_bytes == 0 {
        "-".to_string()
    } else {
        let secs = (remaining_bytes as f64 / speed_bps as f64).ceil() as u64;
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        if h > 0 {
            format!("{h:02}:{m:02}:{s:02}")
        } else {
            format!("{m:02}:{s:02}")
        }
    }
}

fn sanitize_filename_from_url(url: &str, fallback_id: u64) -> String {
    let mut name = url
        .split('?')
        .next()
        .unwrap_or(url)
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        name = format!("download_{fallback_id}");
    }
    name = name
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' | '_' => c,
            _ => '_',
        })
        .collect();
    if name.len() > 200 {
        name.truncate(200);
    }
    name
}

fn row_string(item: &DownloadItem) -> String {
    let status = match &item.status {
        DownloadStatus::Queued => "QUEUED",
        DownloadStatus::Downloading => "DOWNLOADING",
        DownloadStatus::Paused => "PAUSED",
        DownloadStatus::Completed => "DONE",
        DownloadStatus::Canceled => "CANCELED",
        DownloadStatus::Failed(_) => "FAILED",
    };

    let (pct, progress) = match (item.total, item.downloaded) {
        (Some(total), downloaded) if total > 0 => {
            let pct = (downloaded as f64 / total as f64 * 100.0).clamp(0.0, 100.0);
            (
                format!("{pct:6.2}%"),
                format!("{} / {}", human_bytes(downloaded), human_bytes(total)),
            )
        }
        _ => ("   -  ".to_string(), format!("{}", human_bytes(item.downloaded))),
    };

    let name = item
        .dest_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download");

    let extra = match &item.status {
        DownloadStatus::Failed(msg) => format!(" | {msg}"),
        _ => String::new(),
    };

    format!(
        "#{:<4} {:<12} {:>8} | {:<21} | {:<10} | {}{}",
        item.id,
        status,
        pct,
        progress,
        format_speed(item.speed_bps),
        name,
        extra
    )
}

fn details_string(item: Option<&DownloadItem>, max_concurrent: usize) -> String {
    if let Some(item) = item {
        let status = match &item.status {
            DownloadStatus::Queued => "Queued",
            DownloadStatus::Downloading => "Downloading",
            DownloadStatus::Paused => "Paused",
            DownloadStatus::Completed => "Completed",
            DownloadStatus::Canceled => "Canceled",
            DownloadStatus::Failed(_) => "Failed",
        };
        let total = item
            .total
            .map(human_bytes)
            .unwrap_or_else(|| "-".to_string());
        let eta = if let (Some(total), downloaded, speed) = (item.total, item.downloaded, item.speed_bps) {
            if total > downloaded && speed > 0 {
                let remaining = total.saturating_sub(downloaded);
                format_eta(remaining, speed)
            } else {
                "-".to_string()
            }
        } else {
            "-".to_string()
        };
        format!(
            "Concurrency: {max_concurrent}\n\nSelected: #{id}\nStatus: {status}\nURL: {url}\nFile: {file}\nDownloaded: {downloaded}\nTotal: {total}\nSpeed: {speed}\nETA: {eta}\n",
            max_concurrent = max_concurrent,
            id = item.id,
            status = status,
            url = item.url,
            file = item.dest_path.display(),
            downloaded = human_bytes(item.downloaded),
            total = total,
            speed = format_speed(item.speed_bps),
            eta = eta,
        )
    } else {
        format!("Concurrency: {max_concurrent}\n\nNo selection.\n\nKeys:\n a = add url\n p = pause/resume/restart\n x = cancel\n r = remove from list\n d = remove + delete file\n +/- = change concurrency\n q = quit\n")
    }
}

#[derive(Serialize, Deserialize, Clone, Copy)]
enum PersistedStatus {
    Queued,
    Paused,
    Completed,
    Failed,
    Canceled,
}

#[derive(Serialize, Deserialize)]
struct PersistedDownloadItem {
    id: u64,
    url: String,
    filename: String,
    status: PersistedStatus,
    downloaded: u64,
    total: Option<u64>,
    failed_message: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct PersistedAppState {
    next_id: u64,
    max_concurrent: usize,
    downloads: Vec<PersistedDownloadItem>,
}

fn to_persisted_state(state: &AppState) -> PersistedAppState {
    let mut downloads = Vec::with_capacity(state.downloads.len());
    for d in &state.downloads {
        let (status, failed_message) = match &d.status {
            DownloadStatus::Queued => (PersistedStatus::Queued, None),
            DownloadStatus::Downloading => (PersistedStatus::Queued, None),
            DownloadStatus::Paused => (PersistedStatus::Paused, None),
            DownloadStatus::Completed => (PersistedStatus::Completed, None),
            DownloadStatus::Canceled => (PersistedStatus::Canceled, None),
            DownloadStatus::Failed(msg) => (PersistedStatus::Failed, Some(msg.clone())),
        };
        let filename = d
            .dest_path
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("download_{}", d.id));
        downloads.push(PersistedDownloadItem {
            id: d.id,
            url: d.url.clone(),
            status,
            filename,
            downloaded: match d.status {
                DownloadStatus::Completed => d.downloaded,
                DownloadStatus::Canceled => 0,
                _ => d.downloaded,
            },
            total: d.total,
            failed_message,
        });
    }
    PersistedAppState {
        next_id: state.next_id,
        max_concurrent: state.max_concurrent,
        downloads,
    }
}

fn from_persisted_state(p: PersistedAppState) -> AppState {
    let mut downloads = Vec::with_capacity(p.downloads.len());
    let mut max_id = 0u64;
    let _ = fs::create_dir_all(DOWNLOAD_DIR);
    for mut d in p.downloads {
        let id = d.id;
        if id > max_id {
            max_id = id;
        }

        let dest_path = Path::new(DOWNLOAD_DIR).join(&d.filename);
        let temp_path = Path::new(DOWNLOAD_DIR).join(format!("{}.part", d.filename));

        let dest_len = fs::metadata(&dest_path).ok().map(|m| m.len());
        let part_len = fs::metadata(&temp_path).ok().map(|m| m.len());

        let mut status = match d.status {
            PersistedStatus::Queued => DownloadStatus::Queued,
            PersistedStatus::Paused => DownloadStatus::Paused,
            PersistedStatus::Completed => DownloadStatus::Completed,
            PersistedStatus::Canceled => DownloadStatus::Canceled,
            PersistedStatus::Failed => DownloadStatus::Failed(
                d.failed_message.clone().unwrap_or_else(|| "failed".to_string()),
            ),
        };

        if matches!(status, DownloadStatus::Completed) {
            if let Some(len) = dest_len {
                d.downloaded = len;
                d.total = Some(len);
            } else if let Some(len) = part_len {
                status = DownloadStatus::Paused;
                d.downloaded = len;
            } else {
                status = DownloadStatus::Paused;
                d.downloaded = 0;
            }
        } else if matches!(status, DownloadStatus::Canceled) {
            d.downloaded = 0;
            d.total = None;
        } else {
            d.downloaded = part_len.unwrap_or(0);
        }

        downloads.push(DownloadItem {
            id,
            url: d.url,
            dest_path,
            temp_path,
            status,
            downloaded: d.downloaded,
            total: d.total,
            started_at: None,
            last_progress_at: None,
            last_progress_bytes: 0,
            speed_bps: 0,
            command: None,
        });
    }
    let next_id = if max_id + 1 > p.next_id {
        max_id + 1
    } else if p.next_id == 0 {
        1
    } else {
        p.next_id
    };
    AppState {
        next_id,
        max_concurrent: if p.max_concurrent == 0 { 1 } else { p.max_concurrent },
        downloads,
    }
}

fn state_file_path() -> PathBuf {
    Path::new(DOWNLOAD_DIR).join(STATE_FILE)
}

fn save_state_to_disk(state: &Arc<Mutex<AppState>>) {
    let persisted = {
        let st = state.lock().unwrap();
        to_persisted_state(&st)
    };
    if fs::create_dir_all(DOWNLOAD_DIR).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_string_pretty(&persisted) {
        let path = state_file_path();
        let tmp_path = path.with_extension("json.tmp");
        if fs::write(&tmp_path, json).is_ok() {
            let _ = fs::remove_file(&path);
            let _ = fs::rename(&tmp_path, &path);
        }
    }
}

fn load_state_from_disk() -> Option<AppState> {
    let path = state_file_path();
    let data = fs::read_to_string(path).ok()?;
    let persisted: PersistedAppState = serde_json::from_str(&data).ok()?;
    Some(from_persisted_state(persisted))
}

fn setup_theme(siv: &mut Cursive) {
    let mut theme = Theme::default();
    theme.shadow = true;
    theme.borders = BorderStyle::Simple;
    theme.palette[PaletteColor::Background] = Color::Dark(BaseColor::Blue);
    theme.palette[PaletteColor::View] = Color::Light(BaseColor::Blue);
    theme.palette[PaletteColor::Primary] = Color::Light(BaseColor::White);
    theme.palette[PaletteColor::Secondary] = Color::Light(BaseColor::Green);
    theme.palette[PaletteColor::TitlePrimary] = Color::Light(BaseColor::Red);
    theme.palette[PaletteColor::Highlight] = Color::Light(BaseColor::Magenta);
    theme.palette[PaletteColor::HighlightInactive] = Color::Dark(BaseColor::Magenta);
    theme.palette[PaletteColor::HighlightText] = Color::Light(BaseColor::Black);
    siv.set_theme(theme);
}

fn refresh_ui(siv: &mut Cursive, state: &Arc<Mutex<AppState>>) {
    let (rows, selected, max_concurrent, details) = {
        let st = state.lock().unwrap();
        let selected = siv
            .call_on_name("downloads", |v: &mut SelectView<u64>| v.selection().map(|id| *id))
            .flatten();
        let mut rows = Vec::with_capacity(st.downloads.len());
        for d in &st.downloads {
            rows.push((row_string(d), d.id));
        }
        let details = details_string(selected.and_then(|id| st.get(id)), st.max_concurrent);
        (rows, selected, st.max_concurrent, details)
    };

    siv.call_on_name("downloads", |v: &mut SelectView<u64>| {
        v.clear();
        for (row, id) in rows {
            v.add_item(row, id);
        }
        if let Some(sel) = selected {
            let mut idx = None;
            for i in 0..v.len() {
                if let Some(id) = v.get_item(i).map(|(_, id)| *id) {
                    if id == sel {
                        idx = Some(i);
                        break;
                    }
                }
            }
            if let Some(i) = idx {
                v.set_selection(i);
            }
        }
    });

    siv.call_on_name("details", |t: &mut TextView| {
        t.set_content(details);
    });

    siv.set_window_title(format!("dl — downloads (concurrency {max_concurrent})"));
}

fn schedule_downloads(state: &Arc<Mutex<AppState>>, cb_sink: cursive::CbSink) {
    let mut to_start = Vec::new();
    {
        let mut st = state.lock().unwrap();
        while st.active_count() < st.max_concurrent {
            let next_id = st
                .downloads
                .iter()
                .find(|d| matches!(d.status, DownloadStatus::Queued))
                .map(|d| d.id);
            let Some(id) = next_id else { break };
            if let Some(item) = st.get_mut(id) {
                let cmd = Arc::new(AtomicU8::new(0));
                item.command = Some(cmd.clone());
                item.status = DownloadStatus::Downloading;
                item.started_at = Some(Instant::now());
                item.last_progress_at = Some(Instant::now());
                item.last_progress_bytes = item.downloaded;
                item.speed_bps = 0;
                to_start.push((id, cmd));
            } else {
                break;
            }
        }
    }

    for (id, cmd) in to_start {
        let state = Arc::clone(state);
        let cb_sink2 = cb_sink.clone();
        thread::spawn(move || {
            run_download(id, state, cb_sink2, cmd);
        });
    }
}

fn parse_total_from_content_range(value: &str) -> Option<u64> {
    let v = value.trim();
    let after_space = v.split_whitespace().nth(1)?;
    let total_str = after_space.split('/').nth(1)?;
    if total_str == "*" {
        None
    } else {
        total_str.parse().ok()
    }
}

fn run_download(id: u64, state: Arc<Mutex<AppState>>, cb_sink: cursive::CbSink, command: Arc<AtomicU8>) {
    let (url, dest_path, temp_path) = {
        let st = state.lock().unwrap();
        let Some(d) = st.get(id) else { return };
        (d.url.clone(), d.dest_path.clone(), d.temp_path.clone())
    };

    if let Err(e) = fs::create_dir_all(DOWNLOAD_DIR) {
        {
            let mut st = state.lock().unwrap();
            if let Some(d) = st.get_mut(id) {
                d.status = DownloadStatus::Failed(format!("create dir: {e}"));
                d.command = None;
                d.speed_bps = 0;
            }
        }
        save_state_to_disk(&state);
        let state_ui = Arc::clone(&state);
        let _ = cb_sink.send(Box::new(move |s| refresh_ui(s, &state_ui)));
        schedule_downloads(&state, cb_sink.clone());
        return;
    }

    let mut resume_from = fs::metadata(&temp_path).map(|m| m.len()).unwrap_or(0);
    {
        let mut st = state.lock().unwrap();
        if let Some(d) = st.get_mut(id) {
            d.downloaded = resume_from;
        }
    }

    let client = match Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            {
                let mut st = state.lock().unwrap();
                if let Some(d) = st.get_mut(id) {
                    d.status = DownloadStatus::Failed(format!("client: {e}"));
                    d.command = None;
                    d.speed_bps = 0;
                }
            }
            save_state_to_disk(&state);
            let state_ui = Arc::clone(&state);
            let _ = cb_sink.send(Box::new(move |s| refresh_ui(s, &state_ui)));
            schedule_downloads(&state, cb_sink.clone());
            return;
        }
    };

    let mut req = client.get(&url);
    if resume_from > 0 {
        req = req.header(RANGE, format!("bytes={resume_from}-"));
    }

    let resp = match req.send() {
        Ok(r) => r,
        Err(e) => {
            {
                let mut st = state.lock().unwrap();
                if let Some(d) = st.get_mut(id) {
                    d.status = DownloadStatus::Failed(format!("request: {e}"));
                    d.command = None;
                    d.speed_bps = 0;
                }
            }
            save_state_to_disk(&state);
            let state_ui = Arc::clone(&state);
            let _ = cb_sink.send(Box::new(move |s| refresh_ui(s, &state_ui)));
            schedule_downloads(&state, cb_sink.clone());
            return;
        }
    };

    let status = resp.status();
    let is_partial = status.as_u16() == 206;
    let is_ok = status.is_success();

    if !is_ok {
        {
            let mut st = state.lock().unwrap();
            if let Some(d) = st.get_mut(id) {
                d.status = DownloadStatus::Failed(format!("http {}", status.as_u16()));
                d.command = None;
                d.speed_bps = 0;
            }
        }
        save_state_to_disk(&state);
        let state_ui = Arc::clone(&state);
        let _ = cb_sink.send(Box::new(move |s| refresh_ui(s, &state_ui)));
        schedule_downloads(&state, cb_sink.clone());
        return;
    }

    if resume_from > 0 && !is_partial {
        let _ = fs::remove_file(&temp_path);
        resume_from = 0;
        let mut st = state.lock().unwrap();
        if let Some(d) = st.get_mut(id) {
            d.downloaded = 0;
        }
    }

    let total = if is_partial {
        resp.headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_total_from_content_range)
    } else {
        resp.headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .map(|len| len + resume_from)
    };

    {
        let mut st = state.lock().unwrap();
        if let Some(d) = st.get_mut(id) {
            d.total = total;
        }
    }

    let mut file = match OpenOptions::new()
        .create(true)
        .write(true)
        .append(resume_from > 0)
        .truncate(resume_from == 0)
        .open(&temp_path)
    {
        Ok(f) => f,
        Err(e) => {
            {
                let mut st = state.lock().unwrap();
                if let Some(d) = st.get_mut(id) {
                    d.status = DownloadStatus::Failed(format!("open file: {e}"));
                    d.command = None;
                    d.speed_bps = 0;
                }
            }
            save_state_to_disk(&state);
            let state_ui = Arc::clone(&state);
            let _ = cb_sink.send(Box::new(move |s| refresh_ui(s, &state_ui)));
            schedule_downloads(&state, cb_sink.clone());
            return;
        }
    };

    let mut resp = resp;
    let mut buf = [0u8; 64 * 1024];
    let mut last_ui = Instant::now();

    loop {
        let cmd = command.load(Ordering::Relaxed);
        if cmd == 1 {
            {
                let mut st = state.lock().unwrap();
                if let Some(d) = st.get_mut(id) {
                    d.status = DownloadStatus::Paused;
                    d.command = None;
                    d.speed_bps = 0;
                }
            }
            save_state_to_disk(&state);
            let state_ui = Arc::clone(&state);
            let _ = cb_sink.send(Box::new(move |s| refresh_ui(s, &state_ui)));
            schedule_downloads(&state, cb_sink.clone());
            return;
        } else if cmd == 2 {
            let _ = fs::remove_file(&temp_path);
            {
                let mut st = state.lock().unwrap();
                if let Some(d) = st.get_mut(id) {
                    d.status = DownloadStatus::Canceled;
                    d.downloaded = 0;
                    d.total = None;
                    d.command = None;
                    d.speed_bps = 0;
                }
            }
            save_state_to_disk(&state);
            let state_ui = Arc::clone(&state);
            let _ = cb_sink.send(Box::new(move |s| refresh_ui(s, &state_ui)));
            schedule_downloads(&state, cb_sink.clone());
            return;
        }

        let read_n = match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                {
                    let mut st = state.lock().unwrap();
                    if let Some(d) = st.get_mut(id) {
                        d.status = DownloadStatus::Failed(format!("read: {e}"));
                        d.command = None;
                        d.speed_bps = 0;
                    }
                }
                save_state_to_disk(&state);
                let state_ui = Arc::clone(&state);
                let _ = cb_sink.send(Box::new(move |s| refresh_ui(s, &state_ui)));
                schedule_downloads(&state, cb_sink.clone());
                return;
            }
        };

        if let Err(e) = file.write_all(&buf[..read_n]) {
            {
                let mut st = state.lock().unwrap();
                if let Some(d) = st.get_mut(id) {
                    d.status = DownloadStatus::Failed(format!("write: {e}"));
                    d.command = None;
                    d.speed_bps = 0;
                }
            }
            save_state_to_disk(&state);
            let state_ui = Arc::clone(&state);
            let _ = cb_sink.send(Box::new(move |s| refresh_ui(s, &state_ui)));
            schedule_downloads(&state, cb_sink.clone());
            return;
        }

        {
            let mut st = state.lock().unwrap();
            if let Some(d) = st.get_mut(id) {
                d.downloaded += read_n as u64;
                let now = Instant::now();
                if let Some(last_at) = d.last_progress_at {
                    let dt = now.duration_since(last_at);
                    if dt >= Duration::from_millis(500) {
                        let delta = d.downloaded.saturating_sub(d.last_progress_bytes);
                        let bps = (delta as f64 / dt.as_secs_f64()).max(0.0) as u64;
                        d.speed_bps = bps;
                        d.last_progress_at = Some(now);
                        d.last_progress_bytes = d.downloaded;
                    }
                } else {
                    d.last_progress_at = Some(now);
                    d.last_progress_bytes = d.downloaded;
                }
            }
        }

        if last_ui.elapsed() >= Duration::from_millis(200) {
            let _ = cb_sink.send(Box::new({
                let state = Arc::clone(&state);
                move |s| refresh_ui(s, &state)
            }));
            last_ui = Instant::now();
        }
    }

    drop(file);

    if let Err(e) = fs::rename(&temp_path, &dest_path) {
        {
            let mut st = state.lock().unwrap();
            if let Some(d) = st.get_mut(id) {
                d.status = DownloadStatus::Failed(format!("finalize: {e}"));
                d.command = None;
                d.speed_bps = 0;
            }
        }
        save_state_to_disk(&state);
        let state_ui = Arc::clone(&state);
        let _ = cb_sink.send(Box::new(move |s| refresh_ui(s, &state_ui)));
        schedule_downloads(&state, cb_sink.clone());
        return;
    }

    {
        let mut st = state.lock().unwrap();
        if let Some(d) = st.get_mut(id) {
            d.status = DownloadStatus::Completed;
            d.command = None;
            d.speed_bps = 0;
            d.total = Some(d.downloaded);
        }
    }
    save_state_to_disk(&state);
    let state_ui = Arc::clone(&state);
    let _ = cb_sink.send(Box::new(move |s| refresh_ui(s, &state_ui)));
    schedule_downloads(&state, cb_sink.clone());
}

fn add_download(url: String, mode: AddMode, state: &Arc<Mutex<AppState>>) -> u64 {
    let mut st = state.lock().unwrap();
    let id = st.next_id;
    st.next_id += 1;

    let filename = sanitize_filename_from_url(&url, id);
    let dest_path = Path::new(DOWNLOAD_DIR).join(&filename);
    let temp_path = Path::new(DOWNLOAD_DIR).join(format!("{filename}.part"));

    let item = DownloadItem {
        id,
        url,
        dest_path,
        temp_path,
        status: match mode {
            AddMode::Paused => DownloadStatus::Paused,
            AddMode::Queued | AddMode::StartNow => DownloadStatus::Queued,
        },
        downloaded: 0,
        total: None,
        started_at: None,
        last_progress_at: None,
        last_progress_bytes: 0,
        speed_bps: 0,
        command: None,
    };
    if matches!(mode, AddMode::StartNow) {
        let insert_pos = st
            .downloads
            .iter()
            .position(|d| matches!(d.status, DownloadStatus::Queued))
            .unwrap_or(st.downloads.len());
        st.downloads.insert(insert_pos, item);
    } else {
        st.downloads.push(item);
    }
    drop(st);
    save_state_to_disk(state);
    id
}

fn toggle_pause_resume(selected: u64, state: &Arc<Mutex<AppState>>, cb_sink: cursive::CbSink) {
    let mut should_schedule = false;
    let mut remove_temp = None::<PathBuf>;
    {
        let mut st = state.lock().unwrap();
        if let Some(d) = st.get_mut(selected) {
            match d.status {
                DownloadStatus::Downloading => {
                    if let Some(cmd) = &d.command {
                        cmd.store(1, Ordering::Relaxed);
                    } else {
                        d.status = DownloadStatus::Paused;
                    }
                }
                DownloadStatus::Queued => {
                    d.status = DownloadStatus::Paused;
                }
                DownloadStatus::Paused | DownloadStatus::Failed(_) => {
                    d.status = DownloadStatus::Queued;
                    should_schedule = true;
                }
                DownloadStatus::Canceled => {
                    d.status = DownloadStatus::Queued;
                    d.downloaded = 0;
                    d.total = None;
                    remove_temp = Some(d.temp_path.clone());
                    should_schedule = true;
                }
                DownloadStatus::Completed => {}
            }
        }
    }
    if let Some(p) = remove_temp {
        let _ = fs::remove_file(p);
    }
    save_state_to_disk(state);
    let _ = cb_sink.send(Box::new({
        let state = Arc::clone(state);
        move |s| refresh_ui(s, &state)
    }));
    if should_schedule {
        schedule_downloads(state, cb_sink);
    }
}

fn cancel_selected(selected: u64, state: &Arc<Mutex<AppState>>, cb_sink: cursive::CbSink) {
    let mut removed_temp = None::<PathBuf>;
    let mut needs_schedule = false;
    {
        let mut st = state.lock().unwrap();
        if let Some(d) = st.get_mut(selected) {
            match d.status {
                DownloadStatus::Downloading => {
                    if let Some(cmd) = &d.command {
                        cmd.store(2, Ordering::Relaxed);
                    } else {
                        d.status = DownloadStatus::Canceled;
                    }
                }
                DownloadStatus::Queued | DownloadStatus::Paused | DownloadStatus::Failed(_) => {
                    d.status = DownloadStatus::Canceled;
                    d.downloaded = 0;
                    d.total = None;
                    removed_temp = Some(d.temp_path.clone());
                    needs_schedule = true;
                }
                DownloadStatus::Completed | DownloadStatus::Canceled => {}
            }
        }
    }

    if let Some(p) = removed_temp {
        let _ = fs::remove_file(p);
    }
    save_state_to_disk(state);

    let _ = cb_sink.send(Box::new({
        let state = Arc::clone(state);
        move |s| refresh_ui(s, &state)
    }));
    if needs_schedule {
        schedule_downloads(state, cb_sink);
    }
}

fn remove_from_list(selected: u64, delete_files: bool, state: &Arc<Mutex<AppState>>) -> Result<(), &'static str> {
    let mut to_delete = Vec::<PathBuf>::new();
    {
        let mut st = state.lock().unwrap();
        let pos = st.downloads.iter().position(|d| d.id == selected);
        let Some(pos) = pos else { return Ok(()) };

        if matches!(st.downloads[pos].status, DownloadStatus::Downloading) {
            return Err("Can't remove an active download.\nPause or cancel it first.");
        }

        if delete_files {
            let d = &st.downloads[pos];
            to_delete.push(d.temp_path.clone());
            to_delete.push(d.dest_path.clone());
        }

        st.downloads.remove(pos);
    }

    if delete_files {
        for p in to_delete {
            let _ = fs::remove_file(p);
        }
    }
    save_state_to_disk(state);
    Ok(())
}

fn main() {
    let state = Arc::new(Mutex::new(load_state_from_disk().unwrap_or_else(AppState::new)));
    let mut initial_urls = Vec::new();
    for a in args().skip(1) {
        if !a.trim().is_empty() {
            initial_urls.push(a);
        }
    }

    let mut siv = cursive::default();
    setup_theme(&mut siv);
    let cb_sink = siv.cb_sink().clone();

    let downloads_view = SelectView::<u64>::new()
        .on_select({
            let state = Arc::clone(&state);
            move |s, id| {
                let details = {
                    let st = state.lock().unwrap();
                    details_string(st.get(*id), st.max_concurrent)
                };
                s.call_on_name("details", |t: &mut TextView| {
                    t.set_content(details);
                });
            }
        })
        .with_name("downloads");

    let details_view = TextView::new(details_string(None, state.lock().unwrap().max_concurrent))
        .with_name("details")
        .fixed_width(60);

    let layout = LinearLayout::horizontal()
        .child(downloads_view.full_screen())
        .child(details_view);

    siv.add_fullscreen_layer(Dialog::around(layout).title("dl — TUI download manager"));

    siv.add_global_callback('q', |s| s.quit());

    siv.add_global_callback('a', {
        let state = Arc::clone(&state);
        let cb_sink = cb_sink.clone();
        move |s| {
            let state2 = Arc::clone(&state);
            let cb_sink2 = cb_sink.clone();
            let mut mode_group: RadioGroup<AddMode> = RadioGroup::new();
            let mode_group2 = mode_group.clone();
            s.add_layer(
                Dialog::new()
                    .title("Add URL")
                    .content(
                        LinearLayout::vertical()
                            .child(EditView::new().with_name("add_url").fixed_width(80))
                            .child(TextView::new(" "))
                            .child(TextView::new("Mode:"))
                            .child(mode_group.button(AddMode::StartNow, "Start now"))
                            .child(mode_group.button(AddMode::Queued, "Queued"))
                            .child(mode_group.button(AddMode::Paused, "Paused")),
                    )
                    .button("Add", move |siv| {
                        let url = siv
                            .call_on_name("add_url", |v: &mut EditView| v.get_content())
                            .unwrap()
                            .to_string();
                        let mode = *mode_group2.selection();
                        siv.pop_layer();
                        if url.trim().is_empty() {
                            return;
                        }
                        add_download(url, mode, &state2);
                        refresh_ui(siv, &state2);
                        if !matches!(mode, AddMode::Paused) {
                            schedule_downloads(&state2, cb_sink2.clone());
                        }
                    })
                    .button("Cancel", |siv| {
                        siv.pop_layer();
                    }),
            );
        }
    });

    siv.add_global_callback('p', {
        let state = Arc::clone(&state);
        let cb_sink = cb_sink.clone();
        move |s| {
            let selected = s
                .call_on_name("downloads", |v: &mut SelectView<u64>| v.selection().map(|id| *id))
                .flatten();
            if let Some(id) = selected {
                toggle_pause_resume(id, &state, cb_sink.clone());
            }
        }
    });

    siv.add_global_callback('x', {
        let state = Arc::clone(&state);
        let cb_sink = cb_sink.clone();
        move |s| {
            let selected = s
                .call_on_name("downloads", |v: &mut SelectView<u64>| v.selection().map(|id| *id))
                .flatten();
            if let Some(id) = selected {
                cancel_selected(id, &state, cb_sink.clone());
            }
        }
    });

    siv.add_global_callback('r', {
        let state = Arc::clone(&state);
        let cb_sink = cb_sink.clone();
        move |s| {
            let selected = s
                .call_on_name("downloads", |v: &mut SelectView<u64>| v.selection().map(|id| *id))
                .flatten();
            if let Some(id) = selected {
                if let Err(msg) = remove_from_list(id, false, &state) {
                    s.add_layer(Dialog::info(msg));
                    return;
                }
                refresh_ui(s, &state);
                schedule_downloads(&state, cb_sink.clone());
            }
        }
    });

    siv.add_global_callback('d', {
        let state = Arc::clone(&state);
        let cb_sink = cb_sink.clone();
        move |s| {
            let selected = s
                .call_on_name("downloads", |v: &mut SelectView<u64>| v.selection().map(|id| *id))
                .flatten();
            if let Some(id) = selected {
                if let Err(msg) = remove_from_list(id, true, &state) {
                    s.add_layer(Dialog::info(msg));
                    return;
                }
                refresh_ui(s, &state);
                schedule_downloads(&state, cb_sink.clone());
            }
        }
    });

    siv.add_global_callback('+', {
        let state = Arc::clone(&state);
        let cb_sink = cb_sink.clone();
        move |s| {
            {
                let mut st = state.lock().unwrap();
                st.max_concurrent = (st.max_concurrent + 1).min(16);
            }
            save_state_to_disk(&state);
            refresh_ui(s, &state);
            schedule_downloads(&state, cb_sink.clone());
        }
    });

    siv.add_global_callback('-', {
        let state = Arc::clone(&state);
        let cb_sink = cb_sink.clone();
        move |s| {
            {
                let mut st = state.lock().unwrap();
                st.max_concurrent = st.max_concurrent.saturating_sub(1).max(1);
            }
            save_state_to_disk(&state);
            refresh_ui(s, &state);
            schedule_downloads(&state, cb_sink.clone());
        }
    });

    for url in initial_urls {
        add_download(url, AddMode::StartNow, &state);
    }
    save_state_to_disk(&state);

    refresh_ui(&mut siv, &state);
    schedule_downloads(&state, cb_sink.clone());

    siv.run();
}
