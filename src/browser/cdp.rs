use crate::browser::{
    BrowserDriver, ScreencastMode, default_dom_markdown, default_html_content, default_storage_json,
    default_text_content, parse_a11y_json,
};
use crate::ctl::CtlCommand;
use crate::js::{
    A11Y_CALL_JS, NEEDS_INIT_SENTINEL, TABFS_RUNTIME_JS, a11y_bootstrap_js, resolve_call_js,
    resolve_target_js,
};
use crate::state::{BrowserRecord, TabEntry, TabRegistry};
use crate::types::{
    A11ySnapshot, BrowserCapabilities, BrowserKind, ConsoleEntry, CustomScreenshotSpec,
    ImageFormat, ScreenshotPreset, ViewportSpec, unix_now_ms,
};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, trace};

#[derive(Debug, Clone)]
pub struct CdpProbe {
    pub port: u16,
    pub kind: BrowserKind,
    pub version: String,
    pub ws_url: String,
}

#[derive(Deserialize)]
struct VersionResp {
    #[serde(rename = "Browser", default)]
    browser: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    ws_url: String,
}

pub async fn probe_cdp_port(port: u16, hint_kind: Option<BrowserKind>) -> Result<CdpProbe> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(800))
        .build()?;
    let url = format!("http://127.0.0.1:{port}/json/version");
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("CDP probe failed on {url}"))?;
    if !resp.status().is_success() {
        bail!("CDP probe HTTP {} on {url}", resp.status());
    }
    let parsed: VersionResp = resp.json().await.context("parse /json/version")?;
    if parsed.ws_url.is_empty() {
        bail!("empty webSocketDebuggerUrl on port {port}");
    }

    let kind = detect_browser_kind(port, &parsed.browser, hint_kind).await;
    Ok(CdpProbe {
        port,
        kind,
        version: parsed.browser,
        ws_url: parsed.ws_url,
    })
}

async fn detect_browser_kind(
    port: u16,
    browser_str: &str,
    hint: Option<BrowserKind>,
) -> BrowserKind {
    // Identify exact binary owning the listening port on macOS so Helium/Brave/Edge/Arc
    // are never mislabeled as Chrome (all report "Chrome/..." in /json/version).
    if let Ok(out) = tokio::process::Command::new("/usr/sbin/lsof")
        .args(["-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-n", "-P"])
        .output()
        .await
        && out.status.success()
        && let Some(pid) = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && let Ok(ps_out) = tokio::process::Command::new("/bin/ps")
            .args(["-p", pid, "-o", "comm="])
            .output()
            .await
        && ps_out.status.success()
    {
        let comm = String::from_utf8_lossy(&ps_out.stdout).to_ascii_lowercase();
        if comm.contains("helium") {
            return BrowserKind::Helium;
        }
        if comm.contains("brave") {
            return BrowserKind::Brave;
        }
        if comm.contains("edge") {
            return BrowserKind::Edge;
        }
        if comm.contains("arc") {
            return BrowserKind::Arc;
        }
        if comm.contains("headless-shell") || comm.contains("headless_shell") {
            return BrowserKind::Chromium;
        }
        if comm.contains("chrome") {
            return BrowserKind::Chrome;
        }
    }

    if let Some(h) = hint {
        return h;
    }

    let lower = browser_str.to_ascii_lowercase();
    if lower.contains("helium") {
        BrowserKind::Helium
    } else if lower.contains("edg") {
        BrowserKind::Edge
    } else if lower.contains("brave") {
        BrowserKind::Brave
    } else if lower.contains("chrome") {
        BrowserKind::Chrome
    } else {
        BrowserKind::Chromium
    }
}

pub struct CdpDriver {
    browser_id: String,
    kind: BrowserKind,
    registry: Arc<TabRegistry>,
    screencast_mode: ScreencastMode,
    no_network: bool,
    tx: mpsc::UnboundedSender<String>,
    next_id: AtomicU64,
    pending: Arc<DashMap<u64, oneshot::Sender<Result<Value>>>>,
    /// Direct binary response waiters (skips `serde_json::Value` tree allocation for 4K PNGs!).
    pending_binary: Arc<DashMap<u64, oneshot::Sender<Result<Vec<u8>>>>>,
    /// target_id -> CDP flat session_id
    target_sessions: Arc<DashMap<String, String>>,
    /// session_id -> target_id (for main pages)
    session_targets: Arc<DashMap<String, String>>,
    /// session_id -> parent target_id (for OOPIF child iframes)
    oopif_sessions: Arc<DashMap<String, String>>,
    /// target_id -> isolated browserContextId (disposed on close_tab)
    target_contexts: Arc<DashMap<String, String>>,
    alive: Arc<AtomicBool>,
}

impl CdpDriver {
    pub async fn connect(
        browser_id: String,
        probe: CdpProbe,
        registry: Arc<TabRegistry>,
        screencast_mode: ScreencastMode,
    ) -> Result<Arc<Self>> {
        Self::connect_with_options(browser_id, probe, registry, screencast_mode, false).await
    }

    pub async fn connect_with_options(
        browser_id: String,
        probe: CdpProbe,
        registry: Arc<TabRegistry>,
        screencast_mode: ScreencastMode,
        no_network: bool,
    ) -> Result<Arc<Self>> {
        let (ws_stream, _) = tokio_tungstenite::connect_async(&probe.ws_url)
            .await
            .with_context(|| format!("failed to connect CDP WebSocket {}", probe.ws_url))?;
        let (mut ws_write, mut ws_read) = ws_stream.split();

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<DashMap<u64, oneshot::Sender<Result<Value>>>> = Arc::new(DashMap::new());
        let pending_binary: Arc<DashMap<u64, oneshot::Sender<Result<Vec<u8>>>>> =
            Arc::new(DashMap::new());
        let target_sessions = Arc::new(DashMap::new());
        let session_targets = Arc::new(DashMap::new());
        let oopif_sessions = Arc::new(DashMap::new());
        let alive = Arc::new(AtomicBool::new(true));

        let record = Arc::new(BrowserRecord::new(
            browser_id.clone(),
            probe.kind,
            probe.kind.display_name().to_string(),
            probe.version.clone(),
            probe.ws_url.clone(),
            BrowserCapabilities::cdp(screencast_mode != ScreencastMode::Off),
            &registry.clock,
        ));
        registry.register_browser(record);

        let driver = Arc::new(Self {
            browser_id: browser_id.clone(),
            kind: probe.kind,
            registry: registry.clone(),
            screencast_mode,
            no_network,
            tx: tx.clone(),
            next_id: AtomicU64::new(1),
            pending: pending.clone(),
            pending_binary: pending_binary.clone(),
            target_sessions: target_sessions.clone(),
            session_targets: session_targets.clone(),
            oopif_sessions: oopif_sessions.clone(),
            target_contexts: Arc::new(DashMap::new()),
            alive: alive.clone(),
        });

        // Writer task
        let alive_w = alive.clone();
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if ws_write.send(Message::Text(msg.into())).await.is_err() {
                    break;
                }
            }
            alive_w.store(false, Ordering::SeqCst);
        });

        // Reader & event dispatcher task
        let driver_r = driver.clone();
        tokio::spawn(async move {
            while let Some(frame) = ws_read.next().await {
                match frame {
                    Ok(Message::Text(txt)) => {
                        // Zero-allocation drop of Network.* event storm in --no-network high-throughput mode
                        if driver_r.no_network && txt.contains("\"method\":\"Network.") {
                            continue;
                        }
                        // Zero-Value fast paths for large base64 screenshot & screencast payloads
                        if driver_r.try_handle_binary_reply(&txt) {
                            continue;
                        }
                        if driver_r.try_handle_screencast_frame(&txt) {
                            continue;
                        }
                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                            driver_r.handle_incoming(val);
                        }
                    }
                    Ok(Message::Close(f)) => {
                        tracing::warn!("CDP WebSocket closed for {}: {:?}", driver_r.browser_id, f);
                        break;
                    }
                    Err(e) => {
                        tracing::warn!("CDP WebSocket error for {}: {e}", driver_r.browser_id);
                        break;
                    }
                    _ => {}
                }
            }
            driver_r.alive.store(false, Ordering::SeqCst);
            let keys: Vec<u64> = driver_r.pending.iter().map(|e| *e.key()).collect();
            for k in keys {
                if let Some((_, ch)) = driver_r.pending.remove(&k) {
                    let _ = ch.send(Err(anyhow!("CDP WebSocket closed")));
                }
            }
            let bkeys: Vec<u64> = driver_r.pending_binary.iter().map(|e| *e.key()).collect();
            for k in bkeys {
                if let Some((_, ch)) = driver_r.pending_binary.remove(&k) {
                    let _ = ch.send(Err(anyhow!("CDP WebSocket closed")));
                }
            }
        });

        // Enable target discovery & auto-attach for existing and future tabs + OOPIFs
        let _ = driver
            .send_cmd(None, "Target.setDiscoverTargets", json!({ "discover": true }))
            .await;
        let _ = driver
            .send_cmd(
                None,
                "Target.setAutoAttach",
                json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": false,
                    "flatten": true
                }),
            )
            .await;

        // Fetch existing targets immediately so tabs are populated before connect() returns
        if let Ok(res) = driver.send_cmd(None, "Target.getTargets", json!({})).await
            && let Some(list) = res.get("targetInfos").and_then(|v| v.as_array())
        {
            for info in list {
                if info.get("type").and_then(|v| v.as_str()) == Some("page") {
                    let tid = info
                        .get("targetId")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let url = info
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let title = info
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    if !tid.is_empty() && !url.starts_with("devtools://") {
                        driver
                            .registry
                            .upsert_tab(&driver.browser_id, driver.kind, tid, url, title);
                        let _ = driver.ensure_attached(tid).await;
                    }
                }
            }
        }

        Ok(driver)
    }

    /// Fast path for `Page.captureScreenshot` replies: extracts `"id"` and base64 `"data"`
    /// directly from the WebSocket text slice without allocating a generic `serde_json::Value` tree.
    fn try_handle_binary_reply(&self, txt: &str) -> bool {
        if self.pending_binary.is_empty() {
            return false;
        }
        let Some(id) = extract_fast_reply_id(txt) else {
            return false;
        };
        let Some((_, ch)) = self.pending_binary.remove(&id) else {
            return false;
        };
        if let Some(b64) = extract_fast_data_field(txt) {
            let decoded = B64.decode(b64).context("decode screenshot base64");
            let _ = ch.send(decoded);
        } else if let Ok(val) = serde_json::from_str::<Value>(txt) {
            if let Some(err) = val.get("error") {
                let msg = err
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("CDP error");
                let _ = ch.send(Err(anyhow!("CDP error: {msg}")));
            } else if let Some(b64) = val
                .get("result")
                .and_then(|r| r.get("data"))
                .and_then(|v| v.as_str())
            {
                let _ = ch.send(B64.decode(b64).context("decode screenshot base64"));
            } else {
                let _ = ch.send(Err(anyhow!("missing screenshot data")));
            }
        } else {
            let _ = ch.send(Err(anyhow!("malformed CDP screenshot response")));
        }
        true
    }

    /// Zero-Value fast path for `Page.screencastFrame` push events at 60fps:
    /// extracts CDP target `sessionId`, numeric frame `sessionId`, `timestamp`, and base64 `data`
    /// without allocating a generic JSON tree, and dispatches `Page.screencastFrameAck` *before*
    /// base64 decoding so Chrome's compositor pipeline stays locked at 60fps.
    fn try_handle_screencast_frame(&self, txt: &str) -> bool {
        let head = &txt[..txt.len().min(96)];
        if !head.contains("\"Page.screencastFrame\"") {
            return false;
        }
        let Some(b64) = extract_fast_data_field(txt) else {
            return false;
        };
        // Metadata and sessionIds live after the base64 `"data":"..."` blob
        let after_data_idx = (b64.as_ptr() as usize) - (txt.as_ptr() as usize) + b64.len();
        let tail = &txt[after_data_idx..];

        let target_sid = extract_fast_str_field(tail, "\"sessionId\":\"")
            .or_else(|| extract_fast_str_field(head, "\"sessionId\":\""));
        let Some(target_sid) = target_sid else {
            return false;
        };

        // Ack immediately before decoding base64 so Chromium can begin capturing the next vsync!
        if let Some(frame_sid) = extract_fast_u64_field(tail, "\"sessionId\":") {
            self.send_fire_and_forget(
                Some(target_sid),
                "Page.screencastFrameAck",
                json!({ "sessionId": frame_sid }),
            );
        }

        let Some(tid) = self.session_targets.get(target_sid).map(|r| r.value().clone()) else {
            return true;
        };
        let Some(tab) = self.registry.get_tab_by_target(&self.browser_id, &tid) else {
            return true;
        };

        let compositor_ts_s = extract_fast_f64_field(tail, "\"timestamp\":").unwrap_or(0.0);
        if let Ok(bytes) = B64.decode(b64) {
            let fmt = if bytes.starts_with(b"\x89PNG") {
                ImageFormat::Png
            } else {
                ImageFormat::Jpeg
            };
            tab.push_screencast_frame(bytes, fmt, compositor_ts_s);
            trace!("screencast frame cached (fast-path) for {}", tab.global_id);
        }
        true
    }

    async fn send_binary_cmd(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Vec<u8>> {
        if !self.alive.load(Ordering::Relaxed) {
            bail!("CDP connection to '{}' is closed", self.browser_id);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (otx, orx) = oneshot::channel();
        self.pending_binary.insert(id, otx);

        let mut payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            payload["sessionId"] = Value::String(sid.to_string());
        }
        let text = serde_json::to_string(&payload)?;
        if self.tx.send(text).is_err() {
            self.pending_binary.remove(&id);
            bail!("CDP writer channel closed");
        }

        match tokio::time::timeout(Duration::from_secs(15), orx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => bail!("CDP binary response channel dropped for {method}"),
            Err(_) => {
                self.pending_binary.remove(&id);
                bail!("CDP timeout waiting for {method}")
            }
        }
    }

    pub async fn send_cmd(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        if !self.alive.load(Ordering::Relaxed) {
            bail!("CDP connection to '{}' is closed", self.browser_id);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (otx, orx) = oneshot::channel();
        self.pending.insert(id, otx);

        let mut payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            payload["sessionId"] = Value::String(sid.to_string());
        }
        let text = serde_json::to_string(&payload)?;
        if self.tx.send(text).is_err() {
            self.pending.remove(&id);
            bail!("CDP writer channel closed");
        }

        match tokio::time::timeout(Duration::from_secs(15), orx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => bail!("CDP response channel dropped for {method}"),
            Err(_) => {
                self.pending.remove(&id);
                bail!("CDP timeout waiting for {method}")
            }
        }
    }

    fn send_fire_and_forget(&self, session_id: Option<&str>, method: &str, params: Value) {
        if !self.alive.load(Ordering::Relaxed) {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            payload["sessionId"] = Value::String(sid.to_string());
        }
        if let Ok(text) = serde_json::to_string(&payload) {
            let _ = self.tx.send(text);
        }
    }

    async fn ensure_attached(&self, target_id: &str) -> Result<String> {
        if let Some(sid) = self.target_sessions.get(target_id) {
            return Ok(sid.value().clone());
        }
        let res = self
            .send_cmd(
                None,
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
            )
            .await?;
        let sid = res
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing sessionId in attachToTarget"))?
            .to_string();
        self.target_sessions.insert(target_id.to_string(), sid.clone());
        self.session_targets.insert(sid.clone(), target_id.to_string());
        self.init_page_session(sid.clone()).await;
        Ok(sid)
    }

    async fn init_page_session(&self, sid: String) {
        // Enable push streams immediately in parallel (fire-and-forget for speed)
        self.send_fire_and_forget(Some(&sid), "Page.enable", json!({}));
        self.send_fire_and_forget(
            Some(&sid),
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": TABFS_RUNTIME_JS }),
        );
        self.send_fire_and_forget(Some(&sid), "Runtime.enable", json!({}));
        self.send_fire_and_forget(Some(&sid), "Log.enable", json!({}));
        if !self.no_network {
            self.send_fire_and_forget(
                Some(&sid),
                "Network.enable",
                json!({ "maxTotalBufferSize": 16_777_216, "maxResourceBufferSize": 4_194_304 }),
            );
        }
        self.send_fire_and_forget(
            Some(&sid),
            "Target.setAutoAttach",
            json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": false,
                "flatten": true
            }),
        );
        match self.screencast_mode {
            ScreencastMode::Off => {}
            ScreencastMode::Jpeg => {
                self.send_fire_and_forget(
                    Some(&sid),
                    "Page.startScreencast",
                    json!({ "format": "jpeg", "quality": 88, "everyNthFrame": 1 }),
                );
            }
            ScreencastMode::Png => {
                self.send_fire_and_forget(
                    Some(&sid),
                    "Page.startScreencast",
                    json!({ "format": "png", "everyNthFrame": 1 }),
                );
            }
        }
    }

    fn handle_incoming(self: &Arc<Self>, val: Value) {
        // 1. RPC response
        if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
            if let Some((_, ch)) = self.pending.remove(&id) {
                if let Some(err) = val.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("CDP error");
                    let _ = ch.send(Err(anyhow!("CDP error: {msg}")));
                } else {
                    let _ = ch.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                }
            }
            return;
        }

        // 2. Push event
        let Some(method) = val.get("method").and_then(|v| v.as_str()) else {
            return;
        };
        let params = val.get("params").cloned().unwrap_or(Value::Null);
        let session_id = val.get("sessionId").and_then(|v| v.as_str());

        match method {
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                if let Some(info) = params.get("targetInfo")
                    && info.get("type").and_then(|v| v.as_str()) == Some("page")
                {
                    let tid = info
                        .get("targetId")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let url = info
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let title = info
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    if !tid.is_empty() && !url.starts_with("devtools://") {
                        self.registry
                            .upsert_tab(&self.browser_id, self.kind, &tid, url, title);
                        if !self.target_sessions.contains_key(&tid) {
                            let me = self.clone();
                            tokio::spawn(async move {
                                let _ = me.ensure_attached(&tid).await;
                            });
                        }
                    }
                }
            }
            "Target.attachedToTarget" => {
                let sid = params
                    .get("sessionId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let info = params.get("targetInfo");
                let ttype = info
                    .and_then(|i| i.get("type"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let tid = info
                    .and_then(|i| i.get("targetId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();

                if !sid.is_empty() && ttype == "page" && !tid.is_empty() {
                    let url = info
                        .and_then(|i| i.get("url"))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let title = info
                        .and_then(|i| i.get("title"))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    if !url.starts_with("devtools://") {
                        self.registry
                            .upsert_tab(&self.browser_id, self.kind, &tid, url, title);
                        let is_new = !self.session_targets.contains_key(&sid);
                        self.target_sessions.insert(tid.clone(), sid.clone());
                        self.session_targets.insert(sid.clone(), tid);
                        if is_new {
                            let me = self.clone();
                            tokio::spawn(async move {
                                me.init_page_session(sid).await;
                            });
                        }
                    }
                } else if !sid.is_empty() && ttype == "iframe" {
                    // OOPIF child frame attached under a parent page session
                    if let Some(parent_sid) = session_id
                        && let Some(parent_tid) = self.session_targets.get(parent_sid)
                    {
                        self.oopif_sessions
                            .insert(sid.clone(), parent_tid.value().clone());
                        self.send_fire_and_forget(Some(&sid), "Runtime.enable", json!({}));
                    }
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(sid) = params.get("sessionId").and_then(|v| v.as_str()) {
                    if let Some((_, tid)) = self.session_targets.remove(sid) {
                        self.target_sessions.remove(&tid);
                    }
                    self.oopif_sessions.remove(sid);
                }
            }
            "Target.targetDestroyed" => {
                if let Some(tid) = params.get("targetId").and_then(|v| v.as_str()) {
                    if let Some((_, sid)) = self.target_sessions.remove(tid) {
                        self.session_targets.remove(&sid);
                    }
                    self.registry.remove_tab_by_target(&self.browser_id, tid);
                }
            }
            "Target.targetCrashed" => {
                if let Some(tid) = params.get("targetId").and_then(|v| v.as_str())
                    && let Some(tab) = self.registry.get_tab_by_target(&self.browser_id, tid)
                {
                    tab.crashed.store(true, Ordering::SeqCst);
                    let status = params
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("crashed");
                    tab.push_console(
                        ConsoleEntry {
                            ts_ms: unix_now_ms(),
                            level: "error".into(),
                            text: format!("target crashed: {status}"),
                            source: Some("browser".into()),
                        },
                        true,
                        &self.registry.clock,
                    );
                }
            }
            _ => {
                if let Some(sid) = session_id {
                    self.handle_session_event(sid, method, &params);
                }
            }
        }
    }

    fn tab_for_session(&self, session_id: &str) -> Option<Arc<TabEntry>> {
        let tid = self
            .session_targets
            .get(session_id)
            .map(|r| r.value().clone())
            .or_else(|| {
                self.oopif_sessions
                    .get(session_id)
                    .map(|r| r.value().clone())
            })?;
        self.registry.get_tab_by_target(&self.browser_id, &tid)
    }

    fn handle_session_event(&self, session_id: &str, method: &str, params: &Value) {
        let Some(tab) = self.tab_for_session(session_id) else {
            return;
        };

        match method {
            "Runtime.consoleAPICalled" => {
                let level = params
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("log")
                    .to_string();
                let text = params
                    .get("args")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .map(format_remote_object)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                let source = params
                    .get("stackTrace")
                    .and_then(|s| s.get("callFrames"))
                    .and_then(|f| f.as_array())
                    .and_then(|a| a.first())
                    .map(|frame| {
                        let u = frame.get("url").and_then(|v| v.as_str()).unwrap_or("");
                        let l = frame.get("lineNumber").and_then(|v| v.as_u64()).unwrap_or(0);
                        if u.is_empty() {
                            String::new()
                        } else {
                            format!("{u}:{l}")
                        }
                    });
                let is_err = matches!(level.as_str(), "error" | "assert");
                tab.push_console(
                    ConsoleEntry {
                        ts_ms: unix_now_ms(),
                        level,
                        text,
                        source,
                    },
                    is_err,
                    &self.registry.clock,
                );
            }
            "Runtime.exceptionThrown" => {
                let details = params.get("exceptionDetails");
                let msg = details
                    .and_then(|d| d.get("exception"))
                    .and_then(|e| e.get("description"))
                    .and_then(|v| v.as_str())
                    .or_else(|| details.and_then(|d| d.get("text")).and_then(|v| v.as_str()))
                    .unwrap_or("Uncaught exception")
                    .to_string();
                let source = details.map(|d| {
                    let u = d.get("url").and_then(|v| v.as_str()).unwrap_or("");
                    let l = d.get("lineNumber").and_then(|v| v.as_u64()).unwrap_or(0);
                    if u.is_empty() {
                        String::new()
                    } else {
                        format!("{u}:{l}")
                    }
                });
                tab.push_console(
                    ConsoleEntry {
                        ts_ms: unix_now_ms(),
                        level: "exception".into(),
                        text: msg,
                        source,
                    },
                    true,
                    &self.registry.clock,
                );
            }
            "Log.entryAdded" => {
                if let Some(entry) = params.get("entry") {
                    let level = entry
                        .get("level")
                        .and_then(|v| v.as_str())
                        .unwrap_or("info")
                        .to_string();
                    let text = entry
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let source = entry.get("url").and_then(|v| v.as_str()).map(|s| s.to_string());
                    let is_err = level == "error";
                    tab.push_console(
                        ConsoleEntry {
                            ts_ms: unix_now_ms(),
                            level,
                            text,
                            source,
                        },
                        is_err,
                        &self.registry.clock,
                    );
                }
            }
            "Network.requestWillBeSent" => {
                let req_id = params
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                if req_id.is_empty() {
                    return;
                }
                let req = params.get("request");
                let method = req
                    .and_then(|r| r.get("method"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("GET")
                    .to_string();
                let url = req
                    .and_then(|r| r.get("url"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let resource_type = params
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Other")
                    .to_string();
                let headers = extract_headers(req.and_then(|r| r.get("headers")));
                let post_data = req
                    .and_then(|r| r.get("postData"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let mtime = self.registry.clock.next();
                tab.network.write().upsert_request(
                    req_id,
                    method,
                    url,
                    resource_type,
                    headers,
                    post_data,
                    mtime,
                );
            }
            "Network.responseReceived" => {
                let req_id = params
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if let Some(resp) = params.get("response") {
                    let status = resp
                        .get("status")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u16;
                    let status_text = resp
                        .get("statusText")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let mime_type = resp
                        .get("mimeType")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let headers = extract_headers(resp.get("headers"));
                    let bytes = resp
                        .get("encodedDataLength")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let mtime = self.registry.clock.next();
                    tab.network.write().record_response(
                        req_id,
                        status,
                        status_text,
                        mime_type,
                        headers,
                        bytes,
                        mtime,
                    );
                }
            }
            "Network.loadingFinished" => {
                let req_id = params
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let bytes = params
                    .get("encodedDataLength")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let mtime = self.registry.clock.next();
                tab.network.write().record_finished(req_id, bytes, mtime);
            }
            "Network.loadingFailed" => {
                let req_id = params
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let err_txt = params
                    .get("errorText")
                    .and_then(|v| v.as_str())
                    .unwrap_or("failed")
                    .to_string();
                let mtime = self.registry.clock.next();
                tab.network.write().record_failed(req_id, err_txt, mtime);
            }
            "Page.frameStartedLoading" => {
                // Only mark the tab loading for main-frame navigations (frameId == target_id);
                // background sub-frame/analytics iframes must not stall `skip-loading` recordings.
                if params.get("frameId").and_then(|v| v.as_str()) == Some(tab.target_id.as_str()) {
                    tab.loading.store(true, Ordering::Relaxed);
                }
            }
            "Page.frameStoppedLoading" => {
                if params.get("frameId").and_then(|v| v.as_str()) == Some(tab.target_id.as_str()) {
                    tab.loading.store(false, Ordering::Relaxed);
                }
            }
            "Page.frameNavigated" => {
                if let Some(frame) = params.get("frame")
                    && frame.get("parentId").is_none()
                    && let Some(u) = frame.get("url").and_then(|v| v.as_str())
                {
                    tab.update_url_title(Some(u.to_string()), None, &self.registry.clock);
                }
            }
            "Page.frameResized" => {
                *tab.viewport.write() = None;
                tab.bump_mutation(&self.registry.clock);
            }
            "Page.domContentEventFired" | "Page.loadEventFired" => {
                tab.loading.store(false, Ordering::Relaxed);
                tab.bump_mutation(&self.registry.clock);
                if tab.cursor_enabled.load(Ordering::Relaxed)
                    && let Some((cx, cy)) = *tab.cursor_pos.read()
                {
                    self.send_fire_and_forget(
                        Some(session_id),
                        "Runtime.evaluate",
                        json!({
                            "expression": format!("if(window.__tabfsOverlay)window.__tabfsOverlay.moveTo({cx:.2},{cy:.2});")
                        }),
                    );
                }
            }
            "Page.screencastFrame" => {
                if let Some(frame_sid) = params.get("sessionId").and_then(|v| v.as_u64()) {
                    self.send_fire_and_forget(
                        Some(session_id),
                        "Page.screencastFrameAck",
                        json!({ "sessionId": frame_sid }),
                    );
                }
                let compositor_ts_s = params
                    .get("metadata")
                    .and_then(|m| m.get("timestamp"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                if let Some(data_b64) = params.get("data").and_then(|v| v.as_str())
                    && let Ok(bytes) = B64.decode(data_b64)
                {
                    let fmt = if bytes.starts_with(b"\x89PNG") {
                        ImageFormat::Png
                    } else {
                        ImageFormat::Jpeg
                    };
                    tab.push_screencast_frame(bytes, fmt, compositor_ts_s);
                    trace!("screencast frame cached for {}", tab.global_id);
                }
            }
            _ => {}
        }
    }

    async fn eval_in_session(&self, sid: &str, expression: &str) -> Result<String> {
        let mut last_err = None;
        for attempt in 0..2 {
            let res = match self
                .send_cmd(
                    Some(sid),
                    "Runtime.evaluate",
                    json!({
                        "expression": expression,
                        "returnByValue": true,
                        "awaitPromise": true,
                        "userGesture": true
                    }),
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    let msg = e.to_string();
                    if attempt == 0
                        && (msg.contains("Execution context was destroyed")
                            || msg.contains("Cannot find context"))
                    {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        last_err = Some(e);
                        continue;
                    }
                    return Err(e);
                }
            };

            if let Some(exc) = res.get("exceptionDetails") {
                let msg = exc
                    .get("exception")
                    .and_then(|e| e.get("description"))
                    .and_then(|v| v.as_str())
                    .or_else(|| exc.get("text").and_then(|v| v.as_str()))
                    .unwrap_or("JS evaluation error");
                bail!("{msg}");
            }

            let result_obj = res.get("result").unwrap_or(&Value::Null);
            if let Some(val) = result_obj.get("value") {
                return match val {
                    Value::String(s) => Ok(s.clone()),
                    Value::Null => Ok("null".to_string()),
                    other => Ok(serde_json::to_string_pretty(other)?),
                };
            } else if let Some(desc) = result_obj.get("description").and_then(|v| v.as_str()) {
                return Ok(desc.to_string());
            } else {
                return Ok("undefined".to_string());
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("Runtime.evaluate failed")))
    }

    async fn eval_a11y_in_session(&self, sid: &str) -> Result<String> {
        let raw = self.eval_in_session(sid, A11Y_CALL_JS).await?;
        if raw == NEEDS_INIT_SENTINEL {
            self.eval_in_session(sid, &a11y_bootstrap_js()).await
        } else {
            Ok(raw)
        }
    }

    async fn resolve_target_in_session(
        &self,
        sid: &str,
        target: &str,
        fill_value: Option<&str>,
        select_value: Option<&str>,
    ) -> Result<String> {
        let raw = self
            .eval_in_session(sid, &resolve_call_js(target, fill_value, select_value))
            .await?;
        if raw == NEEDS_INIT_SENTINEL {
            self.eval_in_session(sid, &resolve_target_js(target, fill_value, select_value))
                .await
        } else {
            Ok(raw)
        }
    }

    /// Direct CDP `Page.captureScreenshot` with `optimizeForSpeed` option (used for benchmarks & fresh capture).
    pub async fn capture_screenshot_direct(
        &self,
        tab: &TabEntry,
        format: ImageFormat,
        optimize_for_speed: bool,
    ) -> Result<Vec<u8>> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        let params = match format {
            ImageFormat::Png => json!({
                "format": "png",
                "optimizeForSpeed": optimize_for_speed
            }),
            ImageFormat::Jpeg => json!({
                "format": "jpeg",
                "quality": 92,
                "optimizeForSpeed": optimize_for_speed
            }),
        };
        self.send_binary_cmd(Some(&sid), "Page.captureScreenshot", params)
            .await
    }

    /// High-quality preset screenshot capture (1x viewport, 2x Retina HiDPI, true 4K 3840px,
    /// full scrollable page, or q92 JPEG) using cached viewport dimensions when available to avoid
    /// extra `Page.getLayoutMetrics` round-trips.
    pub async fn capture_screenshot_preset(
        &self,
        tab: &TabEntry,
        preset: ScreenshotPreset,
    ) -> Result<Vec<u8>> {
        const MAX_TEXTURE_SIDE: f64 = 16_384.0;
        let sid = self.ensure_attached(&tab.target_id).await?;

        match preset {
            ScreenshotPreset::ViewportPng => {
                self.capture_screenshot_direct(tab, ImageFormat::Png, true)
                    .await
            }
            ScreenshotPreset::ViewportJpeg => {
                self.capture_screenshot_direct(tab, ImageFormat::Jpeg, true)
                    .await
            }
            ScreenshotPreset::Retina2xPng | ScreenshotPreset::Ultra4kPng => {
                let (vw, vh) = if let Some((w, h, _)) = *tab.viewport.read()
                    && w > 0.0
                    && h > 0.0
                {
                    (w, h)
                } else {
                    let m = self
                        .send_cmd(Some(&sid), "Page.getLayoutMetrics", json!({}))
                        .await?;
                    let w = m
                        .pointer("/cssVisualViewport/clientWidth")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(1280.0);
                    let h = m
                        .pointer("/cssVisualViewport/clientHeight")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(800.0);
                    *tab.viewport.write() = Some((w, h, 1.0));
                    (w, h)
                };
                let target_scale = match preset {
                    ScreenshotPreset::Retina2xPng => 2.0,
                    ScreenshotPreset::Ultra4kPng => (3840.0 / vw).max(1.0),
                    _ => 1.0,
                };
                let safe_scale = target_scale.min(MAX_TEXTURE_SIDE / vw.max(vh));
                let params = json!({
                    "format": "png",
                    "optimizeForSpeed": true,
                    "captureBeyondViewport": false,
                    "clip": {
                        "x": 0,
                        "y": 0,
                        "width": vw,
                        "height": vh,
                        "scale": safe_scale
                    }
                });
                self.send_binary_cmd(Some(&sid), "Page.captureScreenshot", params)
                    .await
            }
            ScreenshotPreset::FullPagePng => {
                let m = self
                    .send_cmd(Some(&sid), "Page.getLayoutMetrics", json!({}))
                    .await?;
                let vw = m
                    .pointer("/cssVisualViewport/clientWidth")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(1280.0);
                let ch = m
                    .pointer("/cssContentSize/height")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(800.0)
                    .min(MAX_TEXTURE_SIDE);
                let cw = m
                    .pointer("/cssContentSize/width")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(vw)
                    .max(vw)
                    .min(MAX_TEXTURE_SIDE);
                let params = json!({
                    "format": "png",
                    "optimizeForSpeed": true,
                    "captureBeyondViewport": true,
                    "clip": {
                        "x": 0,
                        "y": 0,
                        "width": cw,
                        "height": ch,
                        "scale": 1.0
                    }
                });
                self.send_binary_cmd(Some(&sid), "Page.captureScreenshot", params)
                    .await
            }
        }
    }

    async fn apply_cdp_viewport(
        &self,
        sid: &str,
        _tab: &TabEntry,
        spec: Option<ViewportSpec>,
    ) -> Result<()> {
        if let Some(vp) = spec {
            self.send_cmd(
                Some(sid),
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": vp.width,
                    "height": vp.height,
                    "deviceScaleFactor": vp.dpr,
                    "mobile": vp.mobile,
                    "screenWidth": vp.width,
                    "screenHeight": vp.height,
                }),
            )
            .await?;
        } else {
            self.send_cmd(Some(sid), "Emulation.clearDeviceMetricsOverride", json!({}))
                .await?;
            // Wait two animation frames so `window.innerWidth`/`innerHeight` reflect the restored
            // native window size immediately for subsequent `eval`/`screenshot` reads.
            let _ = self
                .eval_in_session(
                    sid,
                    "new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))",
                )
                .await;
        }
        Ok(())
    }

    pub async fn capture_screenshot_custom(
        &self,
        tab: &TabEntry,
        spec: CustomScreenshotSpec,
    ) -> Result<Vec<u8>> {
        const MAX_TEXTURE_SIDE: f64 = 16_384.0;
        let _guard = tab.emulation_lock.lock().await;
        let sid = self.ensure_attached(&tab.target_id).await?;
        let prev_override = *tab.viewport_override.read();
        let dpr = spec.dpr();
        let temp_vp = ViewportSpec {
            width: spec.width,
            height: spec.height,
            dpr,
            mobile: spec.mobile,
        };

        self.apply_cdp_viewport(&sid, tab, Some(temp_vp)).await?;

        let capture_res = if spec.full_page {
            let ch = match self
                .send_cmd(Some(&sid), "Page.getLayoutMetrics", json!({}))
                .await
            {
                Ok(m) => m
                    .pointer("/cssContentSize/height")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(spec.height as f64),
                Err(_) => spec.height as f64,
            }
            .max(spec.height as f64)
            .min(MAX_TEXTURE_SIDE / dpr);

            let mut params = match spec.format {
                ImageFormat::Png => json!({
                    "format": "png",
                    "optimizeForSpeed": true,
                    "captureBeyondViewport": true
                }),
                ImageFormat::Jpeg => json!({
                    "format": "jpeg",
                    "quality": 92,
                    "optimizeForSpeed": true,
                    "captureBeyondViewport": true
                }),
            };
            params["clip"] = json!({
                "x": 0,
                "y": 0,
                "width": spec.width as f64,
                "height": ch,
                "scale": 1.0
            });
            self.send_binary_cmd(Some(&sid), "Page.captureScreenshot", params)
                .await
        } else {
            let params = match spec.format {
                ImageFormat::Png => json!({
                    "format": "png",
                    "optimizeForSpeed": true,
                    "captureBeyondViewport": false
                }),
                ImageFormat::Jpeg => json!({
                    "format": "jpeg",
                    "quality": 92,
                    "optimizeForSpeed": true,
                    "captureBeyondViewport": false
                }),
            };
            self.send_binary_cmd(Some(&sid), "Page.captureScreenshot", params)
                .await
        };

        // Always restore persistent viewport override (or native window metrics)
        let _ = self.apply_cdp_viewport(&sid, tab, prev_override).await;
        capture_res
    }

    /// Smoothly glides the cursor along an organic quadratic Bezier + asymmetric minimum-jerk
    /// trajectory while dispatching real `Input.dispatchMouseEvent(mouseMoved)` so CSS `:hover`
    /// states light up natively.
    async fn glide_cursor(&self, sid: &str, tab: &TabEntry, tx: f64, ty: f64) {
        let (vw, vh) = match *tab.viewport.read() {
            Some((w, h, _)) if w > 0.0 && h > 0.0 => (w, h),
            _ => (1280.0, 800.0),
        };
        let (fx, fy) = tab
            .cursor_pos
            .read()
            .unwrap_or((vw * 0.5, vh * 0.52));
        let dist = (tx - fx).hypot(ty - fy);
        if dist < 2.0 {
            *tab.cursor_pos.write() = Some((tx, ty));
            self.send_fire_and_forget(
                Some(sid),
                "Runtime.evaluate",
                json!({
                    "expression": format!("if(window.__tabfsOverlay)window.__tabfsOverlay.moveTo({tx:.2},{ty:.2});")
                }),
            );
            return;
        }

        // Fitts's law duration clamped to a brisk, natural 260..620 ms glide
        let fitts = 260.0 + 135.0 * (dist / 80.0 + 1.0).log2();
        let dur_ms = (fitts * 0.65 + 14.0 * dist.sqrt()).clamp(260.0, 620.0);
        let steps = (dur_ms / 16.666).round().clamp(12.0, 42.0) as usize;
        let step_dur = Duration::from_micros(((dur_ms * 1000.0) / (steps as f64)).round() as u64);

        // Pick upward / downward / flat Bezier arc that stays within viewport bounds
        let (cx, cy) = choose_bezier_control(fx, fy, tx, ty, vw, vh);
        let follow = (0.018_f64).min(4.5 / dist.max(1.0));
        let warp = (0.5_f64).ln() / (0.4_f64).ln();
        let bump_a = 8.6_f64;
        let bump_b = 1.4_f64;
        let bump_peak =
            (bump_a / (bump_a + bump_b)).powf(bump_a) * (bump_b / (bump_a + bump_b)).powf(bump_b);

        let mut ticker = tokio::time::interval(step_dur);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        for i in 1..=steps {
            ticker.tick().await;
            let t = (i as f64) / (steps as f64);
            let u_w = t.clamp(0.0, 1.0).powf(warp);
            let min_jerk = u_w * u_w * u_w * (10.0 - 15.0 * u_w + 6.0 * u_w * u_w);
            let bump = if t <= 0.0 || t >= 1.0 {
                0.0
            } else {
                (t.powf(bump_a) * (1.0 - t).powf(bump_b)) / bump_peak
            };
            let p = min_jerk + follow * bump;
            let (px, py) = if p <= 1.0 {
                let r = 1.0 - p;
                (
                    r * r * fx + 2.0 * r * p * cx + p * p * tx,
                    r * r * fy + 2.0 * r * p * cy + p * p * ty,
                )
            } else {
                let dtx = tx - cx;
                let dty = ty - cy;
                let len = dtx.hypot(dty).max(1.0);
                let past = (p - 1.0) * dist;
                (tx + (dtx / len) * past, ty + (dty / len) * past)
            };

            self.send_fire_and_forget(
                Some(sid),
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": px, "y": py }),
            );
            self.send_fire_and_forget(
                Some(sid),
                "Runtime.evaluate",
                json!({
                    "expression": format!("if(window.__tabfsOverlay)window.__tabfsOverlay.moveTo({px:.2},{py:.2});")
                }),
            );
        }

        *tab.cursor_pos.write() = Some((tx, ty));
    }

    async fn dispatch_mouse_click(&self, sid: &str, x: f64, y: f64, double: bool) -> Result<()> {
        let clicks = if double { 2 } else { 1 };
        // Pipeline mouseMoved + mousePressed over the ordered CDP WebSocket and await only
        // the final mouseReleased so 3 sequential RTTs collapse into 1 RTT.
        self.send_fire_and_forget(
            Some(sid),
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": x, "y": y }),
        );
        for click_count in 1..=clicks {
            self.send_fire_and_forget(
                Some(sid),
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": x,
                    "y": y,
                    "button": "left",
                    "clickCount": click_count
                }),
            );
            if click_count < clicks {
                self.send_fire_and_forget(
                    Some(sid),
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseReleased",
                        "x": x,
                        "y": y,
                        "button": "left",
                        "clickCount": click_count
                    }),
                );
            } else {
                self.send_cmd(
                    Some(sid),
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseReleased",
                        "x": x,
                        "y": y,
                        "button": "left",
                        "clickCount": click_count
                    }),
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn dispatch_key(&self, sid: &str, key: &str) -> Result<()> {
        let (k, code, vk, text) = map_key_spec(key);
        let mut down = json!({
            "type": "keyDown",
            "key": k,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk
        });
        if !text.is_empty() {
            down["text"] = Value::String(text.clone());
            down["unmodifiedText"] = Value::String(text);
        }
        self.send_fire_and_forget(Some(sid), "Input.dispatchKeyEvent", down);
        self.send_cmd(
            Some(sid),
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": k,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk
            }),
        )
        .await?;
        Ok(())
    }
}

#[async_trait]
impl BrowserDriver for CdpDriver {
    fn browser_id(&self) -> &str {
        &self.browser_id
    }

    fn kind(&self) -> BrowserKind {
        self.kind
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    async fn eval_js(&self, tab: &TabEntry, expression: &str) -> Result<String> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        self.eval_in_session(&sid, expression).await
    }

    async fn a11y_snapshot(&self, tab: &TabEntry) -> Result<A11ySnapshot> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        let raw = self.eval_a11y_in_session(&sid).await?;
        let mut snap = parse_a11y_json(&raw)?;

        // Also inspect any attached OOPIF child frames belonging to this tab!
        let oopifs: Vec<String> = self
            .oopif_sessions
            .iter()
            .filter(|e| e.value() == &tab.target_id)
            .map(|e| e.key().clone())
            .collect();

        let mut next_seq = snap.elements.len();
        for (idx, child_sid) in oopifs.into_iter().enumerate() {
            if let Ok(child_raw) = self.eval_a11y_in_session(&child_sid).await
                && let Ok(child_snap) = parse_a11y_json(&child_raw)
            {
                for mut el in child_snap.elements {
                    next_seq += 1;
                    el.r#ref = format!("e{next_seq}");
                    el.frame = format!("oopif#{}", idx + 1);
                    el.oopif_session = Some(child_sid.clone());
                    snap.elements.push(el);
                }
            }
        }

        // Sync tab URL/title if drifted
        if !snap.url.is_empty() {
            tab.update_url_title(
                Some(snap.url.clone()),
                Some(snap.title.clone()),
                &self.registry.clock,
            );
        }
        Ok(snap)
    }

    async fn dom_markdown(&self, tab: &TabEntry) -> Result<String> {
        default_dom_markdown(self, tab).await
    }

    async fn text_content(&self, tab: &TabEntry) -> Result<String> {
        default_text_content(self, tab).await
    }

    async fn html_content(&self, tab: &TabEntry) -> Result<String> {
        default_html_content(self, tab).await
    }

    async fn cookies_json(&self, tab: &TabEntry) -> Result<String> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        let url = tab.url.read().clone();
        let params = if url.starts_with("http://") || url.starts_with("https://") {
            json!({ "urls": [url] })
        } else {
            json!({})
        };
        let res = self.send_cmd(Some(&sid), "Network.getCookies", params).await?;
        let cookies = res.get("cookies").cloned().unwrap_or_else(|| json!([]));
        let mut s = serde_json::to_string_pretty(&cookies)?;
        s.push('\n');
        Ok(s)
    }

    async fn storage_json(&self, tab: &TabEntry) -> Result<String> {
        default_storage_json(self, tab).await
    }

    async fn screenshot(&self, tab: &TabEntry, format: ImageFormat) -> Result<Vec<u8>> {
        // Fast path: if GPU-compositor screencast is active and Chromium rendered + pushed a
        // brand-new frame strictly AFTER the last mutation's watermark (both seq AND timestamp),
        // serve straight from RAM in <0.3 ms!
        if self.screencast_mode != ScreencastMode::Off {
            let last_mut_unix = *tab.last_mutation_unix_s.read();
            let min_seq = tab.last_mutation_sc_seq.load(Ordering::SeqCst);
            if let Some(frame) = tab.screencast_frame.read().clone()
                && frame.format == format
                && frame.seq > min_seq
                && frame.compositor_ts_s >= last_mut_unix
            {
                return Ok((*frame.bytes).clone());
            }
        }

        // Fresh direct capture with Chromium's fast Skia PNG/JPEG encoder (`optimizeForSpeed: true`)
        self.capture_screenshot_direct(tab, format, true).await
    }

    async fn screenshot_preset(
        &self,
        tab: &TabEntry,
        preset: ScreenshotPreset,
    ) -> Result<Vec<u8>> {
        if preset == ScreenshotPreset::ViewportPng || preset == ScreenshotPreset::ViewportJpeg {
            return self.screenshot(tab, preset.format()).await;
        }
        self.capture_screenshot_preset(tab, preset).await
    }

    async fn set_viewport(&self, tab: &TabEntry, spec: Option<ViewportSpec>) -> Result<()> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        self.apply_cdp_viewport(&sid, tab, spec).await?;
        *tab.viewport_override.write() = spec;
        if let Some(vp) = spec {
            *tab.viewport.write() = Some((vp.width as f64, vp.height as f64, vp.dpr));
        } else {
            *tab.viewport.write() = None;
        }
        Ok(())
    }

    async fn screenshot_custom(
        &self,
        tab: &TabEntry,
        spec: CustomScreenshotSpec,
    ) -> Result<Vec<u8>> {
        self.capture_screenshot_custom(tab, spec).await
    }

    async fn start_recording_screencast(
        &self,
        tab: &TabEntry,
        _max_w: u32,
        _max_h: u32,
    ) -> Result<bool> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        // Lossless PNG at native display pixel resolution (e.g. 2880x1800 on 2x Retina)
        // avoids JPEG 4:2:0 ringing around crisp UI typography while sustaining 60fps.
        self.send_cmd(
            Some(&sid),
            "Page.startScreencast",
            json!({
                "format": "png",
                "everyNthFrame": 1
            }),
        )
        .await?;
        Ok(true)
    }

    async fn stop_recording_screencast(&self, tab: &TabEntry) -> Result<()> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        let _ = self.send_cmd(Some(&sid), "Page.stopScreencast", json!({})).await;
        Ok(())
    }

    async fn install_video_overlay(
        &self,
        tab: &TabEntry,
        show_cursor: bool,
        init_x: f64,
        init_y: f64,
        ff_label: Option<&str>,
    ) -> Result<()> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        let js = crate::js::cursor_overlay_init_js(show_cursor, init_x, init_y, ff_label);
        // Remove previous document-init overlay script if any
        let old_id = tab.overlay_script_id.write().take();
        if let Some(id) = old_id {
            let _ = self
                .send_cmd(
                    Some(&sid),
                    "Page.removeScriptToEvaluateOnNewDocument",
                    json!({ "identifier": id }),
                )
                .await;
        }
        // Register for future navigations so cursor/badge persists seamlessly across page loads
        if let Ok(res) = self
            .send_cmd(
                Some(&sid),
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": js }),
            )
            .await
            && let Some(id) = res.get("identifier").and_then(|v| v.as_str())
        {
            *tab.overlay_script_id.write() = Some(id.to_string());
        }
        let _ = self.eval_in_session(&sid, &js).await;
        Ok(())
    }

    async fn set_overlay_speed(
        &self,
        tab: &TabEntry,
        multiplier: u32,
        badge: Option<&str>,
    ) -> Result<()> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        let bjson = serde_json::to_string(&badge).unwrap_or_else(|_| "null".to_string());
        let js = format!(
            "if (window.__tabfsOverlay) window.__tabfsOverlay.setSpeed({multiplier}, {bjson});"
        );
        let _ = self.eval_in_session(&sid, &js).await;
        Ok(())
    }

    async fn remove_video_overlay(&self, tab: &TabEntry) -> Result<()> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        let old_id = tab.overlay_script_id.write().take();
        if let Some(id) = old_id {
            let _ = self
                .send_cmd(
                    Some(&sid),
                    "Page.removeScriptToEvaluateOnNewDocument",
                    json!({ "identifier": id }),
                )
                .await;
        }
        let _ = self
            .eval_in_session(
                &sid,
                "if (window.__tabfsOverlay) window.__tabfsOverlay.destroy();",
            )
            .await;
        Ok(())
    }

    async fn network_body(&self, tab: &TabEntry, request_id: &str) -> Result<Vec<u8>> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        let res = self
            .send_cmd(
                Some(&sid),
                "Network.getResponseBody",
                json!({ "requestId": request_id }),
            )
            .await?;
        let body = res
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let is_b64 = res
            .get("base64Encoded")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let bytes = if is_b64 {
            B64.decode(body).unwrap_or_else(|_| body.as_bytes().to_vec())
        } else {
            body.as_bytes().to_vec()
        };
        tab.network.write().set_body(request_id, bytes.clone());
        Ok(bytes)
    }

    async fn execute_command(&self, tab: &TabEntry, cmd: &CtlCommand) -> Result<Option<String>> {
        let sid = self.ensure_attached(&tab.target_id).await?;
        match cmd {
            CtlCommand::Click { target, double } => {
                let (x, y) = if let Some(coords) = parse_xy(target) {
                    coords
                } else if let Some(coords) = cached_in_viewport_center(tab, target) {
                    // 1-RTT fast path: `@eN` came from the current mutation_gen and is already
                    // strictly inside the viewport — skip redundant Runtime.evaluate RTT!
                    coords
                } else {
                    let raw = self
                        .resolve_target_in_session(&sid, target, None, None)
                        .await?;
                    let v: Value = serde_json::from_str(&raw)?;
                    if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                        let err = v
                            .get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("target not found");
                        bail!("{err}");
                    }
                    (
                        v.get("x").and_then(|n| n.as_f64()).unwrap_or(0.0),
                        v.get("y").and_then(|n| n.as_f64()).unwrap_or(0.0),
                    )
                };
                if tab.cursor_enabled.load(Ordering::Relaxed) {
                    self.glide_cursor(&sid, tab, x, y).await;
                    let _ = self
                        .eval_in_session(
                            &sid,
                            &format!(
                                "if (window.__tabfsOverlay) window.__tabfsOverlay.clickAt({x:.2}, {y:.2}, 'left');"
                            ),
                        )
                        .await;
                    // Brief press anticipation beat so click ring starts cleanly on video
                    tokio::time::sleep(Duration::from_millis(55)).await;
                }
                tab.record_timeline_click(x, y, "left", Some(target));
                self.dispatch_mouse_click(&sid, x, y, *double).await?;
                if tab.cursor_enabled.load(Ordering::Relaxed) {
                    // Let the expanding click ring remain visible briefly before next action
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
                Ok(Some(format!("clicked {target} at ({x:.0},{y:.0})")))
            }
            CtlCommand::Hover { target } => {
                let (x, y) = if let Some(coords) = parse_xy(target) {
                    coords
                } else if let Some(coords) = cached_in_viewport_center(tab, target) {
                    coords
                } else {
                    let raw = self
                        .resolve_target_in_session(&sid, target, None, None)
                        .await?;
                    let v: Value = serde_json::from_str(&raw)?;
                    if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                        bail!(
                            "{}",
                            v.get("error")
                                .and_then(|e| e.as_str())
                                .unwrap_or("target not found")
                        );
                    }
                    (
                        v.get("x").and_then(|n| n.as_f64()).unwrap_or(0.0),
                        v.get("y").and_then(|n| n.as_f64()).unwrap_or(0.0),
                    )
                };
                if tab.cursor_enabled.load(Ordering::Relaxed) {
                    self.glide_cursor(&sid, tab, x, y).await;
                }
                self.send_cmd(
                    Some(&sid),
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseMoved", "x": x, "y": y }),
                )
                .await?;
                Ok(Some(format!("hovered {target}")))
            }
            CtlCommand::Fill { target, value } => {
                if tab.cursor_enabled.load(Ordering::Relaxed)
                    && let Some((cx, cy)) = cached_in_viewport_center(tab, target)
                {
                    self.glide_cursor(&sid, tab, cx, cy).await;
                    let _ = self
                        .eval_in_session(
                            &sid,
                            &format!(
                                "if (window.__tabfsOverlay) window.__tabfsOverlay.clickAt({cx:.2}, {cy:.2}, 'left');"
                            ),
                        )
                        .await;
                    tokio::time::sleep(Duration::from_millis(60)).await;
                }
                let raw = self
                    .resolve_target_in_session(&sid, target, Some(value), None)
                    .await?;
                let v: Value = serde_json::from_str(&raw)?;
                if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                    bail!(
                        "{}",
                        v.get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("target not found")
                    );
                }
                Ok(Some(format!("filled {target}")))
            }
            CtlCommand::Type { text } => {
                for ch in text.chars().take(64) {
                    tab.record_timeline_key(&ch.to_string());
                }
                self.send_cmd(Some(&sid), "Input.insertText", json!({ "text": text }))
                    .await?;
                Ok(Some(format!("typed {} chars", text.len())))
            }
            CtlCommand::Select { target, value } => {
                let raw = self
                    .resolve_target_in_session(&sid, target, None, Some(value))
                    .await?;
                let v: Value = serde_json::from_str(&raw)?;
                if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                    bail!(
                        "{}",
                        v.get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("target not found")
                    );
                }
                Ok(Some(format!("selected '{value}' on {target}")))
            }
            CtlCommand::Upload { target, path } => {
                let doc = self
                    .send_cmd(Some(&sid), "DOM.getDocument", json!({ "depth": 0 }))
                    .await?;
                let root_id = doc
                    .pointer("/root/nodeId")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| anyhow!("DOM.getDocument missing root nodeId"))?;
                let q = self
                    .send_cmd(
                        Some(&sid),
                        "DOM.querySelector",
                        json!({ "nodeId": root_id, "selector": target }),
                    )
                    .await?;
                let node_id = q
                    .get("nodeId")
                    .and_then(|v| v.as_i64())
                    .filter(|&id| id > 0)
                    .ok_or_else(|| anyhow!("upload target not found: {target}"))?;
                self.send_cmd(
                    Some(&sid),
                    "DOM.setFileInputFiles",
                    json!({ "nodeId": node_id, "files": [path] }),
                )
                .await?;
                Ok(Some(format!("uploaded {path} to {target}")))
            }
            CtlCommand::Key { key } => {
                tab.record_timeline_key(key);
                self.dispatch_key(&sid, key).await?;
                Ok(Some(format!("pressed {key}")))
            }
            CtlCommand::Shortcut { keys } => {
                tab.record_timeline_shortcut(keys.clone());
                let mut modifiers: u32 = 0;
                let mut primary: Option<&str> = None;
                for k in keys {
                    match k.to_ascii_lowercase().as_str() {
                        "alt" | "option" | "⌥" => modifiers |= 1,
                        "ctrl" | "control" | "⌃" => modifiers |= 2,
                        "cmd" | "meta" | "command" | "super" | "⌘" => modifiers |= 4,
                        "shift" | "⇧" => modifiers |= 8,
                        _ => primary = Some(k.as_str()),
                    }
                }
                if let Some(p) = primary {
                    let (k, code, vk, text) = map_key_spec(p);
                    let mut down = json!({
                        "type": "keyDown",
                        "modifiers": modifiers,
                        "key": k,
                        "code": code,
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk
                    });
                    // macOS chrome-headless-shell lacks an AppKit Edit menu, so raw Meta+A/C/V/X/Z
                    // does not trigger Blink editing commands unless `commands` is set on keyDown.
                    // Restrict strictly to Meta/Cmd (4) and Meta+Shift (12) so Ctrl+A/C/V/Z bindings
                    // (Emacs/terminal shortcuts on macOS) are preserved untouched.
                    let edit_cmd = match (modifiers, k.to_ascii_lowercase().as_str()) {
                        (4, "a") => Some("selectAll"),
                        (4, "c") => Some("copy"),
                        (4, "x") => Some("cut"),
                        (4, "v") => Some("paste"),
                        (4, "z") => Some("undo"),
                        (12, "z") => Some("redo"),
                        _ => None,
                    };
                    if let Some(cmd_name) = edit_cmd {
                        down["commands"] = json!([cmd_name]);
                    }
                    if modifiers == 0 && !text.is_empty() {
                        down["text"] = Value::String(text.clone());
                        down["unmodifiedText"] = Value::String(text);
                    }
                    self.send_fire_and_forget(Some(&sid), "Input.dispatchKeyEvent", down);
                    self.send_cmd(
                        Some(&sid),
                        "Input.dispatchKeyEvent",
                        json!({
                            "type": "keyUp",
                            "modifiers": modifiers,
                            "key": k,
                            "code": code,
                            "windowsVirtualKeyCode": vk,
                            "nativeVirtualKeyCode": vk
                        }),
                    )
                    .await?;
                }
                Ok(Some(format!("shortcut {}", keys.join("+"))))
            }
            CtlCommand::Goto { url, fast } => {
                self.send_cmd(Some(&sid), "Page.navigate", json!({ "url": url }))
                    .await?;
                if *fast {
                    return Ok(Some(format!("navigating to {url}")));
                }
                // Wait briefly for navigation commit / DOM ready
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                tokio::time::sleep(Duration::from_millis(60)).await;
                while tokio::time::Instant::now() < deadline {
                    if let Ok(state) = self.eval_in_session(&sid, "document.readyState").await
                        && (state == "complete" || state == "interactive")
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                if let Ok(meta) = self
                    .eval_in_session(
                        &sid,
                        "JSON.stringify({url: location.href, title: document.title})",
                    )
                    .await
                    && let Ok(v) = serde_json::from_str::<Value>(&meta)
                {
                    tab.update_url_title(
                        v.get("url").and_then(|s| s.as_str()).map(String::from),
                        v.get("title").and_then(|s| s.as_str()).map(String::from),
                        &self.registry.clock,
                    );
                }
                Ok(Some(format!("navigated to {url}")))
            }
            CtlCommand::Scroll {
                direction,
                amount,
                smooth,
                duration_ms,
            } => {
                let (dx, dy) = match direction.as_str() {
                    "up" => (0.0, -*amount),
                    "down" => (0.0, *amount),
                    "left" => (-*amount, 0.0),
                    "right" => (*amount, 0.0),
                    _ => (0.0, *amount),
                };
                // Scroll at viewport center so both document & nested SPA containers receive wheel input
                let (cx, cy) = match *tab.viewport.read() {
                    Some((w, h, _)) if w > 0.0 && h > 0.0 => (w * 0.5, h * 0.5),
                    _ => (640.0, 400.0),
                };

                if !smooth || amount.abs() < 4.0 {
                    self.send_cmd(
                        Some(&sid),
                        "Input.dispatchMouseEvent",
                        json!({
                            "type": "mouseWheel",
                            "x": cx,
                            "y": cy,
                            "deltaX": dx,
                            "deltaY": dy
                        }),
                    )
                    .await?;
                } else {
                    // 60Hz cubic ease-in-out (smoothstep: 3u^2 - 2u^3) real mouseWheel stream:
                    // glides smoothly across compositor vsyncs and sums to exact (dx, dy) pixels.
                    let dur_ms = duration_ms.unwrap_or_else(|| {
                        ((amount.abs() / 1.4).clamp(240.0, 680.0)).round() as u64
                    });
                    let steps = ((dur_ms as f64) / 16.666).round().clamp(10.0, 180.0) as usize;
                    let step_dur = Duration::from_micros(((dur_ms * 1000) / (steps as u64)).max(4000));
                    let mut ticker = tokio::time::interval(step_dur);
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

                    let mut prev_x = 0.0f64;
                    let mut prev_y = 0.0f64;
                    for i in 1..=steps {
                        ticker.tick().await;
                        let u = (i as f64) / (steps as f64);
                        let ease = u * u * (3.0 - 2.0 * u);
                        let cur_x = dx * ease;
                        let cur_y = dy * ease;
                        let step_dx = cur_x - prev_x;
                        let step_dy = cur_y - prev_y;
                        prev_x = cur_x;
                        prev_y = cur_y;

                        let payload = json!({
                            "type": "mouseWheel",
                            "x": cx,
                            "y": cy,
                            "deltaX": step_dx,
                            "deltaY": step_dy
                        });
                        if i < steps {
                            self.send_fire_and_forget(
                                Some(&sid),
                                "Input.dispatchMouseEvent",
                                payload,
                            );
                        } else {
                            self.send_cmd(Some(&sid), "Input.dispatchMouseEvent", payload)
                                .await?;
                        }
                    }
                }
                Ok(Some(format!(
                    "scrolled {direction} {amount}{}",
                    if *smooth { " (smooth)" } else { " (instant)" }
                )))
            }
            CtlCommand::Back => {
                let _ = self.eval_in_session(&sid, "history.back()").await?;
                Ok(Some("navigated back".into()))
            }
            CtlCommand::Forward => {
                let _ = self.eval_in_session(&sid, "history.forward()").await?;
                Ok(Some("navigated forward".into()))
            }
            CtlCommand::Reload => {
                self.send_cmd(Some(&sid), "Page.reload", json!({})).await?;
                Ok(Some("reloaded".into()))
            }
            CtlCommand::Focus => {
                self.send_cmd(
                    None,
                    "Target.activateTarget",
                    json!({ "targetId": tab.target_id }),
                )
                .await?;
                self.registry.set_active_tab(&self.browser_id, &tab.global_id);
                Ok(Some("focused tab".into()))
            }
            CtlCommand::Viewport {
                width,
                height,
                dpr,
                mobile,
            } => {
                let vp = ViewportSpec {
                    width: *width,
                    height: *height,
                    dpr: *dpr,
                    mobile: *mobile,
                };
                self.set_viewport(tab, Some(vp)).await?;
                Ok(Some(format!(
                    "viewport set to {width}x{height}@{dpr}x{}",
                    if *mobile { " (mobile)" } else { "" }
                )))
            }
            CtlCommand::ViewportReset => {
                self.set_viewport(tab, None).await?;
                Ok(Some("viewport reset to native window size".to_string()))
            }
            CtlCommand::Headers { headers } => {
                if self.no_network {
                    self.send_fire_and_forget(
                        Some(&sid),
                        "Network.enable",
                        json!({ "maxTotalBufferSize": 0, "maxResourceBufferSize": 0 }),
                    );
                }
                self.send_cmd(
                    Some(&sid),
                    "Network.setExtraHTTPHeaders",
                    json!({ "headers": headers }),
                )
                .await?;
                Ok(Some(format!("set {} extra headers", headers.len())))
            }
            CtlCommand::InitScript { source } => {
                let old_id = tab.user_init_script_id.write().take();
                if let Some(old_id) = old_id {
                    self.send_fire_and_forget(
                        Some(&sid),
                        "Page.removeScriptToEvaluateOnNewDocument",
                        json!({ "identifier": old_id }),
                    );
                }
                if source.trim().eq_ignore_ascii_case("clear") {
                    return Ok(Some("cleared init script".to_string()));
                }
                let res = self
                    .send_cmd(
                        Some(&sid),
                        "Page.addScriptToEvaluateOnNewDocument",
                        json!({ "source": source }),
                    )
                    .await?;
                if let Some(id) = res.get("identifier").and_then(|v| v.as_str()) {
                    *tab.user_init_script_id.write() = Some(id.to_string());
                }
                Ok(Some("registered init script".to_string()))
            }
            CtlCommand::ClearCookies => {
                self.send_cmd(Some(&sid), "Network.clearBrowserCookies", json!({}))
                    .await?;
                Ok(Some("cleared cookies".to_string()))
            }
            CtlCommand::ClearOrigin { origin } => {
                let raw_origin = match origin {
                    Some(o) => o.clone(),
                    None => tab.url.read().clone(),
                };
                let parsed = url::Url::parse(&raw_origin)
                    .with_context(|| format!("invalid origin '{raw_origin}'"))?;
                let origin_str = parsed.origin().ascii_serialization();
                let target_host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
                // 1. Delete every cookie belonging to this exact host (including httpOnly),
                //    leaving sibling subdomain origins (e.g. t1.localhost vs t2.localhost) intact.
                let url_with_slash = format!("{origin_str}/");
                if let Ok(res) = self
                    .send_cmd(
                        Some(&sid),
                        "Network.getCookies",
                        json!({ "urls": [&url_with_slash] }),
                    )
                    .await
                    && let Some(cookies) = res.get("cookies").and_then(|v| v.as_array())
                {
                    for c in cookies {
                        let name = c.get("name").and_then(|v| v.as_str()).unwrap_or_default();
                        let domain = c
                            .get("domain")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        let path = c.get("path").and_then(|v| v.as_str()).unwrap_or("/");
                        if name.is_empty() {
                            continue;
                        }
                        let norm_domain = domain.trim_start_matches('.').to_ascii_lowercase();
                        if norm_domain == target_host || domain.is_empty() {
                            self.send_fire_and_forget(
                                Some(&sid),
                                "Network.deleteCookies",
                                json!({
                                    "name": name,
                                    "domain": domain,
                                    "path": path
                                }),
                            );
                        }
                    }
                }
                // 2. Clear localStorage + sessionStorage for this exact origin (acts as ordered CDP barrier)
                self.send_cmd(
                    Some(&sid),
                    "Storage.clearDataForOrigin",
                    json!({
                        "origin": origin_str,
                        "storageTypes": "local_storage,session_storage"
                    }),
                )
                .await?;
                Ok(Some(format!("cleared origin storage for {origin_str}")))
            }
            CtlCommand::Gc => {
                // Safe non-destructive V8 major GC (never call Memory.forciblyPurgeJavaScriptMemory,
                // which invalidates live execution contexts in the renderer).
                self.send_cmd(Some(&sid), "HeapProfiler.collectGarbage", json!({}))
                    .await?;
                Ok(Some("collected V8 garbage".to_string()))
            }
            CtlCommand::Close
            | CtlCommand::WaitMs { .. }
            | CtlCommand::WaitText { .. }
            | CtlCommand::Refresh
            | CtlCommand::RecordStart { .. }
            | CtlCommand::RecordStop
            | CtlCommand::RecordPause
            | CtlCommand::RecordResume
            | CtlCommand::RecordSpeed { .. }
            | CtlCommand::RecordCue { .. } => Ok(None),
        }
    }

    async fn create_tab(&self, url: &str) -> Result<Arc<TabEntry>> {
        self.create_tab_inner(url, false, false).await
    }

    async fn create_tab_isolated(&self, url: &str) -> Result<Arc<TabEntry>> {
        self.create_tab_inner(url, true, false).await
    }

    async fn create_tab_with_options(
        &self,
        url: &str,
        isolated: bool,
        new_window: bool,
    ) -> Result<Arc<TabEntry>> {
        self.create_tab_inner(url, isolated, new_window).await
    }

    async fn close_tab(&self, tab: &TabEntry) -> Result<()> {
        let _ = self
            .send_cmd(
                None,
                "Target.closeTarget",
                json!({ "targetId": tab.target_id }),
            )
            .await?;
        if let Some((_, ctx_id)) = self.target_contexts.remove(&tab.target_id) {
            let _ = self
                .send_cmd(
                    None,
                    "Target.disposeBrowserContext",
                    json!({ "browserContextId": ctx_id }),
                )
                .await;
        }
        if let Some((_, sid)) = self.target_sessions.remove(&tab.target_id) {
            self.session_targets.remove(&sid);
        }
        self.registry.remove_tab(&tab.global_id);
        Ok(())
    }
}

impl CdpDriver {
    async fn create_tab_inner(
        &self,
        url: &str,
        isolated: bool,
        new_window: bool,
    ) -> Result<Arc<TabEntry>> {
        let ctx_id = if isolated {
            let ctx = self
                .send_cmd(
                    None,
                    "Target.createBrowserContext",
                    json!({ "disposeOnDetach": true }),
                )
                .await?;
            ctx.get("browserContextId")
                .and_then(|v| v.as_str())
                .map(String::from)
        } else {
            None
        };
        let mut params = json!({ "url": url });
        if let Some(ref cid) = ctx_id {
            params["browserContextId"] = json!(cid);
        }
        if new_window {
            params["newWindow"] = json!(true);
        }
        let res = self.send_cmd(None, "Target.createTarget", params).await?;
        let tid = res
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Target.createTarget did not return targetId"))?
            .to_string();
        if let Some(cid) = ctx_id {
            self.target_contexts.insert(tid.clone(), cid);
        }

        let tab = self.registry.upsert_tab(
            &self.browser_id,
            self.kind,
            &tid,
            url.to_string(),
            String::new(),
        );
        let sid = self.ensure_attached(&tid).await?;
        self.registry.set_active_tab(&self.browser_id, &tab.global_id);

        if url != "about:blank" {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while tokio::time::Instant::now() < deadline {
                if let Ok(state) = self.eval_in_session(&sid, "document.readyState").await
                    && state == "complete"
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            if let Ok(meta) = self
                .eval_in_session(
                    &sid,
                    "JSON.stringify({url: location.href, title: document.title})",
                )
                .await
                && let Ok(v) = serde_json::from_str::<Value>(&meta)
            {
                tab.update_url_title(
                    v.get("url").and_then(|s| s.as_str()).map(String::from),
                    v.get("title").and_then(|s| s.as_str()).map(String::from),
                    &self.registry.clock,
                );
            }
        }
        debug!("created CDP tab {} (isolated={isolated}) -> {url}", tab.global_id);
        Ok(tab)
    }
}

fn format_remote_object(obj: &Value) -> String {
    if let Some(val) = obj.get("value") {
        match val {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    } else if let Some(desc) = obj.get("description").and_then(|v| v.as_str()) {
        desc.to_string()
    } else if let Some(u) = obj.get("unserializableValue").and_then(|v| v.as_str()) {
        u.to_string()
    } else {
        obj.get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("undefined")
            .to_string()
    }
}

fn extract_headers(val: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(obj) = val.and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let s = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            map.insert(k.clone(), s);
        }
    }
    map
}

fn choose_bezier_control(fx: f64, fy: f64, tx: f64, ty: f64, vw: f64, vh: f64) -> (f64, f64) {
    let dx = tx - fx;
    let dy = ty - fy;
    let dist = dx.hypot(dy).max(1.0);
    let ux = dx / dist;
    let uy = dy / dist;
    let upward = if ux >= 0.0 { -1.0 } else { 1.0 };
    let bend = (0.18 * dist).min(115.0);
    let pad = 20.0;

    let calc = |side: f64| -> (f64, f64) {
        (
            fx + dx * 0.56 - uy * side * bend,
            fy + dy * 0.56 + ux * side * bend,
        )
    };
    let fits = |cx: f64, cy: f64| -> bool {
        for i in 1..16 {
            let u = (i as f64) / 16.0;
            let r = 1.0 - u;
            let px = r * r * fx + 2.0 * r * u * cx + u * u * tx;
            let py = r * r * fy + 2.0 * r * u * cy + u * u * ty;
            if px < pad || py < pad || px > vw - pad || py > vh - pad {
                return false;
            }
        }
        true
    };

    let (ux_c, uy_c) = calc(upward);
    if fits(ux_c, uy_c) {
        return (ux_c, uy_c);
    }
    let (dx_c, dy_c) = calc(-upward);
    if fits(dx_c, dy_c) {
        return (dx_c, dy_c);
    }
    calc(0.0)
}

fn parse_xy(s: &str) -> Option<(f64, f64)> {
    let (a, b) = s.split_once(',')?;
    let x = a.trim().parse::<f64>().ok()?;
    let y = b.trim().parse::<f64>().ok()?;
    Some((x, y))
}

/// Returns cached center `(cx, cy)` for `@eN` when `tab.last_a11y` was captured at the exact
/// current `mutation_gen` and the element is already strictly inside the visible viewport.
fn cached_in_viewport_center(tab: &TabEntry, target: &str) -> Option<(f64, f64)> {
    let key = target.strip_prefix('@')?;
    if tab.last_a11y_gen.load(Ordering::SeqCst) != tab.mutation_gen.load(Ordering::SeqCst) {
        return None;
    }
    let guard = tab.last_a11y.read();
    let snap = guard.as_ref()?;
    if snap.viewport_w <= 0.0 || snap.viewport_h <= 0.0 {
        return None;
    }
    let el = snap.elements.iter().find(|e| e.r#ref == key)?;
    let r = &el.rect;
    if r.w < 1.0 || r.h < 1.0 {
        return None;
    }
    if r.x >= 0.0 && r.y >= 0.0 && (r.x + r.w) <= snap.viewport_w && (r.y + r.h) <= snap.viewport_h {
        Some((r.x + r.w * 0.5, r.y + r.h * 0.5))
    } else {
        None
    }
}

/// Extracts top-level `"id": <u64>` from a CDP JSON reply prefix without parsing the entire body.
fn extract_fast_reply_id(txt: &str) -> Option<u64> {
    let prefix = &txt[..txt.len().min(64)];
    let pos = prefix.find("\"id\":")?;
    let rest = prefix[pos + 5..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse::<u64>().ok()
}

/// Extracts the raw base64 slice of `"data":"..."` from a `Page.captureScreenshot` reply
/// (base64 contains no quotes or backslashes, so scanning to the closing `"` is exact and zero-alloc).
fn extract_fast_data_field(txt: &str) -> Option<&str> {
    let needle = "\"data\":\"";
    let start = txt.find(needle)? + needle.len();
    let tail = &txt[start..];
    let end = tail.find('"')?;
    Some(&tail[..end])
}

fn extract_fast_str_field<'a>(txt: &'a str, needle: &str) -> Option<&'a str> {
    let start = txt.find(needle)? + needle.len();
    let tail = &txt[start..];
    let end = tail.find('"')?;
    Some(&tail[..end])
}

fn extract_fast_u64_field(txt: &str, needle: &str) -> Option<u64> {
    let mut search = txt;
    while let Some(pos) = search.find(needle) {
        let rest = search[pos + needle.len()..].trim_start();
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if end > 0 {
            return rest[..end].parse::<u64>().ok();
        }
        search = &search[pos + needle.len()..];
    }
    None
}

fn extract_fast_f64_field(txt: &str, needle: &str) -> Option<f64> {
    let pos = txt.find(needle)?;
    let rest = txt[pos + needle.len()..].trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+' || c == 'e' || c == 'E'))
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse::<f64>().ok()
}

fn map_key_spec(key: &str) -> (String, String, u32, String) {
    match key {
        "Enter" | "Return" => ("Enter".into(), "Enter".into(), 13, "\r".into()),
        "Tab" => ("Tab".into(), "Tab".into(), 9, String::new()),
        "Escape" | "Esc" => ("Escape".into(), "Escape".into(), 27, String::new()),
        "Backspace" => ("Backspace".into(), "Backspace".into(), 8, String::new()),
        "Delete" => ("Delete".into(), "Delete".into(), 46, String::new()),
        "ArrowUp" => ("ArrowUp".into(), "ArrowUp".into(), 38, String::new()),
        "ArrowDown" => ("ArrowDown".into(), "ArrowDown".into(), 40, String::new()),
        "ArrowLeft" => ("ArrowLeft".into(), "ArrowLeft".into(), 37, String::new()),
        "ArrowRight" => ("ArrowRight".into(), "ArrowRight".into(), 39, String::new()),
        "Home" => ("Home".into(), "Home".into(), 36, String::new()),
        "End" => ("End".into(), "End".into(), 35, String::new()),
        "PageUp" => ("PageUp".into(), "PageUp".into(), 33, String::new()),
        "PageDown" => ("PageDown".into(), "PageDown".into(), 34, String::new()),
        "Space" | " " => (" ".into(), "Space".into(), 32, " ".into()),
        single if single.chars().count() == 1 => {
            let ch = single.chars().next().unwrap();
            let vk = ch.to_ascii_uppercase() as u32;
            (
                single.to_string(),
                format!("Key{}", ch.to_ascii_uppercase()),
                vk,
                single.to_string(),
            )
        }
        other => (other.to_string(), other.to_string(), 0, String::new()),
    }
}
