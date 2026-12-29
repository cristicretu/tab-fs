mod common;

use common::NfsClient;
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use std::path::PathBuf;
use std::process::{Child, Command as StdCommand, Stdio};
use std::time::{Duration, Instant};
use tab_fs::browser::{BrowserManager, ScreencastMode, find_chromium_binary};
use tab_fs::state::TabRegistry;
use tab_fs::types::{BrowserKind, ConsoleEntry, unix_now_ms};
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

fn pct(samples: &mut [f64]) -> (f64, f64) {
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let p50 = samples[n / 2];
    let p95 = samples[((n as f64) * 0.95).floor().min((n - 1) as f64) as usize];
    (p50, p95)
}

/// Realistic heavy web-app fixture: ~1,600 DOM nodes (200 table rows x 8 elements, nested divs,
/// badges, Shadow DOM widgets, buttons, links) to expose O(N) style-recalc and VFS bottlenecks.
async fn spawn_heavy_app() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");

    let mut rows = String::with_capacity(64 * 1024);
    for i in 1..=200 {
        rows.push_str(&format!(
            "<tr class='row'><td><div class='cell'><span>SVC-{i:04}</span></div></td>\
             <td><div class='desc'><span>Worker pool latency spike in us-east-1 shard {i}</span></div></td>\
             <td><div class='meta'><span class='tag'>prod</span><span class='sev'>p2</span></div></td>\
             <td><button class='btn' onclick='hit({i})'>Inspect #{i}</button> <a href='/svc/{i}'>Logs</a></td></tr>\n"
        ));
    }
    let html = format!(
        r#"<!doctype html>
<html>
<head><title>Heavy Production Console</title>
<style>
  body {{ font-family: -apple-system, sans-serif; margin: 16px; background: #fff; color: #111; }}
  table {{ border-collapse: collapse; width: 100%; }}
  td, th {{ border: 1px solid #ddd; padding: 6px; }}
  .tag {{ background: #eef; padding: 2px 6px; border-radius: 4px; margin-right: 4px; }}
</style>
</head>
<body>
  <header>
    <h1>Production Fleet (200 Services)</h1>
    <input id="q" type="search" placeholder="Filter services..." />
    <button id="toggle-bg" onclick="toggleBg()">Toggle Theme</button>
    <span id="counter">0</span>
  </header>
  <shadow-toolbar id="tb"></shadow-toolbar>
  <table><thead><tr><th>Service</th><th>Description</th><th>Tags</th><th>Actions</th></tr></thead>
  <tbody>{rows}</tbody></table>
  <script>
    let n = 0;
    function hit(i) {{ n++; document.getElementById('counter').textContent = String(n); }}
    function toggleBg() {{
      n++;
      document.body.style.background = (n % 2 === 1) ? '#1e293b' : '#ffffff';
      document.body.style.color = (n % 2 === 1) ? '#f8fafc' : '#111111';
      document.getElementById('counter').textContent = 'theme-' + n;
    }}
    class ShadowToolbar extends HTMLElement {{
      constructor() {{
        super();
        const r = this.attachShadow({{ mode: 'open' }});
        r.innerHTML = '<div><button id="s-refresh">Shadow Refresh</button></div>';
      }}
    }}
    customElements.define('shadow-toolbar', ShadowToolbar);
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
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                    html.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    (base_url, handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn perf_profile_heavy_workload() {
    let (base_url, app_handle) = spawn_heavy_app().await;
    let debug_port = free_port();
    let (bin, _) = find_chromium_binary(BrowserKind::Chrome).unwrap();
    let profile_dir = std::env::temp_dir().join(format!("tabfs-prof-{}", std::process::id()));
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

    let registry = TabRegistry::new();
    let manager = BrowserManager::new(registry.clone(), ScreencastMode::Off);
    manager
        .connect_cdp(debug_port, Some(BrowserKind::Chrome), Some("chrome"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Seed realistic heavy console (~512 KB, 4000 lines) + 400 network requests to profile
    // both NetworkStore ingestion complexity AND VFS read-copy overhead!
    let tab = registry.active_tab().unwrap();
    let t_net_ingest = Instant::now();
    {
        let mut net = tab.network.write();
        for i in 0..400u64 {
            let mtime = registry.clock.next();
            let rid = format!("req-{i}");
            net.upsert_request(
                rid.clone(),
                "GET".into(),
                format!("http://127.0.0.1/api/v1/services/{i}?page=1"),
                "Fetch".into(),
                Default::default(),
                None,
                mtime,
            );
            net.record_response(
                &rid,
                if i % 25 == 0 { 500 } else { 200 },
                "OK".into(),
                "application/json".into(),
                Default::default(),
                1024,
                registry.clock.next(),
            );
        }
    }
    let net_ingest_ms = t_net_ingest.elapsed().as_secs_f64() * 1000.0;

    for i in 0..4000u64 {
        tab.push_console(
            ConsoleEntry {
                ts_ms: unix_now_ms(),
                level: "log".into(),
                text: format!(
                    "worker[{i:04}] processed batch payload=0123456789abcdef0123456789abcdef0123456789abcdef status=ok"
                ),
                source: Some("app.js:42".into()),
            },
            false,
            &registry.clock,
        );
    }
    let console_kb = tab.console.read().bytes.len() as f64 / 1024.0;

    let vfs = TabFsVfs::new(manager.clone());
    let listener = NFSTcpListener::bind("127.0.0.1:0", vfs).await.unwrap();
    let nfs_port = listener.get_listen_port();
    let nfs_task = tokio::spawn(async move {
        let _ = listener.handle_forever().await;
    });

    let reg_b = registry.clone();
    let base_b = base_url.clone();
    tokio::task::spawn_blocking(move || {
        let mut nfs = NfsClient::connect(nfs_port);
        let root = nfs.mount("/");
        let ctl_fh = nfs.resolve_path(&root, "active/ctl");
        nfs.truncate_and_write(&ctl_fh, format!("goto {base_b}/\n").as_bytes());
        std::thread::sleep(Duration::from_millis(400));

        let con_fh = nfs.resolve_path(&root, "active/console.log");
        let net_fh = nfs.resolve_path(&root, "active/network/summary.tsv");
        let a11y_fh = nfs.resolve_path(&root, "active/a11y.txt");
        let dom_fh = nfs.resolve_path(&root, "active/dom.md");
        let shot_fh = nfs.resolve_path(&root, "active/screenshot.png");
        let shot2x_fh = nfs.resolve_path(&root, "active/screenshot-2x.png");
        let shot4k_fh = nfs.resolve_path(&root, "active/screenshot-4k.png");
        let annot_fh = nfs.resolve_path(&root, "active/screenshot-annotated.png");

        let (a11y_raw, _) = nfs.read_file_with_attr(&a11y_fh);
        let a11y_str = String::from_utf8(a11y_raw).unwrap();
        let el_count = a11y_str.lines().filter(|l| l.starts_with('@')).count();
        let toggle_ref = a11y_str
            .lines()
            .find(|l| l.contains("Toggle Theme"))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();

        let n = 15usize;
        let mut t_con_512k = Vec::with_capacity(n);
        let mut t_net_400 = Vec::with_capacity(n);
        let mut t_a11y_cold = Vec::with_capacity(n);
        let mut t_dom_cold = Vec::with_capacity(n);
        let mut t_click = Vec::with_capacity(n);
        let mut t_shot_post_click = Vec::with_capacity(n);
        let mut t_shot_2x = Vec::with_capacity(5);
        let mut t_shot_4k = Vec::with_capacity(5);
        let mut t_annot_cold = Vec::with_capacity(n);

        for iter in 0..n {
            let t = Instant::now();
            let (b, _) = nfs.read_file_with_attr(&con_fh);
            assert!(b.len() > 200_000);
            t_con_512k.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            let (b, _) = nfs.read_file_with_attr(&net_fh);
            assert!(b.len() > 10_000);
            t_net_400.push(t.elapsed().as_secs_f64() * 1000.0);

            reg_b.active_tab().unwrap().bump_mutation(&reg_b.clock);
            let t = Instant::now();
            let (a, _) = nfs.read_file_with_attr(&a11y_fh);
            assert!(!a.is_empty());
            t_a11y_cold.push(t.elapsed().as_secs_f64() * 1000.0);

            reg_b.active_tab().unwrap().bump_mutation(&reg_b.clock);
            let t = Instant::now();
            let (d, _) = nfs.read_file_with_attr(&dom_fh);
            assert!(!d.is_empty());
            t_dom_cold.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            nfs.truncate_and_write(&ctl_fh, format!("click {toggle_ref}\n").as_bytes());
            t_click.push(t.elapsed().as_secs_f64() * 1000.0);

            // Immediate screenshot right after click + HARD PIXEL-PARITY PROOF on all 15 flips!
            let t = Instant::now();
            let (s, _) = nfs.read_file_with_attr(&shot_fh);
            assert!(s.starts_with(b"\x89PNG"));
            t_shot_post_click.push(t.elapsed().as_secs_f64() * 1000.0);

            // Verify actual rendered background toggled dark (odd click) <-> light (even click)
            let img = image::load_from_memory(&s).expect("valid png").to_rgb8();
            let px = img.get_pixel(img.width() - 4, img.height() - 4);
            let luma = (px[0] as u32 + px[1] as u32 + px[2] as u32) / 3;
            let expect_dark = (iter % 2) == 0;
            if expect_dark {
                assert!(
                    luma < 80,
                    "STALE post-click screenshot on iter {iter}: expected dark (#1e293b) got pixel={px:?} luma={luma}"
                );
            } else {
                assert!(
                    luma > 200,
                    "STALE post-click screenshot on iter {iter}: expected light (#ffffff) got pixel={px:?} luma={luma}"
                );
            }

            reg_b.active_tab().unwrap().bump_mutation(&reg_b.clock);
            let t = Instant::now();
            let (an, _) = nfs.read_file_with_attr(&annot_fh);
            assert!(an.starts_with(b"\x89PNG"));
            t_annot_cold.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // Also benchmark crisp 2x Retina & 4K lossless PNG capture
        for _ in 0..5 {
            reg_b.active_tab().unwrap().bump_mutation(&reg_b.clock);
            let t = Instant::now();
            let (b2x, _) = nfs.read_file_with_attr(&shot2x_fh);
            assert!(b2x.starts_with(b"\x89PNG"));
            t_shot_2x.push(t.elapsed().as_secs_f64() * 1000.0);

            reg_b.active_tab().unwrap().bump_mutation(&reg_b.clock);
            let t = Instant::now();
            let (b4k, _) = nfs.read_file_with_attr(&shot4k_fh);
            assert!(b4k.starts_with(b"\x89PNG"));
            t_shot_4k.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        let (c50, c95) = pct(&mut t_con_512k);
        let (n50, n95) = pct(&mut t_net_400);
        let (a50, a95) = pct(&mut t_a11y_cold);
        let (d50, d95) = pct(&mut t_dom_cold);
        let (k50, k95) = pct(&mut t_click);
        let (s50, s95) = pct(&mut t_shot_post_click);
        let (s2x50, s2x95) = pct(&mut t_shot_2x);
        let (s4k50, s4k95) = pct(&mut t_shot_4k);
        let (an50, an95) = pct(&mut t_annot_cold);

        println!("\n=== HEAVY WORKLOAD PROFILE (1600+ DOM nodes, {el_count} @eN refs, {console_kb:.0} KB console, 400 net reqs, N={n}) ===");
        println!("  network_ingest (400 reqs x 2 events): {net_ingest_ms:.2} ms total");
        println!("  cat console.log ({console_kb:.0} KB)       : p50={c50:.2} ms  p95={c95:.2} ms");
        println!("  cat network/summary.tsv (400 rows)  : p50={n50:.2} ms  p95={n95:.2} ms");
        println!("  cat a11y.txt (cold, 1600 nodes)     : p50={a50:.2} ms  p95={a95:.2} ms");
        println!("  cat dom.md (cold, 1600 nodes)       : p50={d50:.2} ms  p95={d95:.2} ms");
        println!("  echo click @eN > ctl (1600 nodes)   : p50={k50:.2} ms  p95={k95:.2} ms");
        println!("  cp screenshot.png (post-click)      : p50={s50:.2} ms  p95={s95:.2} ms");
        println!("  cp screenshot-2x.png (Retina 2x)    : p50={s2x50:.2} ms  p95={s2x95:.2} ms");
        println!("  cp screenshot-4k.png (3840px 4K)    : p50={s4k50:.2} ms  p95={s4k95:.2} ms");
        println!("  cp screenshot-annotated.png (cold)  : p50={an50:.2} ms  p95={an95:.2} ms");

        nfs.umount("/");
    })
    .await
    .unwrap();

    nfs_task.abort();
    app_handle.abort();
}
