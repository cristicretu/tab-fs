use crate::annotate::{decode_png_dimensions, transcode_to_fast_png};
use crate::browser::BrowserDriver;
use crate::state::{MonotonicClock, TabEntry};
use crate::types::{
    ImageFormat, RecordOptions, TimelineClickEvent, TimelineCueEvent, TimelineKeyEvent,
    TimelineShortcutEvent, VideoStatusJson, VideoTimeline, ViewportSpec,
};
use anyhow::{Context, Result, anyhow, bail};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

/// Shared lightweight event log captured during an active recording.
/// Uses `frames_written` + `fps` to stamp every interaction at its exact output video timestamp
/// (automatically accounting for `skip-loading`, `skip-idle`, `record pause`, and `record ff`).
pub struct ActiveTimeline {
    pub fps: u32,
    pub frames_written: Arc<AtomicU64>,
    pub clicks: Mutex<Vec<TimelineClickEvent>>,
    pub keys: Mutex<Vec<TimelineKeyEvent>>,
    pub shortcuts: Mutex<Vec<TimelineShortcutEvent>>,
    pub cues: Mutex<Vec<TimelineCueEvent>>,
}

impl ActiveTimeline {
    pub fn new(fps: u32, frames_written: Arc<AtomicU64>) -> Self {
        Self {
            fps: fps.max(1),
            frames_written,
            clicks: Mutex::new(Vec::new()),
            keys: Mutex::new(Vec::new()),
            shortcuts: Mutex::new(Vec::new()),
            cues: Mutex::new(Vec::new()),
        }
    }

    pub fn current_ms(&self) -> u64 {
        (self.frames_written.load(Ordering::Relaxed) * 1000) / (self.fps as u64)
    }
}

pub struct ActiveRecording {
    stop_tx: Option<oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<Result<RawVideoFinish>>,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub css_width: f64,
    pub css_height: f64,
    pub dpr: f64,
    pub started_at: Instant,
    pub frames_written: Arc<AtomicU64>,
    pub unique_frames: Arc<AtomicU64>,
    pub skipped_frames: Arc<AtomicU64>,
    pub paused: Arc<AtomicBool>,
    pub speed_multiplier: Arc<AtomicU32>,
    pub cursor: bool,
    pub skip_loading: bool,
    pub idle_cap_ms: Option<u64>,
    pub plugin: Option<String>,
    pub plugin_args: Vec<(String, String)>,
    pub encoder: String,
    pub started_screencast: bool,
    pub restore_viewport: Option<Option<ViewportSpec>>,
    pub timeline: Arc<ActiveTimeline>,
}

struct RawVideoFinish {
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    fps: u32,
    frames_written: u64,
    unique_frames: u64,
    skipped_frames: u64,
    duration_ms: u64,
    encoder: String,
}

pub struct VideoFinish {
    pub bytes: Vec<u8>,
    pub timeline_json: Vec<u8>,
    pub vtt_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frames_written: u64,
    pub unique_frames: u64,
    pub skipped_frames: u64,
    pub duration_ms: u64,
    pub encoder: String,
    pub cursor: bool,
    pub skip_loading: bool,
    pub idle_cap_ms: Option<u64>,
    pub plugin: Option<String>,
    pub plugin_ms: Option<u64>,
}

pub fn find_ffmpeg() -> Option<PathBuf> {
    for candidate in [
        "/opt/homebrew/bin/ffmpeg",
        "/usr/local/bin/ffmpeg",
        "/usr/bin/ffmpeg",
    ] {
        let p = Path::new(candidate);
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }
    if let Ok(out) = std::process::Command::new("which").arg("ffmpeg").output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(PathBuf::from(s));
        }
    }
    None
}

pub use crate::plugin::resolve_plugin_path;

fn ensure_even(n: u32) -> u32 {
    let e = n & !1;
    e.max(2)
}

async fn ensure_png_bytes(raw: Vec<u8>) -> Result<Arc<Vec<u8>>> {
    if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        Ok(Arc::new(raw))
    } else {
        let converted = tokio::task::spawn_blocking(move || transcode_to_fast_png(&raw))
            .await
            .context("png transcode panicked")??;
        Ok(Arc::new(converted))
    }
}

pub async fn start_recording(
    driver: Arc<dyn BrowserDriver>,
    tab: Arc<TabEntry>,
    opts: RecordOptions,
    screencast_already_on: bool,
) -> Result<ActiveRecording> {
    let ffmpeg = find_ffmpeg().ok_or_else(|| {
        anyhow!("ffmpeg not found (install via `brew install ffmpeg` to enable video recording)")
    })?;

    // Validate plugin upfront so callers fail fast on typos before recording starts
    if let Some(ref plugin_name) = opts.plugin {
        let _ = resolve_plugin_path(plugin_name)?;
    }

    let fps = opts.fps.clamp(5, 60);

    if let Ok(rs) = driver.eval_js(&tab, "document.readyState").await
        && (rs == "complete" || rs == "interactive")
    {
        tab.loading.store(false, Ordering::Relaxed);
    }

    let restore_viewport = if let Some(vp) = opts.viewport {
        let prev = *tab.viewport_override.read();
        driver.set_viewport(&tab, Some(vp)).await?;
        let _ = driver
            .eval_js(
                &tab,
                "new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))",
            )
            .await;
        Some(prev)
    } else {
        None
    };

    if opts.cursor {
        tab.cursor_enabled.store(true, Ordering::SeqCst);
        let (init_x, init_y) = {
            let cur = *tab.cursor_pos.read();
            if let Some(p) = cur {
                p
            } else {
                let (vw, vh) = match *tab.viewport.read() {
                    Some((w, h, _)) if w > 0.0 && h > 0.0 => (w, h),
                    _ => opts
                        .viewport
                        .map(|v| (v.width as f64, v.height as f64))
                        .unwrap_or((1280.0, 800.0)),
                };
                let p = (vw * 0.5, vh * 0.52);
                *tab.cursor_pos.write() = Some(p);
                p
            }
        };
        let _ = driver
            .install_video_overlay(&tab, true, init_x, init_y, None)
            .await;
        let _ = driver
            .eval_js(&tab, "new Promise(r => requestAnimationFrame(() => r()))")
            .await;
    }

    let sc_seq_before = tab.screencast_count.load(Ordering::SeqCst);
    let started_screencast = if !screencast_already_on {
        driver
            .start_recording_screencast(&tab, 0, 0)
            .await
            .unwrap_or(false)
    } else {
        false
    };

    let expected_dims = opts.viewport.map(|vp| {
        (
            (vp.width as f64 * vp.dpr).round() as u32,
            (vp.height as f64 * vp.dpr).round() as u32,
        )
    });
    let mut init_png_opt: Option<Arc<Vec<u8>>> = None;
    let mut initial_sc_seq = sc_seq_before;
    if started_screencast || screencast_already_on {
        let mut last_checked_seq = sc_seq_before;
        let wait_deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < wait_deadline {
            let maybe = {
                let guard = tab.screencast_frame.read();
                guard.as_ref().and_then(|f| {
                    if f.seq > last_checked_seq {
                        Some((f.seq, f.format, f.bytes.clone()))
                    } else {
                        None
                    }
                })
            };
            if let Some((seq, fmt, bytes)) = maybe {
                last_checked_seq = seq;
                let png_arc = if fmt == ImageFormat::Png && bytes.starts_with(b"\x89PNG\r\n\x1a\n")
                {
                    Some(bytes)
                } else {
                    ensure_png_bytes((*bytes).clone()).await.ok()
                };
                if let Some(p) = png_arc {
                    let dims = decode_png_dimensions(&p).ok();
                    initial_sc_seq = seq;
                    init_png_opt = Some(p);
                    if expected_dims.is_none() || dims == expected_dims {
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    let init_png = match init_png_opt {
        Some(p) => p,
        None => {
            let raw_init = driver.screenshot(&tab, ImageFormat::Png).await?;
            ensure_png_bytes(raw_init).await?
        }
    };

    let (raw_w, raw_h) = decode_png_dimensions(&init_png).unwrap_or((1280, 720));
    let out_w = ensure_even(raw_w);
    let out_h = ensure_even(raw_h);
    let needs_crop = raw_w != out_w || raw_h != out_h;

    let (css_width, css_height, dpr) = match opts.viewport {
        Some(vp) => (vp.width as f64, vp.height as f64, (out_w as f64) / (vp.width as f64)),
        None => match *tab.viewport.read() {
            Some((w, h, _)) if w > 0.0 && h > 0.0 => (w, h, (out_w as f64) / w),
            _ => (out_w as f64, out_h as f64, 1.0),
        },
    };

    let out_path = std::env::temp_dir().join(format!(
        "tabfs-rec-{}-{}.mp4",
        std::process::id(),
        crate::types::unix_now_ms()
    ));

    let (mut child, encoder_name) =
        spawn_ffmpeg_encoder(&ffmpeg, fps, out_w, out_h, needs_crop, &out_path)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("failed to open ffmpeg stdin"))?;

    let frames_written = Arc::new(AtomicU64::new(0));
    let frames_written_bg = frames_written.clone();
    let unique_frames = Arc::new(AtomicU64::new(1));
    let unique_frames_bg = unique_frames.clone();
    let skipped_frames = Arc::new(AtomicU64::new(0));
    let skipped_frames_bg = skipped_frames.clone();
    let paused = Arc::new(AtomicBool::new(false));
    let paused_bg = paused.clone();
    let speed_multiplier = Arc::new(AtomicU32::new(1));
    let speed_bg = speed_multiplier.clone();

    let timeline = Arc::new(ActiveTimeline::new(fps, frames_written.clone()));
    *tab.active_timeline.write() = Some(timeline.clone());

    let started_at = Instant::now();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let (frame_tx, mut frame_rx) = mpsc::channel::<Arc<Vec<u8>>>(180);
    let writer_handle = tokio::spawn(async move {
        let mut write_err: Option<anyhow::Error> = None;
        while let Some(buf) = frame_rx.recv().await {
            if let Err(e) = stdin.write_all(&buf).await {
                write_err = Some(anyhow!("ffmpeg pipe write failed: {e}"));
                break;
            }
        }
        let _ = stdin.shutdown().await;
        drop(stdin);
        write_err
    });

    let poll_stop = Arc::new(AtomicBool::new(false));
    let poll_latest: Arc<parking_lot::RwLock<(u64, Arc<Vec<u8>>)>> =
        Arc::new(parking_lot::RwLock::new((0, init_png.clone())));
    let poll_handle = if !started_screencast && !screencast_already_on {
        let stop_flag = poll_stop.clone();
        let latest = poll_latest.clone();
        let drv = driver.clone();
        let t = tab.clone();
        Some(tokio::spawn(async move {
            let mut seq = 1u64;
            while !stop_flag.load(Ordering::Relaxed) {
                if let Ok(raw) = drv.screenshot(&t, ImageFormat::Png).await
                    && let Ok(p) = ensure_png_bytes(raw).await
                {
                    *latest.write() = (seq, p);
                    seq += 1;
                }
                tokio::time::sleep(Duration::from_millis(8)).await;
            }
        }))
    } else {
        None
    };

    let tab_bg = tab.clone();
    let enc_bg = encoder_name.clone();
    let use_screencast = started_screencast || screencast_already_on;
    let max_idle_ticks: Option<u64> = opts
        .idle_cap_ms
        .map(|ms| ((ms * (fps as u64)) / 1000).max(1));

    let join = tokio::spawn(async move {
        let period = Duration::from_nanos(1_000_000_000u64 / (fps.max(1) as u64));
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);

        let mut last_sc_seq: u64 = initial_sc_seq;
        let mut last_poll_seq: u64 = 0;
        let mut current_png: Arc<Vec<u8>> = init_png;
        let mut idle_ticks: u64 = 0;
        let mut ff_tick: u64 = 0;

        loop {
            tokio::select! {
                biased;
                _ = &mut stop_rx => {
                    break;
                }
                _ = ticker.tick() => {
                    let mut got_new_frame = false;
                    if use_screencast {
                        let maybe_new = {
                            let guard = tab_bg.screencast_frame.read();
                            guard.as_ref().and_then(|f| {
                                if f.seq > last_sc_seq {
                                    Some((f.seq, f.format, f.bytes.clone()))
                                } else {
                                    None
                                }
                            })
                        };
                        if let Some((seq, fmt, bytes)) = maybe_new {
                            last_sc_seq = seq;
                            if fmt == ImageFormat::Png && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                                if decode_png_dimensions(&bytes).ok() == Some((raw_w, raw_h)) {
                                    current_png = bytes;
                                    got_new_frame = true;
                                }
                            } else if let Ok(p) = ensure_png_bytes((*bytes).clone()).await
                                && decode_png_dimensions(&p).ok() == Some((raw_w, raw_h))
                            {
                                current_png = p;
                                got_new_frame = true;
                            }
                        }
                    } else {
                        let (seq, buf) = poll_latest.read().clone();
                        if seq > last_poll_seq {
                            last_poll_seq = seq;
                            current_png = buf;
                            got_new_frame = true;
                        }
                    }

                    if got_new_frame {
                        idle_ticks = 0;
                    } else {
                        idle_ticks += 1;
                    }

                    if paused_bg.load(Ordering::Relaxed) {
                        skipped_frames_bg.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }

                    if opts.skip_loading
                        && tab_bg.loading.load(Ordering::Relaxed)
                        && frames_written_bg.load(Ordering::Relaxed) > 0
                    {
                        skipped_frames_bg.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }

                    let mult = speed_bg.load(Ordering::Relaxed).max(1) as u64;
                    if mult > 1 {
                        ff_tick += 1;
                        if !ff_tick.is_multiple_of(mult) {
                            skipped_frames_bg.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    } else {
                        ff_tick = 0;
                    }

                    if let Some(cap) = max_idle_ticks
                        && !got_new_frame
                        && idle_ticks > cap
                        && frames_written_bg.load(Ordering::Relaxed) > 0
                    {
                        skipped_frames_bg.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }

                    if got_new_frame {
                        unique_frames_bg.fetch_add(1, Ordering::Relaxed);
                    }
                    if frame_tx.send(current_png.clone()).await.is_err() {
                        break;
                    }
                    frames_written_bg.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        poll_stop.store(true, Ordering::Relaxed);
        if let Some(h) = poll_handle {
            let _ = h.await;
        }
        drop(frame_tx);
        let write_err = writer_handle.await.ok().flatten();

        let output = child
            .wait_with_output()
            .await
            .context("wait for ffmpeg exit")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let _ = std::fs::remove_file(&out_path);
            let tail: String = stderr
                .lines()
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n");
            bail!("ffmpeg exited with {}: {}", output.status, tail);
        }
        if let Some(err) = write_err {
            warn!("{err}");
        }

        let mp4_bytes = std::fs::read(&out_path)
            .with_context(|| format!("read encoded mp4 {}", out_path.display()))?;
        let _ = std::fs::remove_file(&out_path);

        let frames = frames_written_bg.load(Ordering::Relaxed);
        let uniq = unique_frames_bg.load(Ordering::Relaxed);
        let skipped = skipped_frames_bg.load(Ordering::Relaxed);
        let duration_ms = ((frames * 1000) / (fps.max(1) as u64)).max(1);
        debug!(
            "finished raw recording: {}x{} @ {}fps, {} frames ({} unique, {} skipped), {} ms, {} bytes ({})",
            out_w,
            out_h,
            fps,
            frames,
            uniq,
            skipped,
            duration_ms,
            mp4_bytes.len(),
            enc_bg
        );
        Ok(RawVideoFinish {
            bytes: mp4_bytes,
            width: out_w,
            height: out_h,
            fps,
            frames_written: frames,
            unique_frames: uniq,
            skipped_frames: skipped,
            duration_ms,
            encoder: enc_bg,
        })
    });

    Ok(ActiveRecording {
        stop_tx: Some(stop_tx),
        join,
        fps,
        width: out_w,
        height: out_h,
        css_width,
        css_height,
        dpr,
        started_at,
        frames_written,
        unique_frames,
        skipped_frames,
        paused,
        speed_multiplier,
        cursor: opts.cursor,
        skip_loading: opts.skip_loading,
        idle_cap_ms: opts.idle_cap_ms,
        plugin: opts.plugin,
        plugin_args: opts.plugin_args,
        encoder: encoder_name,
        started_screencast,
        restore_viewport,
        timeline,
    })
}

pub async fn stop_recording(
    driver: &Arc<dyn BrowserDriver>,
    tab: &Arc<TabEntry>,
    mut rec: ActiveRecording,
    clock: &MonotonicClock,
) -> Result<VideoFinish> {
    if let Some(tx) = rec.stop_tx.take() {
        let _ = tx.send(());
    }
    *tab.active_timeline.write() = None;
    let raw = rec.join.await.context("video recorder task panicked")??;

    // Clean up browser state before optional plugin post-processing
    tab.cursor_enabled.store(false, Ordering::SeqCst);
    let _ = driver.remove_video_overlay(tab).await;
    if rec.started_screencast {
        let _ = driver.stop_recording_screencast(tab).await;
    }
    if let Some(prev_vp) = rec.restore_viewport {
        let _ = driver.set_viewport(tab, prev_vp).await;
    }

    let timeline_obj = VideoTimeline {
        width: raw.width,
        height: raw.height,
        css_width: rec.css_width,
        css_height: rec.css_height,
        dpr: rec.dpr,
        fps: raw.fps,
        duration_ms: raw.duration_ms,
        frames_written: raw.frames_written,
        unique_frames: raw.unique_frames,
        skipped_frames: raw.skipped_frames,
        cursor: rec.cursor,
        clicks: rec.timeline.clicks.lock().clone(),
        keys: rec.timeline.keys.lock().clone(),
        shortcuts: rec.timeline.shortcuts.lock().clone(),
        cues: rec.timeline.cues.lock().clone(),
    };
    let mut timeline_json =
        serde_json::to_vec_pretty(&timeline_obj).unwrap_or_else(|_| b"{}".to_vec());
    timeline_json.push(b'\n');

    let mut final_mp4 = raw.bytes;
    let mut final_vtt = Vec::new();
    let mut plugin_ms: Option<u64> = None;

    if let Some(ref plugin_name) = rec.plugin {
        let bin = resolve_plugin_path(plugin_name)?;
        let stamp = format!("{}-{}", std::process::id(), crate::types::unix_now_ms());
        let in_mp4 = std::env::temp_dir().join(format!("tabfs-pl-in-{stamp}.mp4"));
        let in_tl = std::env::temp_dir().join(format!("tabfs-pl-tl-{stamp}.json"));
        let out_mp4 = std::env::temp_dir().join(format!("tabfs-pl-out-{stamp}.mp4"));
        let out_vtt = std::env::temp_dir().join(format!("tabfs-pl-out-{stamp}.vtt"));

        std::fs::write(&in_mp4, &final_mp4)?;
        std::fs::write(&in_tl, &timeline_json)?;

        let tp = Instant::now();
        let mut cmd = Command::new(&bin);
        cmd.arg("--input")
            .arg(&in_mp4)
            .arg("--timeline")
            .arg(&in_tl)
            .arg("--output")
            .arg(&out_mp4)
            .arg("--captions")
            .arg(&out_vtt);
        for (k, v) in &rec.plugin_args {
            cmd.arg("--opt").arg(format!("{k}={v}"));
        }
        let output = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .with_context(|| format!("failed to run recording plugin {}", bin.display()))?;
        let elapsed_ms = tp.elapsed().as_millis() as u64;

        let _ = std::fs::remove_file(&in_mp4);
        let _ = std::fs::remove_file(&in_tl);

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let _ = std::fs::remove_file(&out_mp4);
            let _ = std::fs::remove_file(&out_vtt);
            bail!(
                "recording plugin '{}' exited with {}: {}",
                plugin_name,
                output.status,
                stderr.trim()
            );
        }

        final_mp4 = std::fs::read(&out_mp4)
            .with_context(|| format!("plugin '{}' did not write output MP4", plugin_name))?;
        let _ = std::fs::remove_file(&out_mp4);

        if out_vtt.exists() {
            if let Ok(v) = std::fs::read(&out_vtt) {
                final_vtt = v;
            }
            let _ = std::fs::remove_file(&out_vtt);
        }
        plugin_ms = Some(elapsed_ms);
    }

    let status = VideoStatusJson {
        recording: false,
        fps: raw.fps,
        width: Some(raw.width),
        height: Some(raw.height),
        frames_written: raw.frames_written,
        unique_frames: raw.unique_frames,
        skipped_frames: raw.skipped_frames,
        paused: false,
        speed_multiplier: 1,
        cursor: rec.cursor,
        skip_loading: rec.skip_loading,
        idle_cap_ms: rec.idle_cap_ms,
        plugin: rec.plugin.clone(),
        plugin_ms,
        duration_ms: raw.duration_ms,
        bytes: final_mp4.len(),
        encoder: Some(raw.encoder.clone()),
        error: None,
    };
    tab.set_video_artifacts(
        final_mp4.clone(),
        timeline_json.clone(),
        final_vtt.clone(),
        status,
        clock,
    );

    Ok(VideoFinish {
        bytes: final_mp4,
        timeline_json,
        vtt_bytes: final_vtt,
        width: raw.width,
        height: raw.height,
        fps: raw.fps,
        frames_written: raw.frames_written,
        unique_frames: raw.unique_frames,
        skipped_frames: raw.skipped_frames,
        duration_ms: raw.duration_ms,
        encoder: raw.encoder,
        cursor: rec.cursor,
        skip_loading: rec.skip_loading,
        idle_cap_ms: rec.idle_cap_ms,
        plugin: rec.plugin,
        plugin_ms,
    })
}

fn spawn_ffmpeg_encoder(
    ffmpeg: &Path,
    fps: u32,
    width: u32,
    height: u32,
    needs_crop: bool,
    out_path: &Path,
) -> Result<(tokio::process::Child, String)> {
    let vf = if needs_crop {
        format!("crop={width}:{height}:0:0,scale=in_range=pc:out_range=tv:out_color_matrix=bt709,format=yuv420p")
    } else {
        "scale=in_range=pc:out_range=tv:out_color_matrix=bt709,format=yuv420p".to_string()
    };

    let x264_child = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-framerate",
            &fps.to_string(),
            "-i",
            "pipe:0",
            "-vf",
            &vf,
            "-c:v",
            "libx264",
            "-profile:v",
            "high",
            "-preset",
            "superfast",
            "-crf",
            "15",
            "-pix_fmt",
            "yuv420p",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-movflags",
            "+faststart",
        ])
        .arg(out_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    if let Ok(child) = x264_child {
        return Ok((child, "libx264".to_string()));
    }

    let vt_child = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-framerate",
            &fps.to_string(),
            "-i",
            "pipe:0",
            "-vf",
            &vf,
            "-c:v",
            "h264_videotoolbox",
            "-profile:v",
            "high",
            "-q:v",
            "82",
            "-allow_sw",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-movflags",
            "+faststart",
        ])
        .arg(out_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn ffmpeg")?;
    Ok((vt_child, "h264_videotoolbox".to_string()))
}
