//! Wayland clipboard via `wl-copy`.
//!
//! Wayland clipboard contents are not stored by the compositor: the client
//! that set the selection must keep serving it. `wl-copy` handles this by
//! reading all of stdin, forking, and leaving a background child that serves
//! the selection until another client replaces it. The foreground process
//! exits as soon as the fork is done, so we wait for *that* process only.
//! The child must not share our stdout/stderr pipes (it would hold them open
//! forever), and it is never killed during cleanup: it is the intentional
//! persistent clipboard provider.

use std::ffi::OsString;
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Environment override for the clipboard program (tests, benchmarks).
pub const ENV_OVERRIDE: &str = "PHONECLIP_CLIPBOARD_CMD";

#[derive(Debug, Clone)]
pub struct Clipboard {
    program: OsString,
}

impl Clipboard {
    pub fn new(program: impl Into<OsString>) -> Self {
        Clipboard {
            program: program.into(),
        }
    }

    /// `wl-copy` from `$PATH`, unless `PHONECLIP_CLIPBOARD_CMD` names another program.
    pub fn from_env() -> Self {
        Self::new(std::env::var_os(ENV_OVERRIDE).unwrap_or_else(|| "wl-copy".into()))
    }

    pub fn program(&self) -> &OsString {
        &self.program
    }

    /// Offer `data` as `mime` on the clipboard. Data goes through stdin, so
    /// no temporary file is created.
    pub fn copy(&self, data: &[u8], mime: &str) -> io::Result<()> {
        self.copy_with(mime, |w| w.write_all(data)).map(|_| ())
    }

    /// Like `copy`, but `fill` streams the data into wl-copy's stdin.
    pub fn copy_with<T>(
        &self,
        mime: &str,
        fill: impl FnOnce(&mut dyn Write) -> io::Result<T>,
    ) -> io::Result<T> {
        let spawn = || {
            Command::new(&self.program)
                .arg("--type")
                .arg(mime)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        };
        // ETXTBSY can occur transiently if the program file was just written
        // while another thread forked; retry briefly.
        let mut attempt = spawn();
        for _ in 0..5 {
            match &attempt {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                    std::thread::sleep(Duration::from_millis(20));
                    attempt = spawn();
                }
                _ => break,
            }
        }
        let mut child = attempt
            .map_err(|e| io::Error::new(e.kind(), format!("cannot run {:?}: {e}", self.program)))?;

        let write_result = {
            let mut stdin = child.stdin.take().expect("piped stdin");
            fill(&mut stdin)
        };
        // stdin is dropped (closed) here; wl-copy now forks and the parent exits.

        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "wl-copy did not finish",
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let value = write_result?;
        if !status.success() {
            return Err(io::Error::other(format!("wl-copy failed ({status})")));
        }
        Ok(value)
    }

    pub fn copy_text(&self, text: &str) -> io::Result<()> {
        self.copy(text.as_bytes(), "text/plain;charset=utf-8")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake(dir: &std::path::Path, body: &str) -> Clipboard {
        let path = dir.join("fake-wl-copy");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Clipboard::new(path)
    }

    fn tmpdir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("phoneclip-test-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn passes_mime_and_stdin() {
        let d = tmpdir("clip-ok");
        let out = d.join("out");
        let args = d.join("args");
        let cb = fake(
            &d,
            &format!("echo \"$@\" > {}; cat > {}", args.display(), out.display()),
        );
        cb.copy(b"\x89PNGdata", "image/png").unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"\x89PNGdata");
        assert_eq!(
            std::fs::read_to_string(&args).unwrap().trim(),
            "--type image/png"
        );
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn reports_failure_exit() {
        let d = tmpdir("clip-fail");
        let cb = fake(&d, "cat >/dev/null; exit 3");
        assert!(cb.copy(b"x", "image/png").is_err());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn missing_program_is_an_error() {
        let cb = Clipboard::new("/nonexistent/wl-copy");
        assert!(cb.copy(b"x", "image/png").is_err());
    }

    #[test]
    fn background_child_does_not_block() {
        // Mimic wl-copy: read stdin, fork a long-lived child, parent exits.
        let d = tmpdir("clip-fork");
        let cb = fake(&d, "cat >/dev/null; (sleep 5 &) ; exit 0");
        let t = Instant::now();
        cb.copy(b"x", "image/png").unwrap();
        assert!(t.elapsed() < Duration::from_secs(2));
        std::fs::remove_dir_all(d).unwrap();
    }
}
