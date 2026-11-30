//! Minimal HTTP/1.1 server on `std::net`.
//!
//! Only four routes exist, each request gets its own short-lived thread and
//! connection (`Connection: close`), and every limit (header size, body size,
//! timeouts, concurrent connections) is explicit. Writing this by hand keeps
//! the binary small and avoids pulling an async runtime into a program that
//! serves a handful of requests in its lifetime.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::clipboard::Clipboard;
use crate::imaging::{self, ImageError};
use crate::session::{ClaimError, Event, Session};
use crate::vlog;

const INDEX_HTML: &str = include_str!("../web/index.html");
const STYLES_CSS: &str = include_str!("../web/styles.css");
const CAPTURE_JS: &str = include_str!("../web/capture.js");

const MAX_HEAD: usize = 16 * 1024;
/// Total time allowed for the request line and headers (a deadline, not a
/// per-read timeout, so a byte-at-a-time slowloris cannot hold a slot).
const HEAD_DEADLINE: Duration = Duration::from_secs(10);
/// Max silence between body packets.
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
/// Total time allowed for an upload body (25 MB needs ~170 KB/s).
const BODY_DEADLINE: Duration = Duration::from_secs(150);
/// Concurrent connections from one peer address. Browsers open up to 6.
const MAX_PER_PEER: usize = 6;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const LINGER: Duration = Duration::from_secs(2);

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; \
                   connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub type Notify = Arc<dyn Fn(Event) + Send + Sync>;

pub struct Config {
    /// `host:port` the QR code advertises. Requests with any other `Host`
    /// are refused (DNS-rebinding guard) and it defines the allowed Origin.
    pub host: String,
    pub max_upload: usize,
    pub preview: bool,
    pub image: imaging::Options,
    pub clipboard: Clipboard,
    pub max_connections: usize,
}

pub fn session_path(token: &str) -> String {
    format!("/s/{token}/")
}

/// Run the accept loop on a background thread.
pub fn spawn(
    listener: TcpListener,
    session: Arc<Session>,
    cfg: Arc<Config>,
    notify: Notify,
) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("http".into())
        .spawn(move || {
            let active = Arc::new(AtomicUsize::new(0));
            let peers: Arc<Mutex<HashMap<IpAddr, usize>>> = Arc::default();
            for conn in listener.incoming() {
                let stream = match conn {
                    Ok(s) => s,
                    Err(e) if is_transient(&e) => {
                        vlog!("accept: {e}");
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    Err(e) => {
                        notify(Event::Fatal(format!("server stopped: {e}")));
                        return;
                    }
                };
                let Some(guard) = Slot::acquire(&stream, &active, &peers, cfg.max_connections)
                else {
                    vlog!("connection limit reached, dropping one");
                    continue;
                };
                let (session, cfg, notify) = (session.clone(), cfg.clone(), notify.clone());
                // The slot guard moves into the thread; if spawning fails the
                // closure (and guard) is dropped here, releasing the slot.
                let spawned = std::thread::Builder::new()
                    .name("conn".into())
                    .spawn(move || {
                        let _guard = guard;
                        if let Err(e) = handle(stream, &session, &cfg, &notify) {
                            vlog!("connection error: {e}");
                        }
                    });
                if let Err(e) = spawned {
                    vlog!("cannot spawn connection thread: {e}");
                }
            }
        })
}

/// One connection slot: counts against the global and per-peer limits
/// until dropped.
struct Slot {
    active: Arc<AtomicUsize>,
    peers: Arc<Mutex<HashMap<IpAddr, usize>>>,
    peer: Option<IpAddr>,
}

impl Slot {
    fn acquire(
        stream: &TcpStream,
        active: &Arc<AtomicUsize>,
        peers: &Arc<Mutex<HashMap<IpAddr, usize>>>,
        max: usize,
    ) -> Option<Slot> {
        if active.fetch_add(1, Ordering::AcqRel) >= max {
            active.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        let slot = Slot {
            active: active.clone(),
            peers: peers.clone(),
            peer: None,
        };
        let ip = stream.peer_addr().ok()?.ip();
        let mut map = peers.lock().unwrap_or_else(|e| e.into_inner());
        let n = map.entry(ip).or_insert(0);
        if *n >= MAX_PER_PEER {
            return None; // `slot` drops and releases the global count
        }
        *n += 1;
        drop(map);
        let mut slot = slot;
        slot.peer = Some(ip);
        Some(slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
        if let Some(ip) = self.peer {
            let mut map = self.peers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(n) = map.get_mut(&ip) {
                *n -= 1;
                if *n == 0 {
                    map.remove(&ip);
                }
            }
        }
    }
}

fn is_transient(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
    ) || matches!(
        e.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    )
}

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    /// Body bytes that arrived together with the head.
    leftover: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

enum HeadError {
    Io(io::Error),
    TooLarge,
    Bad,
}

fn read_head(s: &mut TcpStream) -> Result<Request, HeadError> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let deadline = Instant::now() + HEAD_DEADLINE;
    let end = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(HeadError::Io(io::ErrorKind::TimedOut.into()));
        }
        s.set_read_timeout(Some(left)).map_err(HeadError::Io)?;
        let n = s.read(&mut chunk).map_err(HeadError::Io)?;
        if n == 0 {
            return Err(HeadError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
        let scan_from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf[scan_from..].windows(4).position(|w| w == b"\r\n\r\n") {
            if scan_from + p + 4 > MAX_HEAD {
                return Err(HeadError::TooLarge);
            }
            break scan_from + p;
        }
        if buf.len() > MAX_HEAD {
            return Err(HeadError::TooLarge);
        }
    };
    let head = std::str::from_utf8(&buf[..end]).map_err(|_| HeadError::Bad)?;
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().ok_or(HeadError::Bad)?.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HeadError::Bad);
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(HeadError::Bad);
    }
    let mut headers = Vec::new();
    for line in lines {
        if line.starts_with([' ', '\t']) {
            return Err(HeadError::Bad); // obsolete line folding
        }
        let (n, v) = line.split_once(':').ok_or(HeadError::Bad)?;
        headers.push((n.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    let path = target.split(['?', '#']).next().unwrap_or("/").to_string();
    Ok(Request {
        method: method.to_string(),
        path,
        headers,
        leftover: buf[end + 4..].to_vec(),
    })
}

fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        301 => "Moved Permanently",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        421 => "Misdirected Request",
        422 => "Unprocessable Content",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    }
}

fn respond(
    s: &mut TcpStream,
    status: u16,
    ctype: &str,
    body: &[u8],
    extra: &str,
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\nCross-Origin-Resource-Policy: same-origin\r\n\
         Content-Security-Policy: {CSP}\r\nConnection: close\r\n{extra}\r\n",
        reason(status),
        body.len()
    );
    s.write_all(head.as_bytes())?;
    s.write_all(body)?;
    s.flush()
}

fn text(s: &mut TcpStream, status: u16, msg: &str) -> io::Result<()> {
    respond(s, status, "text/plain; charset=utf-8", msg.as_bytes(), "")
}

/// Close our side but keep reading briefly, so a client still sending a body
/// we rejected receives our response instead of a TCP reset.
fn linger_close(s: &mut TcpStream) {
    let _ = s.shutdown(Shutdown::Write);
    let _ = s.set_read_timeout(Some(Duration::from_millis(250)));
    let start = Instant::now();
    let mut sink = [0u8; 16 * 1024];
    while start.elapsed() < LINGER {
        match s.read(&mut sink) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
}

fn handle(mut s: TcpStream, session: &Session, cfg: &Config, notify: &Notify) -> io::Result<()> {
    s.set_write_timeout(Some(WRITE_TIMEOUT))?;
    s.set_nodelay(true)?;

    let req = match read_head(&mut s) {
        Ok(r) => r,
        Err(HeadError::Io(e)) => return Err(e),
        Err(HeadError::TooLarge) => {
            text(&mut s, 431, "Request headers too large")?;
            linger_close(&mut s);
            return Ok(());
        }
        Err(HeadError::Bad) => {
            text(&mut s, 400, "Bad request")?;
            linger_close(&mut s);
            return Ok(());
        }
    };

    if !req
        .header("host")
        .is_some_and(|h| h.eq_ignore_ascii_case(&cfg.host))
    {
        text(&mut s, 421, "Wrong host")?;
        linger_close(&mut s);
        return Ok(());
    }

    // /s/<token>[/<resource>]
    let rest = req.path.strip_prefix("/s/");
    let (token, resource) = match rest.map(|r| r.split_once('/').unwrap_or((r, ""))) {
        Some((t, res)) if session.check_token(t) => (t, res),
        _ => {
            // Unknown path and wrong token look identical.
            text(&mut s, 404, "Not found")?;
            linger_close(&mut s);
            return Ok(());
        }
    };
    let trailing_slash = req.path.len() > 3 + token.len();

    match (req.method.as_str(), resource) {
        ("GET", "") if !trailing_slash => {
            let loc = format!("Location: {}\r\n", session_path(token));
            respond(&mut s, 301, "text/plain", b"", &loc)?;
        }
        ("GET", "") => {
            if session.is_expired(Instant::now()) || session.is_consumed() {
                text(
                    &mut s,
                    410,
                    "This capture session has ended. Start a new one on your computer.",
                )?;
            } else {
                vlog!("capture page requested");
                notify(Event::PageOpened);
                let html = INDEX_HTML
                    .replace("{{PREVIEW}}", if cfg.preview { "1" } else { "0" })
                    .replace("{{MULTI}}", if session.multi() { "1" } else { "0" })
                    .replace("{{MAX_BYTES}}", &cfg.max_upload.to_string());
                respond(&mut s, 200, "text/html; charset=utf-8", html.as_bytes(), "")?;
            }
        }
        ("GET", "styles.css") => respond(
            &mut s,
            200,
            "text/css; charset=utf-8",
            STYLES_CSS.as_bytes(),
            "",
        )?,
        ("GET", "capture.js") => respond(
            &mut s,
            200,
            "text/javascript; charset=utf-8",
            CAPTURE_JS.as_bytes(),
            "",
        )?,
        ("POST", "upload") => return upload(s, req, session, cfg, notify),
        (_, "upload") => {
            respond(
                &mut s,
                405,
                "text/plain",
                b"Method not allowed",
                "Allow: POST\r\n",
            )?;
            linger_close(&mut s);
        }
        _ => {
            text(&mut s, 404, "Not found")?;
            linger_close(&mut s);
        }
    }
    Ok(())
}

fn reject(s: &mut TcpStream, status: u16, msg: &str) -> io::Result<()> {
    text(s, status, msg)?;
    linger_close(s);
    Ok(())
}

fn upload(
    mut s: TcpStream,
    req: Request,
    session: &Session,
    cfg: &Config,
    notify: &Notify,
) -> io::Result<()> {
    // CSRF / cross-site guard. The token already makes the URL unguessable;
    // this rejects any browser-initiated request from another origin.
    if let Some(origin) = req.header("origin")
        && !origin.eq_ignore_ascii_case(&format!("http://{}", cfg.host))
    {
        return reject(&mut s, 403, "Cross-origin upload refused");
    }
    if req
        .header("sec-fetch-site")
        .is_some_and(|v| v != "same-origin" && v != "none")
    {
        return reject(&mut s, 403, "Cross-site upload refused");
    }
    if req.header("transfer-encoding").is_some() {
        return reject(&mut s, 411, "Chunked uploads are not supported");
    }
    let lengths: Vec<&str> = req
        .headers
        .iter()
        .filter(|(n, _)| n == "content-length")
        .map(|(_, v)| v.as_str())
        .collect();
    let len: usize = match lengths.as_slice() {
        [one] => match one.parse() {
            Ok(n) => n,
            Err(_) => return reject(&mut s, 400, "Invalid Content-Length"),
        },
        [] => return reject(&mut s, 411, "Content-Length required"),
        _ => return reject(&mut s, 400, "Duplicate Content-Length"),
    };
    if len == 0 {
        return reject(&mut s, 400, "Empty upload");
    }
    if len > cfg.max_upload {
        let msg = format!(
            "Image is too large ({:.1} MB, limit {} MB)",
            len as f64 / 1e6,
            cfg.max_upload / 1_000_000
        );
        notify(Event::UploadFailed("image too large".into()));
        return reject(&mut s, 413, &msg);
    }

    let claim = match session.try_claim() {
        Ok(c) => c,
        Err(ClaimError::Busy) => return reject(&mut s, 409, "Another upload is in progress"),
        Err(ClaimError::Consumed | ClaimError::Expired) => {
            return reject(
                &mut s,
                410,
                "This capture session has ended. Start a new one on your computer.",
            );
        }
    };
    notify(Event::UploadStarted);
    let started = Instant::now();

    if req
        .header("expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        s.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }

    // One allocation of exactly the declared size.
    let mut body = Vec::with_capacity(len);
    body.extend_from_slice(&req.leftover[..req.leftover.len().min(len)]);
    drop(req);
    if let Err(e) = read_body(&mut s, &mut body, len) {
        drop(claim);
        notify(Event::UploadFailed("upload interrupted".into()));
        let _ = text(&mut s, 400, "Upload interrupted");
        return Err(e);
    }
    vlog!("received {} bytes in {:?}", len, started.elapsed());

    let t = Instant::now();
    let img = match imaging::process(body, &cfg.image) {
        Ok(img) => img,
        Err(e) => {
            let status = match e {
                ImageError::Unsupported(_) => 415,
                ImageError::TooLarge { .. } => 413,
                ImageError::Malformed => 422,
            };
            vlog!("rejected upload: {e}");
            drop(claim); // allow a retry
            notify(Event::UploadFailed(e.to_string()));
            return text(&mut s, status, &capitalize(&e.to_string()));
        }
    };
    vlog!(
        "validated {}x{} {} ({}) in {:?}",
        img.width,
        img.height,
        img.mime,
        if img.converted {
            "converted"
        } else {
            "unchanged"
        },
        t.elapsed()
    );

    let t = Instant::now();
    let bytes = match cfg.clipboard.copy_with(img.mime, |w| img.write_to(w)) {
        Ok(n) => n as usize,
        Err(e) => {
            vlog!("clipboard error: {e}");
            drop(claim);
            notify(Event::UploadFailed("clipboard error".into()));
            return text(
                &mut s,
                500,
                "The desktop could not copy the image to the clipboard",
            );
        }
    };
    vlog!("clipboard copy ({bytes} bytes) took {:?}", t.elapsed());
    claim.commit();

    // Deliver the response before telling the front-end, which may exit.
    let res = text(&mut s, 200, "Copied to clipboard");
    let _ = s.shutdown(Shutdown::Write);
    notify(Event::Copied {
        mime: img.mime,
        bytes,
    });
    res
}

/// Fill `body` to `len` bytes, bounded by both an idle and a total deadline
/// (so a token holder trickling bytes cannot keep the session busy).
fn read_body(s: &mut TcpStream, body: &mut Vec<u8>, len: usize) -> io::Result<()> {
    let deadline = Instant::now() + BODY_DEADLINE;
    let mut chunk = vec![0u8; 64 * 1024];
    while body.len() < len {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        s.set_read_timeout(Some(left.min(BODY_IDLE_TIMEOUT)))?;
        let want = (len - body.len()).min(chunk.len());
        match s.read(&mut chunk[..want]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}
