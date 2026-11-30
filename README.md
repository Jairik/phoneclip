# phoneclip

Press a key, scan the QR code with your phone, take a photo. The photo is on your
Wayland clipboard; paste it anywhere with Ctrl+V.

No phone app, no account, no cloud, no daemon. phoneclip runs only while the QR code is
on screen (≈4–6 MB RSS), then exits.

```mermaid
sequenceDiagram
    participant K as Hyprland keybind
    participant P as phoneclip
    participant M as Phone browser
    participant W as wl-copy
    K->>P: exec phoneclip
    P->>P: random 128-bit token, bind LAN address, show QR window
    M->>P: GET /s/<token>/  (scanned QR)
    M->>P: POST /s/<token>/upload  (photo)
    P->>P: sniff + validate, JPEG/WebP → PNG (lossless)
    P->>W: image bytes on stdin
    W-->>P: forked, now serving the clipboard
    P-->>M: 200 "Copied"
    P->>P: close window, exit
```

## Install (Arch Linux)

```bash
sudo pacman -S --needed wl-clipboard libnotify   # libnotify is optional
git clone <this repo> phoneclip && cd phoneclip
make install            # builds with cargo, installs ~/.local/bin/phoneclip
phoneclip doctor        # checks wl-copy, Wayland, network, port
```

- **Package:** `packaging/arch/PKGBUILD` is AUR-ready. Set `url` and `sha256sums` before you publish it.
- **No Rust toolchain:** `make dist` builds a tarball with the prebuilt binary. Copy `phoneclip` into `~/.local/bin`. Its only runtime libraries are glibc and libxkbcommon, which Hyprland already needs.
- **Uninstall:** `make uninstall` (plus `~/.config/phoneclip/` if you created one). phoneclip writes no other files.

Building needs `cargo` ≥ 1.89. Use `make build-terminal` for a terminal-only binary without the window.

## Hyprland

On Lua configs (Hyprland 0.57+), add the following, or `require` [`contrib/hyprland/phoneclip.lua`](contrib/hyprland/phoneclip.lua):

```lua
hl.bind("SUPER + SHIFT + P", hl.dsp.exec_cmd("phoneclip"))

hl.window_rule({
	name = "phoneclip",
	match = { class = "^phoneclip$" },
	float = true,
	center = true,
	pin = true,          -- visible on every workspace, above tiled windows
	stay_focused = true, -- Esc keeps working
})
```

On hyprlang configs, see [`contrib/hyprland/phoneclip.conf`](contrib/hyprland/phoneclip.conf):

```ini
bind = SUPER SHIFT, P, exec, phoneclip
windowrule = float, class:^(phoneclip)$
windowrule = center, class:^(phoneclip)$
windowrule = pin, class:^(phoneclip)$
windowrule = stayfocused, class:^(phoneclip)$
```

The window's app id is `phoneclip` and it has a fixed size of 360×520. Hyprland floats it even without
rules. To close it, press **Esc** or **q**, click **Cancel**, or close the window normally. **c** copies the
link as text.

## Usage

```text
phoneclip                    # full workflow, QR window
phoneclip --terminal         # QR code in the terminal
phoneclip --timeout 2m --multi
phoneclip --tailscale        # phone on mobile data, via Tailscale
phoneclip doctor
```

| Option | Purpose |
|---|---|
| `-t, --timeout <DUR>` | Session lifetime: `60`, `90s`, `2m` (default 60 s) |
| `-p, --port <N>` | Fixed port (default: random free port) |
| `-i, --interface <NAME>` | Use this interface's IPv4 address |
| `-b, --bind <IP>` | Listen on exactly this address |
| `--advertise <HOST>` | Host name/IP written into the QR code |
| `--tailscale` | Only use a Tailscale interface |
| `--terminal` / `--window` | QR display mode |
| `--preview` | Phone shows the photo and asks before sending |
| `--multi` | Accept several photos until the timeout; the last one stays on the clipboard |
| `--format png\|original` | Clipboard type for JPEG/WebP uploads (default `png`) |
| `--max-upload-mb <N>` | Upload size limit (default 25) |
| `--resize <PX>` | Downscale the longest side to PX (off by default) |
| `--no-notify` | No `notify-send` notifications |
| `-c, --config <PATH>` | Alternative config file |
| `-v, --verbose` | Diagnostics on stderr (never tokens or image data) |

Exit status: `0` copied · `1` error · `2` bad arguments · `3` expired · `4` cancelled · `5` already running.

### Configuration

Optional. Copy [`config.example.toml`](config.example.toml) to `~/.config/phoneclip/config.toml`
(`$XDG_CONFIG_HOME` is respected). Precedence is defaults < file < command line. phoneclip reads a
small TOML subset itself instead of pulling in serde plus a TOML crate. The subset covers sections,
strings, integers, booleans and comments. Unknown keys produce a warning, not an error.

## How it works

| Component | Implementation | Why |
|---|---|---|
| Session manager | `src/main.rs`, `src/session.rs` | Token from `getrandom(2)`: 128 bits, base64url. An atomic `Open → Busy → Consumed` state allows exactly one upload. A failed upload re-opens the session so you can retry. |
| HTTP server | `src/server.rs`, hand-written on `std::net` | Four routes and one request per connection. Every limit is explicit: 16 KiB head with a 10 s total deadline, body ≤ `max_upload` with 20 s idle and 150 s total deadlines, 10 s write timeout, 16 connections in total and 6 per peer IP (stops slowloris). No async runtime. |
| Mobile page | `web/*` via `include_str!` | Plain HTML/CSS/JS with a strict CSP. No external resources. |
| QR | `qrcodegen` (no dependencies) | ECC level M. The terminal version uses half blocks with forced black-on-white. |
| QR window | `src/gui.rs`: smithay-client-toolkit, `wl_shm`, 8×8 bitmap font | 5.8 MB RSS and first frame ≈5–11 ms after exec. GTK4 would add a GL/Cairo stack and tens of MB for one QR code and two buttons. |
| Images | `src/imaging.rs`: `image` crate with only `png`, `jpeg`, `webp` (pure Rust) | See below. |
| Clipboard | `src/clipboard.rs`: `wl-copy --type <mime>` with data on stdin | See below. |
| Single instance | Abstract Unix socket `phoneclip-<uid>` | The kernel releases it even on SIGKILL, and it leaves no lock file. |
| Network | `src/network.rs`: `getifaddrs(3)` plus `/proc/net/route` | Picks the default-route interface's private IPv4, then any private IPv4, then Tailscale. Never picks loopback, link-local, docker/veth/bridge or public addresses. |

### Wayland clipboard ownership

Wayland compositors don't store clipboard contents. The client that set the selection must keep
serving it. `wl-copy` reads stdin, forks, and its child serves the selection until something else
is copied. phoneclip waits only for the foreground `wl-copy` process. It gives the child
`/dev/null` for stdout and stderr so the child can't hold phoneclip's pipes open, and it never kills
the child. That one `wl-copy` process (≈1 MB RSS) is the only thing left after phoneclip exits, and
it goes away on the next copy. `wl-copy` keeps the data in a temporary file under `/tmp`
(tmpfs on Arch) and deletes it when it exits.

### Image handling

- **Detection:** the image type comes from magic bytes. The filename and `Content-Type` are ignored.
- **Supported:** PNG, JPEG and WebP.
- **HEIC/HEIF:** rejected with a clear message. iOS Safari already converts HEIC to JPEG for `accept="image/*"` uploads. For other HEIC, the page first tries a canvas conversion in the browser.
- **Size limits:** header and metadata parsing has a 16 MiB allocation budget, which defuses compressed-metadata bombs such as a huge PNG iCCP profile (`tests/limits.rs`). Dimensions are read from the header before decoding, then checked against `max_megapixels` (default 50 MP) and a 16384 px side limit. Decoder allocations are capped as well. This guards against decompression bombs.
- **PNG uploads:** validated by streaming through every row and CRC while holding two rows in memory. The bytes go to the clipboard unchanged.
- **JPEG/WebP uploads:** converted losslessly to PNG by default, after EXIF orientation is applied. The PNG is encoded straight into `wl-copy`'s stdin with no second buffer. This is the one place phoneclip trades CPU for compatibility. Chromium, and therefore Discord, Slack and other Electron apps, only reads `image/png` from the Wayland clipboard. `--format original` keeps the JPEG bytes as `image/jpeg`; Firefox and GIMP accept that, many apps don't.
- **Quality:** never lowered silently. Resizing is opt-in (`--resize` / `preserve_quality = false`).

### Security model

- **Token:** 128-bit random token in the URL path. A wrong token gets the same `404` as any unknown path. Compared in constant time.
- **Single use:** one upload per session by default. A token that was already used or has expired gets `410`.
- **Host check:** the `Host` header must match the advertised `host:port`, which blocks DNS rebinding. Uploads must come from the same origin (`Origin` / `Sec-Fetch-Site`). There are no CORS headers.
- **Response headers:** `Content-Security-Policy: default-src 'none'; script-src 'self'; …`, `Referrer-Policy: no-referrer`, `Cache-Control: no-store`, `X-Frame-Options: DENY`.
- **Exposure:** listens on one private address, never `0.0.0.0` unless you ask for it. No UPnP, no tunnels.
- **Nothing stored:** uploads are never written to disk. Nothing derived from an upload is ever executed. Logs never contain tokens or image data.

**Plain HTTP is not encrypted.** On your LAN, anyone who can sniff the Wi-Fi can see the photo and
the token while the transfer is happening. The token is useless after one upload or 60 s. On
untrusted networks (cafés, shared offices), use **Tailscale** (`--tailscale`): WireGuard encrypts
the traffic end to end without any certificate setup. Built-in HTTPS was left out on purpose. A
self-signed certificate on a LAN IP means a full-page browser warning on every scan, which defeats
the scan-and-shoot workflow.

## Networking and firewall

The QR code contains `http://<address>:<port>/s/<token>/`. The address is never localhost.

- `phoneclip doctor` lists interfaces and shows which address would be used.
- With multiple NICs, VPNs or Docker, auto-selection skips virtual bridges. Use `--interface` or `--bind` to force a choice, and `--advertise` if the phone should use a DNS name.
- **Firewall:** by default the port is random. If `ufw`/`firewalld`/nftables drop incoming traffic, set a fixed port and allow it from your LAN only:

  ```bash
  # ~/.config/phoneclip/config.toml →  [server] port = 8765
  sudo ufw allow from 192.168.1.0/24 to any port 8765 proto tcp
  sudo firewall-cmd --permanent --add-rich-rule='rule family=ipv4 source address=192.168.1.0/24 port port=8765 protocol=tcp accept' && sudo firewall-cmd --reload
  ```

  Tailscale traffic arrives on `tailscale0`. If your firewall filters that interface, allow the port there as well.
- **Client isolation:** guest Wi-Fi networks often block device-to-device traffic. Use Tailscale there.

## Mobile browsers

`<input type="file" accept="image/*" capture="environment">` opens the rear camera on both iOS and
Android, and it works over plain HTTP. `getUserMedia()` was rejected because it requires HTTPS. A
second input without `capture` opens the photo library. Photos upload as soon as they're taken.
With `--preview`, the phone asks you to confirm first. See [docs/TESTING.md](docs/TESTING.md) for
the per-browser matrix and the manual checks.

## Measured resource usage

From `scripts/benchmark.sh --window` (`make benchmark`) on an x86-64 Arch laptop, Linux 7.3,
Hyprland 0.57.2. Uploads go over loopback, so phone and Wi-Fi time are excluded.

| Metric | Target | Measured |
|---|---|---|
| Processes / RAM when inactive | 0 / 0 MB | 0 / 0 MB |
| Release binary | < 10 MB | 1.9 MB (stripped, LTO) |
| Exec → HTTP server answering | < 250 ms | ≈ 9 ms (includes `curl` polling overhead) |
| Exec → QR window first frame | < 250 ms | 5–11 ms (process-internal measurement) |
| RSS awaiting capture, terminal | < 15 MB | 4.1 MB |
| RSS awaiting capture, with window | < 30 MB | 5.7–5.9 MB |
| CPU awaiting capture | ≈ 0 % | 0 ticks / 10 s (terminal); ≤ 1 tick / 4 s with the 1 Hz countdown |
| Exit after successful upload | — | 1.2 ms after the response; 0 processes and 0 listeners left |
| Leftover clipboard provider (`wl-copy`) | measured separately | ≈ 1 MB RSS, until the next copy |

Transfers used synthetic noisy JPEGs, which have more pixels per MB than real photos, so these
numbers are pessimistic:

| Upload | Pixels | Total time (upload + decode + PNG into wl-copy) | Peak RSS |
|---|---|---|---|
| 0.5 MB | 1.0 MP | 26 ms | 13 MB |
| 2 MB | 3.8 MP | 76 ms | 42 MB |
| 5 MB | 9.6 MP | 167 ms | 65 MB |
| 15 MB | 28.9 MP | 495 ms | 190 MB |
| 25 MB | 48.1 MP | 795 ms | 311 MB |

Peak memory during a JPEG→PNG conversion is dominated by the decoded RGB frame (3 bytes/pixel) plus
the upload buffer. It lasts well under a second, and the process exits right after. A PNG upload
needs no decode buffer at all. `--format original` skips the conversion entirely.

## Limitations

- Wayland only (`wl-copy`). X11 is out of scope.
- **Window text:** the window uses an 8×8 pixel font scaled ×2, and integer HiDPI scaling only. Fractional-scale outputs get the next integer buffer scale, which the compositor downsamples.
- **HEIC from Android:** fails unless the phone's browser can decode HEIC.
- **Large conversions:** converting a 48 MP JPEG briefly needs ≈300 MB. A 50 MP 16-bit PNG that needs resizing or rotation can peak near 800 MB; lower `max_megapixels` if that matters.
- **IPv4 only in auto mode:** IPv6 works with `--bind`.
- **Not yet tested on real devices:** iOS/Android browsers and pasting into specific apps. See [docs/TESTING.md](docs/TESTING.md).

## Development

```bash
make test        # fmt --check, clippy -D warnings, unit + integration tests
make benchmark   # scripts/benchmark.sh (uses a fake clipboard sink)
cargo run -- --terminal -v
```

`PHONECLIP_CLIPBOARD_CMD=/path/to/fake` replaces `wl-copy`. The tests and the benchmark use it so
your clipboard is left alone.
