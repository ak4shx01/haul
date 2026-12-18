use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use parking_lot::Mutex;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, RANGE, RETRY_AFTER};
use reqwest::{Client, StatusCode};
use tokio_util::sync::CancellationToken;

use crate::util;

pub const UNKNOWN_END: u64 = u64::MAX;
const MAX_RETRIES: u32 = 8;
/// Don't split off a new segment smaller than this; per-request overhead would dominate.
const MIN_STEAL: u64 = 2 * 1024 * 1024;

/// A byte range `[start, end)` of the file. `pos` is the next byte to write.
/// Only the owning worker advances `pos`, so a segment must never have two owners;
/// work stealing only ever shrinks `end`. If the owner writes slightly past a freshly
/// shrunk `end`, it writes the same bytes the thief will, so the overlap is harmless.
pub struct Segment {
    pub start: u64,
    pub end: AtomicU64,
    pub pos: AtomicU64,
    owned: AtomicBool,
}

impl Segment {
    pub fn new(start: u64, end: u64, pos: u64) -> Arc<Self> {
        Arc::new(Self { start, end: AtomicU64::new(end), pos: AtomicU64::new(pos), owned: AtomicBool::new(false) })
    }
    fn claim(&self) -> bool {
        self.owned.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }
    pub fn end(&self) -> u64 {
        self.end.load(Ordering::Acquire)
    }
    pub fn pos(&self) -> u64 {
        self.pos.load(Ordering::Acquire)
    }
    pub fn done_bytes(&self) -> u64 {
        self.pos().min(self.end()).saturating_sub(self.start)
    }
    pub fn snapshot(&self) -> [u64; 3] {
        [self.start, self.end(), self.pos()]
    }
}

#[derive(Debug)]
pub enum DlError {
    Cancelled,
    /// Server refused the URL (401/403/404/410): usually a signed link that expired.
    LinkExpired(String),
    /// The connection kept dropping: worth retrying on its own once the network is back.
    Network(String),
    /// 401 with a WWW-Authenticate challenge: the site wants a username and password.
    Login(String),
    Fatal(String),
}

impl std::fmt::Display for DlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DlError::Cancelled => write!(f, "cancelled"),
            DlError::LinkExpired(m) | DlError::Network(m) | DlError::Login(m) | DlError::Fatal(m) => write!(f, "{m}"),
        }
    }
}

/// Lets the UI tell "slow" apart from "every connection is waiting to retry".
#[derive(Default)]
pub struct Health {
    /// Live connections. Shrinks when the server pushes back with 429/503.
    pub workers: AtomicUsize,
    pub retrying: AtomicUsize,
    pub last_error: Mutex<Option<String>>,
    /// Unix ms of the last 429/503, 0 if none.
    pub throttled_at: AtomicU64,
    /// Responses being received right now, and the most at once: what the server actually
    /// allowed, as opposed to how many workers asked.
    pub streaming: AtomicUsize,
    pub peak: AtomicUsize,
    /// Connections the user wants; can change mid-run. 0 = not set.
    pub target: AtomicUsize,
    /// Pinged when `target` goes up, so new connections start now rather than at the next ramp.
    pub nudge: tokio::sync::Notify,
}

pub struct Probe {
    pub size: Option<u64>,
    pub resumable: bool,
    pub file_name: String,
    pub etag: Option<String>,
    /// The link opens a web page rather than a file.
    pub page: bool,
}

/// Asks for byte 0 only: a 206 with Content-Range proves the server supports ranges
/// and tells us the total size without downloading the body.
/// Headers a download may carry from the browser that started it. Anything else (Range, Host…)
/// is Haul's to set, so it's dropped rather than trusted.
pub fn header_allowed(name: &str) -> bool {
    const ALLOWED: [&str; 5] = ["cookie", "referer", "user-agent", "authorization", "accept-language"];
    ALLOWED.contains(&name.to_ascii_lowercase().as_str())
}

pub fn with_headers(mut req: reqwest::RequestBuilder, headers: &[(String, String)]) -> reqwest::RequestBuilder {
    for (k, v) in headers {
        if !header_allowed(k) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            req = req.header(name, value);
        }
    }
    req
}

pub async fn probe(client: &Client, url: &str, headers: &[(String, String)]) -> Result<Probe, DlError> {
    let resp = with_headers(client.get(url), headers)
        .header(RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|e| DlError::Network(format!("could not connect: {}", root_cause(&e))))?;
    let status = resp.status();
    if let Some(e) = login_needed(&resp) {
        return Err(e);
    }
    if is_refused(status) {
        return Err(DlError::LinkExpired(format!("server refused the link ({status})")));
    }
    if !status.is_success() {
        return Err(DlError::Fatal(format!("server returned {status}")));
    }
    let attachment = resp
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("attachment"));
    let page = is_html(&resp) && !attachment;
    let headers = resp.headers();
    let (size, resumable) = if status == StatusCode::PARTIAL_CONTENT {
        let total = headers
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.parse::<u64>().ok());
        (total, total.is_some())
    } else {
        let len = headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        (len, false)
    };
    let final_url = resp.url().clone();
    let name = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(util::filename_from_disposition)
        .or_else(|| util::filename_from_url(&final_url))
        .unwrap_or_else(|| "download".into());
    // Weak ETags (W/"…") may legitimately differ between mirrors, so only strong ones are kept.
    let etag = headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.starts_with("W/"))
        .map(str::to_string);
    Ok(Probe {
        size,
        resumable,
        file_name: util::sanitize_filename(&name),
        etag,
        page,
    })
}

/// Statuses that mean "this URL is no good any more" rather than a passing hiccup.
/// 400 is here because some signed-URL schemes answer an expired signature with it.
fn is_refused(s: StatusCode) -> bool {
    matches!(s.as_u16(), 400 | 401 | 403 | 404 | 410)
}

/// A bare 401 is how some signed links say they expired; a real login prompt carries a challenge.
fn login_needed(resp: &reqwest::Response) -> Option<DlError> {
    if resp.status() != StatusCode::UNAUTHORIZED {
        return None;
    }
    let challenge = resp.headers().get(reqwest::header::WWW_AUTHENTICATE)?.to_str().ok()?;
    if !challenge.trim_start().to_ascii_lowercase().starts_with("basic") {
        let scheme = challenge.split_whitespace().next().unwrap_or("an unknown");
        return Some(DlError::Fatal(format!("the site asks for a {scheme} sign-in, which Haul doesn't support")));
    }
    Some(DlError::Login(match realm_of(challenge) {
        Some(r) => format!("{r} needs a username and password"),
        None => "the site needs a username and password".into(),
    }))
}

fn realm_of(challenge: &str) -> Option<String> {
    let i = challenge.to_ascii_lowercase().find("realm=")?;
    let rest = &challenge[i + 6..];
    let realm = match rest.strip_prefix('"') {
        Some(q) => q.split('"').next()?,
        None => rest.split(',').next()?.trim(),
    };
    (!realm.is_empty()).then(|| realm.to_string())
}

fn is_html(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().starts_with("text/html"))
}

/// Downloads `len` bytes at `offset` from `url` and compares them with what's already on disk,
/// to prove a replacement link serves the same file before resuming into it.
pub async fn sample_matches(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    path: &std::path::Path,
    offset: u64,
    len: u64,
) -> Result<bool, String> {
    let resp = with_headers(client.get(url), headers)
        .header(RANGE, format!("bytes={offset}-{}", offset + len - 1))
        .send()
        .await
        .map_err(|e| root_cause(&e))?;
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        return Err(format!("server returned {} for a byte range", resp.status()));
    }
    let remote = resp.bytes().await.map_err(|e| root_cause(&e))?;
    if remote.len() as u64 != len {
        return Ok(false);
    }
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut local = vec![0u8; len as usize];
    util::read_exact_at(&file, &mut local, offset).map_err(|e| e.to_string())?;
    Ok(local == remote.as_ref())
}

fn root_cause(e: &dyn std::error::Error) -> String {
    let mut cur = e;
    while let Some(src) = cur.source() {
        cur = src;
    }
    cur.to_string()
}

/// Everything the workers of one running download share.
pub struct Job {
    pub client: Client,
    pub url: String,
    pub file: Arc<File>,
    pub token: CancellationToken,
    pub resumable: bool,
    pub segments: Arc<Mutex<Vec<Arc<Segment>>>>,
    /// Shared cap across all downloads, then this download's own.
    pub limiter: Arc<crate::manager::RateLimiter>,
    pub own_limiter: Arc<crate::manager::RateLimiter>,
    pub health: Arc<Health>,
    pub headers: Vec<(String, String)>,
}

impl Job {
    /// Splits the largest remaining segment in half and hands the back half to an idle worker.
    /// This keeps every connection busy until the very end instead of waiting on one slow tail.
    fn steal(&self) -> Option<Arc<Segment>> {
        if !self.resumable {
            return None;
        }
        let mut segs = self.segments.lock();
        // A range abandoned by a throttled worker comes first: nobody else will finish it.
        if let Some(orphan) = segs.iter().find(|s| s.pos() < s.end() && s.claim()) {
            return Some(orphan.clone());
        }
        let victim = segs
            .iter()
            .filter(|s| s.end() != UNKNOWN_END)
            .max_by_key(|s| s.end().saturating_sub(s.pos()))?
            .clone();
        let (pos, end) = (victim.pos(), victim.end());
        let remaining = end.saturating_sub(pos);
        if remaining < MIN_STEAL * 2 {
            return None;
        }
        let mid = pos + remaining / 2;
        victim.end.store(mid, Ordering::Release);
        let seg = Segment::new(mid, end, mid);
        seg.claim();
        segs.push(seg.clone());
        Some(seg)
    }
}

type Workers = tokio::task::JoinSet<Result<(), DlError>>;

/// Starts a worker per unfinished segment, up to `max`; the rest are left unowned for workers
/// to pick up as they free up. Only call when none of the job's workers are running:
/// ownership left over from a cancelled run is simply overwritten.
pub fn start_workers(job: &Arc<Job>, set: &mut Workers, max: usize) -> usize {
    let pending: Vec<_> = job.segments.lock().iter().filter(|s| s.pos() < s.end()).cloned().collect();
    let n = pending.len().min(max.max(1));
    for (i, s) in pending.iter().enumerate() {
        s.owned.store(i < n, Ordering::Release);
    }
    job.health.workers.store(n, Ordering::Release);
    for seg in pending.into_iter().take(n) {
        set.spawn(worker(job.clone(), seg));
    }
    n
}

/// Runs the job to the end with `initial` connections, then every `ramp_every` tries one more,
/// up to `target`, as long as the server hasn't throttled for twice that long.
pub async fn drive(job: &Arc<Job>, initial: usize, target: usize, ramp_every: Duration) -> Result<(), DlError> {
    let mut failure: Option<DlError> = None;
    job.health.target.store(target, Ordering::Release);
    // Normally one pass. A throttled worker can retire just as the last one exits,
    // stranding a range; another pass picks it up.
    loop {
        let mut set = Workers::new();
        let throttled = job.health.throttled_at.load(Ordering::Acquire) != 0;
        let n = if throttled { job.health.peak.load(Ordering::Acquire).max(1) } else { initial };
        if start_workers(job, &mut set, n) == 0 {
            break;
        }
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + ramp_every, ramp_every);
        loop {
            tokio::select! {
                res = set.join_next() => {
                    let Some(res) = res else { break };
                    let res = res.unwrap_or_else(|e| Err(DlError::Fatal(format!("worker crashed: {e}"))));
                    if let Err(e) = res {
                        if failure.is_none() && !matches!(e, DlError::Cancelled) {
                            failure = Some(e);
                            job.token.cancel();
                        }
                    }
                }
                _ = tick.tick() => {
                    if !job.token.is_cancelled() {
                        ramp_up(job, &mut set, ramp_every * 2);
                    }
                }
                _ = job.health.nudge.notified() => {
                    while !job.token.is_cancelled() && grow(job, &mut set) {}
                }
            }
        }
        if failure.is_some() || job.token.is_cancelled() {
            break;
        }
    }
    match failure {
        Some(e) => Err(e),
        None if job.token.is_cancelled() => Err(DlError::Cancelled),
        None => Ok(()),
    }
}

fn ramp_up(job: &Arc<Job>, set: &mut Workers, quiet: Duration) {
    let h = &job.health;
    let last = h.throttled_at.load(Ordering::Acquire);
    if last != 0 && util::now_ms().saturating_sub(last) < quiet.as_millis() as u64 {
        return;
    }
    if h.retrying.load(Ordering::Acquire) > 0 {
        return;
    }
    grow(job, set);
}

/// One more connection if below target and there's a range big enough to split.
fn grow(job: &Arc<Job>, set: &mut Workers) -> bool {
    let h = &job.health;
    if h.workers.load(Ordering::Acquire) >= h.target.load(Ordering::Acquire) {
        return false;
    }
    let Some(seg) = job.steal() else { return false };
    h.workers.fetch_add(1, Ordering::AcqRel);
    set.spawn(worker(job.clone(), seg));
    true
}

fn over_target(job: &Job) -> bool {
    let target = job.health.target.load(Ordering::Acquire);
    target != 0 && job.health.workers.load(Ordering::Acquire) > target
}

async fn worker(job: Arc<Job>, mut seg: Arc<Segment>) -> Result<(), DlError> {
    let mut proven = false;
    loop {
        match fetch_segment(&job, &seg, proven).await? {
            Fetched::Done => proven = true,
            Fetched::Yielded => {
                seg.owned.store(false, Ordering::Release);
                return Ok(());
            }
        }
        if over_target(&job) && try_retire(&job) {
            return Ok(());
        }
        match job.steal() {
            Some(next) => seg = next,
            None => {
                job.health.workers.fetch_sub(1, Ordering::AcqRel);
                return Ok(());
            }
        }
    }
}

enum Fetched {
    Done,
    /// Server is throttling; this worker quit and left its range for the others.
    Yielded,
}

/// Retire one worker, but never the last one: someone has to finish the file.
fn try_retire(job: &Job) -> bool {
    let mut n = job.health.workers.load(Ordering::Acquire);
    while n > 1 {
        match job.health.workers.compare_exchange(n, n - 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(cur) => n = cur,
        }
    }
    false
}

/// `proven`: this worker already had a connection the server accepted. A 429 straight after
/// is usually the server still counting that old connection, so it waits once instead of quitting.
async fn fetch_segment(job: &Job, seg: &Segment, proven: bool) -> Result<Fetched, DlError> {
    let mut attempt = 0u32;
    let mut grace = proven;
    let mut net;
    loop {
        if job.token.is_cancelled() {
            return Err(DlError::Cancelled);
        }
        let pos = seg.pos();
        let end = seg.end();
        if pos >= end {
            return Ok(Fetched::Done);
        }
        let before = pos;
        let mut wait = None;
        let err = match fetch_once(job, seg, pos, end).await {
            Ok(()) => return Ok(Fetched::Done),
            Err(Attempt::Retry(msg, is_net)) => {
                net = is_net;
                msg
            }
            Err(Attempt::Throttled(msg, retry_after)) => {
                net = false;
                job.health.throttled_at.store(util::now_ms(), Ordering::Release);
                if std::mem::take(&mut grace) {
                    wait = Some(retry_after.unwrap_or(Duration::from_secs(1)));
                } else if try_retire(job) {
                    return Ok(Fetched::Yielded);
                } else {
                    wait = retry_after;
                }
                msg
            }
            Err(Attempt::Shed) => return Ok(Fetched::Yielded),
            Err(Attempt::Stop(e)) => return Err(e),
        };
        if seg.pos() > before {
            attempt = 0;
        }
        attempt += 1;
        if attempt > MAX_RETRIES {
            return Err(if net {
                DlError::Network(format!("connection lost: {err}"))
            } else {
                DlError::Fatal(format!("gave up after {MAX_RETRIES} retries: {err}"))
            });
        }
        let backoff = wait.unwrap_or_else(|| Duration::from_millis((500u64 << attempt.min(6)).min(30_000)));
        *job.health.last_error.lock() = Some(err);
        job.health.retrying.fetch_add(1, Ordering::AcqRel);
        let cancelled = tokio::select! {
            _ = tokio::time::sleep(backoff) => false,
            _ = job.token.cancelled() => true,
        };
        job.health.retrying.fetch_sub(1, Ordering::AcqRel);
        if cancelled {
            return Err(DlError::Cancelled);
        }
    }
}

enum Attempt {
    /// A passing failure; the flag says it was the connection itself rather than the server.
    Retry(String, bool),
    /// 429/503, with the server's Retry-After if it sent one.
    Throttled(String, Option<Duration>),
    /// The user lowered the connection count and this worker was retired.
    Shed,
    Stop(DlError),
}

async fn fetch_once(job: &Job, seg: &Segment, pos: u64, end: u64) -> Result<(), Attempt> {
    let mut req = with_headers(job.client.get(&job.url), &job.headers);
    if job.resumable {
        let range = if end == UNKNOWN_END { format!("bytes={pos}-") } else { format!("bytes={pos}-{}", end - 1) };
        req = req.header(RANGE, range);
    }
    let resp = tokio::select! {
        r = req.send() => r.map_err(|e| Attempt::Retry(root_cause(&e), true))?,
        _ = job.token.cancelled() => return Err(Attempt::Stop(DlError::Cancelled)),
    };
    let status = resp.status();
    if let Some(e) = login_needed(&resp) {
        return Err(Attempt::Stop(e));
    }
    if is_refused(status) {
        return Err(Attempt::Stop(DlError::LinkExpired(format!(
            "server refused the link ({status}) — it may have expired; paste a fresh URL to continue"
        ))));
    }
    if matches!(status.as_u16(), 429 | 503) {
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|s| Duration::from_secs(s.min(300)));
        return Err(Attempt::Throttled(format!("server is throttling ({status})"), retry_after));
    }
    if !status.is_success() {
        return Err(Attempt::Retry(format!("server returned {status}"), false));
    }
    if job.resumable && status != StatusCode::PARTIAL_CONTENT {
        if is_html(&resp) {
            return Err(Attempt::Stop(DlError::LinkExpired(
                "the link now opens a web page instead of the file — it may have expired".into(),
            )));
        }
        return Err(Attempt::Stop(DlError::Fatal("server stopped honouring byte ranges".into())));
    }

    struct Streaming<'a>(&'a AtomicUsize);
    impl Drop for Streaming<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let now = job.health.streaming.fetch_add(1, Ordering::AcqRel) + 1;
    job.health.peak.fetch_max(now, Ordering::AcqRel);
    let _streaming = Streaming(&job.health.streaming);
    let mut stream = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            n = stream.next() => n,
            _ = job.token.cancelled() => return Err(Attempt::Stop(DlError::Cancelled)),
        };
        match next {
            Some(Ok(bytes)) => {
                let pos = seg.pos();
                let end = seg.end();
                if pos >= end {
                    return Ok(());
                }
                let n = (bytes.len() as u64).min(end - pos) as usize;
                job.limiter.acquire(n as u64, &job.token).await;
                job.own_limiter.acquire(n as u64, &job.token).await;
                util::write_at(&job.file, &bytes[..n], pos)
                    .map_err(|e| Attempt::Stop(DlError::Fatal(format!("write failed: {e}"))))?;
                seg.pos.fetch_add(n as u64, Ordering::AcqRel);
                if n < bytes.len() {
                    return Ok(());
                }
                if over_target(job) && try_retire(job) {
                    return Err(Attempt::Shed);
                }
            }
            Some(Err(e)) => return Err(Attempt::Retry(root_cause(&e), true)),
            None => {
                let pos = seg.pos();
                if end == UNKNOWN_END {
                    seg.end.store(pos, Ordering::Release);
                    return Ok(());
                }
                return if pos >= seg.end() { Ok(()) } else { Err(Attempt::Retry("connection closed early".into(), true)) };
            }
        }
    }
}

/// Initial layout: `n` equal ranges. Work stealing rebalances them later.
pub fn plan_segments(size: Option<u64>, resumable: bool, connections: u32) -> Vec<Arc<Segment>> {
    match size {
        Some(size) if resumable && size > MIN_STEAL => {
            let n = (connections.max(1) as u64).min(size / MIN_STEAL).max(1);
            let chunk = size / n;
            (0..n)
                .map(|i| {
                    let start = i * chunk;
                    let end = if i == n - 1 { size } else { start + chunk };
                    Segment::new(start, end, start)
                })
                .collect()
        }
        Some(size) => vec![Segment::new(0, size, 0)],
        None => vec![Segment::new(0, UNKNOWN_END, 0)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_covers_whole_file() {
        let size = 100 * 1024 * 1024 + 7;
        let segs = plan_segments(Some(size), true, 8);
        assert_eq!(segs.len(), 8);
        assert_eq!(segs[0].start, 0);
        assert_eq!(segs.last().unwrap().end(), size);
        for w in segs.windows(2) {
            assert_eq!(w[0].end(), w[1].start);
        }
    }

    #[test]
    fn small_or_non_resumable_is_single_segment() {
        assert_eq!(plan_segments(Some(1000), true, 8).len(), 1);
        assert_eq!(plan_segments(Some(1 << 30), false, 8).len(), 1);
        assert_eq!(plan_segments(None, true, 8)[0].end(), UNKNOWN_END);
    }

    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Minimal range-capable HTTP server. The back half of the file is served slowly so
    /// fast workers finish early and must steal; every third connection drops mid-body.
    async fn serve(data: Arc<Vec<u8>>, max_conns: Option<usize>) -> std::net::SocketAddr {
        serve_with(data, max_conns, None).await
    }

    /// `expired`: once set, requests for `?t=old` get 403, like a signed CDN link timing out.
    async fn serve_with(data: Arc<Vec<u8>>, max_conns: Option<usize>, expired: Option<Arc<std::sync::atomic::AtomicBool>>) -> std::net::SocketAddr {
        let limit = Arc::new(AtomicUsize::new(max_conns.unwrap_or(usize::MAX)));
        serve_full(data, limit, max_conns.is_none(), false, expired).await
    }

    /// `limit` can change while serving; `slow` paces the whole body, not just the back half.
    async fn serve_full(
        data: Arc<Vec<u8>>,
        limit: Arc<AtomicUsize>,
        flaky: bool,
        slow: bool,
        expired: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let conns = Arc::new(AtomicUsize::new(0));
        let live = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let data = data.clone();
                let n = conns.fetch_add(1, Ordering::SeqCst);
                let live = live.clone();
                let expired = expired.clone();
                let limit = limit.clone();
                tokio::spawn(async move {
                    struct Live(Arc<AtomicUsize>);
                    impl Drop for Live {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    let now_live = live.fetch_add(1, Ordering::SeqCst) + 1;
                    let _guard = Live(live.clone());
                    let mut req = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        let k = sock.read(&mut buf).await.unwrap();
                        if k == 0 {
                            return;
                        }
                        req.extend_from_slice(&buf[..k]);
                    }
                    let req = String::from_utf8_lossy(&req).to_lowercase();
                    if expired.as_ref().is_some_and(|e| e.load(Ordering::SeqCst)) && req.contains("t=old") {
                        let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    }
                    let len = data.len() as u64;
                    let range = req.lines().find_map(|l| l.strip_prefix("range: bytes=")).map(|r| {
                        let (a, b) = r.trim().split_once('-').unwrap();
                        let a: u64 = a.parse().unwrap();
                        let b: u64 = if b.is_empty() { len - 1 } else { b.parse().unwrap() };
                        (a, b.min(len - 1))
                    });
                    let (a, b) = range.unwrap_or((0, len - 1));
                    if now_live > limit.load(Ordering::SeqCst) && b > a {
                        let _ = sock
                            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    let head = match range {
                        Some(_) => format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{len}\r\nContent-Length: {}\r\nContent-Disposition: attachment; filename=\"file.bin\"\r\nConnection: close\r\n\r\n",
                            b - a + 1
                        ),
                        None => format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"),
                    };
                    sock.write_all(head.as_bytes()).await.unwrap();
                    let body = &data[a as usize..=b as usize];
                    let flaky = flaky && n % 3 == 2 && body.len() > 1 << 20;
                    for (i, chunk) in body.chunks(64 * 1024).enumerate() {
                        if flaky && i == 8 {
                            return;
                        }
                        if sock.write_all(chunk).await.is_err() {
                            return;
                        }
                        if slow || a + (i as u64) * 65536 >= len / 2 {
                            tokio::time::sleep(Duration::from_millis(4)).await;
                        }
                    }
                });
            }
        });
        addr
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn end_to_end_single_file_with_drops_and_stealing() {
        let size = 24 * 1024 * 1024;
        let data: Arc<Vec<u8>> = Arc::new((0..size as u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect());
        let addr = serve(data.clone(), None).await;
        let url = format!("http://{addr}/some/path");
        let client = Client::new();

        let p = probe(&client, &url, &[]).await.unwrap();
        assert_eq!(p.size, Some(size));
        assert!(p.resumable);
        assert_eq!(p.file_name, "file.bin");

        let dir = std::env::temp_dir().join(format!("haul-test-{}", util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file.bin.part");
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        fs4::FileExt::allocate(&file, size).unwrap();
        file.set_len(size).unwrap();

        let segments = Arc::new(Mutex::new(plan_segments(Some(size), true, 4)));
        let job = Arc::new(Job {
            client,
            url,
            file: Arc::new(file),
            token: CancellationToken::new(),
            resumable: true,
            segments: segments.clone(),
            limiter: Arc::new(crate::manager::RateLimiter::new(0)),
            own_limiter: Arc::new(crate::manager::RateLimiter::new(0)),
            health: Default::default(),
            headers: vec![],
        });
        let mut set = tokio::task::JoinSet::new();
        assert_eq!(start_workers(&job, &mut set, usize::MAX), 4);
        while let Some(r) = set.join_next().await {
            r.unwrap().unwrap();
        }

        let segs = segments.lock();
        assert!(segs.len() > 4, "expected work stealing to add segments, got {}", segs.len());
        assert_eq!(segs.iter().map(|s| s.done_bytes()).sum::<u64>(), size);
        drop(segs);
        let on_disk = std::fs::read(&path).unwrap();
        assert_eq!(on_disk.len() as u64, size, "file must never grow past its preallocated size");
        assert!(on_disk == *data, "downloaded bytes differ from the source");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn throttled_server_sheds_connections_instead_of_failing() {
        let size = 16 * 1024 * 1024;
        let data: Arc<Vec<u8>> = Arc::new((0..size as u32).map(|i| (i.wrapping_mul(40503) >> 7) as u8).collect());
        let addr = serve(data.clone(), Some(2)).await;
        let dir = std::env::temp_dir().join(format!("haul-throttle-{}", util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.part");
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        file.set_len(size).unwrap();
        let segments = Arc::new(Mutex::new(plan_segments(Some(size), true, 8)));
        let job = Arc::new(Job {
            client: Client::new(),
            url: format!("http://{addr}/t"),
            file: Arc::new(file),
            token: CancellationToken::new(),
            resumable: true,
            segments: segments.clone(),
            limiter: Arc::new(crate::manager::RateLimiter::new(0)),
            own_limiter: Arc::new(crate::manager::RateLimiter::new(0)),
            health: Default::default(),
            headers: vec![],
        });
        // Mirror the manager: re-run until every range is done.
        let started = std::time::Instant::now();
        while segments.lock().iter().any(|s| s.pos() < s.end()) {
            let mut set = tokio::task::JoinSet::new();
            start_workers(&job, &mut set, usize::MAX);
            while let Some(r) = set.join_next().await {
                r.unwrap().unwrap();
            }
            assert!(started.elapsed() < Duration::from_secs(60), "took too long");
        }
        assert!(std::fs::read(&path).unwrap() == *data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn connections_come_back_after_throttling_stops() {
        let size = 32 * 1024 * 1024;
        let data: Arc<Vec<u8>> = Arc::new((0..size as u32).map(|i| (i.wrapping_mul(7919) >> 5) as u8).collect());
        let limit = Arc::new(AtomicUsize::new(2));
        let addr = serve_full(data.clone(), limit.clone(), false, true, None).await;
        let dir = std::env::temp_dir().join(format!("haul-ramp-{}", util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("r.part");
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        file.set_len(size).unwrap();
        let job = Arc::new(Job {
            client: Client::new(),
            url: format!("http://{addr}/r"),
            file: Arc::new(file),
            token: CancellationToken::new(),
            resumable: true,
            segments: Arc::new(Mutex::new(plan_segments(Some(size), true, 8))),
            limiter: Arc::new(crate::manager::RateLimiter::new(0)),
            own_limiter: Arc::new(crate::manager::RateLimiter::new(0)),
            health: Default::default(),
            headers: vec![],
        });
        let (h, lim) = (job.health.clone(), limit.clone());
        let watcher = tokio::spawn(async move {
            let (mut low, mut high_after) = (usize::MAX, 0);
            for i in 0..400 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let w = h.workers.load(Ordering::Acquire);
                if i == 30 {
                    lim.store(usize::MAX, Ordering::SeqCst);
                }
                if i < 30 && w > 0 {
                    low = low.min(w);
                } else if i >= 30 {
                    high_after = high_after.max(w);
                }
            }
            (low, high_after)
        });
        drive(&job, 8, 8, Duration::from_millis(100)).await.unwrap();
        let (low, high_after) = watcher.await.unwrap();
        println!("throttled down to {low}, ramped back up to {high_after}");
        assert!(low <= 2, "should shed to the server's limit, got {low}");
        assert!(high_after > 2, "should add connections back once throttling stops");
        assert!(job.health.peak.load(Ordering::Acquire) > 2);
        assert!(std::fs::read(&path).unwrap() == *data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn connection_count_changes_mid_download() {
        let size = 32 * 1024 * 1024;
        let data: Arc<Vec<u8>> = Arc::new((0..size as u32).map(|i| (i.wrapping_mul(31) >> 3) as u8).collect());
        let addr = serve_full(data.clone(), Arc::new(AtomicUsize::new(usize::MAX)), false, true, None).await;
        let dir = std::env::temp_dir().join(format!("haul-target-{}", util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.part");
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        file.set_len(size).unwrap();
        let job = Arc::new(Job {
            client: Client::new(),
            url: format!("http://{addr}/t"),
            file: Arc::new(file),
            token: CancellationToken::new(),
            resumable: true,
            segments: Arc::new(Mutex::new(plan_segments(Some(size), true, 6))),
            limiter: Arc::new(crate::manager::RateLimiter::new(0)),
            // Slow enough to still be running when the count goes back up.
            own_limiter: Arc::new(crate::manager::RateLimiter::new(8 * 1024 * 1024)),
            health: Default::default(),
            headers: vec![],
        });
        let h = job.health.clone();
        let watcher = tokio::spawn(async move {
            let (mut low, mut high) = (usize::MAX, 0);
            for i in 0..300 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let w = h.workers.load(Ordering::Acquire);
                match i {
                    20 => h.target.store(2, Ordering::Release),
                    100 => {
                        h.target.store(6, Ordering::Release);
                        h.nudge.notify_one();
                    }
                    60..=99 if w > 0 => low = low.min(w),
                    130.. => high = high.max(w),
                    _ => {}
                }
            }
            (low, high)
        });
        // A ramp interval far longer than the test: only the nudge can add connections back.
        drive(&job, 6, 6, Duration::from_secs(600)).await.unwrap();
        let (low, high) = watcher.await.unwrap();
        println!("lowered to {low}, raised back to {high}");
        assert!(low <= 2, "should drop to 2 connections, got {low}");
        assert!(high > 2, "should add connections straight away when raised, got {high}");
        assert!(std::fs::read(&path).unwrap() == *data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn realm_from_challenge() {
        assert_eq!(realm_of(r#"Basic realm="Members area", charset="UTF-8""#).as_deref(), Some("Members area"));
        assert_eq!(realm_of("Basic realm=files").as_deref(), Some("files"));
        assert_eq!(realm_of("Basic"), None);
    }

    /// Measures what a download really costs on disk. Run with:
    /// cargo test --release peak_disk -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore]
    async fn peak_disk_usage_is_file_size_not_double() {
        use std::os::unix::fs::MetadataExt;
        let size: u64 = 1024 * 1024 * 1024;
        let data: Arc<Vec<u8>> = Arc::new((0..size as u32).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect());
        let addr = serve(data.clone(), None).await;
        let dir = std::env::var("PEAK_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir()).join(format!("haul-peak-{}", util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();

        // Sum of blocks actually allocated by everything in the folder (temp files included).
        let allocated = {
            let dir = dir.clone();
            move || -> u64 {
                std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()?.metadata().ok()).map(|m| m.blocks() * 512).sum()
            }
        };
        let free_before = fs4::available_space(&dir).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sampler = {
            let (stop, allocated, dir) = (stop.clone(), allocated.clone(), dir.clone());
            std::thread::spawn(move || {
                let (mut peak_alloc, mut min_free, mut max_files) = (0u64, u64::MAX, 0usize);
                while !stop.load(Ordering::Relaxed) {
                    peak_alloc = peak_alloc.max(allocated());
                    min_free = min_free.min(fs4::available_space(&dir).unwrap());
                    max_files = max_files.max(std::fs::read_dir(&dir).unwrap().count());
                    std::thread::sleep(Duration::from_millis(20));
                }
                (peak_alloc, min_free, max_files)
            })
        };

        assert!(fs4::available_space(&dir).unwrap() >= size);
        let part = dir.join("big.bin.part");
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&part).unwrap();
        fs4::FileExt::allocate(&file, size).unwrap();
        file.set_len(size).unwrap();
        let after_prealloc = allocated();

        let segments = Arc::new(Mutex::new(plan_segments(Some(size), true, 8)));
        let file = Arc::new(file);
        let job = Arc::new(Job {
            client: Client::new(),
            url: format!("http://{addr}/big.bin"),
            file: file.clone(),
            token: CancellationToken::new(),
            resumable: true,
            segments: segments.clone(),
            limiter: Arc::new(crate::manager::RateLimiter::new(0)),
            own_limiter: Arc::new(crate::manager::RateLimiter::new(0)),
            health: Default::default(),
            headers: vec![],
        });
        let t = std::time::Instant::now();
        while segments.lock().iter().any(|s| s.pos() < s.end()) {
            let mut set = tokio::task::JoinSet::new();
            start_workers(&job, &mut set, usize::MAX);
            while let Some(r) = set.join_next().await {
                r.unwrap().unwrap();
            }
        }
        file.sync_all().unwrap();
        drop(job);
        drop(file);
        let done = dir.join("big.bin");
        std::fs::rename(&part, &done).unwrap();
        let elapsed = t.elapsed();
        std::thread::sleep(Duration::from_millis(100));
        stop.store(true, Ordering::Relaxed);
        let (peak_alloc, min_free, max_files) = sampler.join().unwrap();
        let final_alloc = allocated();

        let mb = |b: u64| b as f64 / 1048576.0;
        println!("file size               {:>9.1} MB", mb(size));
        println!("allocated after prealloc {:>8.1} MB", mb(after_prealloc));
        println!("peak allocated in folder {:>8.1} MB  ({:.3}x file size)", mb(peak_alloc), peak_alloc as f64 / size as f64);
        println!("final allocated         {:>9.1} MB", mb(final_alloc));
        println!("max files in folder      {max_files}");
        println!("free space drop (peak)  {:>9.1} MB  (noisy: other apps share the disk)", mb(free_before.saturating_sub(min_free)));
        println!("download time            {:.1}s over loopback", elapsed.as_secs_f64());

        assert!(std::fs::read(&done).unwrap() == *data, "content mismatch");
        assert!(peak_alloc <= size + 16 * 1024 * 1024, "peak {} exceeds file size", peak_alloc);
        assert!(max_files <= 1, "a temp/chunk file appeared");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn expired_link_resumes_from_a_fresh_url() {
        let size: u64 = 24 * 1024 * 1024;
        let data: Arc<Vec<u8>> = Arc::new((0..size as u32).map(|i| (i.wrapping_mul(97) ^ (i >> 9)) as u8).collect());
        let expired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let addr = serve_with(data.clone(), None, Some(expired.clone())).await;
        let dir = std::env::temp_dir().join(format!("haul-expire-{}", util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.part");
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        file.set_len(size).unwrap();
        let file = Arc::new(file);
        let segments = Arc::new(Mutex::new(plan_segments(Some(size), true, 4)));
        let job = |url: String| {
            Arc::new(Job {
                client: Client::new(),
                url,
                file: file.clone(),
                token: CancellationToken::new(),
                resumable: true,
                segments: segments.clone(),
                limiter: Arc::new(crate::manager::RateLimiter::new(0)),
                own_limiter: Arc::new(crate::manager::RateLimiter::new(0)),
                health: Default::default(),
                headers: vec![],
            })
        };
        let run = |job: Arc<Job>| async move {
            let mut set = tokio::task::JoinSet::new();
            start_workers(&job, &mut set, usize::MAX);
            let mut err = None;
            while let Some(r) = set.join_next().await {
                if let Err(e) = r.unwrap() {
                    if err.is_none() && !matches!(e, DlError::Cancelled) {
                        err = Some(e);
                        job.token.cancel();
                    }
                }
            }
            err
        };

        // The old link dies 150ms in, while the slow back half is still downloading.
        let flag = expired.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            flag.store(true, Ordering::SeqCst);
        });
        let err = run(job(format!("http://{addr}/f?t=old"))).await;
        let done_before: u64 = segments.lock().iter().map(|s| s.done_bytes()).sum();
        assert!(matches!(err, Some(DlError::LinkExpired(_))), "expected LinkExpired, got {err:?}");
        assert!(done_before > 0 && done_before < size, "should stop part-way, got {done_before}");

        let err = run(job(format!("http://{addr}/f?t=new"))).await;
        assert!(err.is_none(), "fresh link failed: {err:?}");
        assert_eq!(segments.lock().iter().map(|s| s.done_bytes()).sum::<u64>(), size);
        assert!(std::fs::read(&path).unwrap() == *data, "resumed file differs from source");
        println!("old link stopped at {:.1} MB of {:.0} MB; new link finished the rest", done_before as f64 / 1048576.0, size as f64 / 1048576.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sample_check_tells_same_file_from_lookalike() {
        let size = 4 * 1024 * 1024usize;
        let data: Arc<Vec<u8>> = Arc::new((0..size as u32).map(|i| (i.wrapping_mul(31) >> 3) as u8).collect());
        let mut other = (*data).clone();
        other[2 * 1024 * 1024 + 100] ^= 0xff; // same size, one byte different
        let same = serve(data.clone(), None).await;
        let lookalike = serve(Arc::new(other), None).await;

        let path = std::env::temp_dir().join(format!("haul-sample-{}", util::now_ms()));
        std::fs::write(&path, &*data).unwrap();
        let client = Client::new();
        let (off, len) = (2 * 1024 * 1024, 64 * 1024);
        assert!(sample_matches(&client, &format!("http://{same}/x"), &[], &path, off, len).await.unwrap());
        assert!(!sample_matches(&client, &format!("http://{lookalike}/x"), &[], &path, off, len).await.unwrap());
        let _ = std::fs::remove_file(&path);
    }
}
