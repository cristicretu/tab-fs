use crate::browser::{
    BrowserDriver, default_a11y_snapshot, default_dom_markdown, default_html_content,
    default_storage_json, default_text_content,
};
use crate::ctl::CtlCommand;
use crate::js::resolve_target_js;
use crate::state::{BrowserRecord, TabEntry, TabRegistry};
use crate::types::{
    A11ySnapshot, BrowserCapabilities, BrowserKind, ConsoleEntry, ImageFormat, ViewportSpec,
    unix_now_ms,
};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

/// Native Firefox WebDriver BiDi driver (`firefox --remote-debugging-port=9224`).
/// Speaks W3C WebDriver BiDi directly over `ws://127.0.0.1:<port>/session` with zero geckodriver.
pub struct BidiDriver {
    browser_id: String,
    registry: Arc<TabRegistry>,
    tx: mpsc::UnboundedSender<String>,
    next_id: AtomicU64,
    pending: Arc<DashMap<u64, oneshot::Sender<Result<Value>>>>,
    alive: Arc<AtomicBool>,
}

impl BidiDriver {
    pub async fn connect(
        browser_id: String,
        ws_url: String,
        registry: Arc<TabRegistry>,
    ) -> Result<Arc<Self>> {
        let (ws_stream, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .with_context(|| format!("failed connecting BiDi WebSocket {ws_url}"))?;
        let (mut ws_write, mut ws_read) = ws_stream.split();

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<DashMap<u64, oneshot::Sender<Result<Value>>>> = Arc::new(DashMap::new());
        let alive = Arc::new(AtomicBool::new(true));

        let driver = Arc::new(Self {
            browser_id: browser_id.clone(),
            registry: registry.clone(),
            tx: tx.clone(),
            next_id: AtomicU64::new(1),
            pending: pending.clone(),
            alive: alive.clone(),
        });

        let alive_w = alive.clone();
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if ws_write.send(Message::Text(msg.into())).await.is_err() {
                    break;
                }
            }
            alive_w.store(false, Ordering::SeqCst);
        });

        let driver_r = driver.clone();
        tokio::spawn(async move {
            while let Some(frame) = ws_read.next().await {
                match frame {
                    Ok(Message::Text(txt)) => {
                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                            driver_r.handle_incoming(val);
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
            driver_r.alive.store(false, Ordering::SeqCst);
            let keys: Vec<u64> = driver_r.pending.iter().map(|e| *e.key()).collect();
            for k in keys {
                if let Some((_, ch)) = driver_r.pending.remove(&k) {
                    let _ = ch.send(Err(anyhow!("BiDi WebSocket closed")));
                }
            }
        });

        // 1. Handshake: session.new
        let session_res = driver
            .send_cmd("session.new", json!({ "capabilities": {} }))
            .await
            .context("WebDriver BiDi session.new failed")?;

        let version = session_res
            .get("capabilities")
            .and_then(|c| c.get("browserVersion"))
            .and_then(|v| v.as_str())
            .map(|v| format!("Firefox/{v}"))
            .unwrap_or_else(|| "Firefox".to_string());

        let record = Arc::new(BrowserRecord::new(
            browser_id.clone(),
            BrowserKind::Firefox,
            "Firefox".to_string(),
            version,
            ws_url,
            BrowserCapabilities::bidi(),
            &registry.clock,
        ));
        registry.register_browser(record);

        // 2. Populate existing tabs via browsingContext.getTree BEFORE subscribing so early events never miss a tab
        let _ = driver.sync_tabs().await;

        // 3. Subscribe to live BiDi events (console, network, browsingContext lifecycle)
        let _ = driver
            .send_cmd(
                "session.subscribe",
                json!({
                    "events": [
                        "log.entryAdded",
                        "network.beforeRequestSent",
                        "network.responseCompleted",
                        "network.fetchError",
                        "browsingContext.contextCreated",
                        "browsingContext.contextDestroyed",
                        "browsingContext.domContentLoaded",
                        "browsingContext.load",
                        "browsingContext.navigationStarted"
                    ]
                }),
            )
            .await;

        Ok(driver)
    }

    pub async fn send_cmd(&self, method: &str, params: Value) -> Result<Value> {
        if !self.alive.load(Ordering::Relaxed) {
            bail!("BiDi connection '{}' is closed", self.browser_id);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (otx, orx) = oneshot::channel();
        self.pending.insert(id, otx);

        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        let text = serde_json::to_string(&payload)?;
        if self.tx.send(text).is_err() {
            self.pending.remove(&id);
            bail!("BiDi writer closed");
        }

        match tokio::time::timeout(Duration::from_secs(15), orx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => bail!("BiDi response dropped for {method}"),
            Err(_) => {
                self.pending.remove(&id);
                bail!("BiDi timeout waiting for {method}")
            }
        }
    }

    fn handle_incoming(&self, val: Value) {
        let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or_default();
        match msg_type {
            "success" => {
                if let Some(id) = val.get("id").and_then(|v| v.as_u64())
                    && let Some((_, ch)) = self.pending.remove(&id)
                {
                    let _ = ch.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                }
            }
            "error" => {
                if let Some(id) = val.get("id").and_then(|v| v.as_u64())
                    && let Some((_, ch)) = self.pending.remove(&id)
                {
                    let err = val.get("error").and_then(|v| v.as_str()).unwrap_or("error");
                    let msg = val
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("BiDi error");
                    let _ = ch.send(Err(anyhow!("BiDi {err}: {msg}")));
                }
            }
            "event" => {
                let method = val.get("method").and_then(|v| v.as_str()).unwrap_or_default();
                let params = val.get("params").cloned().unwrap_or(Value::Null);
                self.handle_event(method, &params);
            }
            _ => {}
        }
    }

    fn handle_event(&self, method: &str, params: &Value) {
        match method {
            "browsingContext.contextCreated" => {
                // Top-level tabs have parent == null
                if params.get("parent").is_some_and(|v| !v.is_null()) {
                    return;
                }
                if let Some(ctx) = params.get("context").and_then(|v| v.as_str()) {
                    let url = params
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("about:blank")
                        .to_string();
                    self.registry.upsert_tab(
                        &self.browser_id,
                        BrowserKind::Firefox,
                        ctx,
                        url,
                        String::new(),
                    );
                }
            }
            "browsingContext.contextDestroyed" => {
                if let Some(ctx) = params.get("context").and_then(|v| v.as_str()) {
                    self.registry.remove_tab_by_target(&self.browser_id, ctx);
                }
            }
            "browsingContext.navigationStarted" => {
                if let Some(ctx) = params.get("context").and_then(|v| v.as_str())
                    && let Some(tab) = self.registry.get_tab_by_target(&self.browser_id, ctx)
                {
                    tab.loading.store(true, Ordering::Relaxed);
                    if let Some(url) = params.get("url").and_then(|v| v.as_str()) {
                        tab.update_url_title(Some(url.to_string()), None, &self.registry.clock);
                    }
                }
            }
            "browsingContext.domContentLoaded" | "browsingContext.load" => {
                if let Some(ctx) = params.get("context").and_then(|v| v.as_str())
                    && let Some(tab) = self.registry.get_tab_by_target(&self.browser_id, ctx)
                {
                    tab.loading.store(false, Ordering::Relaxed);
                    if let Some(url) = params.get("url").and_then(|v| v.as_str()) {
                        tab.update_url_title(Some(url.to_string()), None, &self.registry.clock);
                    }
                    tab.bump_mutation(&self.registry.clock);
                }
            }
            "log.entryAdded" => {
                let ctx = params
                    .get("source")
                    .and_then(|s| s.get("context"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let tab = if !ctx.is_empty() {
                    Some(
                        self.registry
                            .get_tab_by_target(&self.browser_id, ctx)
                            .unwrap_or_else(|| {
                                self.registry.upsert_tab(
                                    &self.browser_id,
                                    BrowserKind::Firefox,
                                    ctx,
                                    "about:blank".into(),
                                    String::new(),
                                )
                            }),
                    )
                } else {
                    self.registry.active_tab_for_browser(&self.browser_id)
                };
                if let Some(tab) = tab {
                    let level = params
                        .get("level")
                        .and_then(|v| v.as_str())
                        .unwrap_or("info")
                        .to_string();
                    let text = params
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let log_type = params
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("console");
                    let is_err = level == "error" || log_type == "javascript";
                    let ts_ms = params
                        .get("timestamp")
                        .and_then(|v| v.as_u64())
                        .unwrap_or_else(unix_now_ms);
                    tab.push_console(
                        ConsoleEntry {
                            ts_ms,
                            level: if log_type == "javascript" {
                                "exception".into()
                            } else {
                                level
                            },
                            text,
                            source: None,
                        },
                        is_err,
                        &self.registry.clock,
                    );
                }
            }
            "network.beforeRequestSent" => {
                let ctx = params
                    .get("context")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if let Some(tab) = self.registry.get_tab_by_target(&self.browser_id, ctx)
                    && let Some(req) = params.get("request")
                {
                    let req_id = req
                        .get("request")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    if req_id.is_empty() {
                        return;
                    }
                    let method = req
                        .get("method")
                        .and_then(|v| v.as_str())
                        .unwrap_or("GET")
                        .to_string();
                    let url = req
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let headers = extract_bidi_headers(req.get("headers"));
                    let mtime = self.registry.clock.next();
                    tab.network.write().upsert_request(
                        req_id,
                        method,
                        url,
                        "Fetch".into(),
                        headers,
                        None,
                        mtime,
                    );
                }
            }
            "network.responseCompleted" => {
                let ctx = params
                    .get("context")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if let Some(tab) = self.registry.get_tab_by_target(&self.browser_id, ctx) {
                    let req_id = params
                        .get("request")
                        .and_then(|r| r.get("request"))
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
                        let headers = extract_bidi_headers(resp.get("headers"));
                        let bytes = resp
                            .get("bytesReceived")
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
            }
            "network.fetchError" => {
                let ctx = params
                    .get("context")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if let Some(tab) = self.registry.get_tab_by_target(&self.browser_id, ctx) {
                    let req_id = params
                        .get("request")
                        .and_then(|r| r.get("request"))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let err_txt = params
                        .get("errorText")
                        .and_then(|v| v.as_str())
                        .unwrap_or("fetchError")
                        .to_string();
                    let mtime = self.registry.clock.next();
                    tab.network.write().record_failed(req_id, err_txt, mtime);
                }
            }
            _ => {}
        }
    }
}

#[async_trait]
impl BrowserDriver for BidiDriver {
    fn browser_id(&self) -> &str {
        &self.browser_id
    }

    fn kind(&self) -> BrowserKind {
        BrowserKind::Firefox
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    async fn sync_tabs(&self) -> Result<()> {
        let res = self.send_cmd("browsingContext.getTree", json!({})).await?;
        if let Some(contexts) = res.get("contexts").and_then(|v| v.as_array()) {
            for ctx_obj in contexts {
                let ctx_id = ctx_obj
                    .get("context")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let url = ctx_obj
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("about:blank")
                    .to_string();
                if !ctx_id.is_empty() {
                    let tab = self.registry.upsert_tab(
                        &self.browser_id,
                        BrowserKind::Firefox,
                        ctx_id,
                        url,
                        String::new(),
                    );
                    if let Ok(title) = self.eval_js(&tab, "document.title || ''").await
                        && !title.is_empty()
                    {
                        tab.update_url_title(None, Some(title), &self.registry.clock);
                    }
                }
            }
        }
        Ok(())
    }

    async fn eval_js(&self, tab: &TabEntry, expression: &str) -> Result<String> {
        let res = self
            .send_cmd(
                "script.evaluate",
                json!({
                    "expression": expression,
                    "target": { "context": tab.target_id },
                    "awaitPromise": true,
                    "resultOwnership": "none"
                }),
            )
            .await?;

        if res.get("type").and_then(|v| v.as_str()) == Some("exception") {
            let msg = res
                .get("exceptionDetails")
                .and_then(|d| d.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("JS exception");
            bail!("{msg}");
        }

        let r = res.get("result").unwrap_or(&Value::Null);
        Ok(decode_bidi_remote_value(r))
    }

    async fn a11y_snapshot(&self, tab: &TabEntry) -> Result<A11ySnapshot> {
        let snap = default_a11y_snapshot(self, tab).await?;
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

    async fn cookies_json(&self, _tab: &TabEntry) -> Result<String> {
        let res = self.send_cmd("storage.getCookies", json!({})).await?;
        let cookies = res.get("cookies").cloned().unwrap_or_else(|| json!([]));
        let mut s = serde_json::to_string_pretty(&cookies)?;
        s.push('\n');
        Ok(s)
    }

    async fn storage_json(&self, tab: &TabEntry) -> Result<String> {
        default_storage_json(self, tab).await
    }

    async fn screenshot(&self, tab: &TabEntry, _format: ImageFormat) -> Result<Vec<u8>> {
        let res = self
            .send_cmd(
                "browsingContext.captureScreenshot",
                json!({ "context": tab.target_id }),
            )
            .await?;
        let b64 = res
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing BiDi screenshot data"))?;
        let bytes = B64.decode(b64).context("decode BiDi screenshot base64")?;
        Ok(bytes)
    }

    async fn set_viewport(&self, tab: &TabEntry, spec: Option<ViewportSpec>) -> Result<()> {
        let params = if let Some(vp) = spec {
            json!({
                "context": tab.target_id,
                "viewport": { "width": vp.width, "height": vp.height },
                "devicePixelRatio": vp.dpr
            })
        } else {
            json!({
                "context": tab.target_id,
                "viewport": null,
                "devicePixelRatio": null
            })
        };
        self.send_cmd("browsingContext.setViewport", params).await?;
        *tab.viewport_override.write() = spec;
        if let Some(vp) = spec {
            *tab.viewport.write() = Some((vp.width as f64, vp.height as f64, vp.dpr));
        } else {
            *tab.viewport.write() = None;
        }
        Ok(())
    }

    async fn network_body(&self, _tab: &TabEntry, _request_id: &str) -> Result<Vec<u8>> {
        bail!("Firefox WebDriver BiDi does not expose response body retrieval")
    }

    async fn execute_command(&self, tab: &TabEntry, cmd: &CtlCommand) -> Result<Option<String>> {
        match cmd {
            CtlCommand::Click { target, double } => {
                let raw = self.eval_js(tab, &resolve_target_js(target, None, None)).await?;
                let v: Value = serde_json::from_str(&raw)?;
                if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                    bail!(
                        "{}",
                        v.get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("target not found")
                    );
                }
                let x = v.get("x").and_then(|n| n.as_f64()).unwrap_or(0.0).round() as i64;
                let y = v.get("y").and_then(|n| n.as_f64()).unwrap_or(0.0).round() as i64;
                let mut actions = vec![
                    json!({ "type": "pointerMove", "x": x, "y": y, "origin": "viewport" }),
                    json!({ "type": "pointerDown", "button": 0 }),
                    json!({ "type": "pointerUp", "button": 0 }),
                ];
                if *double {
                    actions.push(json!({ "type": "pointerDown", "button": 0 }));
                    actions.push(json!({ "type": "pointerUp", "button": 0 }));
                }
                self.send_cmd(
                    "input.performActions",
                    json!({
                        "context": tab.target_id,
                        "actions": [{
                            "type": "pointer",
                            "id": "mouse",
                            "parameters": { "pointerType": "mouse" },
                            "actions": actions
                        }]
                    }),
                )
                .await?;
                Ok(Some(format!("clicked {target} at ({x},{y})")))
            }
            CtlCommand::Hover { target } => {
                let raw = self.eval_js(tab, &resolve_target_js(target, None, None)).await?;
                let v: Value = serde_json::from_str(&raw)?;
                if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                    bail!(
                        "{}",
                        v.get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("target not found")
                    );
                }
                let x = v.get("x").and_then(|n| n.as_f64()).unwrap_or(0.0).round() as i64;
                let y = v.get("y").and_then(|n| n.as_f64()).unwrap_or(0.0).round() as i64;
                self.send_cmd(
                    "input.performActions",
                    json!({
                        "context": tab.target_id,
                        "actions": [{
                            "type": "pointer",
                            "id": "mouse",
                            "parameters": { "pointerType": "mouse" },
                            "actions": [
                                { "type": "pointerMove", "x": x, "y": y, "origin": "viewport" }
                            ]
                        }]
                    }),
                )
                .await?;
                Ok(Some(format!("hovered {target}")))
            }
            CtlCommand::Fill { target, value } => {
                let raw = self
                    .eval_js(tab, &resolve_target_js(target, Some(value), None))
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
                let mut key_actions = Vec::with_capacity(text.len() * 2);
                for ch in text.chars() {
                    let s = ch.to_string();
                    key_actions.push(json!({ "type": "keyDown", "value": s }));
                    key_actions.push(json!({ "type": "keyUp", "value": s }));
                }
                self.send_cmd(
                    "input.performActions",
                    json!({
                        "context": tab.target_id,
                        "actions": [{
                            "type": "key",
                            "id": "kbd",
                            "actions": key_actions
                        }]
                    }),
                )
                .await?;
                Ok(Some(format!("typed {} chars", text.len())))
            }
            CtlCommand::Select { target, value } => {
                let raw = self
                    .eval_js(tab, &resolve_target_js(target, None, Some(value)))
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
            CtlCommand::Key { key } => {
                tab.record_timeline_key(key);
                let val = map_webdriver_key(key);
                self.send_cmd(
                    "input.performActions",
                    json!({
                        "context": tab.target_id,
                        "actions": [{
                            "type": "key",
                            "id": "kbd",
                            "actions": [
                                { "type": "keyDown", "value": val },
                                { "type": "keyUp", "value": val }
                            ]
                        }]
                    }),
                )
                .await?;
                Ok(Some(format!("pressed {key}")))
            }
            CtlCommand::Goto { url, .. } => {
                self.send_cmd(
                    "browsingContext.navigate",
                    json!({
                        "context": tab.target_id,
                        "url": url,
                        "wait": "complete"
                    }),
                )
                .await?;
                if let Ok(title) = self.eval_js(tab, "document.title || ''").await {
                    tab.update_url_title(Some(url.clone()), Some(title), &self.registry.clock);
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
                if *smooth && amount.abs() >= 4.0 {
                    let dur_ms = duration_ms.unwrap_or_else(|| {
                        ((amount.abs() / 1.4).clamp(240.0, 680.0)).round() as u64
                    });
                    let steps = ((dur_ms as f64) / 16.666).round().clamp(10.0, 120.0) as usize;
                    let step_ms = (dur_ms / (steps as u64)).max(8);
                    let mut actions = Vec::with_capacity(steps);
                    let mut prev_x = 0.0f64;
                    let mut prev_y = 0.0f64;
                    for i in 1..=steps {
                        let u = (i as f64) / (steps as f64);
                        let ease = u * u * (3.0 - 2.0 * u);
                        let cur_x = dx * ease;
                        let cur_y = dy * ease;
                        actions.push(json!({
                            "type": "scroll",
                            "x": 400,
                            "y": 300,
                            "deltaX": (cur_x - prev_x).round() as i64,
                            "deltaY": (cur_y - prev_y).round() as i64,
                            "duration": step_ms
                        }));
                        prev_x = cur_x;
                        prev_y = cur_y;
                    }
                    let _ = self
                        .send_cmd(
                            "input.performActions",
                            json!({
                                "context": tab.target_id,
                                "actions": [{
                                    "type": "wheel",
                                    "id": "wheel",
                                    "actions": actions
                                }]
                            }),
                        )
                        .await;
                } else {
                    let _ = self
                        .eval_js(tab, &format!("window.scrollBy({dx}, {dy})"))
                        .await?;
                }
                Ok(Some(format!("scrolled {direction} {amount}")))
            }
            CtlCommand::Back => {
                let _ = self.eval_js(tab, "history.back()").await?;
                Ok(Some("navigated back".into()))
            }
            CtlCommand::Forward => {
                let _ = self.eval_js(tab, "history.forward()").await?;
                Ok(Some("navigated forward".into()))
            }
            CtlCommand::Reload => {
                self.send_cmd(
                    "browsingContext.reload",
                    json!({ "context": tab.target_id, "wait": "complete" }),
                )
                .await?;
                Ok(Some("reloaded".into()))
            }
            CtlCommand::Focus => {
                let _ = self
                    .send_cmd(
                        "browsingContext.activate",
                        json!({ "context": tab.target_id }),
                    )
                    .await;
                self.registry.set_active_tab(&self.browser_id, &tab.global_id);
                Ok(Some("focused tab".into()))
            }
            CtlCommand::Upload { .. } => {
                bail!("upload via ctl is currently supported on CDP (Chromium/Chrome/Helium)")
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
                Ok(Some(format!("viewport set to {width}x{height}@{dpr}x")))
            }
            CtlCommand::ViewportReset => {
                self.set_viewport(tab, None).await?;
                Ok(Some("viewport reset".to_string()))
            }
            CtlCommand::Shortcut { keys } => {
                tab.record_timeline_shortcut(keys.clone());
                Ok(Some(format!("shortcut {}", keys.join("+"))))
            }
            CtlCommand::Headers { .. }
            | CtlCommand::InitScript { .. }
            | CtlCommand::ClearCookies
            | CtlCommand::ClearOrigin { .. }
            | CtlCommand::Gc => {
                bail!("command not supported by WebDriver BiDi driver")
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
        let res = self
            .send_cmd("browsingContext.create", json!({ "type": "tab" }))
            .await?;
        let ctx = res
            .get("context")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("browsingContext.create missing context"))?
            .to_string();

        let tab = self.registry.upsert_tab(
            &self.browser_id,
            BrowserKind::Firefox,
            &ctx,
            url.to_string(),
            String::new(),
        );
        self.registry.set_active_tab(&self.browser_id, &tab.global_id);

        if url != "about:blank" {
            self.send_cmd(
                "browsingContext.navigate",
                json!({ "context": ctx, "url": url, "wait": "complete" }),
            )
            .await?;
            if let Ok(title) = self.eval_js(&tab, "document.title || ''").await {
                tab.update_url_title(Some(url.to_string()), Some(title), &self.registry.clock);
            }
        }
        Ok(tab)
    }

    async fn close_tab(&self, tab: &TabEntry) -> Result<()> {
        let _ = self
            .send_cmd(
                "browsingContext.close",
                json!({ "context": tab.target_id }),
            )
            .await;
        self.registry.remove_tab(&tab.global_id);
        Ok(())
    }
}

fn decode_bidi_remote_value(v: &Value) -> String {
    let t = v.get("type").and_then(|x| x.as_str()).unwrap_or_default();
    match t {
        "string" => v
            .get("value")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        "number" | "boolean" => v
            .get("value")
            .map(|x| x.to_string())
            .unwrap_or_default(),
        "null" => "null".to_string(),
        "undefined" => "undefined".to_string(),
        _ => serde_json::to_string_pretty(v).unwrap_or_default(),
    }
}

fn extract_bidi_headers(val: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(arr) = val.and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                let value = item
                    .get("value")
                    .and_then(|v| v.get("value"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                map.insert(name.to_string(), value.to_string());
            }
        }
    }
    map
}

fn map_webdriver_key(key: &str) -> String {
    match key {
        "Enter" | "Return" => "\u{E007}".to_string(),
        "Tab" => "\u{E004}".to_string(),
        "Escape" | "Esc" => "\u{E00C}".to_string(),
        "Backspace" => "\u{E003}".to_string(),
        "Delete" => "\u{E017}".to_string(),
        "ArrowLeft" => "\u{E012}".to_string(),
        "ArrowUp" => "\u{E013}".to_string(),
        "ArrowRight" => "\u{E014}".to_string(),
        "ArrowDown" => "\u{E015}".to_string(),
        "Home" => "\u{E011}".to_string(),
        "End" => "\u{E010}".to_string(),
        "PageUp" => "\u{E00E}".to_string(),
        "PageDown" => "\u{E00F}".to_string(),
        "Space" => " ".to_string(),
        other => other.to_string(),
    }
}
