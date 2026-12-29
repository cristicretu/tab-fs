use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserKind {
    Chrome,
    Helium,
    Firefox,
    Safari,
    Brave,
    Edge,
    Arc,
    Chromium,
}

impl BrowserKind {
    pub fn slug(&self) -> &'static str {
        match self {
            BrowserKind::Chrome => "chrome",
            BrowserKind::Helium => "helium",
            BrowserKind::Firefox => "firefox",
            BrowserKind::Safari => "safari",
            BrowserKind::Brave => "brave",
            BrowserKind::Edge => "edge",
            BrowserKind::Arc => "arc",
            BrowserKind::Chromium => "chromium",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            BrowserKind::Chrome => "Google Chrome",
            BrowserKind::Helium => "Helium",
            BrowserKind::Firefox => "Firefox",
            BrowserKind::Safari => "Safari",
            BrowserKind::Brave => "Brave",
            BrowserKind::Edge => "Microsoft Edge",
            BrowserKind::Arc => "Arc",
            BrowserKind::Chromium => "Chromium",
        }
    }

    pub fn parse_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "chrome" | "google-chrome" | "canary" | "chrome-canary" => Some(Self::Chrome),
            "helium" => Some(Self::Helium),
            "firefox" | "ff" | "firefox-dev" | "firefox-developer-edition" => Some(Self::Firefox),
            "safari" => Some(Self::Safari),
            "brave" => Some(Self::Brave),
            "edge" => Some(Self::Edge),
            "arc" => Some(Self::Arc),
            "chromium" | "headless-shell" | "chrome-headless-shell" | "shell" => {
                Some(Self::Chromium)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserCapabilities {
    pub protocol: String,
    pub read_url_title: bool,
    pub a11y_tree: bool,
    pub shadow_dom: bool,
    pub iframes: bool,
    pub oopif_frames: bool,
    pub dom_markdown: bool,
    pub console_streaming: bool,
    pub error_streaming: bool,
    pub network_interception: bool,
    pub network_bodies: bool,
    pub screenshot_png: bool,
    pub screenshot_jpg: bool,
    pub screenshot_annotated: bool,
    pub compositor_screencast: bool,
    pub cookies: bool,
    pub storage: bool,
    pub js_eval: bool,
    pub trusted_input: bool,
    pub open_close_tabs: bool,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub notes: Vec<String>,
}

impl BrowserCapabilities {
    pub fn cdp(screencast: bool) -> Self {
        Self {
            protocol: "cdp".to_string(),
            read_url_title: true,
            a11y_tree: true,
            shadow_dom: true,
            iframes: true,
            oopif_frames: true,
            dom_markdown: true,
            console_streaming: true,
            error_streaming: true,
            network_interception: true,
            network_bodies: true,
            screenshot_png: true,
            screenshot_jpg: true,
            screenshot_annotated: true,
            compositor_screencast: screencast,
            cookies: true,
            storage: true,
            js_eval: true,
            trusted_input: true,
            open_close_tabs: true,
            notes: Vec::new(),
        }
    }

    pub fn bidi() -> Self {
        Self {
            protocol: "webdriver-bidi".to_string(),
            read_url_title: true,
            a11y_tree: true,
            shadow_dom: true,
            iframes: true,
            oopif_frames: false,
            dom_markdown: true,
            console_streaming: true,
            error_streaming: true,
            network_interception: true,
            network_bodies: false,
            screenshot_png: true,
            screenshot_jpg: true,
            screenshot_annotated: true,
            compositor_screencast: false,
            cookies: true,
            storage: true,
            js_eval: true,
            trusted_input: true,
            open_close_tabs: true,
            notes: vec![
                "Firefox WebDriver BiDi response body streaming is not exposed by current Firefox builds; headers, status, method, timing, and URLs are live-streamed.".to_string(),
            ],
        }
    }

    pub fn safari_applescript(js_allowed: bool, screen_capture_ok: bool) -> Self {
        let mut notes = vec![
            "macOS Safari AppleScript bridge: network interception and live console streaming are not exposed by Safari without an extension.".to_string(),
        ];
        if !js_allowed {
            notes.push(
                "Enable Safari > Develop > Developer Settings > 'Allow JavaScript from Apple Events' for a11y.txt, dom.md, eval, storage, and DOM actions.".to_string(),
            );
        }
        if !screen_capture_ok {
            notes.push(
                "Grant macOS Screen Recording permission to your terminal for window screenshots via screencapture -l <wid>.".to_string(),
            );
        }
        Self {
            protocol: "safari-applescript".to_string(),
            read_url_title: true,
            a11y_tree: js_allowed,
            shadow_dom: js_allowed,
            iframes: js_allowed,
            oopif_frames: false,
            dom_markdown: js_allowed,
            console_streaming: false,
            error_streaming: false,
            network_interception: false,
            network_bodies: false,
            screenshot_png: screen_capture_ok,
            screenshot_jpg: screen_capture_ok,
            screenshot_annotated: js_allowed && screen_capture_ok,
            compositor_screencast: false,
            cookies: js_allowed,
            storage: js_allowed,
            js_eval: js_allowed,
            trusted_input: false,
            open_close_tabs: true,
            notes,
        }
    }

    pub fn safari_webdriver() -> Self {
        Self {
            protocol: "safari-webdriver".to_string(),
            read_url_title: true,
            a11y_tree: true,
            shadow_dom: true,
            iframes: true,
            oopif_frames: false,
            dom_markdown: true,
            console_streaming: false,
            error_streaming: false,
            network_interception: false,
            network_bodies: false,
            screenshot_png: true,
            screenshot_jpg: true,
            screenshot_annotated: true,
            compositor_screencast: false,
            cookies: true,
            storage: true,
            js_eval: true,
            trusted_input: true,
            open_close_tabs: true,
            notes: vec![
                "Connected via safaridriver W3C WebDriver; Safari does not expose CDP/BiDi network or console push streams.".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserInfo {
    pub id: String,
    pub kind: BrowserKind,
    pub name: String,
    pub version: String,
    pub endpoint: String,
    pub tab_count: usize,
    pub capabilities: BrowserCapabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A11yElement {
    pub r#ref: String,
    pub role: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub input_type: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub href: String,
    #[serde(default)]
    pub checked: Option<bool>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub expanded: Option<bool>,
    #[serde(default)]
    pub shadow: bool,
    #[serde(default)]
    pub frame: String,
    /// Optional CDP session ID if this element lives in an OOPIF child target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oopif_session: Option<String>,
    pub rect: Rect,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A11ySnapshot {
    pub title: String,
    pub url: String,
    pub viewport_w: f64,
    pub viewport_h: f64,
    pub dpr: f64,
    pub elements: Vec<A11yElement>,
}

impl A11ySnapshot {
    pub fn format_compact(&self) -> String {
        let mut out = String::with_capacity(self.elements.len() * 56 + 128);
        out.push_str("# ");
        if self.title.is_empty() {
            out.push_str("(untitled)");
        } else {
            out.push_str(&sanitize_inline(&self.title, 100));
        }
        out.push_str(" — ");
        out.push_str(&self.url);
        out.push('\n');

        for el in &self.elements {
            out.push('@');
            out.push_str(&el.r#ref);
            out.push_str(" [");
            out.push_str(&el.role);
            if !el.input_type.is_empty() && el.role == "input" && el.input_type != "text" {
                out.push(':');
                out.push_str(&el.input_type);
            }
            out.push(']');

            if !el.name.is_empty() {
                out.push_str(" \"");
                out.push_str(&sanitize_inline(&el.name, 90));
                out.push('"');
            }

            if !el.value.is_empty() || el.role == "input" || el.role == "textarea" || el.role == "select" {
                out.push_str(" value=\"");
                out.push_str(&sanitize_inline(&el.value, 80));
                out.push('"');
            }

            if !el.href.is_empty() && el.role == "link" {
                out.push_str(" href=\"");
                out.push_str(&sanitize_inline(&el.href, 80));
                out.push('"');
            }

            if let Some(checked) = el.checked {
                out.push_str(if checked { " checked" } else { " unchecked" });
            }
            if let Some(expanded) = el.expanded {
                out.push_str(if expanded { " expanded" } else { " collapsed" });
            }
            if el.disabled {
                out.push_str(" disabled");
            }
            if el.focused {
                out.push_str(" focused");
            }
            if el.shadow {
                out.push_str(" (shadow)");
            }
            if !el.frame.is_empty() {
                out.push_str(" (");
                out.push_str(&el.frame);
                out.push(')');
            }
            out.push('\n');
        }
        out
    }
}

pub fn sanitize_inline(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars));
    let mut prev_ws = false;
    let mut count = 0usize;
    for ch in s.trim().chars() {
        if count >= max_chars {
            out.push('…');
            break;
        }
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                count += 1;
                prev_ws = true;
            }
        } else if ch == '"' {
            out.push('\'');
            count += 1;
            prev_ws = false;
        } else {
            out.push(ch);
            count += 1;
            prev_ws = false;
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsoleEntry {
    pub ts_ms: u64,
    pub level: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl ConsoleEntry {
    pub fn format_line(&self) -> String {
        let mut line = format!("[{}] {:<5} {}", self.ts_ms, self.level.to_uppercase(), self.text);
        if let Some(src) = &self.source
            && !src.is_empty()
        {
            line.push_str(" (");
            line.push_str(src);
            line.push(')');
        }
        line.push('\n');
        line
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkEntry {
    pub seq: u64,
    pub request_id: String,
    pub slug: String,
    pub method: String,
    pub url: String,
    pub resource_type: String,
    pub status: Option<u16>,
    pub status_text: String,
    pub mime_type: String,
    pub started_ms: u64,
    pub duration_ms: Option<u64>,
    pub encoded_bytes: u64,
    pub failed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
    pub request_headers: BTreeMap<String, String>,
    pub response_headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_body: Option<Vec<u8>>,
}

impl NetworkEntry {
    pub fn summary_tsv_line(&self) -> String {
        let status = if let Some(s) = self.status {
            s.to_string()
        } else if self.failed {
            "ERR".to_string()
        } else {
            "...".to_string()
        };
        let dur = self
            .duration_ms
            .map(|d| d.to_string())
            .unwrap_or_else(|| "-".to_string());
        let mime = if self.mime_type.is_empty() {
            "-"
        } else {
            self.mime_type.as_str()
        };
        format!(
            "{:04}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            self.seq, status, self.method, dur, self.encoded_bytes, mime, self.url
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabStateJson {
    pub id: String,
    pub target_id: String,
    pub slug: String,
    pub browser: String,
    pub url: String,
    pub title: String,
    pub active: bool,
    pub loading: bool,
    pub crashed: bool,
    pub console_count: usize,
    pub error_count: usize,
    pub network_count: usize,
    pub screencast_frames: u64,
    pub mutation_gen: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CtlResult {
    pub ok: bool,
    pub command: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url_before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url_after: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_after: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub a11y_added: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub a11y_removed: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ViewportSpec {
    pub width: u32,
    pub height: u32,
    pub dpr: f64,
    pub mobile: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CustomScreenshotSpec {
    pub width: u32,
    pub height: u32,
    /// Scale factor in tenths (e.g. 10 = 1.0x, 20 = 2.0x, 30 = 3.0x).
    pub dpr_tenths: u16,
    pub mobile: bool,
    pub full_page: bool,
    pub format: ImageFormat,
}

impl CustomScreenshotSpec {
    pub fn dpr(&self) -> f64 {
        (self.dpr_tenths as f64) / 10.0
    }

    pub fn cache_key(&self) -> String {
        let ext = match self.format {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpg",
        };
        format!(
            "screenshot-{}x{}@{}t{}{}.{}",
            self.width,
            self.height,
            self.dpr_tenths,
            if self.mobile { "-mobile" } else { "" },
            if self.full_page { "-full" } else { "" },
            ext
        )
    }

    /// Parses dynamic virtual screenshot filenames such as:
    /// - `screenshot-1920x1080.png` / `.jpg`
    /// - `screenshot-1440x900@2x.png` / `screenshot-1280x720@1.5x.png`
    /// - `screenshot-390x844@3x-mobile.png`
    /// - `screenshot-1440x900-full.png` / `screenshot-1440x900@2x-full.png`
    pub fn parse_filename(name: &str) -> Option<Self> {
        let rest = name.strip_prefix("screenshot-")?;
        let (stem, format) = if let Some(s) = rest.strip_suffix(".png") {
            (s, ImageFormat::Png)
        } else if let Some(s) = rest.strip_suffix(".jpg") {
            (s, ImageFormat::Jpeg)
        } else {
            let s = rest.strip_suffix(".jpeg")?;
            (s, ImageFormat::Jpeg)
        };

        let mut parts = stem.split('-');
        let dim_part = parts.next()?;
        let mut mobile = false;
        let mut full_page = false;
        for flag in parts {
            match flag {
                "mobile" => mobile = true,
                "full" => full_page = true,
                _ => return None,
            }
        }

        let (wh_part, dpr_tenths) = if let Some((wh, scale_raw)) = dim_part.split_once('@') {
            let scale_str = scale_raw.strip_suffix('x').unwrap_or(scale_raw);
            let dpr: f64 = scale_str.parse().ok()?;
            if !(0.5..=4.0).contains(&dpr) {
                return None;
            }
            (wh, (dpr * 10.0).round() as u16)
        } else {
            (dim_part, 10u16)
        };

        let (w_str, h_str) = wh_part.split_once('x')?;
        let width: u32 = w_str.parse().ok()?;
        let height: u32 = h_str.parse().ok()?;
        if !(64..=7680).contains(&width) || !(64..=7680).contains(&height) {
            return None;
        }
        let dpr = (dpr_tenths as f64) / 10.0;
        if (width as f64 * dpr) > 16_384.0 || (height as f64 * dpr) > 16_384.0 {
            return None;
        }

        Some(Self {
            width,
            height,
            dpr_tenths,
            mobile,
            full_page,
            format,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VideoClipSpec {
    pub duration_secs: u16,
    pub fps: u16,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub dpr_tenths: Option<u16>,
}

impl VideoClipSpec {
    pub fn cache_key(&self) -> String {
        match (self.width, self.height, self.dpr_tenths) {
            (Some(w), Some(h), Some(d)) => {
                format!(
                    "video-{}s-{}fps-{}x{}@{}t.mp4",
                    self.duration_secs, self.fps, w, h, d
                )
            }
            (Some(w), Some(h), None) => {
                format!("video-{}s-{}fps-{}x{}.mp4", self.duration_secs, self.fps, w, h)
            }
            _ => format!("video-{}s-{}fps.mp4", self.duration_secs, self.fps),
        }
    }

    /// Parses on-demand clip filenames:
    /// - `video-3s.mp4`
    /// - `video-5s-60fps.mp4`
    /// - `video-3s-1920x1080.mp4`
    /// - `video-3s-1280x720@2x-30fps.mp4`
    pub fn parse_filename(name: &str) -> Option<Self> {
        let stem = name.strip_prefix("video-")?.strip_suffix(".mp4")?;
        let mut duration_secs: Option<u16> = None;
        let mut fps: u16 = 60;
        let mut width: Option<u32> = None;
        let mut height: Option<u32> = None;
        let mut dpr_tenths: Option<u16> = None;

        for token in stem.split('-') {
            if let Some(sec_s) = token.strip_suffix('s')
                && !token.ends_with("fps")
                && let Ok(s) = sec_s.parse::<u16>()
            {
                if !(1..=60).contains(&s) {
                    return None;
                }
                duration_secs = Some(s);
            } else if let Some(fps_s) = token.strip_suffix("fps")
                && let Ok(f) = fps_s.parse::<u16>()
            {
                if !(5..=60).contains(&f) {
                    return None;
                }
                fps = f;
            } else if token.contains('x') {
                let (wh, dpr_t) = if let Some((wh, sc)) = token.split_once('@') {
                    let sc_s = sc.strip_suffix('x').unwrap_or(sc);
                    let d: f64 = sc_s.parse().ok()?;
                    if !(0.5..=4.0).contains(&d) {
                        return None;
                    }
                    (wh, Some((d * 10.0).round() as u16))
                } else {
                    (token, None)
                };
                let (w_s, h_s) = wh.split_once('x')?;
                let w: u32 = w_s.parse().ok()?;
                let h: u32 = h_s.parse().ok()?;
                if !(64..=3840).contains(&w) || !(64..=2160).contains(&h) {
                    return None;
                }
                width = Some(w);
                height = Some(h);
                dpr_tenths = dpr_t;
            } else {
                return None;
            }
        }

        Some(Self {
            duration_secs: duration_secs?,
            fps,
            width,
            height,
            dpr_tenths,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordOptions {
    pub fps: u32,
    pub viewport: Option<ViewportSpec>,
    pub cursor: bool,
    pub skip_loading: bool,
    pub idle_cap_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugin_args: Vec<(String, String)>,
}

impl Default for RecordOptions {
    fn default() -> Self {
        Self {
            fps: 60,
            viewport: None,
            cursor: false,
            skip_loading: false,
            idle_cap_ms: None,
            plugin: None,
            plugin_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineClickEvent {
    pub at_ms: u64,
    pub x: f64,
    pub y: f64,
    pub button: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineKeyEvent {
    pub at_ms: u64,
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineShortcutEvent {
    pub at_ms: u64,
    pub keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineCueEvent {
    pub at_ms: u64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub w: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VideoTimeline {
    pub width: u32,
    pub height: u32,
    pub css_width: f64,
    pub css_height: f64,
    pub dpr: f64,
    pub fps: u32,
    pub duration_ms: u64,
    pub frames_written: u64,
    pub unique_frames: u64,
    pub skipped_frames: u64,
    pub cursor: bool,
    #[serde(default)]
    pub clicks: Vec<TimelineClickEvent>,
    #[serde(default)]
    pub keys: Vec<TimelineKeyEvent>,
    #[serde(default)]
    pub shortcuts: Vec<TimelineShortcutEvent>,
    #[serde(default)]
    pub cues: Vec<TimelineCueEvent>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VideoStatusJson {
    pub recording: bool,
    pub fps: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub frames_written: u64,
    pub unique_frames: u64,
    pub skipped_frames: u64,
    pub paused: bool,
    pub speed_multiplier: u32,
    pub cursor: bool,
    pub skip_loading: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_cap_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_ms: Option<u64>,
    pub duration_ms: u64,
    pub bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Png,
    Jpeg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenshotPreset {
    /// Native 1x viewport lossless PNG (fast default).
    ViewportPng,
    /// High-quality 2x Retina HiDPI lossless PNG (e.g. 2560x1600 on 1280x800 viewport).
    Retina2xPng,
    /// Crisp 4K lossless PNG (3840px wide via Chromium HiDPI vector rasterization).
    Ultra4kPng,
    /// Full scrollable page lossless PNG (capped at Chromium's 16,384px texture limit).
    FullPagePng,
    /// High-quality viewport JPEG (q92).
    ViewportJpeg,
}

impl ScreenshotPreset {
    pub fn format(self) -> ImageFormat {
        match self {
            Self::ViewportJpeg => ImageFormat::Jpeg,
            _ => ImageFormat::Png,
        }
    }
}

pub fn make_tab_slug(index: u64, url_str: &str, title: &str) -> String {
    let raw = if let Ok(parsed) = url::Url::parse(url_str) {
        if let Some(host) = parsed.host_str() {
            let mut base = host.strip_prefix("www.").unwrap_or(host).to_string();
            if let Some(port) = parsed.port() {
                base.push('-');
                base.push_str(&port.to_string());
            }
            base
        } else if parsed.scheme() == "about" {
            format!("about-{}", parsed.path())
        } else if !title.is_empty() {
            title.to_string()
        } else {
            parsed.scheme().to_string()
        }
    } else if !title.is_empty() {
        title.to_string()
    } else {
        "tab".to_string()
    };

    let cleaned = slugify(&raw, 40);
    if cleaned.is_empty() {
        format!("{index}-tab")
    } else {
        format!("{index}-{cleaned}")
    }
}

pub fn make_network_slug(seq: u64, method: &str, url_str: &str) -> String {
    let path_hint = if let Ok(u) = url::Url::parse(url_str) {
        let p = u.path().trim_matches('/');
        if p.is_empty() {
            u.host_str().unwrap_or("req").to_string()
        } else {
            let segs: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
            if segs.len() > 2 {
                segs[segs.len() - 2..].join("-")
            } else {
                segs.join("-")
            }
        }
    } else {
        "req".to_string()
    };
    let clean = slugify(&path_hint, 36);
    let m = slugify(method, 10).to_ascii_uppercase();
    let m = if m.is_empty() { "REQ".to_string() } else { m };
    if clean.is_empty() {
        format!("{seq:04}-{m}")
    } else {
        format!("{seq:04}-{m}-{clean}")
    }
}

pub fn slugify(s: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_len));
    let mut prev_dash = false;
    for ch in s.chars() {
        if out.len() >= max_len {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

pub fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_custom_screenshot_filenames() {
        assert_eq!(
            CustomScreenshotSpec::parse_filename("screenshot-1920x1080.png"),
            Some(CustomScreenshotSpec {
                width: 1920,
                height: 1080,
                dpr_tenths: 10,
                mobile: false,
                full_page: false,
                format: ImageFormat::Png,
            })
        );
        assert_eq!(
            CustomScreenshotSpec::parse_filename("screenshot-390x844@3x-mobile.png"),
            Some(CustomScreenshotSpec {
                width: 390,
                height: 844,
                dpr_tenths: 30,
                mobile: true,
                full_page: false,
                format: ImageFormat::Png,
            })
        );
        assert_eq!(
            CustomScreenshotSpec::parse_filename("screenshot-1440x900@2x-full.jpg"),
            Some(CustomScreenshotSpec {
                width: 1440,
                height: 900,
                dpr_tenths: 20,
                mobile: false,
                full_page: true,
                format: ImageFormat::Jpeg,
            })
        );
        assert_eq!(CustomScreenshotSpec::parse_filename("screenshot-2x.png"), None);
        assert_eq!(CustomScreenshotSpec::parse_filename("screenshot-99999x100.png"), None);
    }

    #[test]
    fn parses_video_clip_filenames() {
        assert_eq!(
            VideoClipSpec::parse_filename("video-3s.mp4"),
            Some(VideoClipSpec {
                duration_secs: 3,
                fps: 60,
                width: None,
                height: None,
                dpr_tenths: None,
            })
        );
        assert_eq!(
            VideoClipSpec::parse_filename("video-5s-60fps-1920x1080.mp4"),
            Some(VideoClipSpec {
                duration_secs: 5,
                fps: 60,
                width: Some(1920),
                height: Some(1080),
                dpr_tenths: None,
            })
        );
        assert_eq!(
            VideoClipSpec::parse_filename("video-2s-1280x720@2x-24fps.mp4"),
            Some(VideoClipSpec {
                duration_secs: 2,
                fps: 24,
                width: Some(1280),
                height: Some(720),
                dpr_tenths: Some(20),
            })
        );
        assert_eq!(VideoClipSpec::parse_filename("video.mp4"), None);
        assert_eq!(VideoClipSpec::parse_filename("video-999s.mp4"), None);
    }
}
