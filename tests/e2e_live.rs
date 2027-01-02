mod common;

use common::NfsClient;
use futures_util::{SinkExt, StreamExt};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Child, Command as StdCommand, Stdio};
use std::time::Duration;
use tab_fs::annotate::decode_png_dimensions;
use tab_fs::browser::{BrowserManager, ScreencastMode, find_chromium_binary, find_firefox_binary};
use tab_fs::mount::{mount_nfs_macos, unmount_macos};
use tab_fs::state::TabRegistry;
use tab_fs::types::{BrowserCapabilities, BrowserKind};
use tab_fs::vfs::TabFsVfs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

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

struct MountGuard {
    mountpoint: PathBuf,
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        let res = StdCommand::new("/sbin/umount").arg(&self.mountpoint).output();
        if !matches!(res, Ok(o) if o.status.success()) {
            let _ = StdCommand::new("/usr/sbin/diskutil")
                .args(["unmount", "force"])
                .arg(&self.mountpoint)
                .output();
        }
    }
}

fn free_tcp_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Spawns a rich local HTTP test server with forms, Shadow DOM, same-origin iframe,
/// console logs, uncaught errors, 200 OK JSON API, and 500 error API.
async fn spawn_test_app() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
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

                let (status, ctype, body) = match path {
                    "/" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        r#"<!doctype html>
<html>
<head><title>TabFS Test App</title></head>
<body id="app-body" style="background:#ffffff;color:#111111;font-family:sans-serif;padding:20px;">
  <h1>TabFS Control Surface</h1>
  <p>Live browser test fixture for NFSv3 verification.</p>
  <form id="login-form" onsubmit="event.preventDefault(); handleLogin();">
    <label for="email">Email</label>
    <input id="email" type="email" placeholder="you@example.com" />
    <label for="pass">Password</label>
    <input id="pass" type="password" placeholder="secret" />
    <label><input id="rem" type="checkbox" /> Remember me</label>
    <button id="submit-btn" type="submit">Sign in</button>
  </form>
  <button id="err-btn" type="button" onclick="triggerError()">Trigger Error</button>
  <button id="bg-btn" type="button" onclick="paintRed()">Paint Red</button>
  <div id="status-box">idle</div>
  <shadow-card id="scard"></shadow-card>
  <iframe id="child-frame" src="/frame" style="width:320px;height:120px;border:1px solid #999;"></iframe>
  <script>
    document.cookie = "session=tabfs42; path=/";
    localStorage.setItem("theme", "dark");
    sessionStorage.setItem("step", "init");

    class ShadowCard extends HTMLElement {
      constructor() {
        super();
        const root = this.attachShadow({ mode: 'open' });
        root.innerHTML = `<div style="padding:8px;border:1px solid #333;">
          <span id="s-status">Shadow Ready</span>
          <button id="shadow-btn" type="button">Shadow Save</button>
        </div>`;
        root.getElementById('shadow-btn').addEventListener('click', () => {
          root.getElementById('s-status').textContent = 'Shadow Saved!';
          console.log('shadow-clicked');
        });
      }
    }
    customElements.define('shadow-card', ShadowCard);

    async function handleLogin() {
      const email = document.getElementById('email').value;
      document.getElementById('status-box').textContent = 'Signed in as ' + email;
      console.log('submitted: ' + email);
      await fetch('/api/login');
      await fetch('/api/fail');
    }

    function paintRed() {
      document.body.style.background = '#e11d48';
      document.getElementById('status-box').textContent = 'painted-red';
    }

    function triggerError() {
      setTimeout(() => { throw new Error('TabFS synthetic uncaught error'); }, 0);
    }

    console.log('tabfs-app-booted');
  </script>
</body>
</html>"#,
                    ),
                    "/frame" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        r#"<!doctype html>
<html>
<head><title>Child Frame</title></head>
<body>
  <input id="frame-note" type="text" placeholder="Frame Note" />
  <button id="frame-btn" type="button" onclick="document.body.dataset.saved='1'">Save Note</button>
</body>
</html>"#,
                    ),
                    "/api/login" => (
                        "200 OK",
                        "application/json",
                        r#"{"status":"ok","user":"alice"}"#,
                    ),
                    "/api/fail" => (
                        "500 Internal Server Error",
                        "application/json",
                        r#"{"error":"boom","code":500}"#,
                    ),
                    _ => ("404 Not Found", "text/plain", "not found"),
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    (base_url, handle)
}

fn spawn_chromium(kind: BrowserKind, port: u16, url: &str) -> ChildGuard {
    let (bin, _) = find_chromium_binary(kind).expect("browser binary installed");
    let profile_dir = std::env::temp_dir().join(format!(
        "tabfs-e2e-{}-{}-{}",
        kind.slug(),
        port,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&profile_dir);
    std::fs::create_dir_all(&profile_dir).unwrap();

    let child = StdCommand::new(&bin)
        .args([
            "--headless=new",
            "--window-size=1280,800",
            &format!("--remote-debugging-port={port}"),
            &format!("--user-data-dir={}", profile_dir.display()),
            "--no-first-run",
            "--no-default-browser-check",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn chromium");

    ChildGuard { child, profile_dir }
}

async fn wait_for_tcp(port: u16, timeout_ms: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    while tokio::time::Instant::now() < deadline {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    false
}

fn find_ref_in_a11y(a11y: &str, needle: &str) -> Option<String> {
    for line in a11y.lines() {
        if line.contains(needle) {
            return line.split_whitespace().next().map(|s| s.to_string());
        }
    }
    None
}

fn avg_rgb(png_bytes: &[u8]) -> (f64, f64, f64) {
    let img = image::load_from_memory(png_bytes).expect("valid png").to_rgb8();
    let mut r = 0u64;
    let mut g = 0u64;
    let mut b = 0u64;
    let n = (img.width() as u64) * (img.height() as u64);
    for p in img.pixels() {
        r += p[0] as u64;
        g += p[1] as u64;
        b += p[2] as u64;
    }
    (r as f64 / n as f64, g as f64 / n as f64, b as f64 / n as f64)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_chrome_live_nfs_v3_and_macos_mount() {
    let (base_url, server_handle) = spawn_test_app().await;
    let debug_port = free_tcp_port();
    let _chrome = spawn_chromium(BrowserKind::Chrome, debug_port, &base_url);
    assert!(wait_for_tcp(debug_port, 10_000).await, "Chrome debug port did not open");
    tokio::time::sleep(Duration::from_millis(800)).await;

    let registry = TabRegistry::new();
    let manager = BrowserManager::new(registry.clone(), ScreencastMode::Png);
    let browser_id = manager
        .connect_cdp(debug_port, Some(BrowserKind::Chrome), Some("chrome"))
        .await
        .expect("connect CDP to Chrome");
    assert_eq!(browser_id, "chrome");
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Bind live NFSv3 TCP listener
    let vfs = TabFsVfs::new(manager.clone());
    let listener = NFSTcpListener::bind("127.0.0.1:0", vfs).await.unwrap();
    let nfs_port = listener.get_listen_port();
    let nfs_task = tokio::spawn(async move {
        let _ = listener.handle_forever().await;
    });

    // Part A: Verify real macOS `/sbin/mount_nfs` + `/sbin/umount` lifecycle!
    let tmp_mount = tempfile::tempdir().unwrap();
    let mount_path = tmp_mount.path().to_path_buf();
    mount_nfs_macos(nfs_port, &mount_path)
        .await
        .expect("macOS mount_nfs succeeded");
    let _mount_guard = MountGuard {
        mountpoint: mount_path.clone(),
    };
    let mount_out = StdCommand::new("/sbin/mount").output().unwrap();
    let mount_txt = String::from_utf8_lossy(&mount_out.stdout);
    assert!(
        mount_txt.contains(&mount_path.file_name().unwrap().to_string_lossy().to_string()),
        "mount_nfs entry missing in /sbin/mount:\n{mount_txt}"
    );

    // If this terminal has macOS TCC Network Volumes permission, also verify POSIX read_dir directly!
    if let Ok(rd) = std::fs::read_dir(&mount_path) {
        let names: Vec<String> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(names.contains(&"chrome".to_string()));
        assert!(names.contains(&"active".to_string()));
    } else {
        eprintln!(
            "note: macOS TCC Network Volumes blocked POSIX read on mounted NFS in headless runner; verifying full RFC 1813 NFSv3 TCP protocol against the exact same live server"
        );
    }

    // Part B: Full end-to-end RFC 1813 NFSv3 TCP protocol test against live Chrome + TabFsVfs!
    let base_url_clone = base_url.clone();
    tokio::task::spawn_blocking(move || {
        let mut nfs = NfsClient::connect(nfs_port);
        let root_fh = nfs.mount("/");

        // 1. Root directory entries & symlinks
        let root_entries = nfs.readdir(&root_fh);
        assert!(root_entries.contains(&"chrome".to_string()), "root: {root_entries:?}");
        assert!(root_entries.contains(&"active".to_string()));
        assert!(root_entries.contains(&"by-id".to_string()));
        assert!(root_entries.contains(&"browsers.json".to_string()));

        // Verify symlink target of `active`
        let active_link_fh = nfs.lookup(&root_fh, "active").unwrap();
        let active_target = nfs.readlink(&active_link_fh);
        assert!(active_target.starts_with("chrome/"), "active -> {active_target}");

        // Navigate via `active/ctl` to ensure fresh page events post-attach
        let ctl_fh = nfs.resolve_path(&root_fh, "active/ctl");
        nfs.truncate_and_write(&ctl_fh, format!("goto {base_url_clone}/\n").as_bytes());
        std::thread::sleep(Duration::from_millis(250));

        let url_fh = nfs.resolve_path(&root_fh, "active/url");
        let (url_bytes, _) = nfs.read_file_with_attr(&url_fh);
        let url_str = String::from_utf8(url_bytes).unwrap();
        assert!(url_str.trim().starts_with(&base_url_clone), "url: {url_str}");

        let title_fh = nfs.resolve_path(&root_fh, "active/title");
        let (title_bytes, _) = nfs.read_file_with_attr(&title_fh);
        assert_eq!(String::from_utf8(title_bytes).unwrap().trim(), "TabFS Test App");

        // 2. Verify compact a11y.txt covers light DOM, Shadow DOM, and same-origin iframe!
        let a11y_fh = nfs.resolve_path(&root_fh, "active/a11y.txt");
        let (a11y_bytes, a11y_attr_1) = nfs.read_file_with_attr(&a11y_fh);
        let a11y = String::from_utf8(a11y_bytes).unwrap();
        assert!(a11y.contains("[input:email]"), "a11y:\n{a11y}");
        assert!(a11y.contains("\"Sign in\""), "a11y:\n{a11y}");
        assert!(
            a11y.contains("\"Shadow Save\"") && a11y.contains("(shadow)"),
            "missing Shadow DOM in:\n{a11y}"
        );
        assert!(
            a11y.contains("\"Frame Note\"") && a11y.contains("iframe"),
            "missing iframe in:\n{a11y}"
        );

        // 3. dom.md, cookies.json, storage.json
        let dom_fh = nfs.resolve_path(&root_fh, "active/dom.md");
        let (dom_bytes, _) = nfs.read_file_with_attr(&dom_fh);
        assert!(String::from_utf8(dom_bytes).unwrap().contains("TabFS Control Surface"));

        let cookies_fh = nfs.resolve_path(&root_fh, "active/cookies.json");
        let (cookies_bytes, _) = nfs.read_file_with_attr(&cookies_fh);
        assert!(String::from_utf8(cookies_bytes).unwrap().contains("tabfs42"));

        let storage_fh = nfs.resolve_path(&root_fh, "active/storage.json");
        let (storage_bytes, _) = nfs.read_file_with_attr(&storage_fh);
        let storage_str = String::from_utf8(storage_bytes).unwrap();
        assert!(storage_str.contains("dark") && storage_str.contains("init"));

        // 4. Fill email + click Sign in via ctl, check last_result.json & immediate fresh text.txt
        let email_ref = find_ref_in_a11y(&a11y, "[input:email]").unwrap();
        let submit_ref = find_ref_in_a11y(&a11y, "\"Sign in\"").unwrap();
        let shadow_ref = find_ref_in_a11y(&a11y, "\"Shadow Save\"").unwrap();
        let err_ref = find_ref_in_a11y(&a11y, "\"Trigger Error\"").unwrap();
        let red_ref = find_ref_in_a11y(&a11y, "\"Paint Red\"").unwrap();

        nfs.truncate_and_write(
            &ctl_fh,
            format!("fill {email_ref} alice@tabfs.dev\nclick {submit_ref}\n").as_bytes(),
        );
        let res_fh = nfs.resolve_path(&root_fh, "active/last_result.json");
        let (res_bytes, _) = nfs.read_file_with_attr(&res_fh);
        let res_json: Value = serde_json::from_slice(&res_bytes).unwrap();
        assert_eq!(res_json["ok"], true, "ctl failed: {res_json}");

        // Verify a11y mtime strictly increased after mutation (macOS NFS UBC invalidation proof)
        let (_, a11y_attr_2) = nfs.read_file_with_attr(&a11y_fh);
        assert!(
            a11y_attr_2.mtime_ns() > a11y_attr_1.mtime_ns(),
            "mtime did not advance after ctl mutation!"
        );

        let text_fh = nfs.resolve_path(&root_fh, "active/text.txt");
        let (txt_bytes, _) = nfs.read_file_with_attr(&text_fh);
        assert!(
            String::from_utf8(txt_bytes)
                .unwrap()
                .contains("Signed in as alice@tabfs.dev")
        );

        // Click Shadow DOM button & error trigger
        nfs.truncate_and_write(&ctl_fh, format!("click {shadow_ref}\n").as_bytes());
        nfs.truncate_and_write(&ctl_fh, format!("click {err_ref}\n").as_bytes());
        std::thread::sleep(Duration::from_millis(250));

        // 5. Live push-streamed console.log, errors.log, network/summary.tsv, network/*.body
        let con_fh = nfs.resolve_path(&root_fh, "active/console.log");
        let (con_bytes, _) = nfs.read_file_with_attr(&con_fh);
        let console_str = String::from_utf8(con_bytes).unwrap();
        assert!(console_str.contains("submitted: alice@tabfs.dev"), "console:\n{console_str}");
        assert!(console_str.contains("shadow-clicked"), "console:\n{console_str}");

        let err_fh = nfs.resolve_path(&root_fh, "active/errors.log");
        let (err_bytes, _) = nfs.read_file_with_attr(&err_fh);
        assert!(
            String::from_utf8(err_bytes)
                .unwrap()
                .contains("TabFS synthetic uncaught error")
        );

        let net_dir_fh = nfs.resolve_path(&root_fh, "active/network");
        let net_entries = nfs.readdir(&net_dir_fh);
        assert!(net_entries.contains(&"summary.tsv".to_string()));
        let tsv_fh = nfs.lookup(&net_dir_fh, "summary.tsv").unwrap();
        let (tsv_bytes, _) = nfs.read_file_with_attr(&tsv_fh);
        let tsv = String::from_utf8(tsv_bytes).unwrap();
        assert!(tsv.contains("/api/login") && tsv.contains("200"), "tsv:\n{tsv}");
        assert!(tsv.contains("/api/fail") && tsv.contains("500"), "tsv:\n{tsv}");

        let fail_body_name = net_entries
            .iter()
            .find(|n| n.contains("fail") && n.ends_with(".body"))
            .expect("fail .body entry");
        let fail_body_fh = nfs.lookup(&net_dir_fh, fail_body_name).unwrap();
        let (fail_body_bytes, _) = nfs.read_file_with_attr(&fail_body_fh);
        assert!(String::from_utf8(fail_body_bytes).unwrap().contains("boom"));

        // 6. JS eval channel
        let eval_fh = nfs.resolve_path(&root_fh, "active/eval");
        nfs.truncate_and_write(&eval_fh, b"document.title + '::' + (21 * 2)\n");
        let (eval_bytes, _) = nfs.read_file_with_attr(&eval_fh);
        assert_eq!(String::from_utf8(eval_bytes).unwrap().trim(), "TabFS Test App::42");

        // 7. ZERO-STALE-CACHE SCREENSHOT PIXEL-DIFF + MTIME ADVANCE PROOF!
        let shot_fh = nfs.resolve_path(&root_fh, "active/screenshot.png");
        let (shot1, shot1_attr) = nfs.read_file_with_attr(&shot_fh);
        let (w1, h1) = decode_png_dimensions(&shot1).expect("valid shot1 PNG");
        assert!(w1 >= 800 && h1 >= 600);
        let rgb1 = avg_rgb(&shot1);

        // Mutate page background from white -> crimson red via ctl
        nfs.truncate_and_write(&ctl_fh, format!("click {red_ref}\n").as_bytes());

        // Immediately read screenshot.png again (exact same NFS filehandle!)
        let (shot2, shot2_attr) = nfs.read_file_with_attr(&shot_fh);
        let (w2, h2) = decode_png_dimensions(&shot2).expect("valid shot2 PNG");
        assert_eq!((w1, h1), (w2, h2));
        assert!(
            shot2_attr.mtime_ns() > shot1_attr.mtime_ns(),
            "screenshot mtime MUST strictly advance after DOM repaint!"
        );
        let rgb2 = avg_rgb(&shot2);
        let g_delta = (rgb1.1 - rgb2.1).abs();
        assert!(
            g_delta > 60.0,
            "STALE screenshot detected! rgb1={rgb1:?} rgb2={rgb2:?} g_delta={g_delta:.1}"
        );

        // screenshot.jpg, screenshot-2x.png (Retina HiDPI), screenshot-4k.png (3840px), screenshot-full.png & screenshot-annotated.png
        let jpg_fh = nfs.resolve_path(&root_fh, "active/screenshot.jpg");
        let (jpg_bytes, _) = nfs.read_file_with_attr(&jpg_fh);
        assert!(jpg_bytes.starts_with(&[0xFF, 0xD8]));

        let shot2x_fh = nfs.resolve_path(&root_fh, "active/screenshot-2x.png");
        let (shot2x_bytes, _) = nfs.read_file_with_attr(&shot2x_fh);
        let (w2x, h2x) = decode_png_dimensions(&shot2x_bytes).expect("valid 2x Retina PNG");
        assert_eq!(w2x, w2 * 2, "2x Retina screenshot width mismatch");
        assert!(h2x >= h2 * 2 - 2 && h2x <= h2 * 2 + 2);

        let shot4k_fh = nfs.resolve_path(&root_fh, "active/screenshot-4k.png");
        let (shot4k_bytes, _) = nfs.read_file_with_attr(&shot4k_fh);
        let (w4k, h4k) = decode_png_dimensions(&shot4k_bytes).expect("valid 4K PNG");
        assert!((3838..=3842).contains(&w4k), "4K screenshot width expected ~3840, got {w4k}x{h4k}");

        let shotfull_fh = nfs.resolve_path(&root_fh, "active/screenshot-full.png");
        let (shotfull_bytes, _) = nfs.read_file_with_attr(&shotfull_fh);
        let (wf, hf) = decode_png_dimensions(&shotfull_bytes).expect("valid full-page PNG");
        assert!(wf >= w2 && hf >= h2);

        let annot_fh = nfs.resolve_path(&root_fh, "active/screenshot-annotated.png");
        let (annot_bytes, _) = nfs.read_file_with_attr(&annot_fh);
        let (wa, ha) = decode_png_dimensions(&annot_bytes).expect("valid annotated PNG");
        assert_eq!((w2, h2), (wa, ha));
        assert_ne!(shot2, annot_bytes);

        // 8. Open new tab via chrome/new & close via NFS REMOVE on tab dir!
        let chrome_dir = nfs.lookup(&root_fh, "chrome").unwrap();
        let before_count = nfs.readdir(&chrome_dir).len();
        let new_fh = nfs.lookup(&chrome_dir, "new").unwrap();
        // Every open gets its own handle, or macOS would merge simultaneous writes and lose all but one
        assert_ne!(new_fh, nfs.lookup(&chrome_dir, "new").unwrap());
        nfs.truncate_and_write(&new_fh, format!("{base_url_clone}/frame\n").as_bytes());
        let (new_slug_bytes, _) = nfs.read_file_with_attr(&new_fh);
        let new_slug_full = String::from_utf8(new_slug_bytes).unwrap();
        let new_slug = new_slug_full.trim().strip_prefix("chrome/").unwrap();
        assert_eq!(nfs.readdir(&chrome_dir).len(), before_count + 1);

        nfs.remove(&chrome_dir, new_slug);
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(nfs.readdir(&chrome_dir).len(), before_count);

        nfs.umount("/");
    })
    .await
    .unwrap();

    // Many agents that write to the same file of the mount at the same moment: every command counts
    let ctl_mount = mount_path.clone();
    tokio::task::spawn_blocking(move || {
        let eval = ctl_mount.join("active/eval");
        std::fs::write(&eval, "window.presses = 0; addEventListener('keydown', () => presses++); 'ready'").unwrap();
        for round in 1..=4 {
            let start = std::sync::Barrier::new(50);
            std::thread::scope(|s| {
                for _ in 0..50 {
                    s.spawn(|| {
                        start.wait();
                        std::fs::write(ctl_mount.join("active/ctl"), "key a\n").unwrap();
                    });
                }
            });
            std::fs::write(&eval, "presses").unwrap();
            let presses = std::fs::read_to_string(&eval).unwrap();
            assert_eq!(presses.trim(), (round * 50).to_string());
        }
    })
    .await
    .unwrap();

    // 9. Multi-agent concurrency stress test: 8 parallel NFSv3 TCP clients hitting live Chrome!
    let mut handles = Vec::new();
    for i in 0..8 {
        handles.push(tokio::task::spawn_blocking(move || {
            let mut nfs = NfsClient::connect(nfs_port);
            let root = nfs.mount("/");
            let con_fh = nfs.resolve_path(&root, "active/console.log");
            let net_fh = nfs.resolve_path(&root, "active/network/summary.tsv");
            let a11y_fh = nfs.resolve_path(&root, "active/a11y.txt");
            let shot_fh = nfs.resolve_path(&root, "active/screenshot.png");
            for _ in 0..3 {
                let (c, _) = nfs.read_file_with_attr(&con_fh);
                assert!(String::from_utf8_lossy(&c).contains("submitted"));
                let (n, _) = nfs.read_file_with_attr(&net_fh);
                assert!(String::from_utf8_lossy(&n).contains("/api/login"));
                if i % 2 == 0 {
                    let (a, _) = nfs.read_file_with_attr(&a11y_fh);
                    assert!(String::from_utf8_lossy(&a).contains("@e1"));
                } else {
                    let (img, _) = nfs.read_file_with_attr(&shot_fh);
                    assert!(img.starts_with(b"\x89PNG"));
                }
            }
            nfs.umount("/");
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    unmount_macos(&mount_path).await.expect("unmount_macos clean");
    nfs_task.abort();
    server_handle.abort();
}

#[tokio::test]
async fn e2e_helium_live_cdp() {
    if find_chromium_binary(BrowserKind::Helium).is_err() {
        eprintln!("skipping Helium test: Helium.app not installed");
        return;
    }
    let (base_url, server_handle) = spawn_test_app().await;
    let debug_port = free_tcp_port();
    let _helium = spawn_chromium(BrowserKind::Helium, debug_port, &base_url);
    assert!(wait_for_tcp(debug_port, 10_000).await, "Helium debug port did not open");
    tokio::time::sleep(Duration::from_millis(800)).await;

    let registry = TabRegistry::new();
    let manager = BrowserManager::new(registry.clone(), ScreencastMode::Off);
    // hint_kind = None verifies lsof + ps identifies Helium accurately!
    let bid = manager
        .connect_cdp(debug_port, None, None)
        .await
        .expect("connect CDP to Helium");
    assert_eq!(bid, "helium", "Helium must be detected as 'helium', not 'chrome'");

    let tab = registry.active_tab().expect("Helium active tab");
    manager.execute_ctl(&tab, &format!("goto {base_url}/")).await;
    let driver = manager.driver_for_tab(&tab).unwrap();
    let a11y = driver.a11y_snapshot(&tab).await.unwrap();
    let compact = a11y.format_compact();
    assert!(compact.contains("\"Sign in\""), "Helium a11y:\n{compact}");
    assert!(compact.contains("\"Shadow Save\""), "Helium shadow DOM:\n{compact}");

    let png = driver
        .screenshot(&tab, tab_fs::types::ImageFormat::Png)
        .await
        .unwrap();
    let (w, h) = decode_png_dimensions(&png).expect("valid Helium PNG");
    assert!(w >= 800 && h >= 600);

    server_handle.abort();
}

#[tokio::test]
async fn e2e_firefox_live_bidi() {
    let Ok(ff_bin) = find_firefox_binary() else {
        eprintln!("skipping live Firefox test: Firefox not installed");
        return;
    };
    let (base_url, server_handle) = spawn_test_app().await;
    let debug_port = free_tcp_port();
    let profile_dir = std::env::temp_dir().join(format!(
        "tabfs-e2e-firefox-{}-{}",
        debug_port,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&profile_dir);
    std::fs::create_dir_all(&profile_dir).unwrap();

    let child = StdCommand::new(&ff_bin)
        .args([
            "--headless",
            &format!("--remote-debugging-port={debug_port}"),
            "-profile",
            profile_dir.to_str().unwrap(),
            "-no-remote",
            "about:blank",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn firefox");
    let _ff = ChildGuard { child, profile_dir };

    assert!(wait_for_tcp(debug_port, 12_000).await, "Firefox BiDi port did not open");
    tokio::time::sleep(Duration::from_millis(600)).await;

    let registry = TabRegistry::new();
    let manager = BrowserManager::new(registry.clone(), ScreencastMode::Off);
    let bid = manager
        .connect_bidi(debug_port, Some("firefox"))
        .await
        .expect("connect Firefox WebDriver BiDi");
    assert_eq!(bid, "firefox");

    let tab = registry.active_tab().expect("Firefox active tab");
    let res = manager.execute_ctl(&tab, &format!("goto {base_url}/")).await;
    assert!(res.ok, "Firefox goto failed: {res:?}");
    tokio::time::sleep(Duration::from_millis(400)).await;

    let driver = manager.driver_for_tab(&tab).unwrap();
    let a11y = driver.a11y_snapshot(&tab).await.unwrap();
    let compact = a11y.format_compact();
    assert!(compact.contains("\"Sign in\""), "Firefox a11y:\n{compact}");
    assert!(compact.contains("\"Shadow Save\""), "Firefox shadow DOM:\n{compact}");

    let email_ref = find_ref_in_a11y(&compact, "[input:email]").unwrap();
    let submit_ref = find_ref_in_a11y(&compact, "\"Sign in\"").unwrap();
    let fill_res = manager
        .execute_ctl(&tab, &format!("fill {email_ref} bob@ff.dev\nclick {submit_ref}"))
        .await;
    assert!(fill_res.ok, "Firefox fill/click failed: {fill_res:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let console = String::from_utf8_lossy(&tab.console.read().bytes).to_string();
    assert!(console.contains("submitted: bob@ff.dev"), "Firefox BiDi console:\n{console}");
    let tsv = String::from_utf8_lossy(tab.network.write().ensure_summary()).to_string();
    assert!(tsv.contains("/api/login") && tsv.contains("200"), "Firefox BiDi network:\n{tsv}");
    assert!(tsv.contains("/api/fail") && tsv.contains("500"), "Firefox BiDi network:\n{tsv}");

    let png = driver
        .screenshot(&tab, tab_fs::types::ImageFormat::Png)
        .await
        .unwrap();
    let (w, h) = decode_png_dimensions(&png).expect("valid Firefox BiDi PNG");
    assert!(w > 100 && h > 100);

    driver.eval_js(&tab, KEYBOARD_FIXTURE).await.unwrap();
    let result = manager
        .execute_ctl(&tab, "type a.#A\nshortcut Cmd+F\nshortcut Cmd+Shift+O")
        .await;
    assert!(result.ok, "{result:?}");
    assert_eq!(driver.eval_js(&tab, "pad.value").await.unwrap(), "a.#A");
    let recorded = driver.eval_js(&tab, "JSON.stringify(events)").await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&recorded).unwrap(),
        json!([
            ["a", "KeyA", 65, false, false],
            [".", "Period", 190, false, false],
            ["#", "Digit3", 51, true, false],
            ["A", "KeyA", 65, true, false],
            ["f", "KeyF", 70, false, true],
            ["O", "KeyO", 79, true, true]
        ])
    );

    server_handle.abort();
}

#[tokio::test]
async fn mock_bidi_protocol_full_lifecycle() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let mock_server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut write, mut read) = ws.split();

        while let Some(Ok(Message::Text(txt))) = read.next().await {
            let req: Value = serde_json::from_str(&txt).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            let result = match method {
                "session.new" => json!({
                    "sessionId": "mock-bidi-1",
                    "capabilities": { "browserName": "firefox", "browserVersion": "160.0" }
                }),
                "session.subscribe" => {
                    let reply = json!({ "type": "success", "id": id, "result": {} });
                    let _ = write.send(Message::Text(reply.to_string().into())).await;
                    let ev_log = json!({
                        "type": "event",
                        "method": "log.entryAdded",
                        "params": {
                            "type": "console",
                            "level": "info",
                            "text": "mock-bidi-hello",
                            "timestamp": 1700000000000u64,
                            "source": { "context": "ctx-1" }
                        }
                    });
                    let ev_req = json!({
                        "type": "event",
                        "method": "network.beforeRequestSent",
                        "params": {
                            "context": "ctx-1",
                            "request": {
                                "request": "r1",
                                "method": "GET",
                                "url": "https://example.test/api/v1",
                                "headers": []
                            }
                        }
                    });
                    let ev_resp = json!({
                        "type": "event",
                        "method": "network.responseCompleted",
                        "params": {
                            "context": "ctx-1",
                            "request": { "request": "r1" },
                            "response": {
                                "status": 500,
                                "statusText": "Err",
                                "mimeType": "application/json",
                                "bytesReceived": 42,
                                "headers": []
                            }
                        }
                    });
                    let _ = write.send(Message::Text(ev_log.to_string().into())).await;
                    let _ = write.send(Message::Text(ev_req.to_string().into())).await;
                    let _ = write.send(Message::Text(ev_resp.to_string().into())).await;
                    continue;
                }
                "browsingContext.getTree" => json!({
                    "contexts": [{ "context": "ctx-1", "url": "https://example.test/" }]
                }),
                "script.evaluate" => json!({
                    "type": "success",
                    "result": { "type": "string", "value": "Mock Title" }
                }),
                _ => json!({}),
            };
            let reply = json!({ "type": "success", "id": id, "result": result });
            let _ = write.send(Message::Text(reply.to_string().into())).await;
        }
    });

    let registry = TabRegistry::new();
    let manager = BrowserManager::new(registry.clone(), ScreencastMode::Off);
    manager
        .connect_bidi_ws(&format!("ws://127.0.0.1:{port}/session"), Some("firefox-mock"))
        .await
        .expect("connect mock BiDi");

    tokio::time::sleep(Duration::from_millis(120)).await;
    let tab = registry.active_tab().expect("mock tab created");
    assert_eq!(*tab.title.read(), "Mock Title");
    let console = String::from_utf8_lossy(&tab.console.read().bytes).to_string();
    assert!(console.contains("mock-bidi-hello"), "console: {console}");
    let tsv = String::from_utf8_lossy(tab.network.write().ensure_summary()).to_string();
    assert!(tsv.contains("500") && tsv.contains("/api/v1"), "tsv: {tsv}");

    mock_server.abort();
}

#[test]
fn safari_capabilities_are_honest() {
    let caps_locked = BrowserCapabilities::safari_applescript(false, false);
    assert!(!caps_locked.network_interception);
    assert!(!caps_locked.console_streaming);
    assert!(!caps_locked.js_eval);
    assert!(!caps_locked.screenshot_png);
    assert!(!caps_locked.notes.is_empty());

    let caps_wd = BrowserCapabilities::safari_webdriver();
    assert!(caps_wd.js_eval);
    assert!(caps_wd.screenshot_png);
    assert!(!caps_wd.network_interception);
    assert_eq!(caps_wd.protocol, "safari-webdriver");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_custom_screenshots_viewport_and_video() {
    // Spawn a tall animated HTML page so we can prove full-page capture, viewport resize,
    // HiDPI screenshots, and real moving-frame MP4 video encoding!
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_port = listener.local_addr().unwrap().port();
    let app_url = format!("http://127.0.0.1:{app_port}/");
    let app_task = tokio::spawn(async move {
        let html = r#"<!doctype html>
<html>
<head><meta name="viewport" content="width=device-width, initial-scale=1"><title>Media Test</title></head>
<body style="margin:0;height:1800px;background:#111827;color:#f9fafb;font-family:sans-serif;overflow-x:hidden;">
  <div style="padding:24px;">
    <h1 id="hdr">TabFS Media & Viewport Proof</h1>
    <button id="toggle-btn" onclick="document.body.style.background='#0f766e'; this.textContent='Clicked!'" style="padding:12px 24px;font-size:18px;">Change Color</button>
    <div id="mover" style="margin-top:24px;width:90px;height:90px;background:#f59e0b;border-radius:12px;position:relative;left:0;"></div>
    <div id="tick" style="margin-top:16px;font-size:28px;">0</div>
  </div>
  <div style="position:absolute;top:1700px;left:24px;">Bottom marker</div>
  <script>
    let t = 0;
    function step() {
      t++;
      document.getElementById('mover').style.left = ((t * 6) % 420) + 'px';
      document.getElementById('tick').textContent = 'frame ' + t;
      requestAnimationFrame(step);
    }
    requestAnimationFrame(step);
  </script>
</body>
</html>"#;
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                html.len()
            );
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let debug_port = free_tcp_port();
    let _chrome = spawn_chromium(BrowserKind::Chrome, debug_port, &app_url);
    assert!(wait_for_tcp(debug_port, 10_000).await, "Chrome debug port did not open");
    tokio::time::sleep(Duration::from_millis(600)).await;

    let registry = TabRegistry::new();
    let manager = BrowserManager::new(registry.clone(), ScreencastMode::Off);
    manager
        .connect_cdp(debug_port, Some(BrowserKind::Chrome), Some("chrome"))
        .await
        .expect("connect CDP");
    tokio::time::sleep(Duration::from_millis(400)).await;

    let vfs = TabFsVfs::new(manager.clone());
    let nfs_listener = NFSTcpListener::bind("127.0.0.1:0", vfs).await.unwrap();
    let nfs_port = nfs_listener.get_listen_port();
    let nfs_task = tokio::spawn(async move {
        let _ = nfs_listener.handle_forever().await;
    });

    tokio::task::spawn_blocking(move || {
        let mut nfs = NfsClient::connect(nfs_port);
        let root_fh = nfs.mount("/");
        let ctl_fh = nfs.resolve_path(&root_fh, "active/ctl");
        let eval_fh = nfs.resolve_path(&root_fh, "active/eval");
        let res_fh = nfs.resolve_path(&root_fh, "active/last_result.json");
        let a11y_fh = nfs.resolve_path(&root_fh, "active/a11y.txt");

        nfs.truncate_and_write(
            &eval_fh,
            b"JSON.stringify([window.innerWidth, window.innerHeight, window.devicePixelRatio])",
        );
        let (init_dims_raw, _) = nfs.read_file_with_attr(&eval_fh);
        let init_dims = String::from_utf8_lossy(&init_dims_raw).trim().to_string();
        eprintln!("initial native viewport: {init_dims}");

        // 1. Dynamic arbitrary screenshot sizes via virtual filename LOOKUP
        let fh_1080 = nfs.resolve_path(&root_fh, "active/screenshot-1920x1080.png");
        let (png_1080, _) = nfs.read_file_with_attr(&fh_1080);
        assert_eq!(decode_png_dimensions(&png_1080).unwrap(), (1920, 1080));

        let fh_retina = nfs.resolve_path(&root_fh, "active/screenshot-1440x900@2x.png");
        let (png_retina, _) = nfs.read_file_with_attr(&fh_retina);
        assert_eq!(decode_png_dimensions(&png_retina).unwrap(), (2880, 1800));

        let fh_mobile = nfs.resolve_path(&root_fh, "active/screenshot-390x844@3x-mobile.png");
        let (png_mobile, _) = nfs.read_file_with_attr(&fh_mobile);
        assert_eq!(decode_png_dimensions(&png_mobile).unwrap(), (1170, 2532));

        let fh_jpg = nfs.resolve_path(&root_fh, "active/screenshot-800x600.jpg");
        let (jpg_bytes, _) = nfs.read_file_with_attr(&fh_jpg);
        assert!(jpg_bytes.starts_with(&[0xFF, 0xD8]), "expected JPEG magic");
        let im_jpg = image::load_from_memory(&jpg_bytes).expect("decode JPEG");
        assert_eq!((im_jpg.width(), im_jpg.height()), (800, 600));

        let fh_full = nfs.resolve_path(&root_fh, "active/screenshot-1000x500-full.png");
        let (png_full, _) = nfs.read_file_with_attr(&fh_full);
        let (fw, fh_px) = decode_png_dimensions(&png_full).unwrap();
        assert_eq!(fw, 1000);
        assert!(fh_px >= 1700, "expected full-page height >= 1700, got {fh_px}");

        // 2. Persistent viewport override + restoration after custom screenshot + reset
        nfs.truncate_and_write(&ctl_fh, b"viewport 640 480 2\n");
        let (vp_res, _) = nfs.read_file_with_attr(&res_fh);
        let vp_json: Value = serde_json::from_slice(&vp_res).unwrap();
        assert_eq!(vp_json["ok"], true, "viewport ctl failed: {vp_json}");

        nfs.truncate_and_write(
            &eval_fh,
            b"JSON.stringify([window.innerWidth, window.innerHeight, window.devicePixelRatio])",
        );
        let (dims_raw, _) = nfs.read_file_with_attr(&eval_fh);
        assert_eq!(String::from_utf8_lossy(&dims_raw).trim(), "[640,480,2]");

        // Base screenshot.png now renders at the persistent 640x480@2x = 1280x960
        let shot_fh = nfs.resolve_path(&root_fh, "active/screenshot.png");
        let (vp_png, _) = nfs.read_file_with_attr(&shot_fh);
        assert_eq!(decode_png_dimensions(&vp_png).unwrap(), (1280, 960));

        // Taking a one-off custom screenshot restores the persistent 640x480@2x afterwards
        let fh_oneoff = nfs.resolve_path(&root_fh, "active/screenshot-320x240.png");
        let (oneoff_png, _) = nfs.read_file_with_attr(&fh_oneoff);
        assert_eq!(decode_png_dimensions(&oneoff_png).unwrap(), (320, 240));
        nfs.truncate_and_write(
            &eval_fh,
            b"JSON.stringify([window.innerWidth, window.innerHeight, window.devicePixelRatio])",
        );
        let (dims_after, _) = nfs.read_file_with_attr(&eval_fh);
        assert_eq!(String::from_utf8_lossy(&dims_after).trim(), "[640,480,2]");

        // Reset viewport back to native window size
        nfs.truncate_and_write(&ctl_fh, b"viewport reset\n");
        nfs.truncate_and_write(
            &eval_fh,
            b"JSON.stringify([window.innerWidth, window.innerHeight, window.devicePixelRatio])",
        );
        let (dims_reset, _) = nfs.read_file_with_attr(&eval_fh);
        assert_eq!(String::from_utf8_lossy(&dims_reset).trim(), init_dims);

        // 3. Smooth scroll accuracy (no double-scroll!) + instant scroll + 60fps MP4 recording
        nfs.truncate_and_write(&eval_fh, b"window.scrollTo(0, 0); window.__scEvents = 0; window.addEventListener('scroll', () => window.__scEvents++); 'ok'");
        let _ = nfs.read_file_with_attr(&eval_fh);

        let (a11y_bytes, _) = nfs.read_file_with_attr(&a11y_fh);
        let a11y_str = String::from_utf8_lossy(&a11y_bytes).to_string();
        let btn_ref = find_ref_in_a11y(&a11y_str, "Change Color").expect("button ref");

        // Record at default 60fps (`record start 960x540`) while smoothly scrolling & clicking!
        nfs.truncate_and_write(&ctl_fh, b"record start 960x540\n");
        let (rec_start_res, _) = nfs.read_file_with_attr(&res_fh);
        let rec_start_json: Value = serde_json::from_slice(&rec_start_res).unwrap();
        assert_eq!(rec_start_json["ok"], true, "record start failed: {rec_start_json}");

        let vjson_fh = nfs.resolve_path(&root_fh, "active/video.json");
        let (vj_live, _) = nfs.read_file_with_attr(&vjson_fh);
        let vj_live_val: Value = serde_json::from_slice(&vj_live).unwrap();
        assert_eq!(vj_live_val["recording"], true);
        assert_eq!(vj_live_val["fps"], 60);

        // Smooth scroll down 600px over 450ms -> must land at exact 600px (not 1200px!) with >= 10 scroll events
        nfs.truncate_and_write(&ctl_fh, b"scroll down 600 450ms\n");
        std::thread::sleep(Duration::from_millis(60));
        nfs.truncate_and_write(&eval_fh, b"JSON.stringify([Math.round(window.scrollY), window.__scEvents])");
        let (sc_check_b, _) = nfs.read_file_with_attr(&eval_fh);
        let sc_check: Value = serde_json::from_slice(&sc_check_b).unwrap();
        let landed_y = sc_check[0].as_i64().unwrap();
        let sc_events = sc_check[1].as_u64().unwrap();
        assert!(
            (landed_y - 600).abs() <= 5,
            "smooth scroll down 600 landed at {landed_y} (expected ~600, no double-scroll)"
        );
        assert!(
            sc_events >= 10,
            "expected smooth scroll to emit >= 10 compositor scroll events, got {sc_events}"
        );

        // Instant scroll back up 600px -> exact 0px
        nfs.truncate_and_write(&ctl_fh, b"scroll instant up 600\n");
        std::thread::sleep(Duration::from_millis(50));
        nfs.truncate_and_write(&eval_fh, b"Math.round(window.scrollY)");
        let (y_top_b, _) = nfs.read_file_with_attr(&eval_fh);
        let y_top: i64 = String::from_utf8_lossy(&y_top_b).trim().parse().unwrap();
        assert!(y_top.abs() <= 5, "scroll instant up 600 landed at {y_top}");

        nfs.truncate_and_write(&ctl_fh, format!("click {btn_ref}\n").as_bytes());
        std::thread::sleep(Duration::from_millis(500));

        let t_stop = std::time::Instant::now();
        nfs.truncate_and_write(&ctl_fh, b"record stop\n");
        let stop_ms = t_stop.elapsed().as_secs_f64() * 1000.0;
        let (rec_stop_res, _) = nfs.read_file_with_attr(&res_fh);
        let rec_stop_json: Value = serde_json::from_slice(&rec_stop_res).unwrap();
        assert_eq!(rec_stop_json["ok"], true, "record stop failed: {rec_stop_json}");
        eprintln!(
            "record stop finalized in {:.1} ms: {}",
            stop_ms, rec_stop_json["message"]
        );

        let (vj_done, _) = nfs.read_file_with_attr(&vjson_fh);
        let vj_done_val: Value = serde_json::from_slice(&vj_done).unwrap();
        let uniq_frames = vj_done_val["unique_frames"].as_u64().unwrap_or(0);
        assert!(
            uniq_frames >= 30,
            "expected >= 30 unique compositor frames in 60fps animated recording, got {uniq_frames} ({vj_done_val})"
        );

        let vmp4_fh = nfs.resolve_path(&root_fh, "active/video.mp4");
        let (mp4_bytes, _) = nfs.read_file_with_attr(&vmp4_fh);
        assert!(mp4_bytes.len() > 2000, "video.mp4 too small: {}", mp4_bytes.len());
        assert_eq!(&mp4_bytes[4..8], b"ftyp", "video.mp4 missing MP4 ftyp header");

        let tmp_mp4 = std::env::temp_dir().join(format!("tabfs-e2e-rec-{}.mp4", std::process::id()));
        std::fs::write(&tmp_mp4, &mp4_bytes).unwrap();
        let probe = StdCommand::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,width,height,r_frame_rate,nb_frames:format=duration",
                "-of",
                "json",
            ])
            .arg(&tmp_mp4)
            .output()
            .expect("run ffprobe");
        let _ = std::fs::remove_file(&tmp_mp4);
        assert!(probe.status.success(), "ffprobe failed: {:?}", probe);
        let probe_json: Value = serde_json::from_slice(&probe.stdout).unwrap();
        eprintln!("ffprobe video.mp4: {probe_json}");
        assert_eq!(probe_json["streams"][0]["codec_name"], "h264");
        assert_eq!(probe_json["streams"][0]["width"], 960);
        assert_eq!(probe_json["streams"][0]["height"], 540);
        assert_eq!(probe_json["streams"][0]["r_frame_rate"], "60/1");
        let dur: f64 = probe_json["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(dur >= 0.7, "expected video duration >= 0.7s, got {dur}");

        // 4. On-demand clip via dynamic virtual filename (`video-1s-640x360-24fps.mp4`)
        let clip_fh = nfs.resolve_path(&root_fh, "active/video-1s-640x360-24fps.mp4");
        let (clip_bytes, _) = nfs.read_file_with_attr(&clip_fh);
        assert!(clip_bytes.len() > 1500);
        assert_eq!(&clip_bytes[4..8], b"ftyp");
        let tmp_clip = std::env::temp_dir().join(format!("tabfs-e2e-clip-{}.mp4", std::process::id()));
        std::fs::write(&tmp_clip, &clip_bytes).unwrap();
        let probe2 = StdCommand::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,width,height",
                "-of",
                "json",
            ])
            .arg(&tmp_clip)
            .output()
            .expect("run ffprobe clip");
        let _ = std::fs::remove_file(&tmp_clip);
        let probe2_json: Value = serde_json::from_slice(&probe2.stdout).unwrap();
        assert_eq!(probe2_json["streams"][0]["codec_name"], "h264");
        assert_eq!(probe2_json["streams"][0]["width"], 640);
        assert_eq!(probe2_json["streams"][0]["height"], 360);

        // 5. Optional cursor + click ripple + skip-loading + skip-idle + pause/resume + ff 8x
        nfs.truncate_and_write(
            &ctl_fh,
            b"record start 960x540 cursor skip-loading skip-idle=250ms\n",
        );
        let (rc_start, _) = nfs.read_file_with_attr(&res_fh);
        let rc_start_json: Value = serde_json::from_slice(&rc_start).unwrap();
        assert_eq!(rc_start_json["ok"], true, "cursor record start failed: {rc_start_json}");

        // Overlay canvas must exist in DOM, and must NOT leak into a11y.txt
        nfs.truncate_and_write(
            &eval_fh,
            b"Boolean(document.getElementById('__tabfs_cursor_canvas') && window.__tabfsOverlay && window.__tabfsOverlay.alive)",
        );
        let (ov_b, _) = nfs.read_file_with_attr(&eval_fh);
        assert_eq!(String::from_utf8_lossy(&ov_b).trim(), "true");
        let (a11y_cur, _) = nfs.read_file_with_attr(&a11y_fh);
        assert!(!String::from_utf8_lossy(&a11y_cur).contains("__tabfs_cursor_canvas"));

        let (vj_cur_b, _) = nfs.read_file_with_attr(&vjson_fh);
        let vj_cur: Value = serde_json::from_slice(&vj_cur_b).unwrap();
        assert_eq!(vj_cur["cursor"], true);
        assert_eq!(vj_cur["skip_loading"], true);
        assert_eq!(vj_cur["idle_cap_ms"], 250);

        // Click button (glides cursor along Bezier curve + fires blue click ring)
        nfs.truncate_and_write(&ctl_fh, format!("click {btn_ref}\n").as_bytes());

        // Pause off-timeline for 350ms -> skipped_frames must grow
        nfs.truncate_and_write(&ctl_fh, b"record pause\n");
        std::thread::sleep(Duration::from_millis(350));
        nfs.truncate_and_write(&ctl_fh, b"record resume\n");

        // Fast-forward 8x for 350ms -> shows 8x badge and skips 7 of 8 frames
        nfs.truncate_and_write(&ctl_fh, b"record ff 8x\n");
        std::thread::sleep(Duration::from_millis(350));
        nfs.truncate_and_write(&ctl_fh, b"record normal\n");

        nfs.truncate_and_write(&ctl_fh, b"record stop\n");
        let (rc_stop, _) = nfs.read_file_with_attr(&res_fh);
        let rc_stop_json: Value = serde_json::from_slice(&rc_stop).unwrap();
        assert_eq!(rc_stop_json["ok"], true, "cursor record stop failed: {rc_stop_json}");
        eprintln!("cursor+skip stop: {}", rc_stop_json["message"]);

        let (vj_end_b, _) = nfs.read_file_with_attr(&vjson_fh);
        let vj_end: Value = serde_json::from_slice(&vj_end_b).unwrap();
        let skipped = vj_end["skipped_frames"].as_u64().unwrap_or(0);
        assert!(skipped >= 20, "expected >= 20 skipped frames from pause+ff, got {skipped}");

        // Overlay must be cleanly removed after `record stop`
        nfs.truncate_and_write(
            &eval_fh,
            b"Boolean(document.getElementById('__tabfs_cursor_canvas'))",
        );
        let (ov_after, _) = nfs.read_file_with_attr(&eval_fh);
        assert_eq!(String::from_utf8_lossy(&ov_after).trim(), "false");

        // 6. Generic open-source recording plugin contract (`video-timeline.json`, `video.vtt`, `--opt`, cues, shortcut)
        let mock_plugin = std::env::temp_dir().join(format!("tabfs-mock-plugin-{}.sh", std::process::id()));
        std::fs::write(
            &mock_plugin,
            r#"#!/bin/sh
set -eu
IN=""
TL=""
OUT=""
VTT=""
OPTS=""
while [ $# -gt 0 ]; do
  case "$1" in
    --input) IN="$2"; shift 2 ;;
    --timeline) TL="$2"; shift 2 ;;
    --output) OUT="$2"; shift 2 ;;
    --captions) VTT="$2"; shift 2 ;;
    --opt) OPTS="$OPTS $2"; shift 2 ;;
    *) shift ;;
  esac
done
cp "$IN" "$OUT"
printf "WEBVTT\n\n00:00.000 --> 00:01.000\nPlugin ok:%s\n" "$OPTS" > "$VTT"
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&mock_plugin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let start_pl_cmd = format!(
            "record start 960x540 plugin={} pad=48 theme=light\n",
            mock_plugin.display()
        );
        nfs.truncate_and_write(&ctl_fh, start_pl_cmd.as_bytes());
        let (pl_s_res, _) = nfs.read_file_with_attr(&res_fh);
        let pl_s_json: Value = serde_json::from_slice(&pl_s_res).unwrap();
        assert_eq!(pl_s_json["ok"], true, "plugin record start failed: {pl_s_json}");

        nfs.truncate_and_write(&ctl_fh, format!("record cue zoom 1.4 {btn_ref}\n").as_bytes());
        nfs.truncate_and_write(&ctl_fh, b"record cue speak \"Click the button.\"\n");
        nfs.truncate_and_write(&ctl_fh, format!("click {btn_ref}\n").as_bytes());
        nfs.truncate_and_write(&ctl_fh, b"shortcut Cmd+K\n");
        std::thread::sleep(Duration::from_millis(250));
        nfs.truncate_and_write(&ctl_fh, b"record stop\n");

        let (pl_stop_res, _) = nfs.read_file_with_attr(&res_fh);
        let pl_stop_json: Value = serde_json::from_slice(&pl_stop_res).unwrap();
        assert_eq!(pl_stop_json["ok"], true, "plugin record stop failed: {pl_stop_json}");
        let _ = std::fs::remove_file(&mock_plugin);

        let tl_fh = nfs.resolve_path(&root_fh, "active/video-timeline.json");
        let (tl_bytes, _) = nfs.read_file_with_attr(&tl_fh);
        let tl_val: Value = serde_json::from_slice(&tl_bytes).unwrap();
        assert!(!tl_val["clicks"].as_array().unwrap().is_empty(), "timeline missing clicks: {tl_val}");
        assert_eq!(tl_val["shortcuts"].as_array().unwrap().len(), 1, "timeline missing shortcut: {tl_val}");
        assert_eq!(tl_val["cues"].as_array().unwrap().len(), 2, "timeline missing cues: {tl_val}");
        assert_eq!(tl_val["cues"][0]["kind"], "zoom");
        assert!(tl_val["cues"][0]["x"].as_f64().is_some(), "zoom cue missing resolved @eN x: {tl_val}");

        let vtt_fh = nfs.resolve_path(&root_fh, "active/video.vtt");
        let (vtt_bytes, _) = nfs.read_file_with_attr(&vtt_fh);
        let vtt_str = String::from_utf8_lossy(&vtt_bytes);
        assert!(vtt_str.contains("WEBVTT") && vtt_str.contains("pad=48") && vtt_str.contains("theme=light"), "unexpected video.vtt: {vtt_str}");
    })
    .await
    .unwrap();

    nfs_task.abort();
    app_task.abort();
}

const KEYBOARD_FIXTURE: &str = r#"
    window.pad = document.body.appendChild(document.createElement('textarea'));
    pad.focus();
    window.events = [];
    pad.onkeydown = e => {
        // WebDriver also emits separate keydowns for the modifiers.
        if (e.key === 'Shift' || e.key === 'Meta') return;
        events.push([e.key, e.code, e.keyCode, e.shiftKey, e.metaKey]);
        if (e.metaKey) e.preventDefault();
    };
    true
"#;

#[tokio::test]
async fn e2e_chrome_keyboard_events() {
    let port = free_tcp_port();
    let _chrome = spawn_chromium(BrowserKind::Chrome, port, "about:blank");
    assert!(wait_for_tcp(port, 10_000).await);
    let registry = TabRegistry::new();
    let manager = BrowserManager::new(registry.clone(), ScreencastMode::Off);
    manager
        .connect_cdp(port, Some(BrowserKind::Chrome), Some("chrome"))
        .await
        .unwrap();
    let tab = registry.active_tab().unwrap();
    let driver = manager.driver_for_tab(&tab).unwrap();
    driver.eval_js(&tab, KEYBOARD_FIXTURE).await.unwrap();

    let sample = "a.b'c#d$e(f%g&h-i";
    let result = manager.execute_ctl(&tab, &format!("type {sample}")).await;
    assert!(result.ok, "{result:?}");
    assert_eq!(driver.eval_js(&tab, "pad.value").await.unwrap(), sample);
    let read = "JSON.stringify(events.splice(0))";
    let actual: Value = serde_json::from_str(&driver.eval_js(&tab, read).await.unwrap()).unwrap();
    assert_eq!(
        actual,
        json!([
            ["a", "KeyA", 65, false, false],
            [".", "Period", 190, false, false],
            ["b", "KeyB", 66, false, false],
            ["'", "Quote", 222, false, false],
            ["c", "KeyC", 67, false, false],
            ["#", "Digit3", 51, true, false],
            ["d", "KeyD", 68, false, false],
            ["$", "Digit4", 52, true, false],
            ["e", "KeyE", 69, false, false],
            ["(", "Digit9", 57, true, false],
            ["f", "KeyF", 70, false, false],
            ["%", "Digit5", 53, true, false],
            ["g", "KeyG", 71, false, false],
            ["&", "Digit7", 55, true, false],
            ["h", "KeyH", 72, false, false],
            ["-", "Minus", 189, false, false],
            ["i", "KeyI", 73, false, false]
        ])
    );

    let result = manager.execute_ctl(&tab,
        "key .\nkey é\ntype 🙂中文\nshortcut Cmd+F\nshortcut Cmd+f\nshortcut Cmd+Shift+O\nkey Enter\nkey Tab"
    ).await;
    assert!(result.ok, "{result:?}");
    assert_eq!(
        driver.eval_js(&tab, "pad.value").await.unwrap(),
        format!("{sample}.é🙂中文\n")
    );
    let actual: Value = serde_json::from_str(&driver.eval_js(&tab, read).await.unwrap()).unwrap();
    assert_eq!(
        actual,
        json!([
            [".", "Period", 190, false, false],
            ["f", "KeyF", 70, false, true],
            ["f", "KeyF", 70, false, true],
            ["O", "KeyO", 79, true, true],
            ["Enter", "Enter", 13, false, false],
            ["Tab", "Tab", 9, false, false]
        ])
    );
}
