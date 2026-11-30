//! End-to-end tests of the `phoneclip` binary with a fake clipboard program.
//!
//! Tests that start a session share the abstract-socket single-instance lock
//! (`phoneclip-<uid>`), so they are serialized with `LOCK`.

mod common;

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use common::*;

static LOCK: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

const BIN: &str = env!("CARGO_BIN_EXE_phoneclip");

fn command(dir: &Path, clipboard: &Path, args: &[&str]) -> Command {
    let xdg = dir.join("xdg");
    std::fs::create_dir_all(&xdg).unwrap();
    let mut c = Command::new(BIN);
    c.args(["--terminal", "--no-notify", "--bind", "127.0.0.1"])
        .args(args)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("PHONECLIP_CLIPBOARD_CMD", clipboard)
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

/// A running phoneclip session; killed on drop.
struct Session {
    child: Child,
    url: String,
    addr: SocketAddr,
    token_path: String,
    stdout: Receiver<String>,
}

impl Session {
    fn start(dir: &Path, clipboard: &Path, args: &[&str]) -> Session {
        let mut child = command(dir, clipboard, args).spawn().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, stdout) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let url = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match stdout.recv_timeout(left) {
                Ok(l) if l.starts_with("  http://") => break l.trim().to_string(),
                Ok(_) => {}
                Err(_) => {
                    let _ = child.kill();
                    let out = child.wait_with_output().unwrap();
                    panic!(
                        "no URL printed; stderr: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
            }
        };
        let rest = url.strip_prefix("http://").unwrap();
        let (hostport, path) = rest.split_once('/').unwrap();
        let addr: SocketAddr = hostport.parse().unwrap();
        assert!(
            path.starts_with("s/") && url.ends_with('/'),
            "unexpected URL {url}"
        );
        Session {
            child,
            url: url.clone(),
            addr,
            token_path: format!("/{path}"),
            stdout,
        }
    }

    fn host(&self) -> String {
        self.addr.to_string()
    }

    fn upload(&self, ctype: &str, body: &[u8]) -> Response {
        let path = format!("{}upload", self.token_path);
        raw_request(
            self.addr,
            &post_request(&path, &self.host(), ctype, &[], body),
        )
    }

    /// Wait up to `within` for exit; returns the exit code.
    fn wait_exit(&mut self, within: Duration) -> Option<i32> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                return Some(st.code().unwrap_or(-1));
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn stderr(&mut self) -> String {
        use std::io::Read;
        let mut s = String::new();
        if let Some(mut e) = self.child.stderr.take() {
            let _ = e.read_to_string(&mut s);
        }
        s
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn port_closed(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err()
}

fn wait_port_closed(addr: SocketAddr) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if port_closed(addr) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

// ------------------------------------------------------------ no-session CLI

fn run_simple(args: &[&str]) -> std::process::Output {
    let dir = TempDir::new("cli-simple");
    let clip = recording_clipboard(dir.path(), "");
    command(dir.path(), &clip, &[]).args(args).output().unwrap()
}

#[test]
fn version_prints_package_version() {
    let _g = serial();
    let o = run_simple(&["--version"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim(),
        format!("phoneclip {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn help_lists_usage_and_exit_codes() {
    let _g = serial();
    let o = run_simple(&["--help"]);
    assert_eq!(o.status.code(), Some(0));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("USAGE"), "{out}");
    assert!(out.contains("--timeout"), "{out}");
    assert!(out.contains("5 already running"), "{out}");
}

#[test]
fn unknown_flag_exits_2_with_message() {
    let _g = serial();
    let o = run_simple(&["--definitely-not-a-flag"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(o.stdout.is_empty());
    assert!(String::from_utf8_lossy(&o.stderr).contains("phoneclip:"));
}

#[test]
fn invalid_option_values_exit_2() {
    let _g = serial();
    for bad in [
        &["--timeout", "0s"][..],
        &["--timeout", "abc"],
        &["--port", "70000"],
        &["--bind", "nope"],
    ] {
        let o = run_simple(bad);
        assert_eq!(o.status.code(), Some(2), "{bad:?}");
    }
}

// ----------------------------------------------------------------- sessions

#[test]
fn timeout_without_upload_exits_3_and_closes_port() {
    let _g = serial();
    let dir = TempDir::new("cli-timeout");
    let clip = recording_clipboard(dir.path(), "");
    let started = Instant::now();
    let mut s = Session::start(dir.path(), &clip, &["--timeout", "1s"]);
    // Port is open while the session lives.
    assert!(!port_closed(s.addr));
    let code = s.wait_exit(Duration::from_secs(3));
    assert_eq!(code, Some(3), "stderr: {}", s.stderr());
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "took {:?}",
        started.elapsed()
    );
    assert!(wait_port_closed(s.addr), "port still accepting after exit");
    assert!(s.stderr().contains("expired"));
    assert!(read_out(dir.path()).is_none());
}

#[test]
fn successful_upload_copies_exits_0_and_closes_port() {
    let _g = serial();
    let dir = TempDir::new("cli-upload");
    let clip = recording_clipboard(dir.path(), "");
    let mut s = Session::start(dir.path(), &clip, &["--timeout", "30s"]);

    // Page is reachable at the printed URL.
    let page = raw_request(
        s.addr,
        &build_request("GET", &s.token_path, &s.host(), &[], b""),
    );
    assert_eq!(page.status, 200, "{}", s.url);

    let png = png_bytes(48, 32);
    let r = s.upload("image/png", &png);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.text(), "Copied to clipboard");

    let code = s.wait_exit(Duration::from_secs(3));
    assert_eq!(code, Some(0), "stderr: {}", s.stderr());
    assert_eq!(read_out(dir.path()).as_deref(), Some(png.as_slice()));
    assert_eq!(
        invocations(dir.path()),
        vec!["--type image/png".to_string()]
    );
    assert!(wait_port_closed(s.addr), "port still accepting after exit");

    let mut rest = String::new();
    while let Ok(l) = s.stdout.recv_timeout(Duration::from_millis(500)) {
        rest.push_str(&l);
        rest.push('\n');
    }
    assert!(rest.contains("Image copied to clipboard."), "{rest}");
}

#[test]
fn jpeg_upload_through_binary_is_converted_to_png() {
    let _g = serial();
    let dir = TempDir::new("cli-jpeg");
    let clip = recording_clipboard(dir.path(), "");
    let mut s = Session::start(dir.path(), &clip, &["--timeout", "30s"]);
    assert_eq!(s.upload("image/jpeg", &jpeg_bytes(30, 20)).status, 200);
    assert_eq!(s.wait_exit(Duration::from_secs(3)), Some(0));
    assert!(read_out(dir.path()).unwrap().starts_with(PNG_MAGIC));
}

#[test]
fn rejected_upload_keeps_session_alive_until_valid_upload() {
    let _g = serial();
    let dir = TempDir::new("cli-retry");
    let clip = recording_clipboard(dir.path(), "");
    let mut s = Session::start(dir.path(), &clip, &["--timeout", "30s"]);
    assert_eq!(s.upload("image/png", b"not an image").status, 415);
    assert_eq!(
        s.wait_exit(Duration::from_millis(400)),
        None,
        "must keep running"
    );
    assert!(read_out(dir.path()).is_none());
    let png = png_bytes(16, 16);
    assert_eq!(s.upload("image/png", &png).status, 200);
    assert_eq!(s.wait_exit(Duration::from_secs(3)), Some(0));
    assert_eq!(read_out(dir.path()).as_deref(), Some(png.as_slice()));
}

#[test]
fn clipboard_failure_keeps_session_alive() {
    let _g = serial();
    let dir = TempDir::new("cli-clipfail");
    let clip = failing_clipboard(dir.path());
    let mut s = Session::start(dir.path(), &clip, &["--timeout", "30s"]);
    assert_eq!(s.upload("image/png", &png_bytes(8, 8)).status, 500);
    assert_eq!(s.wait_exit(Duration::from_millis(400)), None);
}

#[test]
fn second_instance_exits_5_while_first_runs() {
    let _g = serial();
    let dir = TempDir::new("cli-second");
    let clip = recording_clipboard(dir.path(), "");
    let s = Session::start(dir.path(), &clip, &["--timeout", "30s"]);

    let dir2 = TempDir::new("cli-second-b");
    let started = Instant::now();
    let o = command(dir2.path(), &clip, &["--timeout", "5s"])
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(5),
        "stderr: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(String::from_utf8_lossy(&o.stderr).contains("already running"));
    // The first one is unaffected.
    assert!(!port_closed(s.addr));
}

#[test]
fn lock_is_released_after_first_instance_exits() {
    let _g = serial();
    let dir = TempDir::new("cli-relock");
    let clip = recording_clipboard(dir.path(), "");
    let mut a = Session::start(dir.path(), &clip, &["--timeout", "1s"]);
    assert_eq!(a.wait_exit(Duration::from_secs(3)), Some(3));
    let mut b = Session::start(dir.path(), &clip, &["--timeout", "1s"]);
    assert_eq!(b.wait_exit(Duration::from_secs(3)), Some(3));
}

#[test]
fn multi_session_takes_several_uploads_then_exits_0_at_deadline() {
    let _g = serial();
    let dir = TempDir::new("cli-multi");
    let clip = recording_clipboard(dir.path(), "");
    let mut s = Session::start(dir.path(), &clip, &["--timeout", "2s", "--multi"]);
    let a = png_bytes(8, 8);
    let b = png_bytes(9, 9);
    assert_eq!(s.upload("image/png", &a).status, 200);
    assert_eq!(s.upload("image/png", &b).status, 200);
    // Still running after the uploads (multi mode waits for the deadline).
    assert_eq!(s.wait_exit(Duration::from_millis(300)), None);
    assert_eq!(s.wait_exit(Duration::from_secs(4)), Some(0));
    assert_eq!(read_out(dir.path()).as_deref(), Some(b.as_slice()));
    assert_eq!(invocations(dir.path()).len(), 2);
    assert!(s.stdout.try_iter().any(|l| l.contains("2 images copied")));
}

#[test]
fn sigint_cancels_with_exit_code_4_or_signal() {
    // Ctrl+C has no handler in terminal mode, so the process dies by SIGINT
    // (no exit code). Verify at least that it terminates and frees the lock.
    let _g = serial();
    let dir = TempDir::new("cli-sigint");
    let clip = recording_clipboard(dir.path(), "");
    let mut s = Session::start(dir.path(), &clip, &["--timeout", "30s"]);
    // SAFETY: plain kill(2) on our own child.
    unsafe { libc::kill(s.child.id() as i32, libc::SIGINT) };
    let st = s.child.wait().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert!(
        st.code() == Some(4) || st.signal() == Some(libc::SIGINT),
        "{st:?}"
    );
    assert!(wait_port_closed(s.addr));
}
