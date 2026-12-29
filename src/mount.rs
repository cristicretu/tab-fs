use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;
use tracing::warn;

pub fn expand_tilde(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    if s == "~" {
        return dirs::home_dir().unwrap_or_else(|| path.to_path_buf());
    }
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    path.to_path_buf()
}

/// Mounts the localhost NFSv3 server on macOS with `noac` so dynamic browser state,
/// screenshots, and console logs never suffer stale kernel attribute/data caching,
/// and `dumbtimer` so macOS does not collapse its adaptive RPC timeout from sub-ms
/// metadata replies and spuriously retransmit slower `eval`/`goto` writes.
pub async fn mount_nfs_macos(port: u16, mountpoint: &Path) -> Result<()> {
    let opts = format!(
        "rw,nolocks,vers=3,tcp,rsize=131072,wsize=131072,soft,intr,timeo=300,retrans=3,dumbtimer,noac,port={port},mountport={port}"
    );
    let output = Command::new("/sbin/mount_nfs")
        .args(["-o", &opts, "127.0.0.1:/"])
        .arg(mountpoint)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("failed to execute /sbin/mount_nfs")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("mount_nfs failed ({}): {}", output.status, stderr.trim());
    }
    Ok(())
}

pub async fn unmount_macos(mountpoint: &Path) -> Result<()> {
    let attempts: &[(&str, &[&str])] = &[
        ("/sbin/umount", &[]),
        ("/usr/sbin/diskutil", &["unmount"]),
        ("/usr/sbin/diskutil", &["unmount", "force"]),
    ];

    let mut last_err = String::new();
    for (idx, (bin, args)) in attempts.iter().enumerate() {
        let output = Command::new(bin)
            .args(*args)
            .arg(mountpoint)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .with_context(|| format!("failed to execute {bin}"))?;

        if output.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let combined = format!("{} {}", stdout.trim(), stderr.trim())
            .trim()
            .to_string();

        if combined.contains("not currently mounted") || combined.contains("already unmounted") {
            return Ok(());
        }

        if idx == 0 {
            warn!("graceful umount failed ({combined}), retrying with diskutil unmount");
        }
        last_err = combined;
    }

    bail!("failed to unmount {}: {}", mountpoint.display(), last_err);
}
