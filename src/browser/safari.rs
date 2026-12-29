use crate::browser::{
    BrowserDriver, default_a11y_snapshot, default_dom_markdown, default_html_content,
    default_storage_json, default_text_content,
};
use crate::ctl::CtlCommand;
use crate::js::resolve_target_js;
use crate::state::{BrowserRecord, TabEntry, TabRegistry};
use crate::types::{A11ySnapshot, BrowserCapabilities, BrowserKind, ImageFormat};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::process::Command;

pub async fn is_safari_running() -> bool {
    let out = Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "tell application \"System Events\" to (name of processes) contains \"Safari\"",
        ])
        .output()
        .await;
    matches!(out, Ok(o) if o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
}

#[derive(Debug, Deserialize)]
struct SafariTabRow {
    win_id: u64,
    tab_idx: usize,
    url: String,
    title: String,
    active: bool,
}

/// Live macOS Safari bridge via JXA/AppleScript + Quartz window capture (`screencapture -l <wid>`).
/// Exposes honest capability flags in `capabilities.json` (never fakes network interception).
pub struct SafariAppleScriptDriver {
    browser_id: String,
    registry: Arc<TabRegistry>,
    js_allowed: AtomicBool,
    screen_capture_ok: AtomicBool,
    alive: AtomicBool,
}

impl SafariAppleScriptDriver {
    pub async fn connect(browser_id: String, registry: Arc<TabRegistry>) -> Result<Arc<Self>> {
        let driver = Arc::new(Self {
            browser_id: browser_id.clone(),
            registry: registry.clone(),
            js_allowed: AtomicBool::new(false),
            screen_capture_ok: AtomicBool::new(true),
            alive: AtomicBool::new(true),
        });

        let version = safari_version().await.unwrap_or_else(|| "Safari".to_string());
        let record = Arc::new(BrowserRecord::new(
            browser_id.clone(),
            BrowserKind::Safari,
            "Safari".to_string(),
            version,
            "applescript://Safari".to_string(),
            BrowserCapabilities::safari_applescript(false, true),
            &registry.clock,
        ));
        registry.register_browser(record);

        let _ = driver.sync_tabs().await;

        // Probe whether "Allow JavaScript from Apple Events" is enabled on the first live tab
        if let Some(first) = registry.tabs_for_browser(&browser_id).into_iter().next() {
            let js_ok = driver.eval_js(&first, "String(1+1)").await.is_ok();
            driver.js_allowed.store(js_ok, Ordering::Relaxed);
            driver.refresh_capabilities();
        }

        // Background lightweight sync loop (every 2s)
        let d = driver.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if !is_safari_running().await {
                    d.alive.store(false, Ordering::SeqCst);
                    break;
                }
                let _ = d.sync_tabs().await;
            }
        });

        Ok(driver)
    }

    fn refresh_capabilities(&self) {
        if let Some(rec) = self.registry.browsers.get(&self.browser_id) {
            *rec.capabilities.write() = BrowserCapabilities::safari_applescript(
                self.js_allowed.load(Ordering::Relaxed),
                self.screen_capture_ok.load(Ordering::Relaxed),
            );
        }
    }

    fn parse_target(target_id: &str) -> Result<(u64, usize)> {
        let (w, t) = target_id
            .split_once(':')
            .ok_or_else(|| anyhow!("invalid safari target_id '{target_id}'"))?;
        Ok((w.parse()?, t.parse()?))
    }
}

async fn safari_version() -> Option<String> {
    let out = Command::new("/usr/bin/defaults")
        .args([
            "read",
            "/Applications/Safari.app/Contents/Info.plist",
            "CFBundleShortVersionString",
        ])
        .output()
        .await
        .ok()?;
    if out.status.success() {
        let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !v.is_empty() {
            return Some(format!("Safari/{v}"));
        }
    }
    None
}

#[async_trait]
impl BrowserDriver for SafariAppleScriptDriver {
    fn browser_id(&self) -> &str {
        &self.browser_id
    }

    fn kind(&self) -> BrowserKind {
        BrowserKind::Safari
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    async fn sync_tabs(&self) -> Result<()> {
        let script = r#"
const safari = Application('Safari');
const out = [];
if (safari.running()) {
  const wins = safari.windows();
  for (let wi = 0; wi < wins.length; wi++) {
    const w = wins[wi];
    let wid = 0;
    try { wid = w.id(); } catch (_) { continue; }
    let curIdx = -1;
    try { curIdx = w.currentTab().index(); } catch (_) {}
    let tabs = [];
    try { tabs = w.tabs(); } catch (_) { continue; }
    for (let ti = 0; ti < tabs.length; ti++) {
      const t = tabs[ti];
      let url = '', title = '';
      try { url = t.url() || ''; } catch (_) {}
      try { title = t.name() || ''; } catch (_) {}
      out.push({ win_id: wid, tab_idx: ti + 1, url, title, active: (wi === 0 && (ti + 1) === curIdx) });
    }
  }
}
JSON.stringify(out);
"#;
        let out = Command::new("/usr/bin/osascript")
            .args(["-l", "JavaScript", "-e", script])
            .output()
            .await
            .context("failed running JXA Safari tab listing")?;
        if !out.status.success() {
            bail!(
                "Safari JXA failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let rows: Vec<SafariTabRow> = serde_json::from_slice(&out.stdout).unwrap_or_default();
        let mut seen = HashSet::new();
        for row in rows {
            let tid = format!("{}:{}", row.win_id, row.tab_idx);
            seen.insert(tid.clone());
            let tab = self.registry.upsert_tab(
                &self.browser_id,
                BrowserKind::Safari,
                &tid,
                row.url,
                row.title,
            );
            if row.active {
                self.registry.set_active_tab(&self.browser_id, &tab.global_id);
            }
        }
        // Remove closed tabs
        let stale: Vec<String> = self
            .registry
            .tabs_for_browser(&self.browser_id)
            .into_iter()
            .filter(|t| !seen.contains(&t.target_id))
            .map(|t| t.global_id.clone())
            .collect();
        for gid in stale {
            self.registry.remove_tab(&gid);
        }
        Ok(())
    }

    async fn eval_js(&self, tab: &TabEntry, expression: &str) -> Result<String> {
        let (win_id, tab_idx) = Self::parse_target(&tab.target_id)?;
        let script = r#"
on run argv
  set wid to (item 1 of argv) as integer
  set tidx to (item 2 of argv) as integer
  set jsCode to item 3 of argv
  tell application "Safari"
    set targetWin to first window whose id is wid
    set targetTab to tab tidx of targetWin
    set res to do JavaScript jsCode in targetTab
    if res is missing value then
      return ""
    else
      return res as text
    end if
  end tell
end run
"#;
        let out = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                script,
                &win_id.to_string(),
                &tab_idx.to_string(),
                expression,
            ])
            .output()
            .await
            .context("osascript Safari do JavaScript failed")?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if stderr.contains("Allow JavaScript from Apple Events") {
                self.js_allowed.store(false, Ordering::Relaxed);
                self.refresh_capabilities();
                bail!(
                    "Safari blocked Apple Events JS. Enable Safari > Develop > Developer Settings > 'Allow JavaScript from Apple Events'."
                );
            }
            bail!("Safari JS error: {stderr}");
        }
        self.js_allowed.store(true, Ordering::Relaxed);
        self.refresh_capabilities();
        let stdout = String::from_utf8_lossy(&out.stdout);
        Ok(stdout.trim_end_matches('\n').to_string())
    }

    async fn a11y_snapshot(&self, tab: &TabEntry) -> Result<A11ySnapshot> {
        default_a11y_snapshot(self, tab).await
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
        let raw = self.eval_js(tab, "document.cookie || ''").await?;
        let pairs: Vec<Value> = raw
            .split(';')
            .filter_map(|part| {
                let (k, v) = part.split_once('=')?;
                Some(json!({ "name": k.trim(), "value": v.trim() }))
            })
            .collect();
        let mut s = serde_json::to_string_pretty(&pairs)?;
        s.push('\n');
        Ok(s)
    }

    async fn storage_json(&self, tab: &TabEntry) -> Result<String> {
        default_storage_json(self, tab).await
    }

    async fn screenshot(&self, tab: &TabEntry, _format: ImageFormat) -> Result<Vec<u8>> {
        let (win_id, _) = Self::parse_target(&tab.target_id)?;
        let tmp = std::env::temp_dir().join(format!(
            "tabfs-safari-{}-{}.png",
            win_id,
            crate::types::unix_now_ms()
        ));
        let out = Command::new("/usr/sbin/screencapture")
            .args(["-x", "-o", "-l", &win_id.to_string()])
            .arg(&tmp)
            .output()
            .await
            .context("failed running /usr/sbin/screencapture")?;

        if !out.status.success() || !tmp.exists() {
            self.screen_capture_ok.store(false, Ordering::Relaxed);
            self.refresh_capabilities();
            let _ = std::fs::remove_file(&tmp);
            bail!(
                "Safari window screenshot failed (grant Screen Recording permission to terminal): {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let bytes = std::fs::read(&tmp)?;
        let _ = std::fs::remove_file(&tmp);
        self.screen_capture_ok.store(true, Ordering::Relaxed);
        self.refresh_capabilities();
        Ok(bytes)
    }

    async fn network_body(&self, _tab: &TabEntry, _request_id: &str) -> Result<Vec<u8>> {
        bail!("Safari AppleScript bridge does not support network interception")
    }

    async fn execute_command(&self, tab: &TabEntry, cmd: &CtlCommand) -> Result<Option<String>> {
        let (win_id, tab_idx) = Self::parse_target(&tab.target_id)?;
        match cmd {
            CtlCommand::Goto { url, .. } => {
                let script = r#"
on run argv
  set wid to (item 1 of argv) as integer
  set tidx to (item 2 of argv) as integer
  set targetUrl to item 3 of argv
  tell application "Safari"
    set URL of tab tidx of (first window whose id is wid) to targetUrl
  end tell
end run
"#;
                let out = Command::new("/usr/bin/osascript")
                    .args(["-e", script, &win_id.to_string(), &tab_idx.to_string(), url])
                    .output()
                    .await?;
                if !out.status.success() {
                    bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
                }
                tab.update_url_title(Some(url.clone()), None, &self.registry.clock);
                Ok(Some(format!("navigated to {url}")))
            }
            CtlCommand::Click { target, .. } => {
                let js = format!(
                    r#"(() => {{
  const r = JSON.parse({resolve});
  if (!r.ok) return JSON.stringify(r);
  const el = {t}.startsWith('@') ? window.__tabfs_refs[{t}.slice(1)] : document.querySelector({t});
  if (el) el.click();
  return JSON.stringify(r);
}})()"#,
                    resolve = resolve_target_js(target, None, None),
                    t = serde_json::to_string(target)?
                );
                let raw = self.eval_js(tab, &js).await?;
                let v: Value = serde_json::from_str(&raw)?;
                if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                    bail!(
                        "{}",
                        v.get("error").and_then(|e| e.as_str()).unwrap_or("click failed")
                    );
                }
                Ok(Some(format!("clicked {target}")))
            }
            CtlCommand::Fill { target, value } => {
                let raw = self
                    .eval_js(tab, &resolve_target_js(target, Some(value), None))
                    .await?;
                let v: Value = serde_json::from_str(&raw)?;
                if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                    bail!(
                        "{}",
                        v.get("error").and_then(|e| e.as_str()).unwrap_or("fill failed")
                    );
                }
                Ok(Some(format!("filled {target}")))
            }
            CtlCommand::Select { target, value } => {
                let raw = self
                    .eval_js(tab, &resolve_target_js(target, None, Some(value)))
                    .await?;
                let v: Value = serde_json::from_str(&raw)?;
                if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                    bail!(
                        "{}",
                        v.get("error").and_then(|e| e.as_str()).unwrap_or("select failed")
                    );
                }
                Ok(Some(format!("selected '{value}' on {target}")))
            }
            CtlCommand::Scroll {
                direction,
                amount,
                smooth,
                ..
            } => {
                let (dx, dy) = match direction.as_str() {
                    "up" => (0.0, -*amount),
                    "down" => (0.0, *amount),
                    "left" => (-*amount, 0.0),
                    "right" => (*amount, 0.0),
                    _ => (0.0, *amount),
                };
                let behavior = if *smooth { "smooth" } else { "instant" };
                let _ = self
                    .eval_js(
                        tab,
                        &format!("window.scrollBy({{left:{dx},top:{dy},behavior:'{behavior}'}})"),
                    )
                    .await?;
                Ok(Some(format!("scrolled {direction} {amount}")))
            }
            CtlCommand::Reload => {
                let _ = self.eval_js(tab, "location.reload()").await?;
                Ok(Some("reloaded".into()))
            }
            CtlCommand::Back => {
                let _ = self.eval_js(tab, "history.back()").await?;
                Ok(Some("back".into()))
            }
            CtlCommand::Forward => {
                let _ = self.eval_js(tab, "history.forward()").await?;
                Ok(Some("forward".into()))
            }
            CtlCommand::Focus => {
                let script = format!(
                    "tell application \"Safari\" to set current tab of (first window whose id is {win_id}) to tab {tab_idx} of (first window whose id is {win_id})"
                );
                let _ = Command::new("/usr/bin/osascript")
                    .args(["-e", &script])
                    .output()
                    .await;
                self.registry.set_active_tab(&self.browser_id, &tab.global_id);
                Ok(Some("focused tab".into()))
            }
            _ => bail!("command not supported by Safari AppleScript bridge; see capabilities.json"),
        }
    }

    async fn create_tab(&self, url: &str) -> Result<Arc<TabEntry>> {
        let script = r#"
on run argv
  set targetUrl to item 1 of argv
  tell application "Safari"
    if (count of windows) is 0 then
      make new document with properties {URL:targetUrl}
    else
      tell front window
        set current tab to (make new tab with properties {URL:targetUrl})
      end tell
    end if
    set wid to id of front window
    set tidx to index of current tab of front window
    return (wid as text) & ":" & (tidx as text)
  end tell
end run
"#;
        let out = Command::new("/usr/bin/osascript")
            .args(["-e", script, url])
            .output()
            .await?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let tid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let tab = self.registry.upsert_tab(
            &self.browser_id,
            BrowserKind::Safari,
            &tid,
            url.to_string(),
            String::new(),
        );
        self.registry.set_active_tab(&self.browser_id, &tab.global_id);
        Ok(tab)
    }

    async fn close_tab(&self, tab: &TabEntry) -> Result<()> {
        let (win_id, tab_idx) = Self::parse_target(&tab.target_id)?;
        let script = format!(
            "tell application \"Safari\" to close tab {tab_idx} of (first window whose id is {win_id})"
        );
        let _ = Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .output()
            .await;
        self.registry.remove_tab(&tab.global_id);
        Ok(())
    }
}

/// Optional W3C WebDriver bridge for `safaridriver -p <port>`.
pub struct SafariWebDriver {
    browser_id: String,
    base_url: String,
    session_id: String,
    client: reqwest::Client,
    registry: Arc<TabRegistry>,
    alive: AtomicBool,
}

impl SafariWebDriver {
    pub async fn connect(
        browser_id: String,
        base_url: String,
        registry: Arc<TabRegistry>,
    ) -> Result<Arc<Self>> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()?;
        let resp = client
            .post(format!("{base_url}/session"))
            .json(&json!({ "capabilities": { "alwaysMatch": { "browserName": "safari" } } }))
            .send()
            .await
            .context("POST /session to safaridriver failed")?;
        if !resp.status().is_success() {
            let txt = resp.text().await.unwrap_or_default();
            bail!("safaridriver session creation failed: {txt}");
        }
        let body: Value = resp.json().await?;
        let sid = body
            .get("value")
            .and_then(|v| v.get("sessionId"))
            .and_then(|s| s.as_str())
            .ok_or_else(|| anyhow!("missing sessionId from safaridriver"))?
            .to_string();
        let version = body
            .get("value")
            .and_then(|v| v.get("capabilities"))
            .and_then(|c| c.get("browserVersion"))
            .and_then(|s| s.as_str())
            .map(|v| format!("Safari/{v}"))
            .unwrap_or_else(|| "Safari".to_string());

        let record = Arc::new(BrowserRecord::new(
            browser_id.clone(),
            BrowserKind::Safari,
            "Safari (WebDriver)".to_string(),
            version,
            base_url.clone(),
            BrowserCapabilities::safari_webdriver(),
            &registry.clock,
        ));
        registry.register_browser(record);

        let driver = Arc::new(Self {
            browser_id,
            base_url,
            session_id: sid,
            client,
            registry,
            alive: AtomicBool::new(true),
        });
        let _ = driver.sync_tabs().await;
        Ok(driver)
    }

    async fn switch_window(&self, handle: &str) -> Result<()> {
        self.client
            .post(format!("{}/session/{}/window", self.base_url, self.session_id))
            .json(&json!({ "handle": handle }))
            .send()
            .await?;
        Ok(())
    }
}

#[async_trait]
impl BrowserDriver for SafariWebDriver {
    fn browser_id(&self) -> &str {
        &self.browser_id
    }

    fn kind(&self) -> BrowserKind {
        BrowserKind::Safari
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    async fn sync_tabs(&self) -> Result<()> {
        let resp: Value = self
            .client
            .get(format!("{}/session/{}/window/handles", self.base_url, self.session_id))
            .send()
            .await?
            .json()
            .await?;
        if let Some(handles) = resp.get("value").and_then(|v| v.as_array()) {
            for h in handles.iter().filter_map(|v| v.as_str()) {
                let _ = self.switch_window(h).await;
                let url = match self
                    .client
                    .get(format!("{}/session/{}/url", self.base_url, self.session_id))
                    .send()
                    .await
                {
                    Ok(r) => r
                        .json::<Value>()
                        .await
                        .ok()
                        .and_then(|v| v.get("value").and_then(|u| u.as_str()).map(String::from))
                        .unwrap_or_else(|| "about:blank".to_string()),
                    Err(_) => "about:blank".to_string(),
                };
                self.registry
                    .upsert_tab(&self.browser_id, BrowserKind::Safari, h, url, String::new());
            }
        }
        Ok(())
    }

    async fn eval_js(&self, tab: &TabEntry, expression: &str) -> Result<String> {
        self.switch_window(&tab.target_id).await?;
        let wrapped = format!("return ({expression});");
        let resp: Value = self
            .client
            .post(format!("{}/session/{}/execute/sync", self.base_url, self.session_id))
            .json(&json!({ "script": wrapped, "args": [] }))
            .send()
            .await?
            .json()
            .await?;
        match resp.get("value") {
            Some(Value::String(s)) => Ok(s.clone()),
            Some(Value::Null) => Ok("null".to_string()),
            Some(other) => Ok(serde_json::to_string_pretty(other)?),
            None => Ok(String::new()),
        }
    }

    async fn a11y_snapshot(&self, tab: &TabEntry) -> Result<A11ySnapshot> {
        default_a11y_snapshot(self, tab).await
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
        self.switch_window(&tab.target_id).await?;
        let resp: Value = self
            .client
            .get(format!("{}/session/{}/cookie", self.base_url, self.session_id))
            .send()
            .await?
            .json()
            .await?;
        let mut s = serde_json::to_string_pretty(resp.get("value").unwrap_or(&json!([])))?;
        s.push('\n');
        Ok(s)
    }

    async fn storage_json(&self, tab: &TabEntry) -> Result<String> {
        default_storage_json(self, tab).await
    }

    async fn screenshot(&self, tab: &TabEntry, _format: ImageFormat) -> Result<Vec<u8>> {
        self.switch_window(&tab.target_id).await?;
        let resp: Value = self
            .client
            .get(format!("{}/session/{}/screenshot", self.base_url, self.session_id))
            .send()
            .await?
            .json()
            .await?;
        let b64 = resp
            .get("value")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing safaridriver screenshot"))?;
        Ok(B64.decode(b64)?)
    }

    async fn network_body(&self, _tab: &TabEntry, _request_id: &str) -> Result<Vec<u8>> {
        bail!("Safari WebDriver does not support network interception")
    }

    async fn execute_command(&self, tab: &TabEntry, cmd: &CtlCommand) -> Result<Option<String>> {
        self.switch_window(&tab.target_id).await?;
        match cmd {
            CtlCommand::Goto { url, .. } => {
                self.client
                    .post(format!("{}/session/{}/url", self.base_url, self.session_id))
                    .json(&json!({ "url": url }))
                    .send()
                    .await?;
                tab.update_url_title(Some(url.clone()), None, &self.registry.clock);
                Ok(Some(format!("navigated to {url}")))
            }
            CtlCommand::Fill { target, value } => {
                let raw = self
                    .eval_js(tab, &resolve_target_js(target, Some(value), None))
                    .await?;
                let v: Value = serde_json::from_str(&raw)?;
                if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                    bail!("fill failed for {target}");
                }
                Ok(Some(format!("filled {target}")))
            }
            CtlCommand::Click { target, .. } => {
                let raw = self.eval_js(tab, &resolve_target_js(target, None, None)).await?;
                let v: Value = serde_json::from_str(&raw)?;
                if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                    bail!("target not found: {target}");
                }
                let x = v.get("x").and_then(|n| n.as_f64()).unwrap_or(0.0).round() as i64;
                let y = v.get("y").and_then(|n| n.as_f64()).unwrap_or(0.0).round() as i64;
                self.client
                    .post(format!("{}/session/{}/actions", self.base_url, self.session_id))
                    .json(&json!({
                        "actions": [{
                            "type": "pointer",
                            "id": "mouse",
                            "parameters": { "pointerType": "mouse" },
                            "actions": [
                                { "type": "pointerMove", "duration": 0, "x": x, "y": y, "origin": "viewport" },
                                { "type": "pointerDown", "button": 0 },
                                { "type": "pointerUp", "button": 0 }
                            ]
                        }]
                    }))
                    .send()
                    .await?;
                Ok(Some(format!("clicked {target}")))
            }
            _ => bail!("command not implemented for SafariWebDriver"),
        }
    }

    async fn create_tab(&self, url: &str) -> Result<Arc<TabEntry>> {
        let resp: Value = self
            .client
            .post(format!("{}/session/{}/window/new", self.base_url, self.session_id))
            .json(&json!({ "type": "tab" }))
            .send()
            .await?
            .json()
            .await?;
        let handle = resp
            .get("value")
            .and_then(|v| v.get("handle"))
            .and_then(|s| s.as_str())
            .ok_or_else(|| anyhow!("missing handle from /window/new"))?
            .to_string();
        let tab = self.registry.upsert_tab(
            &self.browser_id,
            BrowserKind::Safari,
            &handle,
            url.to_string(),
            String::new(),
        );
        if url != "about:blank" {
            let _ = self.execute_command(&tab, &CtlCommand::Goto { url: url.to_string(), fast: false }).await;
        }
        Ok(tab)
    }

    async fn close_tab(&self, tab: &TabEntry) -> Result<()> {
        self.switch_window(&tab.target_id).await?;
        let _ = self
            .client
            .delete(format!("{}/session/{}/window", self.base_url, self.session_id))
            .send()
            .await;
        self.registry.remove_tab(&tab.global_id);
        Ok(())
    }
}
