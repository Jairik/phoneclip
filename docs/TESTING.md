# Testing

## Automated

```bash
cargo test                          # unit + integration tests
cargo clippy --all-targets -- -D warnings
cargo fmt --check
make test                           # all three
```

The Rust toolchain has no separate race-detector flag the way `go test -race` does.
Safe Rust rules out data races at compile time. The concurrency-sensitive paths are
tested directly instead: racing upload claims (`session::tests::concurrent_claims_have_one_winner`)
and racing HTTP uploads (`tests/server.rs`).

| Area | Where |
|---|---|
| Token generation, entropy, constant-time compare | `src/session.rs` |
| Expiry, single-use, retry after failure, multi mode, grace period | `src/session.rs` |
| HTTP auth (wrong token = 404), Host/Origin/Sec-Fetch-Site checks | `tests/server.rs` |
| Oversized, chunked, missing/duplicate Content-Length, 100-continue | `tests/server.rs` |
| Content sniffing, wrong MIME, truncated/corrupt PNG/JPEG, HEIC, decompression bombs | `src/imaging.rs`, `tests/server.rs` |
| EXIF orientation, JPEG→PNG, pass-through, resize | `src/imaging.rs` |
| Concurrent uploads (exactly one wins) | `src/session.rs`, `tests/server.rs` |
| Interface selection (default route, Tailscale, docker, down, explicit) | `src/network.rs` |
| Config parsing and precedence (defaults < file < CLI) | `src/config.rs` |
| Clipboard adapter with a fake `wl-copy` (args, stdin, failure, forking child) | `src/clipboard.rs` |
| Graceful shutdown: exit codes, port closed, no process left, single instance | `tests/cli.rs` |

The tests never touch the real clipboard: they set `PHONECLIP_CLIPBOARD_CMD` to a fake script.

## Manual checklist

Run each item and record the result. The status column shows what had been verified when this file was written.

| # | Test | How | Status |
|---|---|---|---|
| 1 | Hyprland keybind opens a floating, centred QR window | `SUPER+SHIFT+P` | Window verified on Hyprland 0.57.2 (auto-floats at 360×520); keybind not yet pressed |
| 2 | `Esc` / `q` / Cancel button / window close cancel the session | press the key or click | Verified: Esc (sent with Hyprland `send_shortcut`), `c` (copy link) and a Cancel click |
| 3 | Window closes and process exits after a successful upload | upload from phone | Verified with a loopback upload (`curl`) |
| 4 | Clipboard keeps the image after phoneclip exits | `wl-paste --list-types` after exit | Verified: `image/png` stays available, served by the reparented `wl-copy` |
| 5 | iOS Safari: **Take Photo** opens the camera | scan QR → Take Photo | **Not yet tested** |
| 6 | iOS Safari: **Choose Image** opens the photo library | | **Not yet tested** |
| 7 | iOS HEIC photo arrives (Safari transcodes to JPEG) | pick a HEIC from the library | **Not yet tested** |
| 8 | Android Chrome: Take Photo / Choose Image | | **Not yet tested** |
| 9 | Android Firefox / Samsung Internet | | **Not yet tested** |
| 10 | Paste into Chromium / Chrome | Ctrl+V in a Google Docs or chat box | **Not yet tested** |
| 11 | Paste into Firefox | Ctrl+V in a web page that accepts images | **Not yet tested** |
| 12 | Paste into Discord, Slack, ChatGPT (web/Electron) | Ctrl+V | **Not yet tested** |
| 13 | Over Tailscale (phone on mobile data) | `phoneclip --tailscale` | **Not yet tested** |
| 14 | Second keypress while a session runs | press keybind twice | Exit code 5 verified by `tests/cli.rs`; notification not checked by eye |
| 15 | Session expiry notification | wait 60 s | Exit code 3 verified; notification not checked by eye |
| 16 | `--preview` confirm/discard flow on the phone | | **Not yet tested** |
| 17 | `--multi` several photos in one session | | Server side verified by tests; phone UI not yet tested |

### Expected mobile browser behaviour

These come from the platforms' documented behaviour. They still need confirming on real devices (items 5–9).

| Browser | `capture="environment"` | Library picker | HEIC | Notes |
|---|---|---|---|---|
| iOS Safari (iOS 16+) | Opens the camera directly | Opens Photos/Files | Converted to JPEG by iOS because the page accepts `image/*` | Works over plain HTTP: file inputs need no secure context |
| iOS Chrome/Firefox | Same as Safari (WebKit) | Same | Same | |
| Android Chrome | Opens the camera app | Opens the system photo picker | Not converted; the page tries a canvas conversion, which fails if the browser can't decode HEIC, and shows an error | Camera photos are JPEG |
| Android Firefox | Opens the camera app | System picker | As Chrome | |
| Samsung Internet | Opens the camera app | System picker | Usually JPEG | |

`getUserMedia()` was deliberately not used: it requires HTTPS (a secure context), and would mean certificates on a LAN IP.
