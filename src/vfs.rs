use crate::browser::BrowserManager;
use crate::state::{CachedBytes, TabEntry};
use crate::types::{CustomScreenshotSpec, ScreenshotPreset, VideoClipSpec};
use async_trait::async_trait;
use dashmap::DashMap;
use nfsserve::nfs::{
    fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3, set_size3, specdata3,
};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tracing::{debug, warn};

const ROOT_ID: fileid3 = 1;
const SNAPSHOT_COALESCE_TTL: Duration = Duration::from_millis(100);
const SCREENSHOT_COALESCE_TTL: Duration = Duration::from_millis(200);
const VIDEO_CLIP_COALESCE_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum VNode {
    Root,
    BrowsersJson,
    GlobalActiveLink,
    ByIdDir,
    ByIdLink {
        global_id: String,
    },
    BrowserDir {
        browser_id: String,
    },
    BrowserCapabilities {
        browser_id: String,
    },
    BrowserNew {
        browser_id: String,
    },
    BrowserActiveLink {
        browser_id: String,
    },
    TabDir {
        global_id: String,
    },
    TabFile {
        global_id: String,
        kind: TabFileKind,
    },
    CustomScreenshot {
        global_id: String,
        spec: CustomScreenshotSpec,
    },
    VideoClip {
        global_id: String,
        spec: VideoClipSpec,
    },
    NetworkDir {
        global_id: String,
    },
    NetworkSummary {
        global_id: String,
    },
    NetworkMeta {
        global_id: String,
        request_id: String,
    },
    NetworkBody {
        global_id: String,
        request_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TabFileKind {
    Url,
    Title,
    StateJson,
    CapabilitiesJson,
    A11yTxt,
    A11yJson,
    DomMd,
    TextTxt,
    Html,
    CookiesJson,
    StorageJson,
    ConsoleLog,
    ErrorsLog,
    ScreenshotPng,
    Screenshot2xPng,
    Screenshot4kPng,
    ScreenshotFullPng,
    ScreenshotJpg,
    ScreenshotAnnotatedPng,
    VideoMp4,
    VideoJson,
    VideoTimelineJson,
    VideoVtt,
    Ctl,
    LastResultJson,
    Eval,
}

impl TabFileKind {
    const ALL: &[(&'static str, TabFileKind)] = &[
        ("a11y.json", TabFileKind::A11yJson),
        ("a11y.txt", TabFileKind::A11yTxt),
        ("capabilities.json", TabFileKind::CapabilitiesJson),
        ("console.log", TabFileKind::ConsoleLog),
        ("cookies.json", TabFileKind::CookiesJson),
        ("ctl", TabFileKind::Ctl),
        ("dom.md", TabFileKind::DomMd),
        ("errors.log", TabFileKind::ErrorsLog),
        ("eval", TabFileKind::Eval),
        ("html", TabFileKind::Html),
        ("last_result.json", TabFileKind::LastResultJson),
        ("screenshot-2x.png", TabFileKind::Screenshot2xPng),
        ("screenshot-4k.png", TabFileKind::Screenshot4kPng),
        ("screenshot-annotated.png", TabFileKind::ScreenshotAnnotatedPng),
        ("screenshot-full.png", TabFileKind::ScreenshotFullPng),
        ("screenshot.jpg", TabFileKind::ScreenshotJpg),
        ("screenshot.png", TabFileKind::ScreenshotPng),
        ("state.json", TabFileKind::StateJson),
        ("storage.json", TabFileKind::StorageJson),
        ("text.txt", TabFileKind::TextTxt),
        ("title", TabFileKind::Title),
        ("url", TabFileKind::Url),
        ("video-timeline.json", TabFileKind::VideoTimelineJson),
        ("video.json", TabFileKind::VideoJson),
        ("video.mp4", TabFileKind::VideoMp4),
        ("video.vtt", TabFileKind::VideoVtt),
    ];

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(n, _)| *n == name).map(|(_, k)| *k)
    }

    fn cache_key(self) -> &'static str {
        match self {
            Self::Url => "url",
            Self::Title => "title",
            Self::StateJson => "state.json",
            Self::CapabilitiesJson => "capabilities.json",
            Self::A11yTxt => "a11y.txt",
            Self::A11yJson => "a11y.json",
            Self::DomMd => "dom.md",
            Self::TextTxt => "text.txt",
            Self::Html => "html",
            Self::CookiesJson => "cookies.json",
            Self::StorageJson => "storage.json",
            Self::ConsoleLog => "console.log",
            Self::ErrorsLog => "errors.log",
            Self::ScreenshotPng => "screenshot.png",
            Self::Screenshot2xPng => "screenshot-2x.png",
            Self::Screenshot4kPng => "screenshot-4k.png",
            Self::ScreenshotFullPng => "screenshot-full.png",
            Self::ScreenshotJpg => "screenshot.jpg",
            Self::ScreenshotAnnotatedPng => "screenshot-annotated.png",
            Self::VideoMp4 => "video.mp4",
            Self::VideoJson => "video.json",
            Self::VideoTimelineJson => "video-timeline.json",
            Self::VideoVtt => "video.vtt",
            Self::Ctl => "ctl",
            Self::LastResultJson => "last_result.json",
            Self::Eval => "eval",
        }
    }

    fn is_writable(self) -> bool {
        matches!(self, Self::Ctl | Self::Eval | Self::Url)
    }
}

pub struct TabFsVfs {
    manager: Arc<BrowserManager>,
    id_to_node: DashMap<fileid3, VNode>,
    node_to_id: DashMap<VNode, fileid3>,
    next_id: AtomicU64,
    /// Lookups of `new` so far, see [`Self::fresh`].
    opens: AtomicU64,
    uid: u32,
    gid: u32,
}

impl TabFsVfs {
    pub fn new(manager: Arc<BrowserManager>) -> Self {
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        let id_to_node = DashMap::new();
        let node_to_id = DashMap::new();
        id_to_node.insert(ROOT_ID, VNode::Root);
        node_to_id.insert(VNode::Root, ROOT_ID);

        Self {
            manager,
            id_to_node,
            node_to_id,
            next_id: AtomicU64::new(ROOT_ID + 1),
            opens: AtomicU64::new(0),
            uid,
            gid,
        }
    }

    fn intern(&self, node: VNode) -> fileid3 {
        if let Some(id) = self.node_to_id.get(&node) {
            return *id;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        match self.node_to_id.entry(node.clone()) {
            dashmap::mapref::entry::Entry::Occupied(e) => *e.get(),
            dashmap::mapref::entry::Entry::Vacant(e) => {
                e.insert(id);
                self.id_to_node.insert(id, node);
                id
            }
        }
    }

    /// A new id for the same node, with a counter in the upper half that `get_node` ignores.
    ///
    /// macOS keeps one page cache per id, so when several programs write to `new` at the same moment
    /// the last one replaces the others before anything is sent here. With an id each, every write arrives.
    fn fresh(&self, id: fileid3) -> fileid3 {
        id | (self.opens.fetch_add(1, Ordering::Relaxed) + 1) << 32
    }

    fn get_node(&self, id: fileid3) -> Result<VNode, nfsstat3> {
        self.id_to_node
            .get(&(id & u64::from(u32::MAX)))
            .map(|r| r.value().clone())
            .ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn get_tab(&self, global_id: &str) -> Result<Arc<TabEntry>, nfsstat3> {
        self.manager
            .registry
            .tabs
            .get(global_id)
            .map(|r| r.value().clone())
            .ok_or(nfsstat3::NFS3ERR_NOENT)
    }

    fn make_fattr(
        &self,
        id: fileid3,
        ftype: ftype3,
        mode: u32,
        size: u64,
        mtime: nfstime3,
    ) -> fattr3 {
        let nlink = match ftype {
            ftype3::NF3DIR => 2,
            _ => 1,
        };
        fattr3 {
            ftype,
            mode,
            nlink,
            uid: self.uid,
            gid: self.gid,
            size,
            used: size,
            rdev: specdata3::default(),
            fsid: 0x5441_4246, // "TABF"
            fileid: id,
            atime: mtime,
            mtime,
            ctime: mtime,
        }
    }

    fn root_mtime(&self) -> nfstime3 {
        *self.manager.registry.root_mtime.read()
    }

    fn fast_dir_attr(&self, id: fileid3, mtime: nfstime3) -> fattr3 {
        self.make_fattr(id, ftype3::NF3DIR, 0o755, 512, mtime)
    }

    fn fast_link_attr(&self, id: fileid3, target_len: usize, mtime: nfstime3) -> fattr3 {
        self.make_fattr(id, ftype3::NF3LNK, 0o777, target_len as u64, mtime)
    }

    /// Cheap, zero-IPC attribute estimate used ONLY inside `readdir` so `ls` / `ls -l` never
    /// triggers screenshots or DOM snapshots across all files.
    fn fast_tab_file_attr(&self, id: fileid3, tab: &TabEntry, kind: TabFileKind) -> fattr3 {
        let mode = if kind.is_writable() { 0o644 } else { 0o444 };
        let (size, mtime) = match kind {
            TabFileKind::Url => {
                let u = tab.url.read();
                ((u.len() + 1) as u64, *tab.meta_mtime.read())
            }
            TabFileKind::Title => {
                let t = tab.title.read();
                ((t.len() + 1) as u64, *tab.meta_mtime.read())
            }
            TabFileKind::ConsoleLog => {
                let c = tab.console.read();
                (c.bytes.len() as u64, c.mtime)
            }
            TabFileKind::ErrorsLog => {
                let e = tab.errors.read();
                (e.bytes.len() as u64, e.mtime)
            }
            TabFileKind::LastResultJson => {
                let r = tab.last_result.read();
                (r.bytes.len() as u64, r.mtime)
            }
            TabFileKind::Eval => {
                let e = tab.eval_result.read();
                (e.bytes.len() as u64, e.mtime)
            }
            TabFileKind::Ctl => (0, *tab.meta_mtime.read()),
            _ => {
                if let Some(c) = tab.snapshots.get(kind.cache_key()) {
                    (c.bytes.len() as u64, c.mtime)
                } else {
                    (0, *tab.meta_mtime.read())
                }
            }
        };
        self.make_fattr(id, ftype3::NF3REG, mode, size, mtime)
    }

    /// Materializes coherent bytes + strictly-increasing mtime for a tab file.
    /// Used by both `getattr` and `read` so NFS `stat()` and `read()` always agree byte-for-byte
    /// and never double-fetch or serve stale cache!
    async fn materialize_tab_file(
        &self,
        tab: &Arc<TabEntry>,
        kind: TabFileKind,
    ) -> Result<CachedBytes, nfsstat3> {
        let clock = &self.manager.registry.clock;

        match kind {
            // Instant RAM-backed files (<0.2ms, zero browser IPC)
            TabFileKind::Url => {
                let mut s = tab.url.read().clone();
                s.push('\n');
                let mtime = *tab.meta_mtime.read();
                return Ok(CachedBytes {
                    bytes: Arc::new(s.into_bytes()),
                    mtime,
                    captured_at: std::time::Instant::now(),
                    mutation_gen: tab.mutation_gen.load(Ordering::Relaxed),
                });
            }
            TabFileKind::Title => {
                let mut s = tab.title.read().clone();
                s.push('\n');
                let mtime = *tab.meta_mtime.read();
                return Ok(CachedBytes {
                    bytes: Arc::new(s.into_bytes()),
                    mtime,
                    captured_at: std::time::Instant::now(),
                    mutation_gen: tab.mutation_gen.load(Ordering::Relaxed),
                });
            }
            TabFileKind::ConsoleLog => {
                let c = tab.console.read();
                return Ok(CachedBytes {
                    bytes: Arc::new(c.bytes.clone()),
                    mtime: c.mtime,
                    captured_at: std::time::Instant::now(),
                    mutation_gen: tab.mutation_gen.load(Ordering::Relaxed),
                });
            }
            TabFileKind::ErrorsLog => {
                let e = tab.errors.read();
                return Ok(CachedBytes {
                    bytes: Arc::new(e.bytes.clone()),
                    mtime: e.mtime,
                    captured_at: std::time::Instant::now(),
                    mutation_gen: tab.mutation_gen.load(Ordering::Relaxed),
                });
            }
            TabFileKind::StateJson => {
                let is_active = self
                    .manager
                    .registry
                    .global_active_tab
                    .read()
                    .as_deref()
                    == Some(tab.global_id.as_str());
                let mut bytes = serde_json::to_vec_pretty(&tab.state_json(is_active))
                    .unwrap_or_else(|_| b"{}".to_vec());
                bytes.push(b'\n');
                return Ok(CachedBytes {
                    bytes: Arc::new(bytes),
                    mtime: clock.next(),
                    captured_at: std::time::Instant::now(),
                    mutation_gen: tab.mutation_gen.load(Ordering::Relaxed),
                });
            }
            TabFileKind::CapabilitiesJson => {
                let caps = self
                    .manager
                    .registry
                    .browsers
                    .get(&tab.browser_id)
                    .map(|b| b.capabilities.read().clone())
                    .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                let mut bytes = serde_json::to_vec_pretty(&caps).unwrap_or_else(|_| b"{}".to_vec());
                bytes.push(b'\n');
                return Ok(CachedBytes {
                    bytes: Arc::new(bytes),
                    mtime: *tab.meta_mtime.read(),
                    captured_at: std::time::Instant::now(),
                    mutation_gen: tab.mutation_gen.load(Ordering::Relaxed),
                });
            }
            TabFileKind::Ctl => {
                let mtime = *tab.meta_mtime.read();
                return Ok(CachedBytes {
                    bytes: Arc::new(Vec::new()),
                    mtime,
                    captured_at: std::time::Instant::now(),
                    mutation_gen: tab.mutation_gen.load(Ordering::Relaxed),
                });
            }
            TabFileKind::LastResultJson => {
                return Ok(self.manager.ensure_last_result(tab).await);
            }
            TabFileKind::VideoMp4 => {
                return Ok(tab.video_mp4.read().clone());
            }
            TabFileKind::VideoTimelineJson => {
                return Ok(tab.video_timeline.read().clone());
            }
            TabFileKind::VideoVtt => {
                return Ok(tab.video_vtt.read().clone());
            }
            TabFileKind::VideoJson => {
                let status = self.manager.video_status_json(tab).await;
                let mut bytes =
                    serde_json::to_vec_pretty(&status).unwrap_or_else(|_| b"{}".to_vec());
                bytes.push(b'\n');
                return Ok(CachedBytes {
                    bytes: Arc::new(bytes),
                    mtime: clock.next(),
                    captured_at: std::time::Instant::now(),
                    mutation_gen: tab.mutation_gen.load(Ordering::Relaxed),
                });
            }
            TabFileKind::Eval => {
                // Flush any staged multi-chunk JS write before reading
                if tab.eval_dirty.load(Ordering::SeqCst) {
                    let code = {
                        let buf = tab.eval_staging.read();
                        String::from_utf8_lossy(&buf).to_string()
                    };
                    if !code.trim().is_empty() {
                        match self.manager.execute_eval(tab, &code).await {
                            Ok(_) => {}
                            Err(e) => {
                                tab.set_eval_result(format!("ERROR: {e:#}\n"), clock);
                            }
                        }
                    } else {
                        tab.eval_dirty.store(false, Ordering::SeqCst);
                    }
                }
                return Ok(tab.eval_result.read().clone());
            }
            _ => {}
        }

        // Dynamic live-browser snapshot files: check short coherent coalesce cache first
        // (guarantees getattr + multi-chunk read of a single `cat`/`cp` hit the exact same bytes,
        // while any mutation or screencast frame invalidates immediately!).
        let ttl = match kind {
            TabFileKind::ScreenshotPng
            | TabFileKind::Screenshot2xPng
            | TabFileKind::Screenshot4kPng
            | TabFileKind::ScreenshotFullPng
            | TabFileKind::ScreenshotJpg
            | TabFileKind::ScreenshotAnnotatedPng => SCREENSHOT_COALESCE_TTL,
            _ => SNAPSHOT_COALESCE_TTL,
        };
        if let Some(fresh) = tab.get_fresh_snapshot(kind.cache_key(), ttl) {
            return Ok(fresh);
        }

        let driver = self
            .manager
            .driver_for_tab(tab)
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;

        let bytes: Vec<u8> = match kind {
            TabFileKind::A11yTxt => {
                let snap = driver.a11y_snapshot(tab).await.map_err(|e| {
                    warn!("a11y_snapshot failed for {}: {e:#}", tab.global_id);
                    nfsstat3::NFS3ERR_IO
                })?;
                let txt = snap.format_compact().into_bytes();
                tab.store_a11y(snap);
                return Ok(tab.put_snapshot("a11y.txt", txt, clock));
            }
            TabFileKind::A11yJson => {
                let snap = driver.a11y_snapshot(tab).await.map_err(|e| {
                    warn!("a11y_snapshot failed for {}: {e:#}", tab.global_id);
                    nfsstat3::NFS3ERR_IO
                })?;
                let txt = snap.format_compact().into_bytes();
                let mut js = serde_json::to_vec_pretty(&snap).unwrap_or_else(|_| b"{}".to_vec());
                js.push(b'\n');
                tab.store_a11y(snap);
                tab.put_snapshot("a11y.txt", txt, clock);
                return Ok(tab.put_snapshot("a11y.json", js, clock));
            }
            TabFileKind::DomMd => driver
                .dom_markdown(tab)
                .await
                .map_err(|e| {
                    warn!("dom_markdown failed for {}: {e:#}", tab.global_id);
                    nfsstat3::NFS3ERR_IO
                })?
                .into_bytes(),
            TabFileKind::TextTxt => driver
                .text_content(tab)
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)?
                .into_bytes(),
            TabFileKind::Html => driver
                .html_content(tab)
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)?
                .into_bytes(),
            TabFileKind::CookiesJson => driver
                .cookies_json(tab)
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)?
                .into_bytes(),
            TabFileKind::StorageJson => driver
                .storage_json(tab)
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)?
                .into_bytes(),
            TabFileKind::ScreenshotPng => self
                .manager
                .screenshot_with_preset(tab, ScreenshotPreset::ViewportPng)
                .await
                .map_err(|e| {
                    warn!("screenshot.png failed for {}: {e:#}", tab.global_id);
                    nfsstat3::NFS3ERR_IO
                })?,
            TabFileKind::Screenshot2xPng => self
                .manager
                .screenshot_with_preset(tab, ScreenshotPreset::Retina2xPng)
                .await
                .map_err(|e| {
                    warn!("screenshot-2x.png failed for {}: {e:#}", tab.global_id);
                    nfsstat3::NFS3ERR_IO
                })?,
            TabFileKind::Screenshot4kPng => self
                .manager
                .screenshot_with_preset(tab, ScreenshotPreset::Ultra4kPng)
                .await
                .map_err(|e| {
                    warn!("screenshot-4k.png failed for {}: {e:#}", tab.global_id);
                    nfsstat3::NFS3ERR_IO
                })?,
            TabFileKind::ScreenshotFullPng => self
                .manager
                .screenshot_with_preset(tab, ScreenshotPreset::FullPagePng)
                .await
                .map_err(|e| {
                    warn!("screenshot-full.png failed for {}: {e:#}", tab.global_id);
                    nfsstat3::NFS3ERR_IO
                })?,
            TabFileKind::ScreenshotJpg => self
                .manager
                .screenshot_with_preset(tab, ScreenshotPreset::ViewportJpeg)
                .await
                .map_err(|e| {
                    warn!("screenshot.jpg failed for {}: {e:#}", tab.global_id);
                    nfsstat3::NFS3ERR_IO
                })?,
            TabFileKind::ScreenshotAnnotatedPng => self
                .manager
                .screenshot_annotated_png(tab)
                .await
                .map_err(|e| {
                    warn!("screenshot-annotated.png failed for {}: {e:#}", tab.global_id);
                    nfsstat3::NFS3ERR_IO
                })?,
            _ => unreachable!(),
        };

        Ok(tab.put_snapshot(kind.cache_key(), bytes, clock))
    }

    async fn materialize_custom_screenshot(
        &self,
        tab: &Arc<TabEntry>,
        spec: CustomScreenshotSpec,
    ) -> Result<CachedBytes, nfsstat3> {
        let key = spec.cache_key();
        if let Some(fresh) = tab.get_fresh_snapshot(&key, SCREENSHOT_COALESCE_TTL) {
            return Ok(fresh);
        }
        let bytes = self
            .manager
            .screenshot_custom(tab, spec)
            .await
            .map_err(|e| {
                warn!("custom screenshot {} failed for {}: {e:#}", key, tab.global_id);
                nfsstat3::NFS3ERR_IO
            })?;
        Ok(tab.put_snapshot(key, bytes, &self.manager.registry.clock))
    }

    async fn materialize_video_clip(
        &self,
        tab: &Arc<TabEntry>,
        spec: VideoClipSpec,
    ) -> Result<CachedBytes, nfsstat3> {
        let key = spec.cache_key();
        if let Some(fresh) = tab.get_fresh_snapshot(&key, VIDEO_CLIP_COALESCE_TTL) {
            return Ok(fresh);
        }
        let bytes = self.manager.record_clip(tab, spec).await.map_err(|e| {
            warn!("video clip {} failed for {}: {e:#}", key, tab.global_id);
            nfsstat3::NFS3ERR_IO
        })?;
        Ok(tab.put_snapshot(key, bytes, &self.manager.registry.clock))
    }

    async fn materialize_network_meta(
        &self,
        tab: &TabEntry,
        request_id: &str,
    ) -> Result<(Vec<u8>, nfstime3), nfsstat3> {
        let net = tab.network.read();
        let entry = net.by_id.get(request_id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        let mut copy = entry.clone();
        copy.cached_body = None; // keep metadata JSON compact; body lives in .body
        let mut bytes = serde_json::to_vec_pretty(&copy).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        Ok((bytes, net.mtime))
    }

    async fn materialize_network_body(
        &self,
        tab: &TabEntry,
        request_id: &str,
    ) -> Result<(Vec<u8>, nfstime3), nfsstat3> {
        {
            let net = tab.network.read();
            let entry = net.by_id.get(request_id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            if let Some(body) = &entry.cached_body {
                return Ok((body.clone(), net.mtime));
            }
        }
        let driver = self
            .manager
            .driver_for_tab(tab)
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        match driver.network_body(tab, request_id).await {
            Ok(bytes) => Ok((bytes, self.manager.registry.clock.next())),
            Err(e) => {
                let msg = format!("{e}\n").into_bytes();
                Ok((msg, self.manager.registry.clock.next()))
            }
        }
    }

    fn resolve_symlink_target(&self, node: &VNode) -> Result<String, nfsstat3> {
        match node {
            VNode::GlobalActiveLink => {
                let tab = self
                    .manager
                    .registry
                    .active_tab()
                    .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                Ok(format!("{}/{}", tab.browser_id, tab.slug.read()))
            }
            VNode::BrowserActiveLink { browser_id } => {
                let tab = self
                    .manager
                    .registry
                    .active_tab_for_browser(browser_id)
                    .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                Ok(tab.slug.read().clone())
            }
            VNode::ByIdLink { global_id } => {
                let tab = self.get_tab(global_id)?;
                Ok(format!("../{}/{}", tab.browser_id, tab.slug.read()))
            }
            _ => Err(nfsstat3::NFS3ERR_INVAL),
        }
    }
}

fn is_macos_noise(name: &str) -> bool {
    name == ".DS_Store"
        || name.starts_with("._")
        || name == ".Spotlight-V100"
        || name == ".Trashes"
        || name == ".fseventsd"
        || name == ".TemporaryItems"
}

fn slice_read(bytes: &[u8], offset: u64, count: u32) -> (Vec<u8>, bool) {
    let start = offset as usize;
    if start >= bytes.len() {
        return (Vec::new(), true);
    }
    let end = start.saturating_add(count as usize).min(bytes.len());
    let eof = end >= bytes.len();
    (bytes[start..end].to_vec(), eof)
}

fn paginate(entries: Vec<DirEntry>, start_after: fileid3, max_entries: usize) -> ReadDirResult {
    let start_idx = if start_after == 0 {
        0
    } else {
        match entries.iter().position(|e| e.fileid == start_after) {
            Some(pos) => pos + 1,
            None => entries.len(),
        }
    };
    let slice: Vec<DirEntry> = entries
        .into_iter()
        .skip(start_idx)
        .take(max_entries)
        .collect();
    let end = slice.len() < max_entries;
    ReadDirResult {
        entries: slice,
        end,
    }
}

#[async_trait]
impl NFSFileSystem for TabFsVfs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT_ID
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = std::str::from_utf8(filename.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        if is_macos_noise(name) {
            return Err(nfsstat3::NFS3ERR_NOENT);
        }

        let parent = self.get_node(dirid)?;
        if name == "." {
            return Ok(dirid);
        }
        if name == ".." {
            return Ok(match parent {
                VNode::Root => ROOT_ID,
                VNode::ByIdDir | VNode::BrowserDir { .. } => ROOT_ID,
                VNode::TabDir { global_id } => {
                    if let Ok(tab) = self.get_tab(&global_id) {
                        self.intern(VNode::BrowserDir {
                            browser_id: tab.browser_id.clone(),
                        })
                    } else {
                        ROOT_ID
                    }
                }
                VNode::NetworkDir { global_id } => self.intern(VNode::TabDir { global_id }),
                _ => ROOT_ID,
            });
        }

        match parent {
            VNode::Root => match name {
                "browsers.json" => Ok(self.intern(VNode::BrowsersJson)),
                "active" => {
                    if self.manager.registry.active_tab().is_some() {
                        Ok(self.intern(VNode::GlobalActiveLink))
                    } else {
                        Err(nfsstat3::NFS3ERR_NOENT)
                    }
                }
                "by-id" => Ok(self.intern(VNode::ByIdDir)),
                other => {
                    if self.manager.registry.browsers.contains_key(other) {
                        Ok(self.intern(VNode::BrowserDir {
                            browser_id: other.to_string(),
                        }))
                    } else {
                        Err(nfsstat3::NFS3ERR_NOENT)
                    }
                }
            },
            VNode::ByIdDir => {
                if self.manager.registry.tabs.contains_key(name) {
                    Ok(self.intern(VNode::ByIdLink {
                        global_id: name.to_string(),
                    }))
                } else {
                    Err(nfsstat3::NFS3ERR_NOENT)
                }
            }
            VNode::BrowserDir { browser_id } => {
                if !self.manager.registry.browsers.contains_key(&browser_id) {
                    return Err(nfsstat3::NFS3ERR_NOENT);
                }
                match name {
                    "capabilities.json" => Ok(self.intern(VNode::BrowserCapabilities { browser_id })),
                    "new" => Ok(self.fresh(self.intern(VNode::BrowserNew { browser_id }))),
                    "active" => {
                        if self
                            .manager
                            .registry
                            .active_tab_for_browser(&browser_id)
                            .is_some()
                        {
                            Ok(self.intern(VNode::BrowserActiveLink { browser_id }))
                        } else {
                            Err(nfsstat3::NFS3ERR_NOENT)
                        }
                    }
                    slug => {
                        let tab = self
                            .manager
                            .registry
                            .find_tab_by_slug(&browser_id, slug)
                            .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                        Ok(self.intern(VNode::TabDir {
                            global_id: tab.global_id.clone(),
                        }))
                    }
                }
            }
            VNode::TabDir { global_id } => {
                let _tab = self.get_tab(&global_id)?;
                if name == "network" {
                    return Ok(self.intern(VNode::NetworkDir { global_id }));
                }
                if let Some(kind) = TabFileKind::from_name(name) {
                    return Ok(self.intern(VNode::TabFile { global_id, kind }));
                }
                if let Some(spec) = CustomScreenshotSpec::parse_filename(name) {
                    return Ok(self.intern(VNode::CustomScreenshot { global_id, spec }));
                }
                if let Some(spec) = VideoClipSpec::parse_filename(name) {
                    return Ok(self.intern(VNode::VideoClip { global_id, spec }));
                }
                Err(nfsstat3::NFS3ERR_NOENT)
            }
            VNode::NetworkDir { global_id } => {
                let tab = self.get_tab(&global_id)?;
                if name == "summary.tsv" {
                    return Ok(self.intern(VNode::NetworkSummary { global_id }));
                }
                let net = tab.network.read();
                if let Some(slug) = name.strip_suffix(".json")
                    && let Some(req_id) = net.by_slug.get(slug)
                {
                    return Ok(self.intern(VNode::NetworkMeta {
                        global_id,
                        request_id: req_id.clone(),
                    }));
                }
                if let Some(slug) = name.strip_suffix(".body")
                    && let Some(req_id) = net.by_slug.get(slug)
                {
                    return Ok(self.intern(VNode::NetworkBody {
                        global_id,
                        request_id: req_id.clone(),
                    }));
                }
                Err(nfsstat3::NFS3ERR_NOENT)
            }
            _ => Err(nfsstat3::NFS3ERR_NOTDIR),
        }
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        let node = self.get_node(id)?;
        match node {
            VNode::Root | VNode::ByIdDir => Ok(self.fast_dir_attr(id, self.root_mtime())),
            VNode::BrowsersJson => {
                let bytes = self.manager.registry.browsers_json();
                Ok(self.make_fattr(
                    id,
                    ftype3::NF3REG,
                    0o444,
                    bytes.len() as u64,
                    self.root_mtime(),
                ))
            }
            VNode::GlobalActiveLink | VNode::BrowserActiveLink { .. } | VNode::ByIdLink { .. } => {
                let target = self.resolve_symlink_target(&node)?;
                Ok(self.fast_link_attr(id, target.len(), self.root_mtime()))
            }
            VNode::BrowserDir { ref browser_id } => {
                if !self.manager.registry.browsers.contains_key(browser_id) {
                    return Err(nfsstat3::NFS3ERR_NOENT);
                }
                // Always newer, so macOS looks `new` up again for every open instead of reusing its id
                Ok(self.fast_dir_attr(id, self.manager.registry.clock.next()))
            }
            VNode::BrowserCapabilities { ref browser_id } => {
                let rec = self
                    .manager
                    .registry
                    .browsers
                    .get(browser_id)
                    .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                let mut bytes = serde_json::to_vec_pretty(&*rec.capabilities.read())
                    .unwrap_or_else(|_| b"{}".to_vec());
                bytes.push(b'\n');
                Ok(self.make_fattr(
                    id,
                    ftype3::NF3REG,
                    0o444,
                    bytes.len() as u64,
                    self.root_mtime(),
                ))
            }
            VNode::BrowserNew { ref browser_id } => {
                let rec = self
                    .manager
                    .registry
                    .browsers
                    .get(browser_id)
                    .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                let last = rec.last_new_tab.read();
                Ok(self.make_fattr(
                    id,
                    ftype3::NF3REG,
                    0o644,
                    last.bytes.len() as u64,
                    last.mtime,
                ))
            }
            VNode::TabDir { ref global_id } => {
                let tab = self.get_tab(global_id)?;
                Ok(self.fast_dir_attr(id, *tab.meta_mtime.read()))
            }
            VNode::TabFile { ref global_id, kind } => {
                let tab = self.get_tab(global_id)?;
                let mode = if kind.is_writable() { 0o644 } else { 0o444 };
                // Zero-copy fast path for RAM-backed files: never clone multi-hundred-KB buffers on GETATTR!
                match kind {
                    TabFileKind::ConsoleLog => {
                        let c = tab.console.read();
                        return Ok(self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            mode,
                            c.bytes.len() as u64,
                            c.mtime,
                        ));
                    }
                    TabFileKind::ErrorsLog => {
                        let e = tab.errors.read();
                        return Ok(self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            mode,
                            e.bytes.len() as u64,
                            e.mtime,
                        ));
                    }
                    TabFileKind::Url => {
                        let len = (tab.url.read().len() + 1) as u64;
                        return Ok(self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            mode,
                            len,
                            *tab.meta_mtime.read(),
                        ));
                    }
                    TabFileKind::Title => {
                        let len = (tab.title.read().len() + 1) as u64;
                        return Ok(self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            mode,
                            len,
                            *tab.meta_mtime.read(),
                        ));
                    }
                    TabFileKind::Ctl => {
                        return Ok(self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            mode,
                            0,
                            *tab.meta_mtime.read(),
                        ));
                    }
                    TabFileKind::LastResultJson => {
                        if tab.pending_ctl_diff.read().is_none() {
                            let r = tab.last_result.read();
                            return Ok(self.make_fattr(
                                id,
                                ftype3::NF3REG,
                                mode,
                                r.bytes.len() as u64,
                                r.mtime,
                            ));
                        }
                    }
                    TabFileKind::VideoMp4 => {
                        let v = tab.video_mp4.read();
                        return Ok(self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            mode,
                            v.bytes.len() as u64,
                            v.mtime,
                        ));
                    }
                    TabFileKind::VideoTimelineJson => {
                        let v = tab.video_timeline.read();
                        return Ok(self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            mode,
                            v.bytes.len() as u64,
                            v.mtime,
                        ));
                    }
                    TabFileKind::VideoVtt => {
                        let v = tab.video_vtt.read();
                        return Ok(self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            mode,
                            v.bytes.len() as u64,
                            v.mtime,
                        ));
                    }
                    _ => {}
                }
                let cached = self.materialize_tab_file(&tab, kind).await?;
                Ok(self.make_fattr(
                    id,
                    ftype3::NF3REG,
                    mode,
                    cached.bytes.len() as u64,
                    cached.mtime,
                ))
            }
            VNode::CustomScreenshot {
                ref global_id,
                spec,
            } => {
                let tab = self.get_tab(global_id)?;
                let cached = self.materialize_custom_screenshot(&tab, spec).await?;
                Ok(self.make_fattr(
                    id,
                    ftype3::NF3REG,
                    0o444,
                    cached.bytes.len() as u64,
                    cached.mtime,
                ))
            }
            VNode::VideoClip {
                ref global_id,
                spec,
            } => {
                let tab = self.get_tab(global_id)?;
                let cached = self.materialize_video_clip(&tab, spec).await?;
                Ok(self.make_fattr(
                    id,
                    ftype3::NF3REG,
                    0o444,
                    cached.bytes.len() as u64,
                    cached.mtime,
                ))
            }
            VNode::NetworkDir { ref global_id } => {
                let tab = self.get_tab(global_id)?;
                let mtime = tab.network.read().mtime;
                Ok(self.fast_dir_attr(id, mtime))
            }
            VNode::NetworkSummary { ref global_id } => {
                let tab = self.get_tab(global_id)?;
                let (len, mtime) = {
                    let mut net = tab.network.write();
                    let len = net.ensure_summary().len() as u64;
                    (len, net.mtime)
                };
                Ok(self.make_fattr(id, ftype3::NF3REG, 0o444, len, mtime))
            }
            VNode::NetworkMeta {
                ref global_id,
                ref request_id,
            } => {
                let tab = self.get_tab(global_id)?;
                let (bytes, mtime) = self.materialize_network_meta(&tab, request_id).await?;
                Ok(self.make_fattr(id, ftype3::NF3REG, 0o444, bytes.len() as u64, mtime))
            }
            VNode::NetworkBody {
                ref global_id,
                ref request_id,
            } => {
                let tab = self.get_tab(global_id)?;
                let (bytes, mtime) = self.materialize_network_body(&tab, request_id).await?;
                Ok(self.make_fattr(id, ftype3::NF3REG, 0o444, bytes.len() as u64, mtime))
            }
        }
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        let node = self.get_node(id)?;
        let clock = &self.manager.registry.clock;
        match node {
            VNode::TabFile { global_id, kind } if kind.is_writable() => {
                let tab = self.get_tab(&global_id)?;
                if let set_size3::size(0) = setattr.size
                    && kind == TabFileKind::Eval
                {
                    tab.eval_staging.write().clear();
                    tab.eval_dirty.store(false, Ordering::SeqCst);
                }
                Ok(self.make_fattr(id, ftype3::NF3REG, 0o644, 0, clock.next()))
            }
            VNode::BrowserNew { browser_id } => {
                if !self.manager.registry.browsers.contains_key(&browser_id) {
                    return Err(nfsstat3::NFS3ERR_NOENT);
                }
                Ok(self.make_fattr(id, ftype3::NF3REG, 0o644, 0, clock.next()))
            }
            _ => Err(nfsstat3::NFS3ERR_ROFS),
        }
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        let node = self.get_node(id)?;
        match node {
            VNode::BrowsersJson => {
                let bytes = self.manager.registry.browsers_json();
                Ok(slice_read(&bytes, offset, count))
            }
            VNode::BrowserCapabilities { browser_id } => {
                let rec = self
                    .manager
                    .registry
                    .browsers
                    .get(&browser_id)
                    .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                let mut bytes = serde_json::to_vec_pretty(&*rec.capabilities.read())
                    .unwrap_or_else(|_| b"{}".to_vec());
                bytes.push(b'\n');
                Ok(slice_read(&bytes, offset, count))
            }
            VNode::BrowserNew { browser_id } => {
                let rec = self
                    .manager
                    .registry
                    .browsers
                    .get(&browser_id)
                    .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                let last = rec.last_new_tab.read();
                Ok(slice_read(&last.bytes, offset, count))
            }
            VNode::TabFile { global_id, kind } => {
                let tab = self.get_tab(&global_id)?;
                // Zero-copy slice directly under read lock for live ring buffers!
                match kind {
                    TabFileKind::ConsoleLog => {
                        let c = tab.console.read();
                        return Ok(slice_read(&c.bytes, offset, count));
                    }
                    TabFileKind::ErrorsLog => {
                        let e = tab.errors.read();
                        return Ok(slice_read(&e.bytes, offset, count));
                    }
                    TabFileKind::LastResultJson => {
                        if tab.pending_ctl_diff.read().is_none() {
                            let r = tab.last_result.read();
                            return Ok(slice_read(&r.bytes, offset, count));
                        }
                    }
                    TabFileKind::VideoMp4 => {
                        let v = tab.video_mp4.read();
                        return Ok(slice_read(&v.bytes, offset, count));
                    }
                    TabFileKind::VideoTimelineJson => {
                        let v = tab.video_timeline.read();
                        return Ok(slice_read(&v.bytes, offset, count));
                    }
                    TabFileKind::VideoVtt => {
                        let v = tab.video_vtt.read();
                        return Ok(slice_read(&v.bytes, offset, count));
                    }
                    _ => {}
                }
                let cached = self.materialize_tab_file(&tab, kind).await?;
                Ok(slice_read(&cached.bytes, offset, count))
            }
            VNode::CustomScreenshot { global_id, spec } => {
                let tab = self.get_tab(&global_id)?;
                let cached = self.materialize_custom_screenshot(&tab, spec).await?;
                Ok(slice_read(&cached.bytes, offset, count))
            }
            VNode::VideoClip { global_id, spec } => {
                let tab = self.get_tab(&global_id)?;
                let cached = self.materialize_video_clip(&tab, spec).await?;
                Ok(slice_read(&cached.bytes, offset, count))
            }
            VNode::NetworkSummary { global_id } => {
                let tab = self.get_tab(&global_id)?;
                // Fast read-lock path when summary is already up-to-date
                {
                    let net = tab.network.read();
                    if !net.summary_dirty {
                        return Ok(slice_read(&net.summary_tsv, offset, count));
                    }
                }
                let mut net = tab.network.write();
                let slice = net.ensure_summary();
                Ok(slice_read(slice, offset, count))
            }
            VNode::NetworkMeta {
                global_id,
                request_id,
            } => {
                let tab = self.get_tab(&global_id)?;
                let (bytes, _) = self.materialize_network_meta(&tab, &request_id).await?;
                Ok(slice_read(&bytes, offset, count))
            }
            VNode::NetworkBody {
                global_id,
                request_id,
            } => {
                let tab = self.get_tab(&global_id)?;
                let (bytes, _) = self.materialize_network_body(&tab, &request_id).await?;
                Ok(slice_read(&bytes, offset, count))
            }
            VNode::Root
            | VNode::ByIdDir
            | VNode::BrowserDir { .. }
            | VNode::TabDir { .. }
            | VNode::NetworkDir { .. } => Err(nfsstat3::NFS3ERR_ISDIR),
            VNode::GlobalActiveLink | VNode::BrowserActiveLink { .. } | VNode::ByIdLink { .. } => {
                Err(nfsstat3::NFS3ERR_INVAL)
            }
        }
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        let node = self.get_node(id)?;
        let clock = &self.manager.registry.clock;

        match node {
            VNode::TabFile { global_id, kind } => {
                let tab = self.get_tab(&global_id)?;
                let text = String::from_utf8_lossy(data).to_string();
                match kind {
                    TabFileKind::Ctl => {
                        debug!("ctl write on {}: {}", tab.global_id, text.trim());
                        let _res = self.manager.execute_ctl(&tab, &text).await;
                        Ok(self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            0o644,
                            data.len() as u64,
                            clock.next(),
                        ))
                    }
                    TabFileKind::Url => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            let cmd_str = format!("goto {trimmed}");
                            let _res = self.manager.execute_ctl(&tab, &cmd_str).await;
                        }
                        Ok(self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            0o644,
                            data.len() as u64,
                            clock.next(),
                        ))
                    }
                    TabFileKind::Eval => {
                        if offset == 0 && data.len() < 100_000 {
                            let write_mtime = clock.next();
                            let trimmed = text.trim();
                            if !trimmed.is_empty()
                                && let Err(e) = self.manager.execute_eval(&tab, trimmed).await
                            {
                                tab.set_eval_result(format!("ERROR: {e:#}\n"), clock);
                            }
                            // Return a strictly older `write_mtime` than `eval_result.mtime` so
                            // macOS NFS UBC (`noac`) always sees an mtime mismatch on the next
                            // `GETATTR` and never serves back the written JS bytes from page cache!
                            Ok(self.make_fattr(
                                id,
                                ftype3::NF3REG,
                                0o644,
                                data.len() as u64,
                                write_mtime,
                            ))
                        } else {
                            {
                                let mut buf = tab.eval_staging.write();
                                let start = offset as usize;
                                let end = start.saturating_add(data.len());
                                if end > buf.len() {
                                    buf.resize(end, 0);
                                }
                                buf[start..end].copy_from_slice(data);
                            }
                            tab.eval_dirty.store(true, Ordering::SeqCst);
                            Ok(self.make_fattr(
                                id,
                                ftype3::NF3REG,
                                0o644,
                                offset + data.len() as u64,
                                clock.next(),
                            ))
                        }
                    }
                    _ => Err(nfsstat3::NFS3ERR_ROFS),
                }
            }
            VNode::BrowserNew { browser_id } => {
                let write_mtime = clock.next();
                let url = String::from_utf8_lossy(data).trim().to_string();
                let _ = self
                    .manager
                    .create_tab(&browser_id, &url)
                    .await
                    .map_err(|e| {
                        warn!("create_tab failed for {browser_id}: {e:#}");
                        nfsstat3::NFS3ERR_IO
                    })?;
                Ok(self.make_fattr(
                    id,
                    ftype3::NF3REG,
                    0o644,
                    data.len() as u64,
                    write_mtime,
                ))
            }
            _ => Err(nfsstat3::NFS3ERR_ROFS),
        }
    }

    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        _attr: sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = std::str::from_utf8(filename.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        if is_macos_noise(name) {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        // Allow O_CREAT|O_TRUNC opens on existing writable control files (`ctl`, `eval`, `url`, `new`)
        let id = self.lookup(dirid, filename).await.map_err(|_| nfsstat3::NFS3ERR_ROFS)?;
        let node = self.get_node(id)?;
        let writable = matches!(
            node,
            VNode::BrowserNew { .. }
                | VNode::TabFile {
                    kind: TabFileKind::Ctl | TabFileKind::Eval | TabFileKind::Url,
                    ..
                }
        );
        if !writable {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let fattr = self.make_fattr(
            id,
            ftype3::NF3REG,
            0o644,
            0,
            self.manager.registry.clock.next(),
        );
        Ok((id, fattr))
    }

    async fn create_exclusive(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<fileid3, nfsstat3> {
        if self.lookup(dirid, filename).await.is_ok() {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }
        Err(nfsstat3::NFS3ERR_ROFS)
    }

    async fn mkdir(
        &self,
        _dirid: fileid3,
        _dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_ROFS)
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let name = std::str::from_utf8(filename.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        let parent = self.get_node(dirid)?;
        if let VNode::BrowserDir { browser_id } = parent
            && let Some(tab) = self.manager.registry.find_tab_by_slug(&browser_id, name)
        {
            self.manager
                .close_tab(&tab)
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)?;
            return Ok(());
        }
        Err(nfsstat3::NFS3ERR_ROFS)
    }

    async fn rename(
        &self,
        _from_dirid: fileid3,
        _from_filename: &filename3,
        _to_dirid: fileid3,
        _to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        Err(nfsstat3::NFS3ERR_ROFS)
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        let node = self.get_node(dirid)?;
        let mut entries = Vec::new();
        let root_mtime = self.root_mtime();

        match node {
            VNode::Root => {
                if let Some(active) = self.manager.registry.active_tab() {
                    let target = format!("{}/{}", active.browser_id, active.slug.read());
                    let id = self.intern(VNode::GlobalActiveLink);
                    entries.push(DirEntry {
                        fileid: id,
                        name: filename3::from(b"active".as_slice()),
                        attr: self.fast_link_attr(id, target.len(), root_mtime),
                    });
                }
                {
                    let bytes = self.manager.registry.browsers_json();
                    let id = self.intern(VNode::BrowsersJson);
                    entries.push(DirEntry {
                        fileid: id,
                        name: filename3::from(b"browsers.json".as_slice()),
                        attr: self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            0o444,
                            bytes.len() as u64,
                            root_mtime,
                        ),
                    });
                }
                {
                    let id = self.intern(VNode::ByIdDir);
                    entries.push(DirEntry {
                        fileid: id,
                        name: filename3::from(b"by-id".as_slice()),
                        attr: self.fast_dir_attr(id, root_mtime),
                    });
                }
                let mut browser_ids: Vec<String> = self
                    .manager
                    .registry
                    .browsers
                    .iter()
                    .map(|e| e.key().clone())
                    .collect();
                browser_ids.sort();
                for bid in browser_ids {
                    let id = self.intern(VNode::BrowserDir {
                        browser_id: bid.clone(),
                    });
                    entries.push(DirEntry {
                        fileid: id,
                        name: filename3::from(bid.as_bytes()),
                        attr: self.fast_dir_attr(id, root_mtime),
                    });
                }
            }
            VNode::ByIdDir => {
                for tab in self.manager.registry.all_tabs() {
                    let target = format!("../{}/{}", tab.browser_id, tab.slug.read());
                    let id = self.intern(VNode::ByIdLink {
                        global_id: tab.global_id.clone(),
                    });
                    entries.push(DirEntry {
                        fileid: id,
                        name: filename3::from(tab.global_id.as_bytes()),
                        attr: self.fast_link_attr(id, target.len(), *tab.meta_mtime.read()),
                    });
                }
            }
            VNode::BrowserDir { browser_id } => {
                let rec = self
                    .manager
                    .registry
                    .browsers
                    .get(&browser_id)
                    .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                if let Some(active) = self.manager.registry.active_tab_for_browser(&browser_id) {
                    let slug = active.slug.read().clone();
                    let id = self.intern(VNode::BrowserActiveLink {
                        browser_id: browser_id.clone(),
                    });
                    entries.push(DirEntry {
                        fileid: id,
                        name: filename3::from(b"active".as_slice()),
                        attr: self.fast_link_attr(id, slug.len(), root_mtime),
                    });
                }
                {
                    let caps = serde_json::to_vec_pretty(&*rec.capabilities.read())
                        .unwrap_or_else(|_| b"{}".to_vec());
                    let id = self.intern(VNode::BrowserCapabilities {
                        browser_id: browser_id.clone(),
                    });
                    entries.push(DirEntry {
                        fileid: id,
                        name: filename3::from(b"capabilities.json".as_slice()),
                        attr: self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            0o444,
                            (caps.len() + 1) as u64,
                            root_mtime,
                        ),
                    });
                }
                {
                    let last = rec.last_new_tab.read();
                    let id = self.intern(VNode::BrowserNew {
                        browser_id: browser_id.clone(),
                    });
                    entries.push(DirEntry {
                        fileid: id,
                        name: filename3::from(b"new".as_slice()),
                        attr: self.make_fattr(
                            id,
                            ftype3::NF3REG,
                            0o644,
                            last.bytes.len() as u64,
                            last.mtime,
                        ),
                    });
                }
                for tab in self.manager.registry.tabs_for_browser(&browser_id) {
                    let slug = tab.slug.read().clone();
                    let id = self.intern(VNode::TabDir {
                        global_id: tab.global_id.clone(),
                    });
                    entries.push(DirEntry {
                        fileid: id,
                        name: filename3::from(slug.as_bytes()),
                        attr: self.fast_dir_attr(id, *tab.meta_mtime.read()),
                    });
                }
            }
            VNode::TabDir { global_id } => {
                let tab = self.get_tab(&global_id)?;
                for &(name, kind) in TabFileKind::ALL {
                    let id = self.intern(VNode::TabFile {
                        global_id: global_id.clone(),
                        kind,
                    });
                    entries.push(DirEntry {
                        fileid: id,
                        name: filename3::from(name.as_bytes()),
                        attr: self.fast_tab_file_attr(id, &tab, kind),
                    });
                }
                let net_id = self.intern(VNode::NetworkDir {
                    global_id: global_id.clone(),
                });
                let net_mtime = tab.network.read().mtime;
                entries.push(DirEntry {
                    fileid: net_id,
                    name: filename3::from(b"network".as_slice()),
                    attr: self.fast_dir_attr(net_id, net_mtime),
                });
            }
            VNode::NetworkDir { global_id } => {
                let tab = self.get_tab(&global_id)?;
                let net = tab.network.read();
                let sum_id = self.intern(VNode::NetworkSummary {
                    global_id: global_id.clone(),
                });
                entries.push(DirEntry {
                    fileid: sum_id,
                    name: filename3::from(b"summary.tsv".as_slice()),
                    attr: self.make_fattr(
                        sum_id,
                        ftype3::NF3REG,
                        0o444,
                        net.summary_tsv.len() as u64,
                        net.mtime,
                    ),
                });
                for req_id in &net.order {
                    if let Some(item) = net.by_id.get(req_id) {
                        let meta_name = format!("{}.json", item.slug);
                        let meta_id = self.intern(VNode::NetworkMeta {
                            global_id: global_id.clone(),
                            request_id: req_id.clone(),
                        });
                        entries.push(DirEntry {
                            fileid: meta_id,
                            name: filename3::from(meta_name.as_bytes()),
                            attr: self.make_fattr(meta_id, ftype3::NF3REG, 0o444, 512, net.mtime),
                        });

                        let body_name = format!("{}.body", item.slug);
                        let body_id = self.intern(VNode::NetworkBody {
                            global_id: global_id.clone(),
                            request_id: req_id.clone(),
                        });
                        let body_sz = item
                            .cached_body
                            .as_ref()
                            .map(|b| b.len() as u64)
                            .unwrap_or(item.encoded_bytes);
                        entries.push(DirEntry {
                            fileid: body_id,
                            name: filename3::from(body_name.as_bytes()),
                            attr: self.make_fattr(
                                body_id,
                                ftype3::NF3REG,
                                0o444,
                                body_sz,
                                net.mtime,
                            ),
                        });
                    }
                }
            }
            _ => return Err(nfsstat3::NFS3ERR_NOTDIR),
        }

        Ok(paginate(entries, start_after, max_entries))
    }

    async fn symlink(
        &self,
        _dirid: fileid3,
        _linkname: &filename3,
        _symlink: &nfspath3,
        _attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_ROFS)
    }

    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        let node = self.get_node(id)?;
        let target = self.resolve_symlink_target(&node)?;
        Ok(nfspath3::from(target.into_bytes()))
    }
}
