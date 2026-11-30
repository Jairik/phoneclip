//! Desktop integration: notifications, single-instance lock, PATH lookup.

use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Find an executable in `$PATH`.
pub fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Best-effort `notify-send`. Silently does nothing if it is not installed.
pub fn notify(enabled: bool, summary: &str, body: &str, urgent: bool) {
    if !enabled {
        return;
    }
    let mut cmd = Command::new("notify-send");
    cmd.args([
        "--app-name=phoneclip",
        "--icon=camera-photo",
        "--expire-time=4000",
    ])
    .arg(if urgent {
        "--urgency=critical"
    } else {
        "--urgency=normal"
    })
    .arg("--hint=int:transient:1")
    .arg(summary)
    .arg(body)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    // Wait so the notification is sent before we exit (D-Bus call, a few ms).
    if let Ok(mut child) = cmd.spawn() {
        let _ = child.wait();
    }
}

/// Holds the single-instance lock while alive.
///
/// An abstract-namespace Unix socket (Linux only) is used as the lock: the
/// kernel releases it when the process dies, even on SIGKILL, and nothing is
/// left on the filesystem.
pub struct InstanceLock(#[allow(dead_code)] UnixListener);

pub fn lock_name() -> String {
    // SAFETY: getuid never fails.
    let uid = unsafe { libc::getuid() };
    format!("phoneclip-{uid}")
}

pub fn acquire_instance_lock(name: &str) -> io::Result<Option<InstanceLock>> {
    let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
    match UnixListener::bind_addr(&addr) {
        Ok(l) => Ok(Some(InstanceLock(l))),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_lock_is_exclusive_and_released() {
        let name = format!("phoneclip-test-{}", std::process::id());
        let first = acquire_instance_lock(&name).unwrap();
        assert!(first.is_some());
        assert!(acquire_instance_lock(&name).unwrap().is_none());
        drop(first);
        assert!(acquire_instance_lock(&name).unwrap().is_some());
    }

    #[test]
    fn which_finds_sh() {
        assert!(which("sh").is_some());
        assert!(which("definitely-not-a-real-binary-xyz").is_none());
    }
}
