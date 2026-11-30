//! Integration tests driving `phoneclip::server::spawn` over raw HTTP.

mod common;

use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use common::*;
use phoneclip::clipboard::Clipboard;
use phoneclip::imaging;
use phoneclip::server::{self, Config};
use phoneclip::session::{Event, Session};

const TOKEN: &str = "test-token-0123456789ab";
const MAX_UPLOAD: usize = 200_000;

struct Harness {
    addr: SocketAddr,
    host: String,
    dir: TempDir,
    session: Arc<Session>,
    events: Receiver<Event>,
}

impl Harness {
    fn start(session: Session) -> Self {
        let dir = TempDir::new("server");
        let clip = recording_clipboard(dir.path(), "");
        Self::start_with(session, dir, clip)
    }

    fn start_with(session: Session, dir: TempDir, clipboard: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let host = format!("127.0.0.1:{}", addr.port());
        let cfg = Arc::new(Config {
            host: host.clone(),
            max_upload: MAX_UPLOAD,
            preview: false,
            image: imaging::Options::default(),
            clipboard: Clipboard::new(clipboard),
            max_connections: 16,
        });
        let (tx, events) = mpsc::channel();
        let notify: server::Notify = Arc::new(move |ev| {
            let _ = tx.send(ev);
        });
        let session = Arc::new(session);
        server::spawn(listener, session.clone(), cfg, notify).unwrap();
        Harness {
            addr,
            host,
            dir,
            session,
            events,
        }
    }

    fn single() -> Self {
        Self::start(Session::with_token(
            TOKEN.into(),
            Duration::from_secs(60),
            false,
        ))
    }

    fn page(&self) -> String {
        format!("/s/{TOKEN}/")
    }

    fn upload_path(&self) -> String {
        format!("/s/{TOKEN}/upload")
    }

    fn get(&self, path: &str) -> Response {
        raw_request(self.addr, &build_request("GET", path, &self.host, &[], b""))
    }

    fn upload(&self, ctype: &str, body: &[u8]) -> Response {
        self.upload_with(ctype, &[], body)
    }

    fn upload_with(&self, ctype: &str, extra: &[&str], body: &[u8]) -> Response {
        raw_request(
            self.addr,
            &post_request(&self.upload_path(), &self.host, ctype, extra, body),
        )
    }

    /// Wait for an event satisfying `pred`, skipping others.
    fn wait_event(&self, pred: impl Fn(&Event) -> bool) -> Event {
        loop {
            let ev = self
                .events
                .recv_timeout(Duration::from_secs(5))
                .expect("timed out waiting for event");
            if pred(&ev) {
                return ev;
            }
        }
    }

    fn drain_events(&self) -> Vec<Event> {
        self.events.try_iter().collect()
    }

    fn clipboard_out(&self) -> Option<Vec<u8>> {
        read_out(self.dir.path())
    }

    fn clipboard_calls(&self) -> Vec<String> {
        invocations(self.dir.path())
    }
}

// ---------------------------------------------------------------- GET routes

#[test]
fn page_with_valid_token_has_security_headers_and_emits_page_opened() {
    let h = Harness::single();
    let r = h.get(&h.page());
    assert_eq!(r.status, 200);
    assert!(r.header("content-type").unwrap().starts_with("text/html"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_eq!(r.header("referrer-policy"), Some("no-referrer"));
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(r.header("x-frame-options"), Some("DENY"));
    let csp = r.header("content-security-policy").unwrap();
    assert!(csp.contains("default-src 'none'"), "{csp}");
    assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    assert_eq!(r.header("connection"), Some("close"));
    assert_eq!(
        r.header("content-length")
            .unwrap()
            .parse::<usize>()
            .unwrap(),
        r.body.len()
    );
    // Template placeholders must all be substituted.
    let body = r.text();
    assert!(!body.contains("{{"), "unreplaced placeholder in page");
    assert!(
        body.contains(&MAX_UPLOAD.to_string()),
        "max upload not injected"
    );
    assert_eq!(h.wait_event(|e| *e == Event::PageOpened), Event::PageOpened);
}

#[test]
fn static_assets_are_served_with_right_types() {
    let h = Harness::single();
    let css = h.get(&format!("/s/{TOKEN}/styles.css"));
    assert_eq!(css.status, 200);
    assert!(css.header("content-type").unwrap().starts_with("text/css"));
    assert!(!css.body.is_empty());
    let js = h.get(&format!("/s/{TOKEN}/capture.js"));
    assert_eq!(js.status, 200);
    assert!(
        js.header("content-type")
            .unwrap()
            .starts_with("text/javascript")
    );
    assert!(!js.body.is_empty());
    // Assets do not count as opening the page.
    assert!(h.drain_events().is_empty());
}

#[test]
fn wrong_or_missing_token_is_404_and_identical() {
    let h = Harness::single();
    let wrong = h.get("/s/not-the-token/");
    let prefix = h.get(&format!("/s/{}/", &TOKEN[..TOKEN.len() - 1]));
    let longer = h.get(&format!("/s/{TOKEN}x/"));
    let root = h.get("/");
    let bare = h.get("/s/");
    for r in [&wrong, &prefix, &longer, &root, &bare] {
        assert_eq!(r.status, 404, "{r:?}");
    }
    assert_eq!(wrong.body, root.body);
    assert!(
        h.drain_events().is_empty(),
        "wrong token must not emit events"
    );
}

#[test]
fn wrong_token_upload_is_404_and_clipboard_untouched() {
    let h = Harness::single();
    let r = raw_request(
        h.addr,
        &post_request("/s/bad/upload", &h.host, "image/png", &[], &png_bytes(8, 8)),
    );
    assert_eq!(r.status, 404);
    assert!(h.clipboard_out().is_none());
}

#[test]
fn missing_trailing_slash_redirects() {
    let h = Harness::single();
    let r = h.get(&format!("/s/{TOKEN}"));
    assert_eq!(r.status, 301);
    assert_eq!(r.header("location"), Some(h.page().as_str()));
    assert!(r.body.is_empty());
}

#[test]
fn query_string_is_ignored_for_routing() {
    let h = Harness::single();
    assert_eq!(h.get(&format!("/s/{TOKEN}/?x=1")).status, 200);
}

#[test]
fn unknown_resource_is_404_and_get_upload_is_405() {
    let h = Harness::single();
    assert_eq!(h.get(&format!("/s/{TOKEN}/nope")).status, 404);
    let r = h.get(&h.upload_path());
    assert_eq!(r.status, 405);
    assert_eq!(r.header("allow"), Some("POST"));
}

#[test]
fn malformed_request_line_is_400() {
    let h = Harness::single();
    let r = raw_request(h.addr, b"GARBAGE\r\n\r\n");
    assert_eq!(r.status, 400);
    let r = raw_request(h.addr, b"GET /s/x/ HTTP/2.0\r\nHost: a\r\n\r\n");
    assert_eq!(r.status, 400);
}

#[test]
fn very_large_head_is_431() {
    let h = Harness::single();
    let big = format!("X-Pad: {}", "a".repeat(64_000));
    let r = raw_request(
        h.addr,
        &build_request("GET", &h.page(), &h.host, &[&big], b""),
    );
    assert_eq!(r.status, 431);
}

/// KNOWN BUG (src/server.rs:139-142): the terminator search runs before the
/// MAX_HEAD check, so a complete head up to ~MAX_HEAD + 4095 bytes (whatever
/// the final 4 KiB read delivers) is accepted instead of answered with 431.
#[test]
fn head_just_over_16k_is_431() {
    let h = Harness::single();
    let big = format!("X-Pad: {}", "a".repeat(17_000));
    let r = raw_request(
        h.addr,
        &build_request("GET", &h.page(), &h.host, &[&big], b""),
    );
    assert_eq!(r.status, 431, "head > 16 KiB was accepted");
}

// ------------------------------------------------------------ host / origin

#[test]
fn host_mismatch_is_421() {
    let h = Harness::single();
    let r = raw_request(
        h.addr,
        &build_request("GET", &h.page(), "evil.example:80", &[], b""),
    );
    assert_eq!(r.status, 421);
    // Same host name but wrong port is also a mismatch.
    let r = raw_request(
        h.addr,
        &build_request("GET", &h.page(), "127.0.0.1:1", &[], b""),
    );
    assert_eq!(r.status, 421);
    // Missing Host header entirely.
    let r = raw_request(
        h.addr,
        format!("GET {} HTTP/1.1\r\n\r\n", h.page()).as_bytes(),
    );
    assert_eq!(r.status, 421);
    assert!(h.drain_events().is_empty());
}

#[test]
fn host_mismatch_on_upload_does_not_touch_clipboard() {
    let h = Harness::single();
    let req = post_request(
        &h.upload_path(),
        "evil.example",
        "image/png",
        &[],
        &png_bytes(8, 8),
    );
    assert_eq!(raw_request(h.addr, &req).status, 421);
    assert!(h.clipboard_out().is_none());
}

#[test]
fn cross_origin_upload_is_403() {
    let h = Harness::single();
    let png = png_bytes(8, 8);
    let r = h.upload_with("image/png", &["Origin: http://evil.example"], &png);
    assert_eq!(r.status, 403);
    // Right host but https scheme is not the advertised origin either.
    let https = format!("Origin: https://{}", h.host);
    assert_eq!(h.upload_with("image/png", &[&https], &png).status, 403);
    assert!(h.clipboard_out().is_none());
    assert!(!h.session.is_consumed());
}

#[test]
fn same_origin_upload_is_accepted() {
    let h = Harness::single();
    let origin = format!("Origin: http://{}", h.host);
    let r = h.upload_with(
        "image/png",
        &[&origin, "Sec-Fetch-Site: same-origin"],
        &png_bytes(8, 8),
    );
    assert_eq!(r.status, 200, "{}", r.text());
}

#[test]
fn sec_fetch_site_cross_site_is_403() {
    let h = Harness::single();
    let png = png_bytes(8, 8);
    for v in ["cross-site", "same-site"] {
        let hdr = format!("Sec-Fetch-Site: {v}");
        assert_eq!(h.upload_with("image/png", &[&hdr], &png).status, 403, "{v}");
    }
    assert!(h.clipboard_out().is_none());
    // "none" (user-initiated) is allowed.
    assert_eq!(
        h.upload_with("image/png", &["Sec-Fetch-Site: none"], &png)
            .status,
        200
    );
}

// ------------------------------------------------------------------ uploads

#[test]
fn png_upload_reaches_clipboard_unchanged_and_session_is_single_use() {
    let h = Harness::single();
    let png = png_bytes(32, 24);
    let r = h.upload("image/png", &png);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.text(), "Copied to clipboard");

    assert_eq!(h.clipboard_out().as_deref(), Some(png.as_slice()));
    assert_eq!(h.clipboard_calls(), vec!["--type image/png".to_string()]);
    assert_eq!(
        h.wait_event(|e| matches!(e, Event::UploadStarted)),
        Event::UploadStarted
    );
    assert_eq!(
        h.wait_event(|e| matches!(e, Event::Copied { .. })),
        Event::Copied {
            mime: "image/png",
            bytes: png.len()
        }
    );

    // Second upload and page view: session has ended.
    assert_eq!(h.upload("image/png", &png).status, 410);
    assert_eq!(h.get(&h.page()).status, 410);
    assert_eq!(
        h.clipboard_calls().len(),
        1,
        "second upload must not reach clipboard"
    );
    // Assets stay available (they carry no secrets).
    assert_eq!(h.get(&format!("/s/{TOKEN}/styles.css")).status, 200);
}

#[test]
fn jpeg_upload_is_converted_to_png() {
    let h = Harness::single();
    let jpg = jpeg_bytes(40, 30);
    assert_eq!(&jpg[..2], b"\xff\xd8");
    let r = h.upload("image/jpeg", &jpg);
    assert_eq!(r.status, 200, "{}", r.text());
    let out = h.clipboard_out().expect("clipboard received data");
    assert!(out.starts_with(PNG_MAGIC), "clipboard data is not PNG");
    let decoded = image::load_from_memory(&out).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (40, 30));
    assert_eq!(h.clipboard_calls(), vec!["--type image/png".to_string()]);
    assert!(matches!(
        h.wait_event(|e| matches!(e, Event::Copied { .. })),
        Event::Copied {
            mime: "image/png",
            ..
        }
    ));
}

#[test]
fn declared_content_type_is_not_trusted_for_valid_image() {
    // The server sniffs content; a PNG labelled octet-stream is still a PNG.
    let h = Harness::single();
    let png = png_bytes(8, 8);
    assert_eq!(h.upload("application/octet-stream", &png).status, 200);
    assert_eq!(h.clipboard_out().as_deref(), Some(png.as_slice()));
}

#[test]
fn expect_100_continue_is_honoured() {
    let h = Harness::single();
    let png = png_bytes(8, 8);
    let req = post_request(
        &h.upload_path(),
        &h.host,
        "image/png",
        &["Expect: 100-continue"],
        &png,
    );
    let r = raw_request(h.addr, &req);
    // The helper parses the first response, the interim 100; the final 200
    // follows it in the remaining bytes.
    assert_eq!(r.status, 100, "{r:?}");
    assert!(r.text().starts_with("HTTP/1.1 200"), "{}", r.text());
    assert_eq!(h.clipboard_out().as_deref(), Some(png.as_slice()));
}

#[test]
fn oversized_content_length_is_413_without_reading_body() {
    let h = Harness::single();
    let req = build_request(
        "POST",
        &h.upload_path(),
        &h.host,
        &[
            "Content-Type: image/png",
            &format!("Content-Length: {}", MAX_UPLOAD + 1),
        ],
        b"",
    );
    let r = raw_request(h.addr, &req);
    assert_eq!(r.status, 413);
    assert!(h.clipboard_out().is_none());
    assert!(h.clipboard_calls().is_empty());
    assert!(
        h.wait_event(|e| matches!(e, Event::UploadFailed(_))) != Event::PageOpened,
        "413 reports a failure event"
    );
    assert!(!h.session.is_consumed());
}

#[test]
fn oversized_body_actually_sent_is_413() {
    let h = Harness::single();
    let body = vec![0u8; MAX_UPLOAD + 1024];
    let r = h.upload("image/png", &body);
    assert_eq!(r.status, 413);
    assert!(h.clipboard_out().is_none());
}

#[test]
fn upload_exactly_at_limit_is_not_413() {
    // A body of exactly max_upload bytes passes the size check (and then
    // fails image validation, not the limit).
    let h = Harness::single();
    let r = h.upload("image/png", &vec![b'x'; MAX_UPLOAD]);
    assert_eq!(r.status, 415, "{}", r.text());
}

#[test]
fn missing_content_length_is_411() {
    let h = Harness::single();
    let req = build_request(
        "POST",
        &h.upload_path(),
        &h.host,
        &["Content-Type: image/png"],
        b"",
    );
    let r = raw_request(h.addr, &req);
    assert_eq!(r.status, 411);
    assert!(h.clipboard_out().is_none());
}

#[test]
fn chunked_transfer_encoding_is_411() {
    let h = Harness::single();
    let png = png_bytes(8, 8);
    let mut body = format!("{:x}\r\n", png.len()).into_bytes();
    body.extend_from_slice(&png);
    body.extend_from_slice(b"\r\n0\r\n\r\n");
    let req = build_request(
        "POST",
        &h.upload_path(),
        &h.host,
        &["Content-Type: image/png", "Transfer-Encoding: chunked"],
        &body,
    );
    assert_eq!(raw_request(h.addr, &req).status, 411);
    assert!(h.clipboard_out().is_none());
    assert!(!h.session.is_consumed());
}

#[test]
fn bad_content_length_values_are_400() {
    let h = Harness::single();
    for cl in [
        "Content-Length: abc",
        "Content-Length: -5",
        "Content-Length: 0",
    ] {
        let req = build_request("POST", &h.upload_path(), &h.host, &[cl], b"");
        assert_eq!(raw_request(h.addr, &req).status, 400, "{cl}");
    }
    let dup = build_request(
        "POST",
        &h.upload_path(),
        &h.host,
        &["Content-Length: 3", "Content-Length: 3"],
        b"abc",
    );
    assert_eq!(raw_request(h.addr, &dup).status, 400);
    assert!(h.clipboard_out().is_none());
}

#[test]
fn non_image_bodies_are_415_even_when_labelled_png() {
    let h = Harness::single();
    for body in [
        &b"<html><script>alert(1)</script></html>"[..],
        &b"just some plain text"[..],
        &b"GIF89a\x01\x00\x01\x00"[..],
    ] {
        let r = h.upload("image/png", body);
        assert_eq!(r.status, 415, "{}", r.text());
    }
    assert!(h.clipboard_out().is_none());
    assert!(!h.session.is_consumed());
}

#[test]
fn truncated_png_is_422_and_session_stays_usable() {
    let h = Harness::single();
    let png = png_bytes(64, 64);
    let r = h.upload("image/png", &png[..png.len() / 2]);
    assert_eq!(r.status, 422, "{}", r.text());
    assert!(h.clipboard_out().is_none());
    assert!(matches!(
        h.wait_event(|e| matches!(e, Event::UploadFailed(_))),
        Event::UploadFailed(_)
    ));
    assert!(!h.session.is_consumed());
    assert!(!h.session.upload_in_progress());

    let r = h.upload("image/png", &png);
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(h.clipboard_out().as_deref(), Some(png.as_slice()));
}

#[test]
fn truncated_jpeg_is_rejected_and_session_stays_usable() {
    let h = Harness::single();
    let jpg = jpeg_bytes(64, 64);
    let r = h.upload("image/jpeg", &jpg[..jpg.len() / 3]);
    assert!(r.status == 422, "{} {}", r.status, r.text());
    assert!(h.clipboard_out().is_none());
    assert_eq!(h.upload("image/jpeg", &jpg).status, 200);
}

#[test]
fn client_disconnecting_mid_body_releases_the_claim() {
    use std::io::Write;
    let h = Harness::single();
    let png = png_bytes(8, 8);
    {
        let mut s = std::net::TcpStream::connect(h.addr).unwrap();
        let head = build_request(
            "POST",
            &h.upload_path(),
            &h.host,
            &[
                "Content-Type: image/png",
                &format!("Content-Length: {}", png.len()),
            ],
            b"",
        );
        s.write_all(&head).unwrap();
        s.write_all(&png[..png.len() / 2]).unwrap();
    } // dropped: connection closes with the body incomplete
    h.wait_event(|e| matches!(e, Event::UploadFailed(m) if m == "upload interrupted"));
    assert!(!h.session.upload_in_progress());
    assert_eq!(h.upload("image/png", &png).status, 200);
}

#[test]
fn concurrent_uploads_to_single_use_session_yield_exactly_one_success() {
    const N: usize = 6; // = per-peer connection cap (all from 127.0.0.1)
    // Slow clipboard widens the window in which the others see Busy.
    let dir = TempDir::new("race");
    let clip = recording_clipboard(dir.path(), "sleep 0.3");
    let h = Harness::start_with(
        Session::with_token(TOKEN.into(), Duration::from_secs(60), false),
        dir,
        clip,
    );
    let (addr, upload_req) = (
        h.addr,
        post_request(
            &h.upload_path(),
            &h.host,
            "image/png",
            &[],
            &png_bytes(16, 16),
        ),
    );
    let png = png_bytes(16, 16);
    let barrier = Arc::new(Barrier::new(N));
    let handles: Vec<_> = (0..N)
        .map(|_| {
            let (req, barrier) = (upload_req.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                raw_request(addr, &req).status
            })
        })
        .collect();
    let statuses: Vec<u16> = handles.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(
        statuses.iter().filter(|s| **s == 200).count(),
        1,
        "{statuses:?}"
    );
    assert!(
        statuses
            .iter()
            .filter(|s| **s != 200)
            .all(|s| *s == 409 || *s == 410),
        "{statuses:?}"
    );
    assert_eq!(
        h.clipboard_calls().len(),
        1,
        "clipboard must be invoked once"
    );
    assert_eq!(h.clipboard_out().as_deref(), Some(png.as_slice()));
    let copied = h
        .drain_events()
        .into_iter()
        .filter(|e| matches!(e, Event::Copied { .. }))
        .count();
    assert_eq!(copied, 1);
}

#[test]
fn expired_session_rejects_upload_and_page_with_410() {
    let h = Harness::start(Session::with_token(TOKEN.into(), Duration::ZERO, false));
    assert_eq!(h.upload("image/png", &png_bytes(8, 8)).status, 410);
    assert_eq!(h.get(&h.page()).status, 410);
    assert!(h.clipboard_out().is_none());
    assert!(h.clipboard_calls().is_empty());
}

#[test]
fn session_expiring_after_start_rejects_late_upload() {
    let h = Harness::start(Session::with_token(
        TOKEN.into(),
        Duration::from_millis(400),
        false,
    ));
    assert_eq!(h.get(&h.page()).status, 200);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(h.upload("image/png", &png_bytes(8, 8)).status, 410);
    assert!(h.clipboard_calls().is_empty());
}

#[test]
fn clipboard_failure_is_500_and_session_is_not_consumed() {
    let dir = TempDir::new("clipfail");
    let clip = failing_clipboard(dir.path());
    let h = Harness::start_with(
        Session::with_token(TOKEN.into(), Duration::from_secs(60), false),
        dir,
        clip,
    );
    let r = h.upload("image/png", &png_bytes(8, 8));
    assert_eq!(r.status, 500);
    assert!(
        !r.text().contains(h.dir.path().to_str().unwrap()),
        "no path leak"
    );
    assert!(!h.session.is_consumed());
    assert!(!h.session.upload_in_progress());
    h.wait_event(|e| matches!(e, Event::UploadFailed(m) if m == "clipboard error"));
    assert!(
        h.drain_events()
            .iter()
            .all(|e| !matches!(e, Event::Copied { .. }))
    );
    // Page still available for retry.
    assert_eq!(h.get(&h.page()).status, 200);
}

#[test]
fn missing_clipboard_program_is_500() {
    let dir = TempDir::new("noclip");
    let missing = dir.join("does-not-exist");
    let h = Harness::start_with(
        Session::with_token(TOKEN.into(), Duration::from_secs(60), false),
        dir,
        missing,
    );
    assert_eq!(h.upload("image/png", &png_bytes(8, 8)).status, 500);
    assert!(!h.session.is_consumed());
}

#[test]
fn multi_session_accepts_several_uploads() {
    let h = Harness::start(Session::with_token(
        TOKEN.into(),
        Duration::from_secs(60),
        true,
    ));
    let a = png_bytes(8, 8);
    let b = png_bytes(12, 9);
    assert_eq!(h.upload("image/png", &a).status, 200);
    assert_eq!(h.clipboard_out().as_deref(), Some(a.as_slice()));
    assert_eq!(h.upload("image/png", &b).status, 200);
    assert_eq!(h.clipboard_out().as_deref(), Some(b.as_slice()));
    assert_eq!(h.clipboard_calls().len(), 2);
    assert!(!h.session.is_consumed());
    assert_eq!(h.get(&h.page()).status, 200);
    let copied = h
        .drain_events()
        .into_iter()
        .filter(|e| matches!(e, Event::Copied { .. }))
        .count();
    assert_eq!(copied, 2);
}

#[test]
fn max_connections_limit_does_not_wedge_server() {
    // Fill the server with idle connections beyond the limit, then check it
    // still serves once they are closed.
    let h = Harness::single();
    let idle: Vec<_> = (0..40)
        .map(|_| std::net::TcpStream::connect(h.addr).unwrap())
        .collect();
    drop(idle);
    let mut ok = false;
    for _ in 0..50 {
        if h.get(&h.page()).status == 200 {
            ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ok, "server did not recover after connection flood");
}

#[test]
fn per_peer_connection_cap_drops_extra_connections() {
    use std::io::Read;
    let h = Harness::single();
    // Six idle connections from one address hold every per-peer slot...
    let idle: Vec<_> = (0..6)
        .map(|_| std::net::TcpStream::connect(h.addr).unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(100));
    // ...so a seventh is closed straight after accept without a response.
    let mut extra = std::net::TcpStream::connect(h.addr).unwrap();
    extra
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut buf = [0u8; 16];
    let n = extra.read(&mut buf).unwrap_or(0);
    assert_eq!(n, 0, "extra connection should be closed, not served");
    // Freeing the slots restores service.
    drop(idle);
    let mut ok = false;
    for _ in 0..50 {
        if h.get(&h.page()).status == 200 {
            ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ok);
}
