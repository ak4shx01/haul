use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager as _, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_notification::NotificationExt;
use tokio_util::sync::CancellationToken;

use crate::engine::{self, DlError, Job, Segment, UNKNOWN_END};
use crate::util;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Downloading,
    Paused,
    Verifying,
    Completed,
    Failed,
    /// Stopped by the user and the partial file discarded; Retry starts over.
    Cancelled,
}

/// An undoable action waiting out its grace period.
#[derive(Clone, Copy, PartialEq)]
enum PendingKind {
    Cancel,
    Remove { delete_file: bool },
}

struct Pending {
    kind: PendingKind,
    token: CancellationToken,
    prev: Status,
    until: Instant,
}

pub const UNDO_SECS: u64 = 10;

#[derive(Serialize, Deserialize, Clone)]
pub struct Record {
    pub id: String,
    pub url: String,
    pub dir: PathBuf,
    pub file_name: String,
    /// User typed a name, so the server-suggested one must not replace it.
    #[serde(default)]
    pub custom_name: bool,
    /// Sort into a per-type subfolder once the real file name is known.
    #[serde(default)]
    pub auto_sort: bool,
    pub size: Option<u64>,
    pub resumable: bool,
    pub connections: u32,
    pub checksum: Option<String>,
    pub status: Status,
    pub error: Option<String>,
    #[serde(default)]
    pub link_expired: bool,
    /// Failed because the connection dropped; retried by itself once the host is reachable.
    #[serde(default)]
    pub offline: bool,
    #[serde(default)]
    pub auto_retries: u32,
    /// The user asked for this one now, so the schedule doesn't hold it back.
    #[serde(default)]
    pub now: bool,
    pub added_at: u64,
    pub finished_at: Option<u64>,
    /// The `.part` file exists and `segments` describe what's in it.
    #[serde(default)]
    pub started: bool,
    #[serde(default)]
    pub segments: Vec<[u64; 3]>,
    /// Strong ETag from the first probe; a replacement link with the same one is the same file.
    #[serde(default)]
    pub etag: Option<String>,
    /// Cookie/Referer/User-Agent handed over by the browser extension, sent with every request
    /// so downloads behind a login work.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// Stopped at a username/password prompt.
    #[serde(default)]
    pub needs_login: bool,
    /// This download's own cap in KB/s, 0 = none.
    #[serde(default)]
    pub speed_limit_kbps: u64,
    /// No completion dialog for this one.
    #[serde(default)]
    pub quiet_done: bool,
}

pub struct Download {
    pub rec: Mutex<Record>,
    pub segments: Arc<Mutex<Vec<Arc<Segment>>>>,
    cancel: Mutex<Option<CancellationToken>>,
    file: Mutex<Option<Arc<File>>>,
    speed: Mutex<(u64, f64)>,
    health: Arc<engine::Health>,
    /// A run task is alive (possibly still winding down after a pause). Never start a second one:
    /// two runs would both advance the same segments and skip bytes.
    active: std::sync::atomic::AtomicBool,
    pending: Mutex<Option<Pending>>,
    limiter: Arc<RateLimiter>,
}

impl Download {
    fn new(rec: Record) -> Arc<Self> {
        let segs = rec.segments.iter().map(|[s, e, p]| Segment::new(*s, *e, *p)).collect();
        let limiter = Arc::new(RateLimiter::new(rec.speed_limit_kbps * 1024));
        Arc::new(Self {
            limiter,
            rec: Mutex::new(rec),
            segments: Arc::new(Mutex::new(segs)),
            cancel: Mutex::new(None),
            file: Mutex::new(None),
            speed: Mutex::new((0, 0.0)),
            health: Default::default(),
            active: Default::default(),
            pending: Mutex::new(None),
        })
    }

    fn id(&self) -> String {
        self.rec.lock().id.clone()
    }

    fn status(&self) -> Status {
        self.rec.lock().status
    }

    fn set_status(&self, s: Status) {
        self.rec.lock().status = s;
    }

    fn downloaded(&self) -> u64 {
        self.segments.lock().iter().map(|s| s.done_bytes()).sum()
    }

    fn seg_snapshot(&self) -> Vec<[u64; 3]> {
        self.segments.lock().iter().map(|s| s.snapshot()).collect()
    }

    fn part_path(&self) -> PathBuf {
        let r = self.rec.lock();
        util::part_path(&r.dir, &r.file_name)
    }

    fn final_path(&self) -> PathBuf {
        let r = self.rec.lock();
        r.dir.join(&r.file_name)
    }

    fn snapshot(&self) -> Snapshot {
        let rec = self.rec.lock().clone();
        let segs = self.seg_snapshot();
        let downloaded: u64 = segs.iter().map(|[s, e, p]| (*p).min(*e).saturating_sub(*s)).sum();
        let speed = self.speed.lock().1;
        let active = if rec.status == Status::Downloading { self.health.workers.load(Ordering::Relaxed) } else { 0 };
        let eta = match (rec.size, rec.status) {
            (Some(size), Status::Downloading) if speed > 1.0 => Some((size.saturating_sub(downloaded) as f64 / speed) as u64),
            _ => None,
        };
        let file_missing = rec.status == Status::Completed && !rec.dir.join(&rec.file_name).exists();
        // One lock, released here: a guard taken inside the struct literal below would live to the
        // end of the statement, and locking it again for the next field deadlocks.
        let (pending, undo_secs_left) = match self.pending.lock().as_ref() {
            Some(p) => (
                Some(match p.kind {
                    PendingKind::Cancel => "cancel",
                    PendingKind::Remove { .. } => "remove",
                }),
                Some(p.until.saturating_duration_since(Instant::now()).as_secs_f64().ceil() as u64),
            ),
            None => (None, None),
        };
        let mut rec = rec;
        // Cookies stay in the backend; the UI has no use for them.
        rec.headers.clear();
        // UNKNOWN_END would lose precision as a JS number, so report the bytes seen so far instead.
        rec.segments = segs.into_iter().map(|[s, e, p]| [s, if e == UNKNOWN_END { p } else { e }, p]).collect();
        Snapshot {
            rec,
            downloaded,
            speed: speed as u64,
            eta,
            active_connections: active,
            retrying: self.health.retrying.load(Ordering::Relaxed),
            last_error: self.health.last_error.lock().clone(),
            order: 0,
            file_missing,
            pending,
            undo_secs_left,
            link_expires_at: util::link_expiry_ms(&self.rec.lock().url),
            scheduled: false,
        }
    }
}

#[derive(Serialize, Clone)]
pub struct Snapshot {
    #[serde(flatten)]
    rec: Record,
    downloaded: u64,
    speed: u64,
    eta: Option<u64>,
    active_connections: usize,
    retrying: usize,
    last_error: Option<String>,
    /// Position in the queue; queued items start in this order.
    order: usize,
    /// Finished, but the file is no longer where Haul saved it.
    file_missing: bool,
    /// "cancel" or "remove" while the action can still be undone.
    pending: Option<&'static str>,
    /// When a signed link stops working, if its URL says so.
    link_expires_at: Option<u64>,
    undo_secs_left: Option<u64>,
    /// Queued and held back by the schedule.
    scheduled: bool,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Settings {
    pub download_dir: PathBuf,
    pub max_concurrent: u32,
    pub connections: u32,
    pub sort_by_type: bool,
    pub clipboard_watch: bool,
    /// KB/s across all downloads, 0 = unlimited.
    pub speed_limit_kbps: u64,
    /// UI theme id, or "system" to follow the macOS appearance.
    pub theme: String,
    /// Small always-on-top window per running download.
    pub show_progress_window: bool,
    /// Closing that window pauses its download (otherwise it just hides it).
    pub progress_window_close_pauses: bool,
    /// Float above other apps. Off: a normal window that goes behind when you switch apps.
    pub progress_window_on_top: bool,
    /// macOS notification when a download finishes or fails.
    pub notify_on_finish: bool,
    /// top-right, top-left, bottom-right, bottom-left, center, or remember.
    pub progress_window_position: String,
    /// Where the user last dragged a progress window (logical px), for "remember".
    pub progress_window_last: Option<(f64, f64)>,
    /// Only run the queue between `schedule_start` and `schedule_stop` (local "HH:MM").
    pub schedule_enabled: bool,
    pub schedule_start: String,
    pub schedule_stop: String,
    /// nothing, sleep, shutdown or quit, once every download has finished.
    pub when_done: String,
    pub menu_bar: bool,
    /// Green dot on the menu bar icon while something is downloading.
    #[serde(alias = "menu_bar_speed")]
    pub menu_bar_dot: bool,
    /// Sent with links Haul fetches on its own; the browser's own is used for links it sends.
    /// Empty means a current desktop Chrome.
    pub user_agent: String,
    pub open_at_login: bool,
    /// "classic" (toolbar, per-download windows, completion dialog) or "modern".
    pub layout: String,
    /// Classic only: a window with Open / Open Folder when a download finishes.
    pub completion_dialog: bool,
    /// The user has seen "Haul keeps running in the menu bar" and asked not to again.
    pub close_hint_seen: bool,
}

/// Some hosts refuse or slow down clients that don't look like a browser.
pub const BROWSER_UA: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from(".")),
            max_concurrent: 3,
            connections: 8,
            sort_by_type: false,
            clipboard_watch: true,
            speed_limit_kbps: 0,
            theme: "system".into(),
            show_progress_window: true,
            progress_window_close_pauses: false,
            progress_window_on_top: false,
            notify_on_finish: true,
            progress_window_position: "top-right".into(),
            progress_window_last: None,
            schedule_enabled: false,
            schedule_start: "01:00".into(),
            schedule_stop: "07:00".into(),
            when_done: "nothing".into(),
            menu_bar: true,
            menu_bar_dot: true,
            user_agent: String::new(),
            open_at_login: false,
            layout: "classic".into(),
            completion_dialog: true,
            close_hint_seen: false,
        }
    }
}

pub struct RateLimiter {
    bps: AtomicU64,
    state: Mutex<(Instant, f64)>,
}

impl RateLimiter {
    pub(crate) fn new(bps: u64) -> Self {
        Self { bps: AtomicU64::new(bps), state: Mutex::new((Instant::now(), 0.0)) }
    }

    fn set(&self, bps: u64) {
        self.bps.store(bps, Ordering::Relaxed);
    }

    /// Token bucket shared by every worker; the balance may go negative and the caller sleeps it off.
    pub async fn acquire(&self, n: u64, token: &CancellationToken) {
        let bps = self.bps.load(Ordering::Relaxed);
        if bps == 0 {
            return;
        }
        let wait = {
            let mut s = self.state.lock();
            let now = Instant::now();
            let refill = now.duration_since(s.0).as_secs_f64() * bps as f64;
            s.0 = now;
            s.1 = (s.1 + refill).min(bps as f64 / 4.0) - n as f64;
            if s.1 < 0.0 { Duration::from_secs_f64(-s.1 / bps as f64) } else { Duration::ZERO }
        };
        if !wait.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = token.cancelled() => {}
            }
        }
    }
}

#[derive(Serialize)]
pub struct DiskInfo {
    free: Option<u64>,
    total: Option<u64>,
}

#[derive(Serialize)]
pub struct ProbeInfo {
    file_name: String,
    size: Option<u64>,
    resumable: bool,
    dir: PathBuf,
    free_space: Option<u64>,
    fits: bool,
    duplicate: Option<Duplicate>,
    page: bool,
}

/// An entry the new download would repeat.
#[derive(Serialize, Clone)]
pub struct Duplicate {
    id: String,
    file_name: String,
    dir: PathBuf,
    size: Option<u64>,
    status: Status,
    finished_at: Option<u64>,
    downloaded: u64,
}

/// A browser download held back until the user says whether to fetch it again.
struct HeldAdd {
    url: String,
    name: Option<String>,
    headers: Vec<(String, String)>,
}

pub struct Manager {
    app: AppHandle,
    client: Client,
    data_dir: PathBuf,
    downloads: Mutex<Vec<Arc<Download>>>,
    settings: Mutex<Settings>,
    limiter: Arc<RateLimiter>,
    save_lock: Mutex<()>,
    /// Downloads whose progress window the user closed; don't reopen it until they resume.
    dismissed: Mutex<std::collections::HashSet<String>>,
    /// When each progress window was placed, so its own initial move isn't taken as the user's.
    placed_at: Mutex<std::collections::HashMap<String, Instant>>,
    /// Connections each host put up with last time it throttled us, so the next download
    /// starts there instead of being refused first.
    host_limits: Mutex<std::collections::HashMap<String, usize>>,
    held: Mutex<std::collections::HashMap<String, HeldAdd>>,
    /// Something finished since the queue was last idle, so running dry counts as "all done".
    finished_some: std::sync::atomic::AtomicBool,
    /// The "when done" action and when it fires; cleared if more work turns up or it's cancelled.
    when_done_at: Mutex<Option<(String, Instant)>>,
    /// host -> Authorization header for this session, filled from the Keychain on first use.
    logins: Mutex<std::collections::HashMap<String, String>>,
    /// Hosts with a login in the Keychain. Kept so the Keychain is only asked about those.
    saved_logins: Mutex<std::collections::BTreeSet<String>>,
}

const WHEN_DONE_SECS: u64 = 60;
const KEYCHAIN_SERVICE: &str = "Haul";
const CLASSIC_W: f64 = 470.0;
const CLASSIC_H: f64 = 330.0;
const COMPLETE_W: f64 = 480.0;
const COMPLETE_H: f64 = 170.0;

/// After this many tries on its own, an offline download waits for the user.
const MAX_AUTO_RETRIES: u32 = 30;
const RAMP_EVERY: Duration = Duration::from_secs(30);

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

impl Manager {
    pub fn new(app: AppHandle, data_dir: PathBuf) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&data_dir);
        let settings: Settings = read_json(&data_dir.join("settings.json")).unwrap_or_default();
        let mut records: Vec<Record> = read_json(&data_dir.join("downloads.json")).unwrap_or_default();
        for r in &mut records {
            // Anything mid-flight when the app last quit picks up where it left off.
            if matches!(r.status, Status::Downloading | Status::Verifying) {
                r.status = Status::Queued;
            }
        }
        let client = Client::builder()
            .user_agent(concat!("Haul/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(30))
            .build()
            .expect("http client");
        Arc::new(Self {
            app,
            client,
            data_dir: data_dir.clone(),
            limiter: Arc::new(RateLimiter::new(settings.speed_limit_kbps * 1024)),
            settings: Mutex::new(settings),
            downloads: Mutex::new(records.into_iter().map(Download::new).collect()),
            save_lock: Mutex::new(()),
            dismissed: Default::default(),
            placed_at: Default::default(),
            host_limits: Mutex::new(read_json(&data_dir.join("hosts.json")).unwrap_or_default()),
            finished_some: Default::default(),
            held: Default::default(),
            when_done_at: Mutex::new(None),
            logins: Default::default(),
            saved_logins: Mutex::new(read_json(&data_dir.join("logins.json")).unwrap_or_default()),
        })
    }

    pub fn start(self: &Arc<Self>) {
        self.schedule();
        let me = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            let mut n = 0u64;
            loop {
                tick.tick().await;
                n += 1;
                me.update_speeds();
                let _ = me.app.emit("downloads", me.list());
                let active = me.downloads.lock().iter().any(|d| d.status() == Status::Downloading);
                if active && n % 4 == 0 {
                    me.save();
                }
                if n % 4 == 0 {
                    me.check_when_done();
                }
                if n % 20 == 0 {
                    me.enforce_schedule();
                }
                if n % 30 == 0 {
                    let me = me.clone();
                    tauri::async_runtime::spawn(async move { me.retry_offline().await });
                }
            }
        });
    }

    fn update_speeds(&self) {
        for d in self.downloads.lock().iter() {
            let now = d.downloaded();
            let mut sp = d.speed.lock();
            let inst = now.saturating_sub(sp.0) as f64 * 2.0;
            sp.1 = if d.status() == Status::Downloading { sp.1 * 0.7 + inst * 0.3 } else { 0.0 };
            sp.0 = now;
        }
    }

    pub fn list(&self) -> Vec<Snapshot> {
        let open = self.schedule_open();
        self.downloads
            .lock()
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let mut s = d.snapshot();
                s.order = i;
                s.scheduled = !open && s.rec.status == Status::Queued && !s.rec.now;
                s
            })
            .collect()
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().clone()
    }

    pub fn set_settings(self: &Arc<Self>, s: Settings) {
        self.limiter.set(s.speed_limit_kbps * 1024);
        for (label, w) in self.app.webview_windows() {
            if label.starts_with("dl-") {
                let _ = w.set_always_on_top(s.progress_window_on_top);
            }
        }
        *self.settings.lock() = s;
        self.save_settings();
        self.schedule();
    }

    fn find(&self, id: &str) -> Result<Arc<Download>, String> {
        self.downloads
            .lock()
            .iter()
            .find(|d| d.rec.lock().id == id)
            .cloned()
            .ok_or_else(|| "download not found".to_string())
    }

    fn is_duplicate(&self, url: &str) -> bool {
        self.downloads.lock().iter().any(|d| d.rec.lock().url == url)
    }

    /// Same link, or a finished file of the same name (and size, when known) that's still on
    /// disk. Signed links differ on every click, so the name is what usually catches a repeat.
    pub fn find_duplicate(&self, url: &str, name: Option<&str>, size: Option<u64>) -> Option<Duplicate> {
        let key = name.map(|n| same_name_key(&util::sanitize_filename(n)));
        let list = self.downloads.lock().clone();
        list.iter().find_map(|d| {
            if d.pending.lock().is_some() {
                return None;
            }
            let r = d.rec.lock();
            if matches!(r.status, Status::Cancelled | Status::Failed) {
                return None;
            }
            // A finished file the user has since deleted is fair game to fetch again.
            let done = r.status == Status::Completed;
            if done && !r.dir.join(&r.file_name).exists() {
                return None;
            }
            let same_url = r.url == url;
            let same_file = done
                && key.as_deref() == Some(same_name_key(&r.file_name).as_str())
                && (size.is_none() || r.size.is_none() || size == r.size);
            (same_url || same_file).then(|| Duplicate {
                id: r.id.clone(),
                file_name: r.file_name.clone(),
                dir: r.dir.clone(),
                size: r.size,
                status: r.status,
                finished_at: r.finished_at,
                downloaded: 0,
            })
        }).map(|mut dup| {
            if let Some(d) = list.iter().find(|d| d.id() == dup.id) {
                dup.downloaded = d.downloaded();
            }
            dup
        })
    }

    /// Holds a browser download that repeats an existing one and asks the user about it.
    pub fn ask_duplicate(&self, url: String, name: Option<String>, headers: Vec<(String, String)>, dup: Duplicate) {
        let token = format!("{:x}{:x}", util::now_ms(), NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let shown = name.clone().unwrap_or_else(|| dup.file_name.clone());
        self.held.lock().insert(token.clone(), HeldAdd { url, name, headers });
        let _ = self.app.emit_to("main", "duplicate", serde_json::json!({ "token": token, "name": shown, "existing": dup }));
    }

    pub fn answer_duplicate(self: &Arc<Self>, token: &str, download: bool) -> Result<(), String> {
        let Some(h) = self.held.lock().remove(token) else { return Ok(()) };
        if download {
            self.add(&h.url, None, h.name, None, None, true, h.headers)?;
        }
        Ok(())
    }

    pub async fn probe(&self, url: &str, dir: Option<PathBuf>) -> Result<ProbeInfo, String> {
        let url = validate_url(url)?;
        let p = engine::probe(&self.client, &url, &self.request_headers(&url, &[])).await.map_err(|e| match e {
            DlError::Login(m) => format!("LOGIN: {m}"),
            e => e.to_string(),
        })?;
        let s = self.settings();
        let dir = match dir {
            Some(d) => d,
            None if s.sort_by_type => s.download_dir.join(util::category_for(&p.file_name)),
            None => s.download_dir,
        };
        let free_space = nearest_existing(&dir).and_then(|d| fs4::available_space(d).ok());
        let fits = match (p.size, free_space) {
            (Some(size), Some(free)) => size <= free,
            _ => true,
        };
        let duplicate = self.find_duplicate(&url, Some(&p.file_name), p.size);
        Ok(ProbeInfo {
            file_name: p.file_name,
            size: p.size,
            resumable: p.resumable,
            dir,
            free_space,
            fits,
            duplicate,
            page: p.page,
        })
    }

    pub fn add(
        self: &Arc<Self>,
        url: &str,
        dir: Option<PathBuf>,
        file_name: Option<String>,
        connections: Option<u32>,
        checksum: Option<String>,
        force: bool,
        headers: Vec<(String, String)>,
    ) -> Result<Snapshot, String> {
        let url = validate_url(url)?;
        if !force && self.is_duplicate(&url) {
            return Err("DUPLICATE: this URL is already in your list".into());
        }
        let checksum = checksum.map(|c| c.trim().to_string()).filter(|c| !c.is_empty());
        if let Some(c) = &checksum {
            let (algo, hex) = c.split_once(':').ok_or("checksum must look like sha256:<hex>")?;
            if !matches!(algo.to_ascii_lowercase().as_str(), "md5" | "sha1" | "sha256" | "sha512") {
                return Err(format!("unsupported checksum algorithm: {algo}"));
            }
            if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err("checksum digest must be hex".into());
            }
        }
        let s = self.settings();
        let custom_name = file_name.as_deref().is_some_and(|n| !n.trim().is_empty());
        let provisional = url::Url::parse(&url).ok().and_then(|u| util::filename_from_url(&u)).unwrap_or_else(|| "download".into());
        let rec = Record {
            id: format!("{:x}{:x}", util::now_ms(), NEXT_ID.fetch_add(1, Ordering::Relaxed)),
            url,
            auto_sort: dir.is_none() && s.sort_by_type,
            dir: dir.unwrap_or(s.download_dir),
            file_name: util::sanitize_filename(&file_name.filter(|_| custom_name).unwrap_or(provisional)),
            custom_name,
            size: None,
            resumable: false,
            connections: connections.unwrap_or(s.connections).clamp(1, 32),
            checksum,
            status: Status::Queued,
            error: None,
            link_expired: false,
            offline: false,
            auto_retries: 0,
            now: false,
            added_at: util::now_ms(),
            finished_at: None,
            started: false,
            segments: vec![],
            etag: None,
            headers,
            needs_login: false,
            speed_limit_kbps: 0,
            quiet_done: false,
        };
        let d = Download::new(rec);
        let snap = d.snapshot();
        self.downloads.lock().push(d);
        self.save();
        self.schedule();
        Ok(snap)
    }

    pub fn pause(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let d = self.find(id)?;
        match d.status() {
            Status::Downloading | Status::Queued | Status::Verifying => {
                {
                    let mut r = d.rec.lock();
                    r.status = Status::Paused;
                    r.now = false;
                }
                if let Some(t) = d.cancel.lock().take() {
                    t.cancel();
                }
            }
            _ => {}
        }
        self.save();
        self.schedule();
        Ok(())
    }

    pub fn resume(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let d = self.find(id)?;
        if d.pending.lock().is_some() {
            return self.undo(id);
        }
        self.dismissed.lock().remove(id);
        {
            let mut r = d.rec.lock();
            if matches!(r.status, Status::Paused | Status::Failed | Status::Cancelled) {
                r.status = Status::Queued;
                r.error = None;
                r.link_expired = false;
                r.offline = false;
                r.needs_login = false;
                r.auto_retries = 0;
            }
            r.now = true;
        }
        self.save();
        self.schedule();
        Ok(())
    }

    /// Starts a download the schedule is holding back.
    pub fn start_now(self: &Arc<Self>, id: &str) -> Result<(), String> {
        self.resume(id)
    }

    pub fn start_queue_now(self: &Arc<Self>) {
        for d in self.downloads.lock().iter() {
            let mut r = d.rec.lock();
            if r.status == Status::Queued {
                r.now = true;
            }
        }
        self.save();
        self.schedule();
    }

    pub fn pause_all(self: &Arc<Self>) {
        let ids: Vec<String> = self.downloads.lock().iter().map(|d| d.id()).collect();
        for id in ids {
            let _ = self.pause(&id);
        }
    }

    pub fn resume_all(self: &Arc<Self>) {
        let ids: Vec<String> = self
            .downloads
            .lock()
            .iter()
            .filter(|d| d.status() == Status::Paused)
            .map(|d| d.id())
            .collect();
        for id in ids {
            let _ = self.resume(&id);
        }
    }

    pub fn remove(self: &Arc<Self>, id: &str, delete_file: bool) -> Result<(), String> {
        let d = self.find(id)?;
        self.downloads.lock().retain(|x| !Arc::ptr_eq(x, &d));
        if let Some(t) = d.cancel.lock().take() {
            t.cancel();
        }
        self.finish_progress_window(id);
        let _ = std::fs::remove_file(d.part_path());
        let mut result = Ok(());
        if delete_file && d.status() == Status::Completed {
            let path = d.final_path();
            if path.exists() {
                result = trash::delete(&path).map_err(|e| format!("couldn't move to Trash: {e}"));
            }
        }
        self.save();
        self.schedule();
        result
    }

    /// Queued downloads start in list order, so moving one to the front makes it next.
    pub fn move_to_top(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let d = self.find(id)?;
        {
            let mut list = self.downloads.lock();
            list.retain(|x| !Arc::ptr_eq(x, &d));
            list.insert(0, d);
        }
        self.save();
        self.schedule();
        Ok(())
    }

    pub fn disk_info(&self) -> DiskInfo {
        let dir = self.settings().download_dir;
        let base = nearest_existing(&dir).map(Path::to_path_buf).unwrap_or(dir);
        DiskInfo {
            free: fs4::available_space(&base).ok(),
            total: fs4::total_space(&base).ok(),
        }
    }

    /// Starts a finished download over from scratch, e.g. after its file was deleted.
    pub fn redownload(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let d = self.find(id)?;
        {
            let mut r = d.rec.lock();
            r.status = Status::Queued;
            r.started = false;
            r.size = None;
            r.finished_at = None;
            r.error = None;
            r.link_expired = false;
        }
        d.segments.lock().clear();
        self.save();
        self.schedule();
        Ok(())
    }

    fn stop(&self, d: &Download) {
        if let Some(t) = d.cancel.lock().take() {
            t.cancel();
        }
    }

    /// Stops now; after the undo window the partial file is deleted but the entry stays
    /// in the list as Cancelled so it can be retried.
    pub fn cancel(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let d = self.find(id)?;
        let prev = d.status();
        if matches!(prev, Status::Completed | Status::Cancelled) || d.pending.lock().is_some() {
            return Ok(());
        }
        d.set_status(Status::Cancelled);
        self.stop(&d);
        self.finish_progress_window(id);
        self.start_pending(&d, PendingKind::Cancel, prev);
        self.save();
        self.schedule();
        Ok(())
    }

    /// Takes the entry off the list after the undo window; until then it's only hidden.
    pub fn remove_soon(self: &Arc<Self>, id: &str, delete_file: bool) -> Result<(), String> {
        let d = self.find(id)?;
        if let Some(p) = d.pending.lock().as_ref() {
            if matches!(p.kind, PendingKind::Remove { .. }) {
                return Ok(());
            }
        }
        // Removing during a pending cancel: keep the status it had before the cancel for undo.
        let prev = d.pending.lock().take().map(|p| {
            p.token.cancel();
            p.prev
        });
        let prev = prev.unwrap_or_else(|| d.status());
        if matches!(d.status(), Status::Downloading | Status::Queued | Status::Verifying) {
            d.set_status(Status::Paused);
        }
        self.stop(&d);
        self.start_pending(&d, PendingKind::Remove { delete_file }, prev);
        self.save();
        self.schedule();
        Ok(())
    }

    pub fn undo(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let d = self.find(id)?;
        let Some(p) = d.pending.lock().take() else { return Ok(()) };
        p.token.cancel();
        d.set_status(match p.prev {
            Status::Downloading | Status::Queued | Status::Verifying => Status::Queued,
            other => other,
        });
        self.save();
        self.schedule();
        Ok(())
    }

    fn start_pending(self: &Arc<Self>, d: &Arc<Download>, kind: PendingKind, prev: Status) {
        let token = CancellationToken::new();
        let until = Instant::now() + Duration::from_secs(UNDO_SECS);
        *d.pending.lock() = Some(Pending { kind, token: token.clone(), prev, until });
        let me = self.clone();
        let d = d.clone();
        tauri::async_runtime::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(UNDO_SECS)) => me.finalize(&d),
                _ = token.cancelled() => {}
            }
        });
    }

    fn finalize(self: &Arc<Self>, d: &Arc<Download>) {
        let Some(p) = d.pending.lock().take() else { return };
        let id = d.id();
        match p.kind {
            PendingKind::Cancel => {
                let _ = std::fs::remove_file(d.part_path());
                d.segments.lock().clear();
                d.rec.lock().started = false;
                self.finish_progress_window(&id);
                self.save();
            }
            PendingKind::Remove { delete_file } => {
                if let Err(e) = self.remove(&id, delete_file) {
                    self.notify("Couldn't remove download", &e);
                }
            }
        }
    }

    /// Quitting mid-grace-period completes the action rather than leaving it half done.
    pub fn finalize_all(self: &Arc<Self>) {
        let list = self.downloads.lock().clone();
        for d in list {
            self.finalize(&d);
        }
    }

    pub fn clear_completed(&self) {
        self.downloads.lock().retain(|d| d.status() != Status::Completed);
        self.save();
    }

    /// Swaps in another link for the same file (a re-signed CDN URL, a mirror) and keeps the
    /// bytes already on disk. Works on running downloads too: they pause, switch and continue.
    /// `headers`: fresh browser cookies to use from now on, when the browser sent the link.
    pub async fn refresh_url(self: &Arc<Self>, id: &str, url: &str, headers: Option<Vec<(String, String)>>) -> Result<(), String> {
        let d = self.find(id)?;
        let url = validate_url(url)?;
        let headers = headers.unwrap_or_else(|| d.rec.lock().headers.clone());
        let sent = self.request_headers(&url, &headers);
        let p = engine::probe(&self.client, &url, &sent).await.map_err(|e| e.to_string())?;
        let (started, size, etag, status) = {
            let r = d.rec.lock();
            (r.started, r.size, r.etag.clone(), r.status)
        };
        if status == Status::Completed {
            return Err("this download has already finished".into());
        }
        if started {
            if size.is_some() && p.size != size {
                return Err(format!(
                    "the new link points to a different file ({} instead of {})",
                    p.size.map(util::human_bytes).unwrap_or("unknown size".into()),
                    size.map(util::human_bytes).unwrap_or_default()
                ));
            }
            let same_etag = etag.is_some() && etag == p.etag;
            if !same_etag {
                // Same size isn't proof (think: a rebuilt installer), so compare real bytes.
                if let Some((offset, len)) = sample_range(&d.seg_snapshot()) {
                    match engine::sample_matches(&self.client, &url, &sent, &d.part_path(), offset, len).await {
                        Ok(true) => {}
                        Ok(false) => {
                            return Err("the new link has the same size but different content, so it's a different file".into())
                        }
                        Err(e) => return Err(format!("couldn't check the new link is the same file: {e}")),
                    }
                }
            }
        }

        let was_running = matches!(status, Status::Downloading | Status::Verifying);
        if was_running {
            d.set_status(Status::Paused);
            if let Some(t) = d.cancel.lock().take() {
                t.cancel();
            }
            for _ in 0..200 {
                if !d.active.load(Ordering::Acquire) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        {
            let mut r = d.rec.lock();
            r.url = url;
            r.headers = headers;
            if p.etag.is_some() {
                r.etag = p.etag;
            }
            r.link_expired = false;
            r.offline = false;
            r.error = None;
            if was_running || matches!(r.status, Status::Failed | Status::Paused) {
                r.status = Status::Queued;
            }
        }
        self.save();
        self.schedule();
        Ok(())
    }

    pub fn paths(&self, id: &str) -> Result<(PathBuf, bool), String> {
        let d = self.find(id)?;
        let done = d.status() == Status::Completed;
        Ok((if done { d.final_path() } else { d.part_path() }, done))
    }

    fn schedule(self: &Arc<Self>) {
        let max = self.settings.lock().max_concurrent.max(1) as usize;
        let open = self.schedule_open();
        let list = self.downloads.lock().clone();
        let mut running = list
            .iter()
            .filter(|d| matches!(d.status(), Status::Downloading | Status::Verifying))
            .count();
        for d in list {
            if running >= max {
                break;
            }
            if d.status() != Status::Queued || d.active.load(Ordering::Acquire) {
                continue;
            }
            if !open && !d.rec.lock().now {
                continue;
            }
            let token = CancellationToken::new();
            d.set_status(Status::Downloading);
            d.active.store(true, Ordering::Release);
            *d.cancel.lock() = Some(token.clone());
            running += 1;
            self.open_progress_window(&d);
            let me = self.clone();
            tauri::async_runtime::spawn(async move { me.run(d, token).await });
        }
    }

    async fn run(self: Arc<Self>, d: Arc<Download>, token: CancellationToken) {
        let result = self.execute(&d, &token).await;
        *d.file.lock() = None;
        // A cancelled token was already taken by pause/remove, and a quick resume may have
        // stored a fresh one we must not clobber.
        if !token.is_cancelled() {
            *d.cancel.lock() = None;
        }
        let listed = self.downloads.lock().iter().any(|x| Arc::ptr_eq(x, &d));
        if listed {
            let notify = self.settings.lock().notify_on_finish;
            match &result {
                Ok(()) => {
                    self.finished_some.store(true, Ordering::Release);
                    let r = d.rec.lock().clone();
                    if self.wants_completion_dialog(&r) {
                        self.show_completion_window(&r);
                    } else {
                        self.finish_progress_window(&r.id);
                    }
                    if notify && !self.wants_completion_dialog(&r) {
                        self.notify("Download complete", &format!("{} — saved to {}", r.file_name, pretty_dir(&r.dir)));
                    }
                }
                Err(DlError::Cancelled) => {}
                Err(e) => {
                    let (id, name, retrying) = {
                        let mut r = d.rec.lock();
                        r.link_expired = matches!(e, DlError::LinkExpired(_));
                        r.needs_login = matches!(e, DlError::Login(_));
                        r.offline = matches!(e, DlError::Network(_)) && r.auto_retries < MAX_AUTO_RETRIES;
                        r.status = Status::Failed;
                        r.error = Some(e.to_string());
                        // Don't announce every failed reconnect, only the first drop.
                        (r.id.clone(), r.file_name.clone(), r.auto_retries > 0)
                    };
                    self.finish_progress_window(&id);
                    let offline = d.rec.lock().offline;
                    if notify && offline && !retrying {
                        self.notify("Connection lost", &format!("{name} — Haul will continue when the connection is back"));
                    } else if notify && !offline {
                        let reason = e.to_string();
                        self.notify("Download failed", &format!("{name} — {}", reason.split(" — ").next().unwrap_or(&reason)));
                    }
                }
            }
            self.save();
        }
        d.active.store(false, Ordering::Release);
        if listed {
            self.schedule();
        }
    }

    fn notify(&self, title: &str, body: &str) {
        let _ = self.app.notification().builder().title(title).body(body).show();
    }

    fn classic(&self) -> bool {
        self.settings.lock().layout == "classic"
    }

    fn wants_completion_dialog(&self, r: &Record) -> bool {
        let s = self.settings.lock();
        s.layout == "classic" && s.completion_dialog && !r.quiet_done
    }

    /// The progress window turns into the completion view on its own; this opens one if the
    /// download had none (progress windows off, or the user closed it).
    fn show_completion_window(&self, r: &Record) {
        self.dismissed.lock().remove(&r.id);
        let label = format!("dl-{}", r.id);
        if self.app.get_webview_window(&label).is_some() {
            return;
        }
        let (app, name) = (self.app.clone(), r.file_name.clone());
        let pos = self.progress_window_position(0);
        tauri::async_runtime::spawn(async move {
            let mut b = WebviewWindowBuilder::new(&app, &label, WebviewUrl::App("popup.html".into()))
                .title(&name)
                .inner_size(COMPLETE_W, COMPLETE_H)
                .resizable(false)
                .maximizable(false)
                .minimizable(false)
                .always_on_top(true)
                .accept_first_mouse(true);
            if let Some((x, y)) = pos {
                b = b.position(x, y);
            }
            if let Ok(w) = b.build() {
                raise_briefly(w, false).await;
            }
        });
    }

    pub fn close_hint_seen(&self) -> bool {
        self.settings.lock().close_hint_seen
    }

    pub fn mark_close_hint_seen(&self) {
        self.settings.lock().close_hint_seen = true;
        self.save_settings();
    }

    pub fn set_quiet_done(&self, id: &str, quiet: bool) -> Result<(), String> {
        self.find(id)?.rec.lock().quiet_done = quiet;
        self.save();
        Ok(())
    }

    fn open_progress_window(&self, d: &Download) {
        let (id, name) = {
            let r = d.rec.lock();
            (r.id.clone(), r.file_name.clone())
        };
        if !self.settings.lock().show_progress_window || self.dismissed.lock().contains(&id) {
            return;
        }
        let label = format!("dl-{id}");
        if self.app.get_webview_window(&label).is_some() {
            return;
        }
        let stack = self.app.webview_windows().keys().filter(|l| l.starts_with("dl-")).count();
        let pos = self.progress_window_position(stack);
        let on_top = self.settings.lock().progress_window_on_top;
        let (w, h) = self.progress_window_size();
        self.placed_at.lock().insert(label.clone(), Instant::now());
        let app = self.app.clone();
        // Built off the calling thread: creating a window from inside a sync command can deadlock.
        tauri::async_runtime::spawn(async move {
            let mut b = WebviewWindowBuilder::new(&app, &label, WebviewUrl::App("popup.html".into()))
                .title(&name)
                .inner_size(w, h)
                .resizable(false)
                .maximizable(false)
                .always_on_top(true)
                .focused(false)
                // Without this the first click only activates the (unfocused) window.
                .accept_first_mouse(true);
            if let Some((x, y)) = pos {
                b = b.position(x, y);
            }
            if let Ok(w) = b.build() {
                raise_briefly(w, on_top).await;
            }
        });
    }

    /// Closed by Haul itself (finished, failed or removed): destroy skips the close-requested
    /// handler, so this never counts as the user closing it.
    fn finish_progress_window(&self, id: &str) {
        self.dismissed.lock().remove(id);
        if let Some(w) = self.app.get_webview_window(&format!("dl-{id}")) {
            let _ = w.destroy();
        }
    }

    fn progress_window_size(&self) -> (f64, f64) {
        if self.classic() { (CLASSIC_W, CLASSIC_H) } else { (420.0, 176.0) }
    }

    fn progress_window_position(&self, stack: usize) -> Option<(f64, f64)> {
        let (pw, content_h) = self.progress_window_size();
        let ph = content_h + 28.0; // title bar
        const MARGIN: f64 = 16.0;
        let m = self.app.primary_monitor().ok()??;
        let sf = m.scale_factor();
        let wa = m.work_area();
        let (x0, y0) = (wa.position.x as f64 / sf, wa.position.y as f64 / sf);
        let (w, h) = (wa.size.width as f64 / sf, wa.size.height as f64 / sf);
        let rows = (((h - MARGIN) / (ph + 10.0)).floor() as usize).max(1);
        let k = (stack % rows) as f64;
        let step = ph + 10.0;
        let (setting, last) = {
            let s = self.settings.lock();
            (s.progress_window_position.clone(), s.progress_window_last)
        };
        let (right, bottom) = (x0 + w - pw - MARGIN, y0 + h - ph - MARGIN);
        Some(match setting.as_str() {
            "top-left" => (x0 + MARGIN, y0 + MARGIN + k * step),
            "bottom-right" => (right, bottom - k * step),
            "bottom-left" => (x0 + MARGIN, bottom - k * step),
            "center" => (x0 + (w - pw) / 2.0 + k * 24.0, y0 + (h - ph) / 2.0 + k * 24.0),
            "remember" if last.is_some() => {
                let (x, y) = last.unwrap();
                // Keep it on screen even if the display it was on is gone.
                ((x + k * 24.0).clamp(x0, right), (y + k * 24.0).clamp(y0, bottom))
            }
            _ => (right, y0 + MARGIN + k * step),
        })
    }

    pub fn progress_window_moved(&self, label: &str, x: f64, y: f64) {
        let fresh = self.placed_at.lock().get(label).is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
        if fresh {
            return;
        }
        let mut s = self.settings.lock();
        if s.progress_window_position == "remember" {
            s.progress_window_last = Some((x, y));
        }
    }

    pub fn save_settings_now(&self) {
        self.save_settings();
    }

    pub fn progress_window_closed(self: &Arc<Self>, id: &str) {
        self.dismissed.lock().insert(id.to_string());
        if self.settings.lock().progress_window_close_pauses {
            let _ = self.pause(id);
        }
    }

    async fn execute(&self, d: &Arc<Download>, token: &CancellationToken) -> Result<(), DlError> {
        *d.health.last_error.lock() = None;
        loop {
            let started = d.rec.lock().started;
            if !started {
                self.prepare(d).await?;
                break;
            }
            let part = d.part_path();
            if part.exists() {
                break;
            }
            // The partial file vanished (user deleted it), so start over from scratch.
            d.rec.lock().started = false;
            d.segments.lock().clear();
        }
        if token.is_cancelled() {
            return Err(DlError::Cancelled);
        }

        let part = d.part_path();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part)
            .map_err(|e| DlError::Fatal(format!("cannot open {}: {e}", part.display())))?;
        let (url, resumable) = {
            let r = d.rec.lock();
            (r.url.clone(), r.resumable)
        };
        if !resumable {
            // Without range support a broken stream can only be restarted from byte 0.
            for s in d.segments.lock().iter() {
                s.pos.store(s.start, Ordering::Release);
            }
        }
        let file = Arc::new(file);
        *d.file.lock() = Some(file.clone());

        let inner = token.child_token();
        let url_for_headers = url.clone();
        let job = Arc::new(Job {
            client: self.client.clone(),
            url,
            file: file.clone(),
            token: inner.clone(),
            resumable,
            segments: d.segments.clone(),
            limiter: self.limiter.clone(),
            own_limiter: d.limiter.clone(),
            health: d.health.clone(),
            headers: self.request_headers(&url_for_headers, &d.rec.lock().headers.clone()),
        });
        let host = host_of(&job.url);
        let target = d.rec.lock().connections.max(1) as usize;
        let initial = self.host_limits.lock().get(&host).map_or(target, |&n| n.clamp(1, target));
        d.health.peak.store(0, Ordering::Release);
        d.health.throttled_at.store(0, Ordering::Release);
        let result = engine::drive(&job, initial, target, RAMP_EVERY).await;
        let throttled = d.health.throttled_at.load(Ordering::Acquire) != 0;
        if initial < target || throttled {
            self.remember_host_limit(&host, d.health.peak.load(Ordering::Acquire), target, throttled);
        }
        if token.is_cancelled() {
            self.save();
            return Err(DlError::Cancelled);
        }
        result?;

        file.sync_all().map_err(|e| DlError::Fatal(format!("flush failed: {e}")))?;
        let total = d.downloaded();
        {
            let mut r = d.rec.lock();
            if r.size.is_none() {
                r.size = Some(total);
            }
        }
        drop(job);
        drop(file);
        *d.file.lock() = None;

        let checksum = d.rec.lock().checksum.clone();
        if let Some(spec) = checksum {
            d.set_status(Status::Verifying);
            let path = part.clone();
            let verdict = tokio::task::spawn_blocking(move || util::verify_checksum(&path, &spec))
                .await
                .map_err(|e| DlError::Fatal(e.to_string()))?
                .map_err(DlError::Fatal)?;
            if token.is_cancelled() {
                return Err(DlError::Cancelled);
            }
            if let Some(actual) = verdict {
                // Keep nothing from a corrupt download: the next retry starts clean.
                let _ = std::fs::remove_file(&part);
                d.rec.lock().started = false;
                d.segments.lock().clear();
                return Err(DlError::Fatal(format!("checksum mismatch (got {actual}); the file was discarded")));
            }
        }

        let (dir, name) = {
            let r = d.rec.lock();
            (r.dir.clone(), r.file_name.clone())
        };
        let final_name = free_final_name(&dir, &name);
        std::fs::rename(&part, dir.join(&final_name)).map_err(|e| DlError::Fatal(format!("could not rename: {e}")))?;
        let mut r = d.rec.lock();
        r.file_name = final_name;
        r.status = Status::Completed;
        r.finished_at = Some(util::now_ms());
        r.error = None;
        r.offline = false;
        r.auto_retries = 0;
        Ok(())
    }

    /// What actually goes on the wire: the stored headers plus a browser User-Agent and a saved
    /// login, unless the browser already sent its own.
    fn request_headers(&self, url: &str, headers: &[(String, String)]) -> Vec<(String, String)> {
        let mut out = headers.to_vec();
        let has = |out: &[(String, String)], k: &str| out.iter().any(|(n, _)| n.eq_ignore_ascii_case(k));
        if !has(&out, "user-agent") {
            let ua = self.settings.lock().user_agent.trim().to_string();
            out.push(("User-Agent".into(), if ua.is_empty() { BROWSER_UA.into() } else { ua }));
        }
        if !has(&out, "authorization") {
            if let Some(auth) = self.login_for(&host_of(url)) {
                out.push(("Authorization".into(), auth));
            }
        }
        out
    }

    fn login_for(&self, host: &str) -> Option<String> {
        if let Some(a) = self.logins.lock().get(host) {
            return Some(a.clone());
        }
        if !self.saved_logins.lock().contains(host) {
            return None;
        }
        let auth = keyring::Entry::new(KEYCHAIN_SERVICE, host).ok()?.get_password().ok()?;
        self.logins.lock().insert(host.to_string(), auth.clone());
        Some(auth)
    }

    /// Used for every download from this host; `remember` also keeps it in the Keychain.
    pub fn set_login(&self, url: &str, user: &str, password: &str, remember: bool) -> Result<(), String> {
        use base64::Engine;
        let host = host_of(url);
        if host.is_empty() {
            return Err("not a valid link".into());
        }
        let auth = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}")));
        self.logins.lock().insert(host.clone(), auth.clone());
        let entry = keyring::Entry::new(KEYCHAIN_SERVICE, &host).map_err(|e| e.to_string())?;
        let mut saved = self.saved_logins.lock();
        if remember {
            entry.set_password(&auth).map_err(|e| format!("couldn't save to the Keychain: {e}"))?;
            saved.insert(host);
        } else if saved.remove(&host) {
            let _ = entry.delete_credential();
        }
        write_json(&self.data_dir.join("logins.json"), &*saved);
        Ok(())
    }

    pub fn sign_in(self: &Arc<Self>, id: &str, user: &str, password: &str, remember: bool) -> Result<(), String> {
        let url = self.find(id)?.rec.lock().url.clone();
        self.set_login(&url, user, password, remember)?;
        self.resume(id)
    }

    /// Takes effect immediately on a running download.
    pub fn set_download_limits(&self, id: &str, connections: u32, speed_limit_kbps: u64) -> Result<(), String> {
        let d = self.find(id)?;
        let connections = connections.clamp(1, 32);
        {
            let mut r = d.rec.lock();
            if r.resumable || !r.started {
                r.connections = connections;
            }
            r.speed_limit_kbps = speed_limit_kbps;
        }
        d.limiter.set(speed_limit_kbps * 1024);
        d.health.target.store(d.rec.lock().connections as usize, Ordering::Release);
        d.health.nudge.notify_one();
        self.save();
        Ok(())
    }

    pub fn schedule_open(&self) -> bool {
        let s = self.settings.lock();
        if !s.schedule_enabled {
            return true;
        }
        use chrono::Timelike;
        let now = chrono::Local::now();
        in_window(&s.schedule_start, &s.schedule_stop, now.hour() * 60 + now.minute())
    }

    /// Outside the window, downloads the schedule started go back to the queue for next time.
    fn enforce_schedule(self: &Arc<Self>) {
        if !self.schedule_open() {
            let running: Vec<_> = self
                .downloads
                .lock()
                .iter()
                .filter(|d| d.status() == Status::Downloading && !d.rec.lock().now)
                .cloned()
                .collect();
            for d in &running {
                d.set_status(Status::Queued);
                if let Some(t) = d.cancel.lock().take() {
                    t.cancel();
                }
                self.finish_progress_window(&d.id());
            }
            if !running.is_empty() {
                self.save();
            }
        }
        self.schedule();
    }

    pub fn when_done_left(&self) -> Option<(String, u64)> {
        self.when_done_at
            .lock()
            .as_ref()
            .map(|(a, at)| (a.clone(), at.saturating_duration_since(Instant::now()).as_secs()))
    }

    pub fn cancel_when_done(&self) {
        *self.when_done_at.lock() = None;
        self.finished_some.store(false, Ordering::Release);
        let _ = self.app.emit("when-done", None::<(String, u64)>);
    }

    fn check_when_done(self: &Arc<Self>) {
        let action = self.settings.lock().when_done.clone();
        let busy = self.downloads.lock().iter().any(|d| {
            let r = d.rec.lock();
            matches!(r.status, Status::Downloading | Status::Verifying | Status::Queued) || (r.status == Status::Failed && r.offline)
        });
        if action == "nothing" || busy {
            if self.when_done_at.lock().take().is_some() {
                let _ = self.app.emit("when-done", None::<(String, u64)>);
            }
            if action == "nothing" {
                self.finished_some.store(false, Ordering::Release);
            }
            return;
        }
        if !self.finished_some.load(Ordering::Acquire) {
            return;
        }
        let due = {
            let mut at = self.when_done_at.lock();
            match &*at {
                None => {
                    *at = Some((action.clone(), Instant::now() + Duration::from_secs(WHEN_DONE_SECS)));
                    let verb = match action.as_str() {
                        "sleep" => "put your Mac to sleep",
                        "shutdown" => "shut down your Mac",
                        _ => "quit",
                    };
                    self.notify("All downloads finished", &format!("Haul will {verb} in a minute. Open Haul to cancel."));
                    false
                }
                Some((_, when)) => Instant::now() >= *when,
            }
        };
        let _ = self.app.emit("when-done", self.when_done_left());
        if due {
            self.cancel_when_done();
            self.save();
            run_when_done(&self.app, &action);
        }
    }

    /// Only a throttled run can lower a host's limit: an unthrottled one may simply have had
    /// little left to fetch, which says nothing about what the server allows.
    fn remember_host_limit(&self, host: &str, allowed: usize, target: usize, throttled: bool) {
        if host.is_empty() || allowed == 0 {
            return;
        }
        let mut limits = self.host_limits.lock();
        let known = limits.get(host).copied();
        if !throttled && known.is_some_and(|n| allowed <= n) {
            return;
        }
        // One run that lost a race to a slow-closing connection shouldn't halve a known limit.
        let allowed = known.map_or(allowed, |n| allowed.max(n.saturating_sub(1)).max(1));
        let changed = if allowed >= target {
            limits.remove(host).is_some()
        } else {
            limits.insert(host.to_string(), allowed) != Some(allowed)
        };
        if changed {
            write_json(&self.data_dir.join("hosts.json"), &*limits);
        }
    }

    /// Requeues downloads that failed for lack of a connection once their host answers again.
    async fn retry_offline(self: &Arc<Self>) {
        static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if BUSY.swap(true, Ordering::AcqRel) {
            return;
        }
        self.retry_offline_now().await;
        BUSY.store(false, Ordering::Release);
    }

    async fn retry_offline_now(self: &Arc<Self>) {
        let waiting: Vec<_> = self
            .downloads
            .lock()
            .iter()
            .filter(|d| {
                let waiting = {
                    let r = d.rec.lock();
                    r.status == Status::Failed && r.offline
                };
                waiting && d.pending.lock().is_none()
            })
            .cloned()
            .collect();
        for d in waiting {
            let url = d.rec.lock().url.clone();
            if !reachable(&url).await {
                continue;
            }
            {
                let mut r = d.rec.lock();
                if !(r.status == Status::Failed && r.offline) {
                    continue;
                }
                r.status = Status::Queued;
                r.offline = false;
                r.error = None;
                r.auto_retries += 1;
            }
            self.save();
            self.schedule();
        }
    }

    /// The browser handed over a link for a file Haul already has part of, typically because the
    /// old link expired (or is about to) and the user clicked download again. Continue that one
    /// instead of starting a copy. `refresh_url` checks it really is the same file.
    pub async fn adopt_link(self: &Arc<Self>, url: &str, name: Option<&str>, headers: &[(String, String)]) -> bool {
        let name = name
            .map(str::to_string)
            .or_else(|| url::Url::parse(url).ok().and_then(|u| util::filename_from_url(&u)))
            .map(|n| same_name_key(&util::sanitize_filename(&n)));
        let Some(name) = name else { return false };
        let candidates: Vec<String> = self
            .downloads
            .lock()
            .iter()
            .filter(|d| {
                let matches = {
                    let r = d.rec.lock();
                    r.started && r.status != Status::Completed && r.status != Status::Cancelled && same_name_key(&r.file_name) == name
                };
                matches && d.pending.lock().is_none()
            })
            .map(|d| d.id())
            .collect();
        for id in candidates {
            let attempt = self.refresh_url(&id, url, Some(headers.to_vec()));
            if let Ok(Ok(())) = tokio::time::timeout(Duration::from_secs(10), attempt).await {
                if let Ok(d) = self.find(&id) {
                    let (name, size) = {
                        let r = d.rec.lock();
                        (r.file_name.clone(), r.size)
                    };
                    let pct = size.filter(|&s| s > 0).map(|s| d.downloaded() * 100 / s).unwrap_or(0);
                    self.notify("Continuing download", &format!("{name} — picking up at {pct}% with the new link"));
                }
                return true;
            }
        }
        false
    }

    /// First run: probe, pick the folder and name, check free space and preallocate the whole file.
    async fn prepare(&self, d: &Arc<Download>) -> Result<(), DlError> {
        let (url, headers) = {
            let r = d.rec.lock();
            (r.url.clone(), r.headers.clone())
        };
        let p = engine::probe(&self.client, &url, &self.request_headers(&url, &headers)).await?;
        let (mut dir, auto_sort, custom_name, name, connections) = {
            let r = d.rec.lock();
            (r.dir.clone(), r.auto_sort, r.custom_name, r.file_name.clone(), r.connections)
        };
        let name = if custom_name { name } else { p.file_name.clone() };
        if auto_sort {
            dir = dir.join(util::category_for(&name));
        }
        std::fs::create_dir_all(&dir).map_err(|e| DlError::Fatal(format!("cannot create {}: {e}", dir.display())))?;
        let taken: Vec<String> = self
            .downloads
            .lock()
            .iter()
            .filter(|x| !Arc::ptr_eq(x, d))
            .filter_map(|x| {
                let r = x.rec.lock();
                (r.dir == dir && r.status != Status::Completed).then(|| r.file_name.clone())
            })
            .collect();
        let name = util::unique_name(&dir, &name, &taken);

        if let Some(size) = p.size {
            let free = fs4::available_space(&dir).unwrap_or(u64::MAX);
            if size > free {
                return Err(DlError::Fatal(format!(
                    "not enough disk space: needs {}, only {} free",
                    util::human_bytes(size),
                    util::human_bytes(free)
                )));
            }
        }

        let part = util::part_path(&dir, &name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&part)
            .map_err(|e| DlError::Fatal(format!("cannot create {}: {e}", part.display())))?;
        if let Some(size) = p.size {
            // Reserves the blocks up front so other apps can't eat the space mid-download.
            if let Err(e) = fs4::FileExt::allocate(&file, size).and_then(|_| file.set_len(size)) {
                drop(file);
                let _ = std::fs::remove_file(&part);
                return Err(DlError::Fatal(format!("could not reserve {} on disk: {e}", util::human_bytes(size))));
            }
        }
        drop(file);

        *d.segments.lock() = engine::plan_segments(p.size, p.resumable, connections);
        {
            let mut r = d.rec.lock();
            r.dir = dir;
            r.file_name = name;
            r.size = p.size;
            r.resumable = p.resumable;
            r.started = true;
            r.etag = p.etag.clone();
        }
        self.save();
        Ok(())
    }

    /// Snapshot positions first, then fsync, then write state: everything the state file
    /// claims is on disk really is, so a crash can only cost a little re-download.
    pub fn save(&self) {
        let _guard = self.save_lock.lock();
        let list = self.downloads.lock().clone();
        let records: Vec<Record> = list
            .iter()
            .map(|d| {
                let mut r = d.rec.lock().clone();
                r.segments = d.seg_snapshot();
                r
            })
            .collect();
        for d in &list {
            if let Some(f) = d.file.lock().clone() {
                let _ = f.sync_data();
            }
        }
        write_json(&self.data_dir.join("downloads.json"), &records);
    }

    fn save_settings(&self) {
        write_json(&self.data_dir.join("settings.json"), &*self.settings.lock());
    }
}

/// `HH:MM` strings; a window like 23:00–07:00 wraps past midnight. Equal times mean all day.
fn in_window(start: &str, stop: &str, now_min: u32) -> bool {
    let parse = |t: &str| {
        let (h, m) = t.trim().split_once(':')?;
        Some(h.parse::<u32>().ok()?.min(23) * 60 + m.parse::<u32>().ok()?.min(59))
    };
    let (Some(a), Some(b)) = (parse(start), parse(stop)) else { return true };
    match a.cmp(&b) {
        std::cmp::Ordering::Equal => true,
        std::cmp::Ordering::Less => (a..b).contains(&now_min),
        std::cmp::Ordering::Greater => now_min >= a || now_min < b,
    }
}

fn run_when_done(app: &AppHandle, action: &str) {
    // Lets tests check the action fires without sleeping or shutting down the machine.
    if let Some(log) = std::env::var_os("HAUL_WHEN_DONE_LOG") {
        let _ = std::fs::write(log, action);
        return;
    }
    match action {
        "sleep" => {
            let _ = std::process::Command::new("pmset").arg("sleepnow").spawn();
        }
        "shutdown" => {
            let _ = std::process::Command::new("osascript")
                .args(["-e", "tell application \"System Events\" to shut down"])
                .spawn();
        }
        "quit" => app.exit(0),
        _ => {}
    }
}

fn host_of(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).unwrap_or_default()
}

/// "Movie (1).mkv" and "movie.mkv" are the same download as far as adopting a link goes.
fn same_name_key(name: &str) -> String {
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let stem = match stem.rsplit_once(" (") {
        Some((base, n)) if n.ends_with(')') && n[..n.len() - 1].chars().all(|c| c.is_ascii_digit()) => base,
        _ => stem,
    };
    format!("{stem}.{ext}").to_lowercase()
}

/// A TCP handshake with the download's host: cheap, and doesn't spend a signed link's uses.
async fn reachable(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    let (Some(host), Some(port)) = (u.host_str(), u.port_or_known_default()) else { return false };
    matches!(
        tokio::time::timeout(Duration::from_secs(5), tokio::net::TcpStream::connect((host, port))).await,
        Ok(Ok(_))
    )
}

fn validate_url(url: &str) -> Result<String, String> {
    let u = url::Url::parse(url.trim()).map_err(|_| "that doesn't look like a URL".to_string())?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(format!("{}:// links aren't supported yet", u.scheme()));
    }
    Ok(u.to_string())
}

/// A 64 KB window from the middle of the largest finished stretch of the file.
fn sample_range(segs: &[[u64; 3]]) -> Option<(u64, u64)> {
    let [start, end, pos] = *segs.iter().max_by_key(|[s, e, p]| (*p).min(*e).saturating_sub(*s))?;
    let done = pos.min(end).saturating_sub(start);
    if done == 0 {
        return None;
    }
    let len = done.min(64 * 1024);
    Some((start + (done - len) / 2, len))
}

fn pretty_dir(dir: &Path) -> String {
    match dirs::home_dir().and_then(|h| dir.strip_prefix(&h).ok().map(Path::to_path_buf)) {
        Some(rel) => format!("~/{}", rel.display()),
        None => dir.display().to_string(),
    }
}

fn free_final_name(dir: &Path, name: &str) -> String {
    if !dir.join(name).exists() {
        return name.to_string();
    }
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = p.extension().and_then(|e| e.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
    (1..).map(|i| format!("{stem} ({i}){ext}")).find(|n| !dir.join(n).exists()).unwrap()
}

fn nearest_existing(p: &Path) -> Option<&Path> {
    p.ancestors().find(|a| a.exists())
}

/// Haul has no Dock icon, so macOS opens its windows behind the app in use. Opening on top and
/// dropping back to a normal window keeps it in front without taking focus.
async fn raise_briefly(w: tauri::WebviewWindow, stay_on_top: bool) {
    if stay_on_top {
        return;
    }
    tokio::time::sleep(Duration::from_millis(800)).await;
    let _ = w.set_always_on_top(false);
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) {
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec_pretty(value) {
        if std::fs::write(&tmp, bytes).is_ok() {
            // The download list can hold browser cookies, so keep it private to this user.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// What the menu bar shows.
pub struct TraySummary {
    /// id, name, percent (if size known), bytes/s
    pub active: Vec<(String, String, Option<u64>, u64)>,
    pub speed: u64,
    pub paused: usize,
    pub queued: usize,
    /// Queued downloads waiting for the schedule, and when it opens.
    pub scheduled: Option<(usize, String)>,
    pub when_done: Option<(String, u64)>,
}

impl Manager {
    pub fn tray_summary(&self) -> TraySummary {
        let list = self.list();
        let mut t = TraySummary { active: vec![], speed: 0, paused: 0, queued: 0, scheduled: None, when_done: self.when_done_left() };
        let mut held = 0;
        for s in &list {
            match s.rec.status {
                Status::Downloading | Status::Verifying => {
                    let pct = s.rec.size.filter(|&n| n > 0).map(|n| s.downloaded * 100 / n);
                    t.active.push((s.rec.id.clone(), s.rec.file_name.clone(), pct, s.speed));
                    t.speed += s.speed;
                }
                Status::Paused => t.paused += 1,
                Status::Queued if s.scheduled => held += 1,
                Status::Queued => t.queued += 1,
                _ => {}
            }
        }
        if held > 0 {
            t.scheduled = Some((held, self.settings.lock().schedule_start.clone()));
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn limiter_holds_rate() {
        let lim = RateLimiter::new(1024 * 1024);
        let token = CancellationToken::new();
        let t = Instant::now();
        for _ in 0..24 {
            lim.acquire(128 * 1024, &token).await;
        }
        // 3 MB at 1 MB/s, minus the quarter-second burst allowance.
        let secs = t.elapsed().as_secs_f64();
        assert!((2.5..3.5).contains(&secs), "took {secs:.2}s");
    }

    #[test]
    fn repeat_names_match() {
        assert_eq!(same_name_key("Movie (1).mkv"), same_name_key("movie.mkv"));
        assert_ne!(same_name_key("Movie (a).mkv"), same_name_key("movie.mkv"));
        assert_ne!(same_name_key("movie.mp4"), same_name_key("movie.mkv"));
    }

    #[test]
    fn schedule_window() {
        assert!(in_window("01:00", "07:00", 3 * 60));
        assert!(!in_window("01:00", "07:00", 7 * 60));
        assert!(!in_window("01:00", "07:00", 12 * 60));
        assert!(in_window("23:00", "06:30", 23 * 60 + 30));
        assert!(in_window("23:00", "06:30", 2 * 60));
        assert!(!in_window("23:00", "06:30", 6 * 60 + 30));
        assert!(in_window("09:00", "09:00", 0));
        assert!(in_window("junk", "07:00", 12 * 60));
    }

    #[test]
    fn sample_comes_from_finished_bytes() {
        assert_eq!(sample_range(&[[0, 100, 0]]), None);
        let (off, len) = sample_range(&[[0, 1 << 20, 10], [1 << 20, 2 << 20, (1 << 20) + 500_000]]).unwrap();
        assert_eq!(len, 64 * 1024);
        assert!(off >= 1 << 20 && off + len <= (1 << 20) + 500_000);
    }
}
