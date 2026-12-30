use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;
use tracing::{info, warn};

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
///
/// `sync` because macOS keeps one page of a file for everyone who writes to it. Otherwise two commands written to the
/// same `ctl` at the same moment share that page, and the second replaces the first before it was sent. With `sync` the
/// page stays locked until its write has arrived here.
pub async fn mount_nfs_macos(port: u16, mountpoint: &Path) -> Result<()> {
    let opts = format!(
        "rw,nolocks,vers=3,tcp,rsize=131072,wsize=131072,soft,intr,timeo=300,retrans=3,dumbtimer,noac,sync,port={port},mountport={port}"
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

/// Remove what a killed tab-fs left on `mountpoint`. Mounting on top of a dead mount works once, but then neither of
/// the two can be unmounted. Fails when something still serves it.
pub async fn unmount_dead(mountpoint: &Path) -> Result<()> {
    // The path itself must not be touched, that waits for the dead server
    let resolved = match (mountpoint.parent(), mountpoint.file_name()) {
        (Some(dir), Some(name)) => {
            let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
            dir.canonicalize()
                .map(|dir| dir.join(name))
                .unwrap_or_else(|_| mountpoint.to_path_buf())
        }
        _ => return Ok(()),
    };
    for _ in 0..4 {
        let table = Command::new("/sbin/mount").output().await?.stdout;
        let line = format!("127.0.0.1:/ on {} (nfs", resolved.display());
        if !String::from_utf8_lossy(&table).lines().any(|l| l.starts_with(&line)) {
            return Ok(());
        }

        // Asking for this one path would wait for the dead server too
        let all = Command::new("/usr/bin/nfsstat").arg("-m").output().await?.stdout;
        let port = mounted_port(&String::from_utf8_lossy(&all), &resolved);
        let alive = match port {
            Some(port) => tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok(),
            None => true,
        };
        if alive {
            bail!(
                "{} is already mounted. To mount it again, first run: umount {}",
                resolved.display(),
                resolved.display()
            );
        }
        info!("removing a dead mount from {}", resolved.display());
        unmount_macos(&resolved).await?;
    }
    Ok(())
}

/// The port of the server behind a mountpoint, from the output of `nfsstat -m`. Of several mounts on top of each other
/// the last one counts.
fn mounted_port(all: &str, mountpoint: &Path) -> Option<u16> {
    let header = format!("{} from ", mountpoint.display());
    let mut port = None;
    let mut ours = false;
    for line in all.lines() {
        if !line.starts_with(char::is_whitespace) {
            ours = line.starts_with(&header);
        } else if ours {
            let options = line.split(|c: char| c == ',' || c.is_whitespace());
            for value in options.filter_map(|option| option.strip_prefix("port=")) {
                port = value.parse().ok();
            }
        }
    }
    port
}

pub async fn unmount_macos(mountpoint: &Path) -> Result<()> {
    let attempts: &[(&str, &[&str])] = &[
        ("/sbin/umount", &[]),
        ("/sbin/umount", &["-f"]),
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
            warn!("graceful umount failed ({combined}), retrying with force");
        }
        last_err = combined;
    }

    bail!("failed to unmount {}: {}", mountpoint.display(), last_err);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_port_of_a_mount() {
        let all = "/a from 127.0.0.1:/\n  NFS parameters: vers=3,tcp,port=1,mountport=2,soft\n\
                   /a b from 127.0.0.1:/\n  NFS parameters: vers=3,port=3,mountport=4\n  Status flags: 0x0\n\
                   /c from 127.0.0.1:/\n  NFS parameters: vers=3,port=5\n";
        assert_eq!(mounted_port(all, Path::new("/a")), Some(1));
        assert_eq!(mounted_port(all, Path::new("/a b")), Some(3));
        assert_eq!(mounted_port(all, Path::new("/d")), None);
    }
}
