pub mod bidi;
pub mod cdp;
mod keyboard;
pub mod safari;

use crate::annotate::{annotate_screenshot_png, transcode_to_fast_png, transcode_to_jpeg};
use crate::ctl::{CtlCommand, normalize_url, parse_ctl_lines};
use crate::js::{
    A11Y_CALL_JS, DOM_CALL_JS, NEEDS_INIT_SENTINEL, STORAGE_EXTRACT_JS, a11y_bootstrap_js,
    dom_bootstrap_js,
};
use crate::state::{PendingCtlDiff, TabEntry, TabRegistry};
use crate::types::{
    A11ySnapshot, BrowserKind, CtlResult, CustomScreenshotSpec, ImageFormat, RecordOptions,
    ScreenshotPreset, TimelineCueEvent, VideoClipSpec, VideoStatusJson, ViewportSpec,
};
use crate::video::{start_recording, stop_recording};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use dashmap::DashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreencastMode {
    Off,
    Jpeg,
    Png,
}

#[async_trait]
pub trait BrowserDriver: Send + Sync {
    fn browser_id(&self) -> &str;
    fn kind(&self) -> BrowserKind;

    async fn eval_js(&self, tab: &TabEntry, expression: &str) -> Result<String>;
    async fn a11y_snapshot(&self, tab: &TabEntry) -> Result<A11ySnapshot>;
    async fn dom_markdown(&self, tab: &TabEntry) -> Result<String>;
    async fn text_content(&self, tab: &TabEntry) -> Result<String>;
    async fn html_content(&self, tab: &TabEntry) -> Result<String>;
    async fn cookies_json(&self, tab: &TabEntry) -> Result<String>;
    async fn storage_json(&self, tab: &TabEntry) -> Result<String>;
    async fn screenshot(&self, tab: &TabEntry, format: ImageFormat) -> Result<Vec<u8>>;
    async fn screenshot_preset(
        &self,
        tab: &TabEntry,
        preset: ScreenshotPreset,
    ) -> Result<Vec<u8>> {
        self.screenshot(tab, preset.format()).await
    }
    async fn set_viewport(&self, _tab: &TabEntry, _spec: Option<ViewportSpec>) -> Result<()> {
        bail!("viewport emulation is not supported by this browser driver")
    }
    async fn screenshot_custom(
        &self,
        tab: &TabEntry,
        spec: CustomScreenshotSpec,
    ) -> Result<Vec<u8>> {
        let _guard = tab.emulation_lock.lock().await;
        let prev = *tab.viewport_override.read();
        let vp = ViewportSpec {
            width: spec.width,
            height: spec.height,
            dpr: spec.dpr(),
            mobile: spec.mobile,
        };
        self.set_viewport(tab, Some(vp)).await?;
        let res = self.screenshot(tab, spec.format).await;
        let _ = self.set_viewport(tab, prev).await;
        res
    }
    async fn start_recording_screencast(
        &self,
        _tab: &TabEntry,
        _max_w: u32,
        _max_h: u32,
    ) -> Result<bool> {
        Ok(false)
    }
    async fn stop_recording_screencast(&self, _tab: &TabEntry) -> Result<()> {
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
        let js = crate::js::cursor_overlay_init_js(show_cursor, init_x, init_y, ff_label);
        let _ = self.eval_js(tab, &js).await;
        Ok(())
    }
    async fn set_overlay_speed(
        &self,
        tab: &TabEntry,
        multiplier: u32,
        badge: Option<&str>,
    ) -> Result<()> {
        let bjson = serde_json::to_string(&badge).unwrap_or_else(|_| "null".to_string());
        let js = format!(
            "if (window.__tabfsOverlay) window.__tabfsOverlay.setSpeed({multiplier}, {bjson});"
        );
        let _ = self.eval_js(tab, &js).await;
        Ok(())
    }
    async fn remove_video_overlay(&self, tab: &TabEntry) -> Result<()> {
        let _ = self
            .eval_js(tab, "if (window.__tabfsOverlay) window.__tabfsOverlay.destroy();")
            .await;
        Ok(())
    }
    async fn network_body(&self, tab: &TabEntry, request_id: &str) -> Result<Vec<u8>>;

    async fn execute_command(&self, tab: &TabEntry, cmd: &CtlCommand) -> Result<Option<String>>;
    async fn create_tab(&self, url: &str) -> Result<Arc<TabEntry>>;
    async fn create_tab_isolated(&self, url: &str) -> Result<Arc<TabEntry>> {
        self.create_tab(url).await
    }
    async fn create_tab_with_options(
        &self,
        url: &str,
        isolated: bool,
        _new_window: bool,
    ) -> Result<Arc<TabEntry>> {
        if isolated {
            self.create_tab_isolated(url).await
        } else {
            self.create_tab(url).await
        }
    }
    async fn close_tab(&self, tab: &TabEntry) -> Result<()>;
    async fn sync_tabs(&self) -> Result<()> {
        Ok(())
    }
    fn is_alive(&self) -> bool {
        true
    }
}

/// Shared helper to parse A11ySnapshot JSON returned by `A11Y_EXTRACT_JS`.
pub fn parse_a11y_json(raw: &str) -> Result<A11ySnapshot> {
    serde_json::from_str::<A11ySnapshot>(raw).context("parse A11Y_EXTRACT_JS JSON")
}

/// Shared default helpers for executing common JS-based reads using the resident JIT runtime.
pub async fn default_a11y_snapshot(
    driver: &dyn BrowserDriver,
    tab: &TabEntry,
) -> Result<A11ySnapshot> {
    let raw = driver.eval_js(tab, A11Y_CALL_JS).await?;
    let raw = if raw == NEEDS_INIT_SENTINEL {
        driver.eval_js(tab, &a11y_bootstrap_js()).await?
    } else {
        raw
    };
    parse_a11y_json(&raw)
}

pub async fn default_dom_markdown(driver: &dyn BrowserDriver, tab: &TabEntry) -> Result<String> {
    let raw = driver.eval_js(tab, DOM_CALL_JS).await?;
    if raw == NEEDS_INIT_SENTINEL {
        driver.eval_js(tab, &dom_bootstrap_js()).await
    } else {
        Ok(raw)
    }
}

pub async fn default_text_content(driver: &dyn BrowserDriver, tab: &TabEntry) -> Result<String> {
    let s = driver
        .eval_js(tab, "document.body ? document.body.innerText : ''")
        .await?;
    Ok(if s.ends_with('\n') { s } else { format!("{s}\n") })
}

pub async fn default_html_content(driver: &dyn BrowserDriver, tab: &TabEntry) -> Result<String> {
    let s = driver
        .eval_js(tab, "document.documentElement ? document.documentElement.outerHTML : ''")
        .await?;
    Ok(if s.ends_with('\n') { s } else { format!("{s}\n") })
}

pub async fn default_storage_json(driver: &dyn BrowserDriver, tab: &TabEntry) -> Result<String> {
    let s = driver.eval_js(tab, STORAGE_EXTRACT_JS).await?;
    Ok(if s.ends_with('\n') { s } else { format!("{s}\n") })
}

pub struct BrowserManager {
    pub registry: Arc<TabRegistry>,
    pub drivers: DashMap<String, Arc<dyn BrowserDriver>>,
    connected_endpoints: DashMap<String, String>, // endpoint -> browser_id
    pub screencast_mode: ScreencastMode,
    pub no_network: std::sync::atomic::AtomicBool,
}

impl BrowserManager {
    pub fn new(registry: Arc<TabRegistry>, screencast_mode: ScreencastMode) -> Arc<Self> {
        Arc::new(Self {
            registry,
            drivers: DashMap::new(),
            connected_endpoints: DashMap::new(),
            screencast_mode,
            no_network: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn set_no_network(&self, enabled: bool) {
        self.no_network
            .store(enabled, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn driver_for_browser(&self, browser_id: &str) -> Option<Arc<dyn BrowserDriver>> {
        self.drivers.get(browser_id).map(|d| d.clone())
    }

    pub fn driver_for_tab(&self, tab: &TabEntry) -> Result<Arc<dyn BrowserDriver>> {
        self.drivers
            .get(&tab.browser_id)
            .map(|d| d.clone())
            .ok_or_else(|| anyhow!("browser '{}' is not connected", tab.browser_id))
    }

    fn allocate_browser_id(&self, kind: BrowserKind, custom_id: Option<&str>) -> String {
        let base = custom_id
            .map(|s| s.to_string())
            .unwrap_or_else(|| kind.slug().to_string());
        if !self.drivers.contains_key(&base) {
            return base;
        }
        for i in 2..=32 {
            let candidate = format!("{base}-{i}");
            if !self.drivers.contains_key(&candidate) {
                return candidate;
            }
        }
        format!("{base}-{}", crate::types::unix_now_ms())
    }

    pub async fn connect_cdp(
        &self,
        port: u16,
        hint_kind: Option<BrowserKind>,
        custom_id: Option<&str>,
    ) -> Result<String> {
        let ep = format!("cdp://127.0.0.1:{port}");
        let existing = self.connected_endpoints.get(&ep).map(|e| e.value().clone());
        if let Some(id) = existing {
            if self.drivers.get(&id).is_some_and(|d| d.is_alive()) {
                return Ok(id);
            }
            self.connected_endpoints.remove(&ep);
            self.drivers.remove(&id);
            self.registry.unregister_browser(&id);
        }

        let probe = cdp::probe_cdp_port(port, hint_kind).await?;
        let browser_id = self.allocate_browser_id(probe.kind, custom_id);
        let driver = cdp::CdpDriver::connect_with_options(
            browser_id.clone(),
            probe,
            self.registry.clone(),
            self.screencast_mode,
            self.no_network.load(std::sync::atomic::Ordering::Relaxed),
        )
        .await?;

        self.drivers.insert(browser_id.clone(), driver);
        self.connected_endpoints.insert(ep, browser_id.clone());
        info!("connected CDP browser '{browser_id}' on port {port}");
        Ok(browser_id)
    }

    pub async fn connect_bidi(&self, port: u16, custom_id: Option<&str>) -> Result<String> {
        let ws_url = format!("ws://127.0.0.1:{port}/session");
        self.connect_bidi_ws(&ws_url, custom_id).await
    }

    pub async fn connect_bidi_ws(&self, ws_url: &str, custom_id: Option<&str>) -> Result<String> {
        let ep = format!("bidi://{ws_url}");
        let existing = self.connected_endpoints.get(&ep).map(|e| e.value().clone());
        if let Some(id) = existing {
            if self.drivers.get(&id).is_some_and(|d| d.is_alive()) {
                return Ok(id);
            }
            self.connected_endpoints.remove(&ep);
            self.drivers.remove(&id);
            self.registry.unregister_browser(&id);
        }

        let browser_id = self.allocate_browser_id(BrowserKind::Firefox, custom_id);
        let driver = bidi::BidiDriver::connect(
            browser_id.clone(),
            ws_url.to_string(),
            self.registry.clone(),
        )
        .await?;

        self.drivers.insert(browser_id.clone(), driver);
        self.connected_endpoints.insert(ep, browser_id.clone());
        info!("connected Firefox BiDi browser '{browser_id}' at {ws_url}");
        Ok(browser_id)
    }

    pub async fn connect_safari_applescript(&self) -> Result<String> {
        let ep = "safari://applescript".to_string();
        let existing = self.connected_endpoints.get(&ep).map(|e| e.value().clone());
        if let Some(id) = existing
            && self.drivers.get(&id).is_some_and(|d| d.is_alive())
        {
            return Ok(id);
        }
        let browser_id = self.allocate_browser_id(BrowserKind::Safari, Some("safari"));
        let driver = safari::SafariAppleScriptDriver::connect(
            browser_id.clone(),
            self.registry.clone(),
        )
        .await?;
        self.drivers.insert(browser_id.clone(), driver);
        self.connected_endpoints.insert(ep, browser_id.clone());
        info!("connected Safari AppleScript bridge '{browser_id}'");
        Ok(browser_id)
    }

    pub async fn connect_safari_webdriver(&self, port: u16, custom_id: Option<&str>) -> Result<String> {
        let ep = format!("safari-wd://127.0.0.1:{port}");
        let existing = self.connected_endpoints.get(&ep).map(|e| e.value().clone());
        if let Some(id) = existing
            && self.drivers.get(&id).is_some_and(|d| d.is_alive())
        {
            return Ok(id);
        }
        let browser_id = self.allocate_browser_id(BrowserKind::Safari, custom_id.or(Some("safari")));
        let driver = safari::SafariWebDriver::connect(
            browser_id.clone(),
            format!("http://127.0.0.1:{port}"),
            self.registry.clone(),
        )
        .await?;
        self.drivers.insert(browser_id.clone(), driver);
        self.connected_endpoints.insert(ep, browser_id.clone());
        info!("connected Safari WebDriver '{browser_id}' on port {port}");
        Ok(browser_id)
    }

    /// Scans well-known debug ports, `DevToolsActivePort` files, Firefox BiDi port, and running Safari.
    pub async fn discover_browsers(
        &self,
        extra_cdp_ports: &[u16],
        extra_bidi_ports: &[u16],
        enable_safari: bool,
    ) {
        // Reap any dead drivers first
        let dead: Vec<String> = self
            .drivers
            .iter()
            .filter(|e| !e.value().is_alive())
            .map(|e| e.key().clone())
            .collect();
        for id in dead {
            warn!("browser '{id}' disconnected; unregistering");
            self.drivers.remove(&id);
            self.registry.unregister_browser(&id);
            self.connected_endpoints.retain(|_, v| v != &id);
        }

        // 1. Collect CDP candidate ports (explicit + DevToolsActivePort files + standard ports)
        let mut cdp_candidates: Vec<(u16, Option<BrowserKind>)> = Vec::new();
        let mut seen_ports = HashSet::new();

        for &p in extra_cdp_ports {
            if seen_ports.insert(p) {
                cdp_candidates.push((p, None));
            }
        }

        for (port, kind) in discover_devtools_active_ports() {
            if seen_ports.insert(port) {
                cdp_candidates.push((port, Some(kind)));
            }
        }

        for (port, kind) in [
            (9222, None),
            (9223, Some(BrowserKind::Helium)),
            (9225, None),
            (9226, None),
        ] {
            if seen_ports.insert(port) {
                cdp_candidates.push((port, kind));
            }
        }

        for (port, kind_hint) in cdp_candidates {
            let ep = format!("cdp://127.0.0.1:{port}");
            if self.connected_endpoints.contains_key(&ep) {
                continue;
            }
            if let Ok(id) = self.connect_cdp(port, kind_hint, None).await {
                debug!("auto-discovered CDP browser {id} on port {port}");
            }
        }

        // 2. Firefox WebDriver BiDi ports
        let mut bidi_ports: Vec<u16> = extra_bidi_ports.to_vec();
        if !bidi_ports.contains(&9224) {
            bidi_ports.push(9224);
        }
        for port in bidi_ports {
            let ep = format!("bidi://ws://127.0.0.1:{port}/session");
            if self.connected_endpoints.contains_key(&ep) {
                continue;
            }
            // Fast TCP connect check before attempting full BiDi handshake
            if tokio::time::timeout(
                Duration::from_millis(120),
                tokio::net::TcpStream::connect(("127.0.0.1", port)),
            )
            .await
            .is_ok_and(|r| r.is_ok())
            {
                let _ = self.connect_bidi(port, None).await;
            }
        }

        // 3. Safari (only if Safari is actually running on macOS)
        if enable_safari
            && !self.connected_endpoints.contains_key("safari://applescript")
            && safari::is_safari_running().await
        {
            let _ = self.connect_safari_applescript().await;
        }
    }

    pub async fn execute_ctl(&self, tab: &Arc<TabEntry>, raw_input: &str) -> CtlResult {
        let _guard = tab.ctl_lock.lock().await;
        let t0 = Instant::now();
        let trimmed = raw_input.trim().to_string();
        let url_before = tab.url.read().clone();
        let prev_a11y = tab.last_a11y.read().clone();

        let cmds = match parse_ctl_lines(&trimmed) {
            Ok(c) if !c.is_empty() => c,
            Ok(_) => {
                let res = CtlResult {
                    ok: true,
                    command: trimmed,
                    duration_ms: 0,
                    message: Some("noop".to_string()),
                    error: None,
                    url_before: Some(url_before.clone()),
                    url_after: Some(url_before),
                    title_after: Some(tab.title.read().clone()),
                    a11y_added: None,
                    a11y_removed: None,
                };
                tab.set_last_result(&res, &self.registry.clock);
                return res;
            }
            Err(e) => {
                let res = CtlResult {
                    ok: false,
                    command: trimmed,
                    duration_ms: t0.elapsed().as_millis() as u64,
                    message: None,
                    error: Some(e.to_string()),
                    url_before: Some(url_before),
                    url_after: None,
                    title_after: None,
                    a11y_added: None,
                    a11y_removed: None,
                };
                tab.set_last_result(&res, &self.registry.clock);
                return res;
            }
        };

        let driver = match self.driver_for_tab(tab) {
            Ok(d) => d,
            Err(e) => {
                let res = CtlResult {
                    ok: false,
                    command: trimmed,
                    duration_ms: t0.elapsed().as_millis() as u64,
                    message: None,
                    error: Some(e.to_string()),
                    url_before: Some(url_before),
                    url_after: None,
                    title_after: None,
                    a11y_added: None,
                    a11y_removed: None,
                };
                tab.set_last_result(&res, &self.registry.clock);
                return res;
            }
        };

        let mut messages = Vec::new();
        let mut closed = false;
        // Record pre-command compositor watermark so if Chromium renders & pushes a brand-new
        // post-action screencastFrame during the command, screenshot.png serves it in <0.3 ms.
        let cmd_start_unix_s = crate::state::unix_now_s();
        let sc_seq_before = tab
            .screencast_count
            .load(std::sync::atomic::Ordering::SeqCst);
        for cmd in &cmds {
            match cmd {
                CtlCommand::Close => {
                    if let Err(e) = driver.close_tab(tab).await {
                        let res = CtlResult {
                            ok: false,
                            command: trimmed,
                            duration_ms: t0.elapsed().as_millis() as u64,
                            message: None,
                            error: Some(format!("{e:#}")),
                            url_before: Some(url_before),
                            url_after: None,
                            title_after: None,
                            a11y_added: None,
                            a11y_removed: None,
                        };
                        tab.set_last_result(&res, &self.registry.clock);
                        return res;
                    }
                    closed = true;
                    messages.push("closed tab".to_string());
                    break;
                }
                CtlCommand::Refresh => {
                    tab.bump_mutation(&self.registry.clock);
                    messages.push("invalidated snapshots".to_string());
                }
                CtlCommand::RecordStart {
                    fps,
                    width,
                    height,
                    dpr,
                    cursor,
                    skip_loading,
                    idle_cap_ms,
                    plugin,
                    plugin_args,
                } => {
                    let vp = match (width, height) {
                        (Some(w), Some(h)) => Some(ViewportSpec {
                            width: *w,
                            height: *h,
                            dpr: dpr.unwrap_or(1.0),
                            mobile: false,
                        }),
                        _ => None,
                    };
                    let opts = RecordOptions {
                        fps: *fps,
                        viewport: vp,
                        cursor: *cursor,
                        skip_loading: *skip_loading,
                        idle_cap_ms: *idle_cap_ms,
                        plugin: plugin.clone(),
                        plugin_args: plugin_args.clone(),
                    };
                    match self.record_start(tab, opts).await {
                        Ok(msg) => messages.push(msg),
                        Err(e) => {
                            let res = CtlResult {
                                ok: false,
                                command: trimmed,
                                duration_ms: t0.elapsed().as_millis() as u64,
                                message: None,
                                error: Some(format!("{e:#}")),
                                url_before: Some(url_before),
                                url_after: Some(tab.url.read().clone()),
                                title_after: Some(tab.title.read().clone()),
                                a11y_added: None,
                                a11y_removed: None,
                            };
                            tab.set_last_result(&res, &self.registry.clock);
                            return res;
                        }
                    }
                }
                CtlCommand::RecordPause => match self.record_set_paused(tab, true).await {
                    Ok(msg) => messages.push(msg),
                    Err(e) => {
                        let res = CtlResult {
                            ok: false,
                            command: trimmed,
                            duration_ms: t0.elapsed().as_millis() as u64,
                            message: None,
                            error: Some(format!("{e:#}")),
                            url_before: Some(url_before),
                            url_after: Some(tab.url.read().clone()),
                            title_after: Some(tab.title.read().clone()),
                            a11y_added: None,
                            a11y_removed: None,
                        };
                        tab.set_last_result(&res, &self.registry.clock);
                        return res;
                    }
                },
                CtlCommand::RecordResume => match self.record_set_paused(tab, false).await {
                    Ok(msg) => messages.push(msg),
                    Err(e) => {
                        let res = CtlResult {
                            ok: false,
                            command: trimmed,
                            duration_ms: t0.elapsed().as_millis() as u64,
                            message: None,
                            error: Some(format!("{e:#}")),
                            url_before: Some(url_before),
                            url_after: Some(tab.url.read().clone()),
                            title_after: Some(tab.title.read().clone()),
                            a11y_added: None,
                            a11y_removed: None,
                        };
                        tab.set_last_result(&res, &self.registry.clock);
                        return res;
                    }
                },
                CtlCommand::RecordSpeed { multiplier, badge } => {
                    match self
                        .record_set_speed(tab, *multiplier, badge.as_deref())
                        .await
                    {
                        Ok(msg) => messages.push(msg),
                        Err(e) => {
                            let res = CtlResult {
                                ok: false,
                                command: trimmed,
                                duration_ms: t0.elapsed().as_millis() as u64,
                                message: None,
                                error: Some(format!("{e:#}")),
                                url_before: Some(url_before),
                                url_after: Some(tab.url.read().clone()),
                                title_after: Some(tab.title.read().clone()),
                                a11y_added: None,
                                a11y_removed: None,
                            };
                            tab.set_last_result(&res, &self.registry.clock);
                            return res;
                        }
                    }
                }
                CtlCommand::RecordCue {
                    kind,
                    value,
                    target,
                    zoom,
                } => {
                    let (mut cx, mut cy, mut cw, mut ch) = (None, None, None, None);
                    if let Some(tgt) = target.as_deref() {
                        if let Some((a, b)) = tgt.split_once(',')
                            && let (Ok(x), Ok(y)) = (a.trim().parse::<f64>(), b.trim().parse::<f64>())
                        {
                            cx = Some(x);
                            cy = Some(y);
                        } else if let Some(ref_key) = tgt.strip_prefix('@') {
                            let snap = tab.last_a11y.read().clone();
                            if let Some(s) = snap
                                && let Some(el) = s.elements.iter().find(|e| e.r#ref == ref_key)
                            {
                                cx = Some(el.rect.x + el.rect.w * 0.5);
                                cy = Some(el.rect.y + el.rect.h * 0.5);
                                cw = Some(el.rect.w);
                                ch = Some(el.rect.h);
                            }
                        }
                    }
                    tab.record_timeline_cue(TimelineCueEvent {
                        at_ms: 0,
                        kind: kind.clone(),
                        value: value.clone(),
                        x: cx,
                        y: cy,
                        w: cw,
                        h: ch,
                        zoom: *zoom,
                    });
                    messages.push(format!("recorded cue '{kind}'"));
                }
                CtlCommand::RecordStop => match self.record_stop(tab).await {
                    Ok(msg) => messages.push(msg),
                    Err(e) => {
                        let res = CtlResult {
                            ok: false,
                            command: trimmed,
                            duration_ms: t0.elapsed().as_millis() as u64,
                            message: None,
                            error: Some(format!("{e:#}")),
                            url_before: Some(url_before),
                            url_after: Some(tab.url.read().clone()),
                            title_after: Some(tab.title.read().clone()),
                            a11y_added: None,
                            a11y_removed: None,
                        };
                        tab.set_last_result(&res, &self.registry.clock);
                        return res;
                    }
                },
                CtlCommand::WaitMs { ms } => {
                    tokio::time::sleep(Duration::from_millis(*ms)).await;
                    messages.push(format!("waited {ms}ms"));
                }
                CtlCommand::WaitText { text, timeout_ms } => {
                    let deadline = Instant::now() + Duration::from_millis(*timeout_ms);
                    let mut found = false;
                    while Instant::now() < deadline {
                        if let Ok(body) = driver.text_content(tab).await
                            && body.contains(text.as_str())
                        {
                            found = true;
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                    if !found {
                        let res = CtlResult {
                            ok: false,
                            command: trimmed,
                            duration_ms: t0.elapsed().as_millis() as u64,
                            message: None,
                            error: Some(format!(
                                "timeout after {timeout_ms}ms waiting for text '{text}'"
                            )),
                            url_before: Some(url_before),
                            url_after: Some(tab.url.read().clone()),
                            title_after: Some(tab.title.read().clone()),
                            a11y_added: None,
                            a11y_removed: None,
                        };
                        tab.set_last_result(&res, &self.registry.clock);
                        return res;
                    }
                    messages.push(format!("matched text '{text}'"));
                }
                other => match driver.execute_command(tab, other).await {
                    Ok(Some(msg)) => messages.push(msg),
                    Ok(None) => {}
                    Err(e) => {
                        let res = CtlResult {
                            ok: false,
                            command: trimmed,
                            duration_ms: t0.elapsed().as_millis() as u64,
                            message: None,
                            error: Some(format!("{e:#}")),
                            url_before: Some(url_before),
                            url_after: Some(tab.url.read().clone()),
                            title_after: Some(tab.title.read().clone()),
                            a11y_added: None,
                            a11y_removed: None,
                        };
                        tab.set_last_result(&res, &self.registry.clock);
                        return res;
                    }
                },
            }
        }

        // Always invalidate NFS snapshots right after any mutating ctl command while keeping
        // the pre-command compositor watermark so post-click screencast frames are not discarded.
        let new_gen =
            tab.bump_mutation_with_watermark(&self.registry.clock, cmd_start_unix_s, sc_seq_before);

        let base_res = CtlResult {
            ok: true,
            command: trimmed,
            duration_ms: t0.elapsed().as_millis() as u64,
            message: if messages.is_empty() {
                None
            } else {
                Some(messages.join("; "))
            },
            error: None,
            url_before: Some(url_before),
            url_after: Some(tab.url.read().clone()),
            title_after: Some(tab.title.read().clone()),
            a11y_added: None,
            a11y_removed: None,
        };
        tab.set_last_result(&base_res, &self.registry.clock);

        // Defer the post-action a11y diff lazily until `last_result.json` is actually read!
        // Zero wasted a11y round-trips during chained `fill`/`click`/`screenshot` workflows,
        // while keeping `last_result.json` output 100% identical when inspected.
        if !closed && let Some(prev) = prev_a11y {
            *tab.pending_ctl_diff.write() = Some(PendingCtlDiff {
                base_result: base_res.clone(),
                prev_a11y: prev,
                mutation_gen: new_gen,
            });
        } else {
            *tab.pending_ctl_diff.write() = None;
        }
        base_res
    }

    /// Finalizes any deferred `a11y_added`/`a11y_removed` diff on `last_result.json` on demand.
    pub async fn ensure_last_result(&self, tab: &Arc<TabEntry>) -> crate::state::CachedBytes {
        let pending = tab.pending_ctl_diff.write().take();
        if let Some(p) = pending
            && p.mutation_gen == tab.mutation_gen.load(std::sync::atomic::Ordering::SeqCst)
            && let Ok(driver) = self.driver_for_tab(tab)
            && let Ok(new_snap) = driver.a11y_snapshot(tab).await
        {
            let prev_set: HashSet<(&str, &str, &str)> = p
                .prev_a11y
                .elements
                .iter()
                .map(|e| (e.role.as_str(), e.name.as_str(), e.value.as_str()))
                .collect();
            let new_set: HashSet<(&str, &str, &str)> = new_snap
                .elements
                .iter()
                .map(|e| (e.role.as_str(), e.name.as_str(), e.value.as_str()))
                .collect();
            let added: Vec<String> = new_set
                .difference(&prev_set)
                .take(12)
                .map(|(r, n, v)| format!("[{r}] \"{n}\" val=\"{v}\""))
                .collect();
            let removed: Vec<String> = prev_set
                .difference(&new_set)
                .take(12)
                .map(|(r, n, v)| format!("[{r}] \"{n}\" val=\"{v}\""))
                .collect();

            let txt = new_snap.format_compact();
            tab.store_a11y(new_snap);
            tab.put_snapshot("a11y.txt", txt.into_bytes(), &self.registry.clock);

            let mut final_res = p.base_result;
            final_res.url_after = Some(tab.url.read().clone());
            final_res.title_after = Some(tab.title.read().clone());
            final_res.a11y_added = if added.is_empty() { None } else { Some(added) };
            final_res.a11y_removed = if removed.is_empty() { None } else { Some(removed) };
            tab.set_last_result(&final_res, &self.registry.clock);
        }
        tab.last_result.read().clone()
    }

    pub async fn execute_eval(&self, tab: &Arc<TabEntry>, code: &str) -> Result<String> {
        let driver = self.driver_for_tab(tab)?;
        let out = driver.eval_js(tab, code).await?;
        tab.bump_mutation(&self.registry.clock);
        tab.set_eval_result(out.clone(), &self.registry.clock);
        Ok(out)
    }

    pub async fn screenshot_annotated_png(&self, tab: &Arc<TabEntry>) -> Result<Vec<u8>> {
        let driver = self.driver_for_tab(tab)?;
        // Overlap a11y extraction and screenshot capture concurrently. Request PNG so we both
        // hit the compositor PNG screencast ring buffer (<0.3ms) AND use the faster PNG decoder (1.2ms vs 1.8ms JPEG).
        let (a11y, raw_img) = tokio::try_join!(
            driver.a11y_snapshot(tab),
            driver.screenshot(tab, ImageFormat::Png)
        )?;
        let annotated = tokio::task::spawn_blocking(move || annotate_screenshot_png(&raw_img, &a11y))
            .await
            .context("annotate task panicked")??;
        Ok(annotated)
    }

    pub async fn screenshot_with_preset(
        &self,
        tab: &Arc<TabEntry>,
        preset: ScreenshotPreset,
    ) -> Result<Vec<u8>> {
        let driver = self.driver_for_tab(tab)?;
        let raw = driver.screenshot_preset(tab, preset).await?;
        match preset.format() {
            ImageFormat::Png => {
                if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
                    Ok(raw)
                } else {
                    tokio::task::spawn_blocking(move || transcode_to_fast_png(&raw))
                        .await
                        .context("png transcode task panicked")?
                }
            }
            ImageFormat::Jpeg => {
                if raw.starts_with(&[0xFF, 0xD8]) {
                    Ok(raw)
                } else {
                    tokio::task::spawn_blocking(move || transcode_to_jpeg(&raw, 92))
                        .await
                        .context("jpeg transcode task panicked")?
                }
            }
        }
    }

    pub async fn screenshot_in_format(
        &self,
        tab: &Arc<TabEntry>,
        format: ImageFormat,
    ) -> Result<Vec<u8>> {
        let preset = match format {
            ImageFormat::Png => ScreenshotPreset::ViewportPng,
            ImageFormat::Jpeg => ScreenshotPreset::ViewportJpeg,
        };
        self.screenshot_with_preset(tab, preset).await
    }

    pub async fn screenshot_custom(
        &self,
        tab: &Arc<TabEntry>,
        spec: CustomScreenshotSpec,
    ) -> Result<Vec<u8>> {
        let driver = self.driver_for_tab(tab)?;
        let raw = driver.screenshot_custom(tab, spec).await?;
        match spec.format {
            ImageFormat::Png => {
                if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
                    Ok(raw)
                } else {
                    tokio::task::spawn_blocking(move || transcode_to_fast_png(&raw))
                        .await
                        .context("png transcode task panicked")?
                }
            }
            ImageFormat::Jpeg => {
                if raw.starts_with(&[0xFF, 0xD8]) {
                    Ok(raw)
                } else {
                    tokio::task::spawn_blocking(move || transcode_to_jpeg(&raw, 92))
                        .await
                        .context("jpeg transcode task panicked")?
                }
            }
        }
    }

    pub async fn record_start(&self, tab: &Arc<TabEntry>, opts: RecordOptions) -> Result<String> {
        let mut slot = tab.recording.lock().await;
        if slot.is_some() {
            bail!("recording already in progress on this tab (run `record stop` first)");
        }
        let driver = self.driver_for_tab(tab)?;
        let sc_already_on = self.screencast_mode != ScreencastMode::Off;
        let active = start_recording(driver, tab.clone(), opts, sc_already_on).await?;
        let mut flags = Vec::new();
        if active.cursor {
            flags.push("cursor".to_string());
        }
        if active.skip_loading {
            flags.push("skip-loading".to_string());
        }
        if let Some(cap) = active.idle_cap_ms {
            flags.push(format!("skip-idle={cap}ms"));
        }
        if let Some(ref pl) = active.plugin {
            flags.push(format!("plugin={pl}"));
        }
        let flag_str = if flags.is_empty() {
            String::new()
        } else {
            format!(", {}", flags.join(" "))
        };
        let msg = format!(
            "recording started ({}x{} @ {}fps, encoder={}{flag_str})",
            active.width, active.height, active.fps, active.encoder
        );
        *tab.video_status.write() = VideoStatusJson {
            recording: true,
            fps: active.fps,
            width: Some(active.width),
            height: Some(active.height),
            frames_written: 0,
            unique_frames: 1,
            skipped_frames: 0,
            paused: false,
            speed_multiplier: 1,
            cursor: active.cursor,
            skip_loading: active.skip_loading,
            idle_cap_ms: active.idle_cap_ms,
            plugin: active.plugin.clone(),
            plugin_ms: None,
            duration_ms: 0,
            bytes: 0,
            encoder: Some(active.encoder.clone()),
            error: None,
        };
        *slot = Some(active);
        Ok(msg)
    }

    pub async fn record_set_paused(&self, tab: &Arc<TabEntry>, paused: bool) -> Result<String> {
        let slot = tab.recording.lock().await;
        let rec = slot
            .as_ref()
            .ok_or_else(|| anyhow!("no active recording on this tab"))?;
        rec.paused
            .store(paused, std::sync::atomic::Ordering::SeqCst);
        Ok(if paused {
            "recording paused".to_string()
        } else {
            "recording resumed".to_string()
        })
    }

    pub async fn record_set_speed(
        &self,
        tab: &Arc<TabEntry>,
        multiplier: u32,
        badge: Option<&str>,
    ) -> Result<String> {
        let mult = multiplier.clamp(1, 32);
        let show_cursor = {
            let slot = tab.recording.lock().await;
            let rec = slot
                .as_ref()
                .ok_or_else(|| anyhow!("no active recording on this tab"))?;
            rec.speed_multiplier
                .store(mult, std::sync::atomic::Ordering::SeqCst);
            rec.cursor
        };
        let driver = self.driver_for_tab(tab)?;
        if mult > 1 {
            // Ensure overlay is mounted even if `cursor` wasn't enabled so the `8×` badge renders
            let (cx, cy) = tab.cursor_pos.read().unwrap_or((640.0, 400.0));
            let _ = driver
                .install_video_overlay(tab, show_cursor, cx, cy, badge)
                .await;
            let _ = driver.set_overlay_speed(tab, mult, badge).await;
            Ok(format!("recording speed set to {mult}x"))
        } else {
            let _ = driver.set_overlay_speed(tab, 1, None).await;
            Ok("recording speed reset to 1x".to_string())
        }
    }

    pub async fn record_stop(&self, tab: &Arc<TabEntry>) -> Result<String> {
        let rec = {
            let mut slot = tab.recording.lock().await;
            slot.take()
                .ok_or_else(|| anyhow!("no active recording on this tab"))?
        };
        let driver = self.driver_for_tab(tab)?;
        let finish = stop_recording(&driver, tab, rec, &self.registry.clock).await?;
        let skip_str = if finish.skipped_frames > 0 {
            format!(", {} skipped", finish.skipped_frames)
        } else {
            String::new()
        };
        let pl_str = match (&finish.plugin, finish.plugin_ms) {
            (Some(p), Some(ms)) => format!(", plugin={p} ({ms}ms)"),
            _ => String::new(),
        };
        Ok(format!(
            "saved video.mp4 ({}x{} @ {}fps, {} frames / {} unique{skip_str}, {:.2}s, {} KB, {}{pl_str})",
            finish.width,
            finish.height,
            finish.fps,
            finish.frames_written,
            finish.unique_frames,
            finish.duration_ms as f64 / 1000.0,
            finish.bytes.len() / 1024,
            finish.encoder
        ))
    }

    pub async fn record_clip(&self, tab: &Arc<TabEntry>, spec: VideoClipSpec) -> Result<Vec<u8>> {
        let vp = match (spec.width, spec.height) {
            (Some(w), Some(h)) => Some(ViewportSpec {
                width: w,
                height: h,
                dpr: spec.dpr_tenths.map(|d| d as f64 / 10.0).unwrap_or(1.0),
                mobile: false,
            }),
            _ => None,
        };
        let opts = RecordOptions {
            fps: spec.fps as u32,
            viewport: vp,
            ..RecordOptions::default()
        };
        self.record_start(tab, opts).await?;
        tokio::time::sleep(Duration::from_secs(spec.duration_secs as u64)).await;
        self.record_stop(tab).await?;
        Ok((*tab.video_mp4.read().bytes).clone())
    }

    pub async fn video_status_json(&self, tab: &Arc<TabEntry>) -> VideoStatusJson {
        if let Ok(slot) = tab.recording.try_lock()
            && let Some(rec) = slot.as_ref()
        {
            return VideoStatusJson {
                recording: true,
                fps: rec.fps,
                width: Some(rec.width),
                height: Some(rec.height),
                frames_written: rec
                    .frames_written
                    .load(std::sync::atomic::Ordering::Relaxed),
                unique_frames: rec
                    .unique_frames
                    .load(std::sync::atomic::Ordering::Relaxed),
                skipped_frames: rec
                    .skipped_frames
                    .load(std::sync::atomic::Ordering::Relaxed),
                paused: rec.paused.load(std::sync::atomic::Ordering::Relaxed),
                speed_multiplier: rec
                    .speed_multiplier
                    .load(std::sync::atomic::Ordering::Relaxed),
                cursor: rec.cursor,
                skip_loading: rec.skip_loading,
                idle_cap_ms: rec.idle_cap_ms,
                plugin: rec.plugin.clone(),
                plugin_ms: None,
                duration_ms: rec.started_at.elapsed().as_millis() as u64,
                bytes: tab.video_mp4.read().bytes.len(),
                encoder: Some(rec.encoder.clone()),
                error: None,
            };
        }
        tab.video_status.read().clone()
    }

    pub async fn create_tab(&self, browser_id: &str, url: &str) -> Result<Arc<TabEntry>> {
        let driver = self
            .driver_for_browser(browser_id)
            .ok_or_else(|| anyhow!("browser '{browser_id}' is not connected"))?;
        let trimmed = url.trim();
        let mut isolated = false;
        let mut new_window = false;
        let mut rest = trimmed;
        loop {
            let low = rest.to_ascii_lowercase();
            if low == "isolated-window" || low == "window-isolated" {
                isolated = true;
                new_window = true;
                rest = "";
                break;
            } else if low.starts_with("isolated-window ") || low.starts_with("window-isolated ") {
                isolated = true;
                new_window = true;
                rest = rest[16..].trim();
            } else if low == "isolated" {
                isolated = true;
                rest = "";
                break;
            } else if low.starts_with("isolated ") {
                isolated = true;
                rest = rest[9..].trim();
            } else if low == "window" {
                new_window = true;
                rest = "";
                break;
            } else if low.starts_with("window ") {
                new_window = true;
                rest = rest[7..].trim();
            } else {
                break;
            }
        }
        let norm = if rest.is_empty() {
            "about:blank".to_string()
        } else {
            normalize_url(rest.to_string())
        };
        let tab = driver
            .create_tab_with_options(&norm, isolated, new_window)
            .await?;
        if let Some(rec) = self.registry.browsers.get(browser_id) {
            let line = format!("{}/{}\n", browser_id, tab.slug.read());
            *rec.last_new_tab.write() = crate::state::CachedBytes {
                bytes: Arc::new(line.into_bytes()),
                mtime: self.registry.clock.next(),
                captured_at: Instant::now(),
                mutation_gen: 0,
            };
        }
        Ok(tab)
    }

    pub async fn close_tab(&self, tab: &Arc<TabEntry>) -> Result<()> {
        let driver = self.driver_for_tab(tab)?;
        driver.close_tab(tab).await
    }
}

/// Reads standard browser `DevToolsActivePort` files on macOS.
pub fn discover_devtools_active_ports() -> Vec<(u16, BrowserKind)> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let app_support = home.join("Library/Application Support");
    let paths: &[(&str, BrowserKind)] = &[
        ("Google/Chrome/DevToolsActivePort", BrowserKind::Chrome),
        ("Google/Chrome Canary/DevToolsActivePort", BrowserKind::Chrome),
        ("net.imput.helium/DevToolsActivePort", BrowserKind::Helium),
        ("Helium/DevToolsActivePort", BrowserKind::Helium),
        ("BraveSoftware/Brave-Browser/DevToolsActivePort", BrowserKind::Brave),
        ("Microsoft Edge/DevToolsActivePort", BrowserKind::Edge),
        ("Arc/User Data/DevToolsActivePort", BrowserKind::Arc),
        ("Chromium/DevToolsActivePort", BrowserKind::Chromium),
    ];

    let mut out = Vec::new();
    for (rel, kind) in paths {
        let p = app_support.join(rel);
        if let Ok(content) = std::fs::read_to_string(&p)
            && let Some(first_line) = content.lines().next()
            && let Ok(port) = first_line.trim().parse::<u16>()
            && port > 0
        {
            out.push((port, *kind));
        }
    }
    out
}

/// Launches a browser with remote debugging enabled in an isolated profile directory.
pub async fn launch_browser(
    kind: BrowserKind,
    port: Option<u16>,
    headless: bool,
    initial_url: Option<&str>,
) -> Result<(u16, u32)> {
    launch_browser_with_options(kind, port, headless, false, initial_url).await
}

pub async fn launch_browser_with_options(
    kind: BrowserKind,
    port: Option<u16>,
    headless: bool,
    fast: bool,
    initial_url: Option<&str>,
) -> Result<(u16, u32)> {
    launch_browser_with_full_options(kind, port, headless, fast, None, initial_url).await
}

pub async fn launch_browser_with_full_options(
    kind: BrowserKind,
    port: Option<u16>,
    headless: bool,
    fast: bool,
    renderer_limit: Option<u32>,
    initial_url: Option<&str>,
) -> Result<(u16, u32)> {
    let url = initial_url.unwrap_or("about:blank");
    match kind {
        BrowserKind::Chrome | BrowserKind::Helium | BrowserKind::Brave | BrowserKind::Edge | BrowserKind::Chromium => {
            let (bin, default_port, is_headless_shell) = if kind == BrowserKind::Chromium {
                if let Some(shell_bin) = find_headless_shell_binary() {
                    (shell_bin, 9227, true)
                } else {
                    let (b, p) = find_chromium_binary(kind)?;
                    (b, p, false)
                }
            } else {
                let (b, p) = find_chromium_binary(kind)?;
                (b, p, false)
            };
            let debug_port = port.unwrap_or(default_port);
            let profile_dir = dirs::home_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join(".cache/tab-fs/profiles")
                .join(format!("{}-{debug_port}", kind.slug()));
            std::fs::create_dir_all(&profile_dir)?;

            let mut cmd = Command::new(&bin);
            if headless || is_headless_shell {
                if !is_headless_shell {
                    cmd.arg("--headless=new");
                }
                cmd.arg("--disable-background-timer-throttling")
                    .arg("--disable-backgrounding-occluded-windows")
                    .arg("--disable-renderer-backgrounding")
                    .arg("--disable-ipc-flooding-protection")
                    .arg("--disable-background-networking")
                    .arg("--disable-extensions")
                    .arg("--disable-sync")
                    .arg("--disable-default-apps")
                    .arg("--disable-component-update")
                    .arg("--mute-audio")
                    .arg("--disable-features=Translate,BackForwardCache,AcceptCHFrame,MediaRouter,OptimizationHints");
                if is_headless_shell {
                    cmd.arg("--user-agent=Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36");
                }
                if fast {
                    cmd.arg("--window-size=1024,768")
                        .arg("--force-device-scale-factor=1")
                        .arg("--num-raster-threads=1")
                        .arg("--enable-low-end-device-mode")
                        .arg("--disk-cache-size=1")
                        .arg("--media-cache-size=1")
                        .arg("--js-flags=--optimize-for-size,--memory-reducer");
                    if is_headless_shell {
                        cmd.arg("--in-process-gpu");
                    }
                } else {
                    cmd.arg("--window-size=1440,900")
                        .arg("--force-device-scale-factor=2");
                }
            }
            if let Some(limit) = renderer_limit
                && limit > 0
            {
                cmd.arg(format!("--renderer-process-limit={limit}"));
            }
            cmd.arg(format!("--remote-debugging-port={debug_port}"))
                .arg(format!("--user-data-dir={}", profile_dir.display()))
                .arg("--no-first-run")
                .arg("--no-default-browser-check")
                .arg(url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            let child = cmd
                .spawn()
                .with_context(|| format!("failed launching {}", bin.display()))?;
            let pid = child.id().unwrap_or(0);
            Ok((debug_port, pid))
        }
        BrowserKind::Firefox => {
            let bin = find_firefox_binary()?;
            let debug_port = port.unwrap_or(9224);
            let profile_dir = dirs::home_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join(".cache/tab-fs/profiles")
                .join(format!("firefox-{debug_port}"));
            std::fs::create_dir_all(&profile_dir)?;

            let mut cmd = Command::new(&bin);
            if headless {
                cmd.arg("--headless");
            }
            cmd.arg(format!("--remote-debugging-port={debug_port}"))
                .arg("-profile")
                .arg(&profile_dir)
                .arg("-no-remote")
                .arg(url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            let child = cmd
                .spawn()
                .with_context(|| format!("failed launching {}", bin.display()))?;
            let pid = child.id().unwrap_or(0);
            Ok((debug_port, pid))
        }
        BrowserKind::Safari => {
            let debug_port = port.unwrap_or(4444);
            if let Some(p) = port {
                let child = Command::new("/usr/bin/safaridriver")
                    .args(["-p", &p.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .context("failed launching safaridriver (run `safaridriver --enable` first)")?;
                return Ok((p, child.id().unwrap_or(0)));
            }
            let status = Command::new("/usr/bin/open")
                .args(["-a", "Safari", url])
                .status()
                .await
                .context("failed launching Safari")?;
            if !status.success() {
                bail!("open -a Safari failed with {status}");
            }
            Ok((debug_port, 0))
        }
        BrowserKind::Arc => bail!("Arc launch is not supported; pass --cdp-port for a running Arc instance"),
    }
}

pub fn find_headless_shell_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("TAB_FS_HEADLESS_SHELL") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let cand = dir.join("chrome-headless-shell");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let home = dirs::home_dir()?;
    let cache_roots = [
        home.join("Library/Caches/ms-playwright"),
        home.join(".cache/ms-playwright"),
    ];
    let mut matches: Vec<PathBuf> = Vec::new();
    for root in cache_roots {
        let Ok(rd) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("chromium_headless_shell-") {
                continue;
            }
            let Ok(sub) = std::fs::read_dir(entry.path()) else {
                continue;
            };
            for sub_entry in sub.flatten() {
                let cand = sub_entry.path().join("chrome-headless-shell");
                if cand.is_file() {
                    matches.push(cand);
                }
            }
        }
    }
    matches.sort();
    matches.pop()
}

pub fn find_chromium_binary(kind: BrowserKind) -> Result<(PathBuf, u16)> {
    let (candidates, default_port): (&[&str], u16) = match kind {
        BrowserKind::Chrome => (
            &[
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
            ],
            9222,
        ),
        BrowserKind::Helium => (
            &["/Applications/Helium.app/Contents/MacOS/Helium"],
            9223,
        ),
        BrowserKind::Brave => (
            &["/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"],
            9225,
        ),
        BrowserKind::Edge => (
            &["/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"],
            9226,
        ),
        BrowserKind::Chromium => (
            &["/Applications/Chromium.app/Contents/MacOS/Chromium"],
            9227,
        ),
        _ => bail!("not a Chromium-family browser: {kind:?}"),
    };

    for path in candidates {
        let p = PathBuf::from(path);
        if p.exists() {
            return Ok((p, default_port));
        }
    }
    bail!(
        "{} binary not found in /Applications",
        kind.display_name()
    )
}

pub fn find_firefox_binary() -> Result<PathBuf> {
    let candidates = [
        "/Applications/Firefox.app/Contents/MacOS/firefox",
        "/Applications/Firefox Developer Edition.app/Contents/MacOS/firefox",
        "/Applications/Firefox Nightly.app/Contents/MacOS/firefox",
    ];
    for path in candidates {
        let p = PathBuf::from(path);
        if p.exists() {
            return Ok(p);
        }
    }
    bail!("Firefox binary not found in /Applications")
}
