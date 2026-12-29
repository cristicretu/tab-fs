use crate::types::{
    A11ySnapshot, BrowserCapabilities, BrowserInfo, BrowserKind, ConsoleEntry, CtlResult,
    ImageFormat, NetworkEntry, TabStateJson, TimelineClickEvent, TimelineCueEvent,
    TimelineKeyEvent, TimelineShortcutEvent, VideoStatusJson, ViewportSpec, make_network_slug,
    make_tab_slug, unix_now_ms,
};
use crate::video::{ActiveRecording, ActiveTimeline};
use dashmap::DashMap;
use nfsserve::nfs::nfstime3;
use parking_lot::RwLock;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

const MAX_CONSOLE_BYTES: usize = 4 * 1024 * 1024;
const MAX_NETWORK_ENTRIES: usize = 500;

pub fn unix_now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// Monotonic strictly-increasing NFSv3 timestamp generator.
/// Guarantees macOS NFS UBC (`noac`) ALWAYS sees a distinct `(seconds, nseconds)` on every
/// refresh or mutation so stale pages are never served even when file size happens to match.
pub struct MonotonicClock {
    last_ns: AtomicU64,
}

impl MonotonicClock {
    pub fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        Self {
            last_ns: AtomicU64::new(now),
        }
    }

    pub fn next(&self) -> nfstime3 {
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let mut cur = self.last_ns.load(Ordering::Relaxed);
        loop {
            let next = wall.max(cur.saturating_add(1));
            match self
                .last_ns
                .compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::Relaxed)
            {
                Ok(_) => {
                    return nfstime3 {
                        seconds: (next / 1_000_000_000) as u32,
                        nseconds: (next % 1_000_000_000) as u32,
                    };
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct CachedBytes {
    pub bytes: Arc<Vec<u8>>,
    pub mtime: nfstime3,
    pub captured_at: Instant,
    pub mutation_gen: u64,
}

#[derive(Debug, Clone)]
pub struct ScreencastFrame {
    pub bytes: Arc<Vec<u8>>,
    pub format: ImageFormat,
    pub received_at: Instant,
    /// Chromium compositor frame timestamp in Unix seconds (from `metadata.timestamp`).
    pub compositor_ts_s: f64,
    pub seq: u64,
}

pub struct LogBuffer {
    pub bytes: Vec<u8>,
    pub count: usize,
    pub mtime: nfstime3,
}

impl LogBuffer {
    pub fn new(mtime: nfstime3) -> Self {
        Self {
            bytes: Vec::new(),
            count: 0,
            mtime,
        }
    }

    pub fn push_line(&mut self, line: &str, mtime: nfstime3) {
        self.bytes.extend_from_slice(line.as_bytes());
        self.count += 1;
        if self.bytes.len() > MAX_CONSOLE_BYTES {
            let excess = self.bytes.len() - MAX_CONSOLE_BYTES;
            // Trim to next newline so lines stay well-formed
            let cut = self.bytes[excess..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|p| excess + p + 1)
                .unwrap_or(excess);
            self.bytes.drain(0..cut);
        }
        self.mtime = mtime;
    }
}

pub struct NetworkStore {
    pub order: VecDeque<String>, // request_id in insertion order
    pub by_id: HashMap<String, NetworkEntry>,
    pub by_slug: HashMap<String, String>, // slug -> request_id
    pub summary_tsv: Vec<u8>,
    pub summary_dirty: bool,
    pub next_seq: u64,
    pub mtime: nfstime3,
}

impl NetworkStore {
    pub fn new(mtime: nfstime3) -> Self {
        Self {
            order: VecDeque::new(),
            by_id: HashMap::new(),
            by_slug: HashMap::new(),
            summary_tsv: b"seq\tstatus\tmethod\tduration_ms\tsize\tmime\turl\n".to_vec(),
            summary_dirty: false,
            next_seq: 1,
            mtime,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_request(
        &mut self,
        request_id: String,
        method: String,
        url: String,
        resource_type: String,
        request_headers: BTreeMap<String, String>,
        post_data: Option<String>,
        mtime: nfstime3,
    ) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let slug = make_network_slug(seq, &method, &url);

        if let Some(old) = self.by_id.remove(&request_id) {
            self.by_slug.remove(&old.slug);
        } else {
            self.order.push_back(request_id.clone());
        }

        let entry = NetworkEntry {
            seq,
            request_id: request_id.clone(),
            slug: slug.clone(),
            method,
            url,
            resource_type,
            status: None,
            status_text: String::new(),
            mime_type: String::new(),
            started_ms: unix_now_ms(),
            duration_ms: None,
            encoded_bytes: 0,
            failed: false,
            error_text: None,
            request_headers,
            response_headers: BTreeMap::new(),
            post_data,
            cached_body: None,
        };
        self.by_slug.insert(slug, request_id.clone());
        self.by_id.insert(request_id, entry);

        while self.order.len() > MAX_NETWORK_ENTRIES {
            if let Some(evict_id) = self.order.pop_front()
                && let Some(evicted) = self.by_id.remove(&evict_id)
            {
                self.by_slug.remove(&evicted.slug);
            }
        }
        self.summary_dirty = true;
        self.mtime = mtime;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_response(
        &mut self,
        request_id: &str,
        status: u16,
        status_text: String,
        mime_type: String,
        response_headers: BTreeMap<String, String>,
        encoded_bytes: u64,
        mtime: nfstime3,
    ) {
        if let Some(entry) = self.by_id.get_mut(request_id) {
            entry.status = Some(status);
            entry.status_text = status_text;
            if !mime_type.is_empty() {
                entry.mime_type = mime_type;
            }
            if !response_headers.is_empty() {
                entry.response_headers = response_headers;
            }
            if encoded_bytes > 0 {
                entry.encoded_bytes = encoded_bytes;
            }
            let now = unix_now_ms();
            entry.duration_ms = Some(now.saturating_sub(entry.started_ms));
            self.summary_dirty = true;
            self.mtime = mtime;
        }
    }

    pub fn record_finished(&mut self, request_id: &str, encoded_bytes: u64, mtime: nfstime3) {
        if let Some(entry) = self.by_id.get_mut(request_id) {
            if encoded_bytes > 0 {
                entry.encoded_bytes = encoded_bytes;
            }
            let now = unix_now_ms();
            entry.duration_ms = Some(now.saturating_sub(entry.started_ms));
            self.summary_dirty = true;
            self.mtime = mtime;
        }
    }

    pub fn record_failed(&mut self, request_id: &str, error_text: String, mtime: nfstime3) {
        if let Some(entry) = self.by_id.get_mut(request_id) {
            entry.failed = true;
            entry.error_text = Some(error_text);
            let now = unix_now_ms();
            entry.duration_ms = Some(now.saturating_sub(entry.started_ms));
            self.summary_dirty = true;
            self.mtime = mtime;
        }
    }

    pub fn set_body(&mut self, request_id: &str, body: Vec<u8>) {
        if let Some(entry) = self.by_id.get_mut(request_id) {
            entry.cached_body = Some(body);
        }
    }

    /// Lazily rebuilds `summary_tsv` only when mutated since last read (O(1) event ingestion).
    pub fn ensure_summary(&mut self) -> &[u8] {
        if self.summary_dirty {
            self.rebuild_summary();
            self.summary_dirty = false;
        }
        &self.summary_tsv
    }

    fn rebuild_summary(&mut self) {
        let mut out = String::with_capacity(self.order.len() * 84 + 64);
        out.push_str("seq\tstatus\tmethod\tduration_ms\tsize\tmime\turl\n");
        for id in &self.order {
            if let Some(entry) = self.by_id.get(id) {
                out.push_str(&entry.summary_tsv_line());
            }
        }
        self.summary_tsv = out.into_bytes();
    }
}

#[derive(Debug, Clone)]
pub struct PendingCtlDiff {
    pub base_result: CtlResult,
    pub prev_a11y: A11ySnapshot,
    pub mutation_gen: u64,
}

pub struct TabEntry {
    pub global_id: String,
    pub browser_id: String,
    pub browser_kind: BrowserKind,
    pub target_id: String,
    pub tab_index: u64,
    pub slug: RwLock<String>,
    pub url: RwLock<String>,
    pub title: RwLock<String>,
    pub loading: AtomicBool,
    pub crashed: AtomicBool,
    pub mutation_gen: AtomicU64,
    pub last_mutation_at: RwLock<Instant>,
    pub last_mutation_unix_s: RwLock<f64>,
    pub last_mutation_sc_seq: AtomicU64,
    pub meta_mtime: RwLock<nfstime3>,

    // Cached viewport geometry (updated on a11y / layout metrics to avoid extra CDP RTT on screenshots)
    pub viewport: RwLock<Option<(f64, f64, f64)>>, // (width, height, dpr)
    /// Persistent viewport override set via `ctl` (`viewport W H [dpr] [mobile]`).
    pub viewport_override: RwLock<Option<ViewportSpec>>,
    /// Serializes temporary Emulation.setDeviceMetricsOverride calls for custom-size screenshots.
    pub emulation_lock: tokio::sync::Mutex<()>,

    // Live push-streamed buffers (<0.2ms reads)
    pub console: RwLock<LogBuffer>,
    pub errors: RwLock<LogBuffer>,
    pub network: RwLock<NetworkStore>,

    // Screencast compositor ring buffer (latest frame)
    pub screencast_frame: RwLock<Option<ScreencastFrame>>,
    pub screencast_count: AtomicU64,
    pub screencast_notify: Notify,

    // Video recording state (`record start` / `record stop` -> `video.mp4`, `video.json`, `video-timeline.json`, `video.vtt`)
    pub recording: tokio::sync::Mutex<Option<ActiveRecording>>,
    pub active_timeline: RwLock<Option<Arc<ActiveTimeline>>>,
    pub video_mp4: RwLock<CachedBytes>,
    pub video_timeline: RwLock<CachedBytes>,
    pub video_vtt: RwLock<CachedBytes>,
    pub video_status: RwLock<VideoStatusJson>,
    /// Opt-in visual cursor + click-ripple overlay state while recording with `cursor`.
    pub cursor_enabled: AtomicBool,
    pub cursor_pos: RwLock<Option<(f64, f64)>>,
    pub overlay_script_id: RwLock<Option<String>>,
    pub user_init_script_id: RwLock<Option<String>>,

    // Per-file coherent getattr->read snapshot caches (keyed by filename)
    pub snapshots: DashMap<String, CachedBytes>,
    pub last_a11y: RwLock<Option<A11ySnapshot>>,
    pub last_a11y_gen: AtomicU64,

    // Control & eval channels
    pub ctl_lock: tokio::sync::Mutex<()>,
    pub last_result: RwLock<CachedBytes>,
    pub pending_ctl_diff: RwLock<Option<PendingCtlDiff>>,
    pub eval_result: RwLock<CachedBytes>,
    pub eval_staging: RwLock<Vec<u8>>,
    pub eval_dirty: AtomicBool,
}

impl TabEntry {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        global_id: String,
        browser_id: String,
        browser_kind: BrowserKind,
        target_id: String,
        tab_index: u64,
        url: String,
        title: String,
        clock: &MonotonicClock,
    ) -> Self {
        let now = clock.next();
        let slug = make_tab_slug(tab_index, &url, &title);
        let init_result = CachedBytes {
            bytes: Arc::new(b"{}\n".to_vec()),
            mtime: now,
            captured_at: Instant::now(),
            mutation_gen: 0,
        };
        let init_eval = CachedBytes {
            bytes: Arc::new(Vec::new()),
            mtime: now,
            captured_at: Instant::now(),
            mutation_gen: 0,
        };
        let init_video = CachedBytes {
            bytes: Arc::new(Vec::new()),
            mtime: now,
            captured_at: Instant::now(),
            mutation_gen: 0,
        };
        let init_timeline = CachedBytes {
            bytes: Arc::new(b"{}\n".to_vec()),
            mtime: now,
            captured_at: Instant::now(),
            mutation_gen: 0,
        };
        let init_vtt = CachedBytes {
            bytes: Arc::new(Vec::new()),
            mtime: now,
            captured_at: Instant::now(),
            mutation_gen: 0,
        };
        Self {
            global_id,
            browser_id,
            browser_kind,
            target_id,
            tab_index,
            slug: RwLock::new(slug),
            url: RwLock::new(url),
            title: RwLock::new(title),
            loading: AtomicBool::new(false),
            crashed: AtomicBool::new(false),
            mutation_gen: AtomicU64::new(1),
            last_mutation_at: RwLock::new(Instant::now()),
            last_mutation_unix_s: RwLock::new(unix_now_s()),
            last_mutation_sc_seq: AtomicU64::new(0),
            meta_mtime: RwLock::new(now),
            viewport: RwLock::new(None),
            viewport_override: RwLock::new(None),
            emulation_lock: tokio::sync::Mutex::new(()),
            console: RwLock::new(LogBuffer::new(now)),
            errors: RwLock::new(LogBuffer::new(now)),
            network: RwLock::new(NetworkStore::new(now)),
            screencast_frame: RwLock::new(None),
            screencast_count: AtomicU64::new(0),
            screencast_notify: Notify::new(),
            recording: tokio::sync::Mutex::new(None),
            active_timeline: RwLock::new(None),
            video_mp4: RwLock::new(init_video),
            video_timeline: RwLock::new(init_timeline),
            video_vtt: RwLock::new(init_vtt),
            video_status: RwLock::new(VideoStatusJson::default()),
            cursor_enabled: AtomicBool::new(false),
            cursor_pos: RwLock::new(None),
            overlay_script_id: RwLock::new(None),
            user_init_script_id: RwLock::new(None),
            snapshots: DashMap::new(),
            last_a11y: RwLock::new(None),
            last_a11y_gen: AtomicU64::new(0),
            ctl_lock: tokio::sync::Mutex::new(()),
            last_result: RwLock::new(init_result),
            pending_ctl_diff: RwLock::new(None),
            eval_result: RwLock::new(init_eval),
            eval_staging: RwLock::new(Vec::new()),
            eval_dirty: AtomicBool::new(false),
        }
    }

    pub fn bump_mutation(&self, clock: &MonotonicClock) -> u64 {
        let g = self.mutation_gen.fetch_add(1, Ordering::SeqCst) + 1;
        *self.last_mutation_at.write() = Instant::now();
        *self.last_mutation_unix_s.write() = unix_now_s();
        self.last_mutation_sc_seq
            .store(self.screencast_count.load(Ordering::SeqCst), Ordering::SeqCst);
        *self.meta_mtime.write() = clock.next();
        self.snapshots.clear();
        g
    }

    /// Bumps mutation generation & clears NFS snapshots while preserving the exact
    /// pre-command `(unix_s, sc_seq)` watermark so a GPU-compositor screencast frame
    /// rendered and pushed *after* the command's input fired can be served in <0.3 ms.
    pub fn bump_mutation_with_watermark(
        &self,
        clock: &MonotonicClock,
        input_unix_s: f64,
        sc_seq_before: u64,
    ) -> u64 {
        let g = self.mutation_gen.fetch_add(1, Ordering::SeqCst) + 1;
        *self.last_mutation_at.write() = Instant::now();
        *self.last_mutation_unix_s.write() = input_unix_s;
        self.last_mutation_sc_seq.store(sc_seq_before, Ordering::SeqCst);
        *self.meta_mtime.write() = clock.next();
        self.snapshots.clear();
        g
    }

    pub fn update_url_title(&self, url: Option<String>, title: Option<String>, clock: &MonotonicClock) {
        let mut changed = false;
        if let Some(u) = url {
            let mut cur = self.url.write();
            if *cur != u {
                *cur = u;
                changed = true;
            }
        }
        if let Some(t) = title {
            let mut cur = self.title.write();
            if *cur != t {
                *cur = t;
                changed = true;
            }
        }
        if changed {
            let u = self.url.read().clone();
            let t = self.title.read().clone();
            *self.slug.write() = make_tab_slug(self.tab_index, &u, &t);
            self.bump_mutation(clock);
        }
    }

    pub fn push_console(&self, entry: ConsoleEntry, is_error: bool, clock: &MonotonicClock) {
        let line = entry.format_line();
        let ts = clock.next();
        self.console.write().push_line(&line, ts);
        if is_error {
            let ts2 = clock.next();
            self.errors.write().push_line(&line, ts2);
        }
    }

    pub fn push_screencast_frame(&self, bytes: Vec<u8>, format: ImageFormat, compositor_ts_s: f64) {
        let seq = self.screencast_count.fetch_add(1, Ordering::SeqCst) + 1;
        *self.screencast_frame.write() = Some(ScreencastFrame {
            bytes: Arc::new(bytes),
            format,
            received_at: Instant::now(),
            compositor_ts_s,
            seq,
        });
        // Invalidate stale screenshot snapshots so next getattr sees the fresh compositor frame,
        // while keeping entries materialized <120ms ago coherent across in-flight GETATTR -> READ chunks.
        self.snapshots.retain(|k, v| {
            !k.starts_with("screenshot") || v.captured_at.elapsed() < Duration::from_millis(120)
        });
        self.screencast_notify.notify_waiters();
    }

    pub fn get_fresh_snapshot(&self, key: &str, max_age: Duration) -> Option<CachedBytes> {
        let cur_gen = self.mutation_gen.load(Ordering::SeqCst);
        let entry = self.snapshots.get(key)?;
        if entry.mutation_gen == cur_gen && entry.captured_at.elapsed() <= max_age {
            return Some(entry.clone());
        }
        None
    }

    pub fn put_snapshot(
        &self,
        key: impl Into<String>,
        bytes: Vec<u8>,
        clock: &MonotonicClock,
    ) -> CachedBytes {
        let cached = CachedBytes {
            bytes: Arc::new(bytes),
            mtime: clock.next(),
            captured_at: Instant::now(),
            mutation_gen: self.mutation_gen.load(Ordering::SeqCst),
        };
        self.snapshots.insert(key.into(), cached.clone());
        cached
    }

    pub fn set_video_artifacts(
        &self,
        mp4_bytes: Vec<u8>,
        timeline_json: Vec<u8>,
        vtt_bytes: Vec<u8>,
        status: VideoStatusJson,
        clock: &MonotonicClock,
    ) {
        let g = self.mutation_gen.load(Ordering::SeqCst);
        let now = Instant::now();
        *self.video_mp4.write() = CachedBytes {
            bytes: Arc::new(mp4_bytes),
            mtime: clock.next(),
            captured_at: now,
            mutation_gen: g,
        };
        *self.video_timeline.write() = CachedBytes {
            bytes: Arc::new(timeline_json),
            mtime: clock.next(),
            captured_at: now,
            mutation_gen: g,
        };
        *self.video_vtt.write() = CachedBytes {
            bytes: Arc::new(vtt_bytes),
            mtime: clock.next(),
            captured_at: now,
            mutation_gen: g,
        };
        *self.video_status.write() = status;
    }

    pub fn record_timeline_click(&self, x: f64, y: f64, button: &str, target: Option<&str>) {
        if let Some(tl) = self.active_timeline.read().as_ref() {
            let at_ms = tl.current_ms();
            tl.clicks.lock().push(TimelineClickEvent {
                at_ms,
                x,
                y,
                button: button.to_string(),
                target: target.map(|s| s.to_string()),
            });
        }
    }

    pub fn record_timeline_key(&self, key: &str) {
        if let Some(tl) = self.active_timeline.read().as_ref() {
            let at_ms = tl.current_ms();
            tl.keys.lock().push(TimelineKeyEvent {
                at_ms,
                key: key.to_string(),
            });
        }
    }

    pub fn record_timeline_shortcut(&self, keys: Vec<String>) {
        if let Some(tl) = self.active_timeline.read().as_ref() {
            let at_ms = tl.current_ms();
            tl.shortcuts
                .lock()
                .push(TimelineShortcutEvent { at_ms, keys });
        }
    }

    pub fn record_timeline_cue(&self, mut cue: TimelineCueEvent) {
        if let Some(tl) = self.active_timeline.read().as_ref() {
            cue.at_ms = tl.current_ms();
            tl.cues.lock().push(cue);
        }
    }

    pub fn store_a11y(&self, snap: A11ySnapshot) {
        if snap.viewport_w > 0.0 && snap.viewport_h > 0.0 {
            *self.viewport.write() = Some((snap.viewport_w, snap.viewport_h, snap.dpr));
        }
        let cur_gen = self.mutation_gen.load(Ordering::SeqCst);
        *self.last_a11y.write() = Some(snap);
        self.last_a11y_gen.store(cur_gen, Ordering::SeqCst);
    }

    pub fn set_last_result(&self, result: &CtlResult, clock: &MonotonicClock) {
        let mut bytes = serde_json::to_vec_pretty(result).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        *self.last_result.write() = CachedBytes {
            bytes: Arc::new(bytes),
            mtime: clock.next(),
            captured_at: Instant::now(),
            mutation_gen: self.mutation_gen.load(Ordering::SeqCst),
        };
    }

    pub fn set_eval_result(&self, text: String, clock: &MonotonicClock) {
        let mut bytes = text.into_bytes();
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        *self.eval_result.write() = CachedBytes {
            bytes: Arc::new(bytes),
            mtime: clock.next(),
            captured_at: Instant::now(),
            mutation_gen: self.mutation_gen.load(Ordering::SeqCst),
        };
        self.eval_dirty.store(false, Ordering::SeqCst);
    }

    pub fn state_json(&self, is_active: bool) -> TabStateJson {
        TabStateJson {
            id: self.global_id.clone(),
            target_id: self.target_id.clone(),
            slug: self.slug.read().clone(),
            browser: self.browser_id.clone(),
            url: self.url.read().clone(),
            title: self.title.read().clone(),
            active: is_active,
            loading: self.loading.load(Ordering::Relaxed),
            crashed: self.crashed.load(Ordering::Relaxed),
            console_count: self.console.read().count,
            error_count: self.errors.read().count,
            network_count: self.network.read().by_id.len(),
            screencast_frames: self.screencast_count.load(Ordering::Relaxed),
            mutation_gen: self.mutation_gen.load(Ordering::Relaxed),
        }
    }
}

pub struct BrowserRecord {
    pub id: String,
    pub kind: BrowserKind,
    pub name: String,
    pub version: String,
    pub endpoint: String,
    pub capabilities: RwLock<BrowserCapabilities>,
    pub active_tab_id: RwLock<Option<String>>,
    pub last_new_tab: RwLock<CachedBytes>,
    pub next_tab_index: AtomicU64,
}

impl BrowserRecord {
    pub fn new(
        id: String,
        kind: BrowserKind,
        name: String,
        version: String,
        endpoint: String,
        capabilities: BrowserCapabilities,
        clock: &MonotonicClock,
    ) -> Self {
        let now = clock.next();
        Self {
            id,
            kind,
            name,
            version,
            endpoint,
            capabilities: RwLock::new(capabilities),
            active_tab_id: RwLock::new(None),
            last_new_tab: RwLock::new(CachedBytes {
                bytes: Arc::new(Vec::new()),
                mtime: now,
                captured_at: Instant::now(),
                mutation_gen: 0,
            }),
            next_tab_index: AtomicU64::new(1),
        }
    }

    pub fn info(&self, tab_count: usize) -> BrowserInfo {
        BrowserInfo {
            id: self.id.clone(),
            kind: self.kind,
            name: self.name.clone(),
            version: self.version.clone(),
            endpoint: self.endpoint.clone(),
            tab_count,
            capabilities: self.capabilities.read().clone(),
        }
    }
}

pub struct TabRegistry {
    pub clock: Arc<MonotonicClock>,
    pub browsers: DashMap<String, Arc<BrowserRecord>>,
    pub tabs: DashMap<String, Arc<TabEntry>>, // global_id -> TabEntry
    pub target_to_global: DashMap<(String, String), String>, // (browser_id, target_id) -> global_id
    pub global_active_tab: RwLock<Option<String>>,
    pub root_mtime: RwLock<nfstime3>,
}

impl TabRegistry {
    pub fn new() -> Arc<Self> {
        let clock = Arc::new(MonotonicClock::new());
        let now = clock.next();
        Arc::new(Self {
            clock,
            browsers: DashMap::new(),
            tabs: DashMap::new(),
            target_to_global: DashMap::new(),
            global_active_tab: RwLock::new(None),
            root_mtime: RwLock::new(now),
        })
    }

    pub fn register_browser(&self, rec: Arc<BrowserRecord>) {
        self.browsers.insert(rec.id.clone(), rec);
        *self.root_mtime.write() = self.clock.next();
    }

    pub fn unregister_browser(&self, browser_id: &str) {
        self.browsers.remove(browser_id);
        let tab_ids: Vec<String> = self
            .tabs
            .iter()
            .filter(|e| e.value().browser_id == browser_id)
            .map(|e| e.key().clone())
            .collect();
        for tid in tab_ids {
            self.remove_tab(&tid);
        }
        *self.root_mtime.write() = self.clock.next();
    }

    pub fn upsert_tab(
        &self,
        browser_id: &str,
        browser_kind: BrowserKind,
        target_id: &str,
        url: String,
        title: String,
    ) -> Arc<TabEntry> {
        let key = (browser_id.to_string(), target_id.to_string());
        if let Some(existing_gid) = self.target_to_global.get(&key)
            && let Some(tab) = self.tabs.get(existing_gid.value())
        {
            tab.update_url_title(Some(url), Some(title), &self.clock);
            return tab.clone();
        }

        let idx = self
            .browsers
            .get(browser_id)
            .map(|b| b.next_tab_index.fetch_add(1, Ordering::SeqCst))
            .unwrap_or(1);

        let short_tid: String = target_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(10)
            .collect();
        let global_id = if short_tid.is_empty() {
            format!("{browser_id}-{idx}")
        } else {
            format!("{browser_id}-{short_tid}")
        };

        let tab = Arc::new(TabEntry::new(
            global_id.clone(),
            browser_id.to_string(),
            browser_kind,
            target_id.to_string(),
            idx,
            url,
            title,
            &self.clock,
        ));
        self.target_to_global.insert(key, global_id.clone());
        self.tabs.insert(global_id.clone(), tab.clone());

        // Set as active if none set yet
        if let Some(b) = self.browsers.get(browser_id) {
            let mut active = b.active_tab_id.write();
            if active.is_none() {
                *active = Some(global_id.clone());
            }
        }
        {
            let mut g_active = self.global_active_tab.write();
            if g_active.is_none() {
                *g_active = Some(global_id);
            }
        }
        *self.root_mtime.write() = self.clock.next();
        tab
    }

    pub fn remove_tab_by_target(&self, browser_id: &str, target_id: &str) {
        if let Some((_, gid)) = self
            .target_to_global
            .remove(&(browser_id.to_string(), target_id.to_string()))
        {
            self.remove_tab(&gid);
        }
    }

    pub fn remove_tab(&self, global_id: &str) {
        if let Some((_, tab)) = self.tabs.remove(global_id) {
            self.target_to_global
                .remove(&(tab.browser_id.clone(), tab.target_id.clone()));

            // Reassign browser active tab if needed
            if let Some(b) = self.browsers.get(&tab.browser_id) {
                let mut active = b.active_tab_id.write();
                if active.as_deref() == Some(global_id) {
                    *active = self
                        .tabs_for_browser(&tab.browser_id)
                        .into_iter()
                        .next()
                        .map(|t| t.global_id.clone());
                }
            }
            // Reassign global active tab if needed
            {
                let mut g = self.global_active_tab.write();
                if g.as_deref() == Some(global_id) {
                    *g = self.all_tabs().into_iter().next().map(|t| t.global_id.clone());
                }
            }
            *self.root_mtime.write() = self.clock.next();
        }
    }

    pub fn set_active_tab(&self, browser_id: &str, global_id: &str) {
        if let Some(b) = self.browsers.get(browser_id) {
            *b.active_tab_id.write() = Some(global_id.to_string());
        }
        *self.global_active_tab.write() = Some(global_id.to_string());
        *self.root_mtime.write() = self.clock.next();
    }

    pub fn get_tab_by_target(&self, browser_id: &str, target_id: &str) -> Option<Arc<TabEntry>> {
        let gid = self
            .target_to_global
            .get(&(browser_id.to_string(), target_id.to_string()))?;
        self.tabs.get(gid.value()).map(|t| t.clone())
    }

    pub fn tabs_for_browser(&self, browser_id: &str) -> Vec<Arc<TabEntry>> {
        let mut out: Vec<Arc<TabEntry>> = self
            .tabs
            .iter()
            .filter(|e| e.value().browser_id == browser_id)
            .map(|e| e.value().clone())
            .collect();
        out.sort_by_key(|t| t.tab_index);
        out
    }

    pub fn all_tabs(&self) -> Vec<Arc<TabEntry>> {
        let mut out: Vec<Arc<TabEntry>> = self.tabs.iter().map(|e| e.value().clone()).collect();
        out.sort_by(|a, b| a.browser_id.cmp(&b.browser_id).then(a.tab_index.cmp(&b.tab_index)));
        out
    }

    pub fn find_tab_by_slug(&self, browser_id: &str, slug: &str) -> Option<Arc<TabEntry>> {
        let tabs = self.tabs_for_browser(browser_id);
        if let Some(exact) = tabs
            .iter()
            .find(|tab| *tab.slug.read() == slug || tab.global_id == slug)
        {
            return Some(exact.clone());
        }
        // Fallback for macOS NFS cached symlink targets whose host slug changed right after `goto`:
        // e.g. `1-about-blank` still resolves to tab_index 1 (`1-localhost-3000`).
        if let Some((idx_str, _)) = slug.split_once('-')
            && let Ok(idx) = idx_str.parse::<u64>()
        {
            return tabs.into_iter().find(|tab| tab.tab_index == idx);
        }
        None
    }

    pub fn active_tab(&self) -> Option<Arc<TabEntry>> {
        let gid = self.global_active_tab.read().clone();
        if let Some(id) = gid
            && let Some(t) = self.tabs.get(&id)
        {
            return Some(t.clone());
        }
        self.all_tabs().into_iter().next()
    }

    pub fn active_tab_for_browser(&self, browser_id: &str) -> Option<Arc<TabEntry>> {
        if let Some(b) = self.browsers.get(browser_id) {
            let gid = b.active_tab_id.read().clone();
            if let Some(id) = gid
                && let Some(t) = self.tabs.get(&id)
            {
                return Some(t.clone());
            }
        }
        self.tabs_for_browser(browser_id).into_iter().next()
    }

    pub fn browsers_json(&self) -> Vec<u8> {
        let mut list: Vec<BrowserInfo> = self
            .browsers
            .iter()
            .map(|b| {
                let count = self.tabs_for_browser(b.key()).len();
                b.value().info(count)
            })
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        let mut bytes = serde_json::to_vec_pretty(&list).unwrap_or_else(|_| b"[]".to_vec());
        bytes.push(b'\n');
        bytes
    }
}
