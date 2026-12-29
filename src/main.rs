use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use std::path::PathBuf;
use std::time::Duration;
use tab_fs::browser::{BrowserManager, ScreencastMode, launch_browser_with_full_options};
use tab_fs::mount::{expand_tilde, mount_nfs_macos, unmount_dead, unmount_macos};
use tab_fs::plugin::{
    PluginLang, discover_plugins, init_plugin, link_plugin, plugin_spec_json, remove_plugin,
};
use tab_fs::state::TabRegistry;
use tab_fs::types::BrowserKind;
use tab_fs::vfs::TabFsVfs;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ScreencastArg {
    Off,
    Jpeg,
    Png,
}

impl From<ScreencastArg> for ScreencastMode {
    fn from(v: ScreencastArg) -> Self {
        match v {
            ScreencastArg::Off => ScreencastMode::Off,
            ScreencastArg::Jpeg => ScreencastMode::Jpeg,
            ScreencastArg::Png => ScreencastMode::Png,
        }
    }
}

#[derive(Subcommand, Debug)]
enum PluginCommands {
    /// List discovered recording plugins ($TAB_FS_PLUGINS_DIR, ~/.tab-fs/plugins, PATH).
    List {
        /// Output JSON array instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Scaffold a runnable starter recording plugin.
    Init {
        /// Plugin name (invoked via `record start ... plugin=<name>`).
        name: String,

        /// Template language: node, sh, python, rust.
        #[arg(long, default_value = "node")]
        lang: String,

        /// Output directory (defaults to ./tab-fs-plugin-<name>).
        #[arg(long)]
        dir: Option<PathBuf>,

        /// Also symlink the scaffolded plugin into ~/.tab-fs/plugins/<name>.
        #[arg(long)]
        link: bool,
    },
    /// Symlink an executable or script into ~/.tab-fs/plugins/<name>.
    Link {
        /// Plugin name (invoked via `record start ... plugin=<name>`).
        name: String,

        /// Path to the executable binary or script.
        path: PathBuf,

        /// Overwrite an existing plugin link with the same name.
        #[arg(long)]
        force: bool,
    },
    /// Remove a plugin from ~/.tab-fs/plugins/<name>.
    Remove {
        /// Plugin name to remove.
        name: String,
    },
    /// Print the machine-readable plugin CLI & video-timeline.json specification.
    Spec,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Launch a browser with remote debugging enabled for tab-fs.
    Launch {
        /// Browser name: chrome, helium, firefox, safari, brave, edge, chromium, headless-shell.
        browser: String,

        /// Remote debugging port (defaults: chrome=9222, helium=9223, firefox=9224).
        #[arg(long)]
        port: Option<u16>,

        /// Run browser in headless mode.
        #[arg(long)]
        headless: bool,

        /// Optimize headless launch for fast, low-memory parallel E2E runs.
        #[arg(long)]
        fast: bool,

        /// Optional Chromium --renderer-process-limit=N cap to pack multiple tabs into fewer renderer processes.
        #[arg(long)]
        renderer_limit: Option<u32>,

        /// Initial URL to open.
        #[arg(long)]
        url: Option<String>,
    },
    /// Probe currently reachable browsers and print JSON status.
    Probe {
        /// Additional CDP debug ports to probe.
        #[arg(long = "cdp-port")]
        cdp_ports: Vec<u16>,

        /// Additional Firefox WebDriver BiDi ports to probe.
        #[arg(long = "bidi-port")]
        bidi_ports: Vec<u16>,

        /// Include running Safari inspection.
        #[arg(long, default_value_t = true)]
        safari: bool,
    },
    /// Manage and scaffold recording plugins.
    Plugin {
        #[command(subcommand)]
        action: PluginCommands,
    },
}

#[derive(Parser, Debug)]
#[command(
    name = "tab-fs",
    version,
    about = "Plan 9 /proc for live browsers on macOS via zero-kext localhost NFSv3",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Directory where live browsers will be mounted (created if missing; defaults to ~/tabs).
    mountpoint: Option<PathBuf>,

    /// Extra CDP debug ports to attach (repeatable, e.g. --cdp-port 9222 --cdp-port 9223).
    #[arg(long = "cdp-port")]
    cdp_ports: Vec<u16>,

    /// Extra Firefox WebDriver BiDi debug ports to attach (repeatable, default checks 9224).
    #[arg(long = "bidi-port")]
    bidi_ports: Vec<u16>,

    /// Connect to a running safaridriver W3C WebDriver port.
    #[arg(long)]
    safari_webdriver_port: Option<u16>,

    /// Disable automatic Safari AppleScript bridge detection.
    #[arg(long)]
    no_safari: bool,

    /// Skip CDP Network.* event logging & response body buffering for high-throughput parallel E2E.
    #[arg(long)]
    no_network: bool,

    /// Optional CDP compositor screencast ring buffer (off, jpeg, png). Default 'off' avoids
    /// WebSocket head-of-line blocking and yields faster cold screenshots & lower p95 latency.
    #[arg(long, value_enum, default_value_t = ScreencastArg::Off)]
    screencast: ScreencastArg,

    /// Localhost TCP port to bind the NFSv3 server on (0 picks an available ephemeral port).
    #[arg(long, default_value_t = 0)]
    port: u16,

    /// Start the localhost NFSv3 server without calling /sbin/mount_nfs.
    #[arg(long)]
    no_mount: bool,

    /// Enable verbose logging.
    #[arg(short, long)]
    verbose: bool,
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigint = signal(SignalKind::interrupt()).expect("register SIGINT");
        let mut sigterm = signal(SignalKind::terminate()).expect("register SIGTERM");
        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let default_filter = if cli.verbose {
        "tab_fs=debug,nfsserve=info"
    } else {
        "tab_fs=warn,nfsserve=error"
    };
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    if let Some(cmd) = cli.command {
        match cmd {
            Commands::Launch {
                browser,
                port,
                headless,
                fast,
                renderer_limit,
                url,
            } => {
                let Some(kind) = BrowserKind::parse_name(&browser) else {
                    bail!(
                        "unknown browser '{browser}' (expected: chrome, helium, firefox, safari, brave, edge, chromium, headless-shell)"
                    );
                };
                let (debug_port, pid) = launch_browser_with_full_options(
                    kind,
                    port,
                    headless,
                    fast,
                    renderer_limit,
                    url.as_deref(),
                )
                .await?;
                println!(
                    "launched {} (pid={}, debug_port={})",
                    kind.display_name(),
                    pid,
                    debug_port
                );
                return Ok(());
            }
            Commands::Probe {
                cdp_ports,
                bidi_ports,
                safari,
            } => {
                let reg = TabRegistry::new();
                let mgr = BrowserManager::new(reg.clone(), ScreencastMode::Off);
                mgr.discover_browsers(&cdp_ports, &bidi_ports, safari).await;
                print!("{}", String::from_utf8_lossy(&reg.browsers_json()));
                return Ok(());
            }
            Commands::Plugin { action } => {
                match action {
                    PluginCommands::List { json } => {
                        let plugins = discover_plugins();
                        if json {
                            println!("{}", serde_json::to_string_pretty(&plugins)?);
                        } else if plugins.is_empty() {
                            println!("No plugins installed.");
                            println!(
                                "Create one with: tab-fs plugin init <name> --link"
                            );
                        } else {
                            for p in plugins {
                                let mode = if p.executable { "ready" } else { "not-executable" };
                                println!("{:<18} {:<6} {:<14} {}", p.name, p.source, mode, p.path);
                            }
                        }
                    }
                    PluginCommands::Init {
                        name,
                        lang,
                        dir,
                        link,
                    } => {
                        let parsed = PluginLang::parse(&lang)?;
                        let (entry, linked) = init_plugin(&name, parsed, dir.as_deref(), link)?;
                        println!("created {}", entry.display());
                        if let Some(lp) = linked {
                            println!("linked  {}", lp.display());
                        } else if parsed == PluginLang::Rust {
                            println!(
                                "build and link with: cargo build --release && tab-fs plugin link {name} target/release/tab-fs-plugin-{name}"
                            );
                        } else {
                            println!(
                                "link with: tab-fs plugin link {name} {}",
                                entry.display()
                            );
                        }
                        println!("use with:  echo \"record start plugin={name}\" > ~/tabs/active/ctl");
                    }
                    PluginCommands::Link { name, path, force } => {
                        let dest = link_plugin(&name, &path, force)?;
                        println!("linked {} -> {}", dest.display(), path.display());
                    }
                    PluginCommands::Remove { name } => {
                        let removed = remove_plugin(&name)?;
                        println!("removed {}", removed.display());
                    }
                    PluginCommands::Spec => {
                        print!("{}", plugin_spec_json());
                    }
                }
                return Ok(());
            }
        }
    }

    let raw_mount = cli
        .mountpoint
        .unwrap_or_else(|| PathBuf::from("~/tabs"));
    let mountpoint_raw = expand_tilde(&raw_mount);
    if !cli.no_mount {
        unmount_dead(&mountpoint_raw).await?;
        std::fs::create_dir_all(&mountpoint_raw).with_context(|| {
            format!(
                "failed to create mountpoint directory {}",
                mountpoint_raw.display()
            )
        })?;
    }
    let mountpoint = mountpoint_raw
        .canonicalize()
        .unwrap_or_else(|_| mountpoint_raw.clone());

    let registry = TabRegistry::new();
    let manager = BrowserManager::new(registry.clone(), cli.screencast.into());
    if cli.no_network {
        manager.set_no_network(true);
    }

    // Initial discovery before mount
    manager
        .discover_browsers(&cli.cdp_ports, &cli.bidi_ports, !cli.no_safari)
        .await;
    if let Some(wd_port) = cli.safari_webdriver_port {
        let _ = manager.connect_safari_webdriver(wd_port, None).await;
    }

    // Periodic background re-discovery so browsers launched after mount appear automatically
    let bg_mgr = manager.clone();
    let bg_cdp = cli.cdp_ports.clone();
    let bg_bidi = cli.bidi_ports.clone();
    let bg_safari = !cli.no_safari;
    let discovery_handle = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            bg_mgr
                .discover_browsers(&bg_cdp, &bg_bidi, bg_safari)
                .await;
        }
    });

    let vfs = TabFsVfs::new(manager.clone());
    let bind_addr = format!("127.0.0.1:{}", cli.port);
    let listener = NFSTcpListener::bind(&bind_addr, vfs)
        .await
        .with_context(|| format!("failed to bind NFSv3 listener on {bind_addr}"))?;
    let port = listener.get_listen_port();

    let server_handle = tokio::spawn(async move {
        if let Err(e) = listener.handle_forever().await {
            tracing::error!("NFSv3 server stopped with error: {e}");
        }
    });

    if cli.no_mount {
        eprintln!("tab-fs: NFSv3 server listening on 127.0.0.1:{port}");
        eprintln!(
            "Mount manually: /sbin/mount_nfs -o rw,nolocks,vers=3,tcp,rsize=131072,wsize=131072,noac,port={port},mountport={port} 127.0.0.1:/ {}",
            mountpoint.display()
        );
        wait_for_shutdown_signal().await;
        discovery_handle.abort();
        server_handle.abort();
        return Ok(());
    }

    if let Err(e) = mount_nfs_macos(port, &mountpoint).await {
        discovery_handle.abort();
        server_handle.abort();
        return Err(e);
    }

    let browser_count = registry.browsers.len();
    let tab_count = registry.tabs.len();
    info!(
        "mounted {} ({browser_count} browsers, {tab_count} tabs)",
        mountpoint.display()
    );
    eprintln!(
        "tab-fs: mounted {} (127.0.0.1:{port}, {browser_count} browsers, {tab_count} tabs)",
        mountpoint.display()
    );
    if browser_count == 0 {
        eprintln!("No debug-enabled browsers found yet. Launch one with:");
        eprintln!("  tab-fs launch chrome   # or helium | firefox | safari");
    } else {
        eprintln!("Try: ls {} && cat {}/active/a11y.txt", mountpoint.display(), mountpoint.display());
    }
    eprintln!("Press Ctrl+C to unmount.");

    wait_for_shutdown_signal().await;
    eprintln!("\ntab-fs: unmounting {}...", mountpoint.display());
    discovery_handle.abort();
    let umount_res = unmount_macos(&mountpoint).await;
    server_handle.abort();
    umount_res?;
    eprintln!("tab-fs: unmounted cleanly.");
    Ok(())
}
