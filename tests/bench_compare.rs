mod common;

use common::NfsClient;
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use serde_json::json;
use std::path::PathBuf;
use std::process::{Child, Command as StdCommand, Stdio};
use std::time::{Duration, Instant};
use tab_fs::browser::cdp::CdpDriver;
use tab_fs::browser::{BrowserDriver, BrowserManager, ScreencastMode, find_chromium_binary};
use tab_fs::state::TabRegistry;
use tab_fs::types::{BrowserKind, ImageFormat};
use tab_fs::vfs::TabFsVfs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct ChildGuard {
    child: Child,
    profile_dir: PathBuf,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile_dir);
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn percentile_ms(samples: &mut [f64]) -> (f64, f64) {
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let p50 = samples[n / 2];
    let p95 = samples[((n as f64) * 0.95).floor().min((n - 1) as f64) as usize];
    (p50, p95)
}

async fn spawn_rich_dashboard() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");

    let mut rows = String::new();
    for i in 1..=20 {
        rows.push_str(&format!(
            "<tr><td>INC-{i:04}</td><td>Service worker timeout on shard {i}</td><td><span class='badge'>Open</span></td><td><button class='ack' onclick='ack({i})'>Acknowledge #{i}</button> <a href='/incident/{i}'>Details</a></td></tr>\n"
        ));
    }
    let html = format!(
        r#"<!doctype html>
<html>
<head><title>Acme Ops Dashboard</title>
<style>
  body {{ font-family: -apple-system, sans-serif; margin: 24px; background: #f8fafc; color: #0f172a; }}
  nav {{ display: flex; gap: 16px; margin-bottom: 20px; }}
  table {{ border-collapse: collapse; width: 100%; background: #fff; }}
  td, th {{ border: 1px solid #e2e8f0; padding: 8px; text-align: left; }}
</style>
</head>
<body>
  <nav>
    <a href="/">Overview</a>
    <a href="/incidents">Incidents</a>
    <a href="/metrics">Metrics</a>
    <a href="/settings">Settings</a>
    <input id="search" type="search" placeholder="Filter incidents..." />
    <button id="refresh" onclick="doRefresh()">Refresh</button>
  </nav>
  <main>
    <h1>Production Incidents</h1>
    <p id="summary">20 active incidents across 4 regions. Last synced just now.</p>
    <table>
      <thead><tr><th>ID</th><th>Title</th><th>Status</th><th>Actions</th></tr></thead>
      <tbody>{rows}</tbody>
    </table>
  </main>
  <script>
    let clicks = 0;
    function ack(id) {{
      clicks++;
      document.getElementById('summary').textContent = 'Acknowledged #' + id + ' (total ' + clicks + ')';
      console.log('ack incident ' + id);
    }}
    function doRefresh() {{
      clicks++;
      document.body.style.background = (clicks % 2 === 0) ? '#f8fafc' : '#eef2ff';
      document.getElementById('summary').textContent = 'Refreshed #' + clicks;
      fetch('/api/incidents?n=' + clicks);
    }}
    for (let i = 0; i < 10; i++) console.log('boot log line #' + i);
    fetch('/api/incidents?n=0');
  </script>
</body>
</html>"#
    );

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let html = html.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (ctype, body) = if path.starts_with("/api/") {
                    ("application/json", r#"{"ok":true,"count":20}"#.to_string())
                } else {
                    ("text/html; charset=utf-8", html)
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    (base_url, handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bench_tabfs_latency_screenshots_and_tokens() {
    let (base_url, app_handle) = spawn_rich_dashboard().await;
    let debug_port = free_port();
    let (bin, _) = find_chromium_binary(BrowserKind::Chrome).unwrap();
    let profile_dir = std::env::temp_dir().join(format!("tabfs-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&profile_dir);
    std::fs::create_dir_all(&profile_dir).unwrap();

    let child = StdCommand::new(&bin)
        .args([
            "--headless=new",
            "--window-size=1280,800",
            &format!("--remote-debugging-port={debug_port}"),
            &format!("--user-data-dir={}", profile_dir.display()),
            "--no-first-run",
            "--no-default-browser-check",
            &base_url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _guard = ChildGuard { child, profile_dir };

    for _ in 0..80 {
        if tokio::net::TcpStream::connect(("127.0.0.1", debug_port))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    tokio::time::sleep(Duration::from_millis(800)).await;

    // --- PART 1: Screenshot Strategy Perf-Discovery (Interleaved A/B/C on real Chrome 162) ---
    let probe = tab_fs::browser::cdp::probe_cdp_port(debug_port, Some(BrowserKind::Chrome))
        .await
        .unwrap();
    let reg_direct = TabRegistry::new();
    let cdp_direct = CdpDriver::connect(
        "chrome".into(),
        probe.clone(),
        reg_direct.clone(),
        ScreencastMode::Off,
    )
    .await
    .unwrap();
    let tab_direct = reg_direct.active_tab().unwrap();
    let _ = cdp_direct.eval_js(&tab_direct, "location.reload()").await;
    tokio::time::sleep(Duration::from_millis(400)).await;

    let n_shot = 15usize;
    let mut s_png_default = Vec::with_capacity(n_shot);
    let mut s_png_fast = Vec::with_capacity(n_shot);
    let mut s_jpg_fast = Vec::with_capacity(n_shot);
    for _ in 0..n_shot {
        let t0 = Instant::now();
        let b1 = cdp_direct
            .capture_screenshot_direct(&tab_direct, ImageFormat::Png, false)
            .await
            .unwrap();
        s_png_default.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(b1.starts_with(b"\x89PNG"));

        let t1 = Instant::now();
        let b2 = cdp_direct
            .capture_screenshot_direct(&tab_direct, ImageFormat::Png, true)
            .await
            .unwrap();
        s_png_fast.push(t1.elapsed().as_secs_f64() * 1000.0);
        assert!(b2.starts_with(b"\x89PNG"));

        let t2 = Instant::now();
        let b3 = cdp_direct
            .capture_screenshot_direct(&tab_direct, ImageFormat::Jpeg, true)
            .await
            .unwrap();
        s_jpg_fast.push(t2.elapsed().as_secs_f64() * 1000.0);
        assert!(b3.starts_with(&[0xFF, 0xD8]));
    }

    // --- PART 2: Raw CDP Accessibility.getFullAXTree (Playwright MCP baseline) ---
    let sid = {
        let res = cdp_direct
            .send_cmd(
                None,
                "Target.attachToTarget",
                json!({ "targetId": tab_direct.target_id, "flatten": true }),
            )
            .await
            .unwrap();
        res["sessionId"].as_str().unwrap().to_string()
    };
    let t_ax = Instant::now();
    let ax_raw = cdp_direct
        .send_cmd(Some(&sid), "Accessibility.getFullAXTree", json!({}))
        .await
        .unwrap();
    let ax_cdp_ms = t_ax.elapsed().as_secs_f64() * 1000.0;
    let ax_json_bytes = serde_json::to_string(&ax_raw).unwrap().len();
    let ax_pretty_bytes = serde_json::to_string_pretty(&ax_raw).unwrap().len();

    drop(cdp_direct);

    // --- PART 3: Full NFSv3 Wire-Protocol Benchmarks (uncontended ScreencastMode::Off default) ---
    let registry = TabRegistry::new();
    let manager = BrowserManager::new(registry.clone(), ScreencastMode::Off);
    manager
        .connect_cdp(debug_port, Some(BrowserKind::Chrome), Some("chrome"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;

    let vfs = TabFsVfs::new(manager.clone());
    let listener = NFSTcpListener::bind("127.0.0.1:0", vfs).await.unwrap();
    let nfs_port = listener.get_listen_port();
    let nfs_task = tokio::spawn(async move {
        let _ = listener.handle_forever().await;
    });

    let reg_b = registry.clone();
    let base_url_b = base_url.clone();
    let (
        p50_con, p95_con,
        p50_net, p95_net,
        p50_aw, p95_aw,
        p50_ac, p95_ac,
        p50_dom, p95_dom,
        p50_sw, p95_sw,
        p50_sc, p95_sc,
        p50_sj, p95_sj,
        p50_clk, p95_clk,
        a11y_bytes, dom_bytes, html_bytes,
    ) = tokio::task::spawn_blocking(move || {
        let mut nfs = NfsClient::connect(nfs_port);
        let root = nfs.mount("/");
        let ctl_fh = nfs.resolve_path(&root, "active/ctl");
        nfs.truncate_and_write(&ctl_fh, format!("goto {base_url_b}/\n").as_bytes());
        std::thread::sleep(Duration::from_millis(500));

        let con_fh = nfs.resolve_path(&root, "active/console.log");
        let net_fh = nfs.resolve_path(&root, "active/network/summary.tsv");
        let a11y_fh = nfs.resolve_path(&root, "active/a11y.txt");
        let dom_fh = nfs.resolve_path(&root, "active/dom.md");
        let html_fh = nfs.resolve_path(&root, "active/html");
        let shot_fh = nfs.resolve_path(&root, "active/screenshot.png");
        let jpg_fh = nfs.resolve_path(&root, "active/screenshot.jpg");

        let (a11y_raw, _) = nfs.read_file_with_attr(&a11y_fh);
        let a11y_txt = String::from_utf8(a11y_raw).unwrap();
        let (dom_raw, _) = nfs.read_file_with_attr(&dom_fh);
        let (html_raw, _) = nfs.read_file_with_attr(&html_fh);
        let refresh_ref = a11y_txt
            .lines()
            .find(|l| l.contains("\"Refresh\""))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();

        let n = 20usize;
        let mut t_console = Vec::with_capacity(n);
        let mut t_net = Vec::with_capacity(n);
        let mut t_a11y_warm = Vec::with_capacity(n);
        let mut t_a11y_cold = Vec::with_capacity(n);
        let mut t_dom = Vec::with_capacity(n);
        let mut t_shot_warm = Vec::with_capacity(n);
        let mut t_shot_cold = Vec::with_capacity(n);
        let mut t_jpg_cold = Vec::with_capacity(n);
        let mut t_click = Vec::with_capacity(n);

        for _ in 0..n {
            let t = Instant::now();
            let (c, _) = nfs.read_file_with_attr(&con_fh);
            assert!(!c.is_empty());
            t_console.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            let (net, _) = nfs.read_file_with_attr(&net_fh);
            assert!(!net.is_empty());
            t_net.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // Warm a11y.txt
        let _ = nfs.read_file_with_attr(&a11y_fh);
        for _ in 0..n {
            let t = Instant::now();
            let (a, _) = nfs.read_file_with_attr(&a11y_fh);
            assert!(!a.is_empty());
            t_a11y_warm.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // Cold a11y.txt (invalidated every iteration)
        for _ in 0..n {
            reg_b.active_tab().unwrap().bump_mutation(&reg_b.clock);
            let t = Instant::now();
            let (a, _) = nfs.read_file_with_attr(&a11y_fh);
            assert!(!a.is_empty());
            t_a11y_cold.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // Cold dom.md
        for _ in 0..n {
            reg_b.active_tab().unwrap().bump_mutation(&reg_b.clock);
            let t = Instant::now();
            let (d, _) = nfs.read_file_with_attr(&dom_fh);
            assert!(!d.is_empty());
            t_dom.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // Warm screenshot.png (compositor screencast / cached)
        let _ = nfs.read_file_with_attr(&shot_fh);
        for _ in 0..n {
            let t = Instant::now();
            let (b, _) = nfs.read_file_with_attr(&shot_fh);
            assert!(b.starts_with(b"\x89PNG"));
            t_shot_warm.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // Cold screenshot.png (post-mutation invalidation, hits fast path)
        for _ in 0..n {
            reg_b.active_tab().unwrap().bump_mutation(&reg_b.clock);
            let t = Instant::now();
            let (b, _) = nfs.read_file_with_attr(&shot_fh);
            assert!(b.starts_with(b"\x89PNG"));
            t_shot_cold.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // Cold screenshot.jpg (post-mutation invalidation)
        for _ in 0..n {
            reg_b.active_tab().unwrap().bump_mutation(&reg_b.clock);
            let t = Instant::now();
            let (b, _) = nfs.read_file_with_attr(&jpg_fh);
            assert!(b.starts_with(&[0xFF, 0xD8]));
            t_jpg_cold.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // Click @eN via ctl
        for _ in 0..n {
            let t = Instant::now();
            nfs.truncate_and_write(&ctl_fh, format!("click {refresh_ref}\n").as_bytes());
            t_click.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        nfs.umount("/");
        let (p50_con, p95_con) = percentile_ms(&mut t_console);
        let (p50_net, p95_net) = percentile_ms(&mut t_net);
        let (p50_aw, p95_aw) = percentile_ms(&mut t_a11y_warm);
        let (p50_ac, p95_ac) = percentile_ms(&mut t_a11y_cold);
        let (p50_dom, p95_dom) = percentile_ms(&mut t_dom);
        let (p50_sw, p95_sw) = percentile_ms(&mut t_shot_warm);
        let (p50_sc, p95_sc) = percentile_ms(&mut t_shot_cold);
        let (p50_sj, p95_sj) = percentile_ms(&mut t_jpg_cold);
        let (p50_clk, p95_clk) = percentile_ms(&mut t_click);
        (
            p50_con, p95_con,
            p50_net, p95_net,
            p50_aw, p95_aw,
            p50_ac, p95_ac,
            p50_dom, p95_dom,
            p50_sw, p95_sw,
            p50_sc, p95_sc,
            p50_sj, p95_sj,
            p50_clk, p95_clk,
            a11y_txt.len(), dom_raw.len(), html_raw.len(),
        )
    })
    .await
    .unwrap();

    let (p50_def, p95_def) = percentile_ms(&mut s_png_default);
    let (p50_fast, p95_fast) = percentile_ms(&mut s_png_fast);
    let (p50_jpg, p95_jpg) = percentile_ms(&mut s_jpg_fast);

    println!("\n=== SCREENSHOT PERF-DISCOVERY (Chrome 162, 1280x800, N={n_shot}) ===");
    println!("  CDP captureScreenshot PNG (default)         : p50={p50_def:.2} ms  p95={p95_def:.2} ms");
    println!("  CDP captureScreenshot PNG (optimizeForSpeed): p50={p50_fast:.2} ms  p95={p95_fast:.2} ms");
    println!("  CDP captureScreenshot JPEG q88              : p50={p50_jpg:.2} ms  p95={p95_jpg:.2} ms");
    println!("  NFSv3 screenshot.png (warm/compositor)      : p50={p50_sw:.2} ms  p95={p95_sw:.2} ms");
    println!("  NFSv3 screenshot.png (cold post-mutation)   : p50={p50_sc:.2} ms  p95={p95_sc:.2} ms");
    println!("  NFSv3 screenshot.jpg (cold post-mutation)   : p50={p50_sj:.2} ms  p95={p95_sj:.2} ms");

    println!("\n=== TAB-FS NFSv3 LATENCY (macOS Apple Silicon, N=20) ===");
    println!("  cat console.log         : p50={p50_con:.3} ms  p95={p95_con:.3} ms");
    println!("  cat network/summary.tsv : p50={p50_net:.3} ms  p95={p95_net:.3} ms");
    println!("  cat a11y.txt (warm)     : p50={p50_aw:.3} ms  p95={p95_aw:.3} ms");
    println!("  cat a11y.txt (cold)     : p50={p50_ac:.2} ms  p95={p95_ac:.2} ms  (vs CDP getFullAXTree: {ax_cdp_ms:.2} ms)");
    println!("  cat dom.md (cold)       : p50={p50_dom:.2} ms  p95={p95_dom:.2} ms");
    println!("  echo click @eN > ctl    : p50={p50_clk:.2} ms  p95={p95_clk:.2} ms");

    println!("\n=== TOKEN / SIZE COMPARISON (60-element Ops Dashboard) ===");
    println!("  tab-fs a11y.txt              : {:>6} B  (~{:>5} tokens)", a11y_bytes, a11y_bytes / 4);
    println!("  tab-fs dom.md                : {:>6} B  (~{:>5} tokens)", dom_bytes, dom_bytes / 4);
    println!("  raw outerHTML                : {:>6} B  (~{:>5} tokens)  [{:.1}x larger than a11y.txt]", html_bytes, html_bytes / 4, html_bytes as f64 / a11y_bytes as f64);
    println!("  CDP getFullAXTree (compact)  : {:>6} B  (~{:>5} tokens)  [{:.1}x larger than a11y.txt]", ax_json_bytes, ax_json_bytes / 4, ax_json_bytes as f64 / a11y_bytes as f64);
    println!("  CDP getFullAXTree (pretty)   : {:>6} B  (~{:>5} tokens)  [{:.1}x larger than a11y.txt]", ax_pretty_bytes, ax_pretty_bytes / 4, ax_pretty_bytes as f64 / a11y_bytes as f64);

    nfs_task.abort();
    app_handle.abort();
}
