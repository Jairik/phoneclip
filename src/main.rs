//! Session manager: wires network, server, UI and clipboard together for one
//! capture session, then exits. Nothing runs before or after.

use std::io::{IsTerminal, Write};
use std::net::TcpListener;
use std::process::ExitCode;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use phoneclip::clipboard::{self, Clipboard};
use phoneclip::config::{self, Command, Config, QrMode};
use phoneclip::desktop::{self, notify};
use phoneclip::imaging::{self, OutputFormat};
use phoneclip::network::{self, Request};
use phoneclip::server::{self, Notify};
use phoneclip::session::{Controller, Event, Outcome, Session};
use phoneclip::{qr, vlog};

const EXIT_ERROR: u8 = 1;
const EXIT_EXPIRED: u8 = 3;
const EXIT_CANCELLED: u8 = 4;
const EXIT_RUNNING: u8 = 5;

fn main() -> ExitCode {
    phoneclip::started();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (cmd, warnings) = match config::resolve(&args, |p| Some(std::fs::read_to_string(p))) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("phoneclip: {e}");
            return ExitCode::from(2);
        }
    };
    for w in &warnings {
        eprintln!("phoneclip: warning: {w}");
    }
    match cmd {
        Command::Help => {
            print!("{}", config::HELP);
            ExitCode::SUCCESS
        }
        Command::Version => {
            println!("phoneclip {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Command::Doctor(cfg) => {
            phoneclip::set_verbose(cfg.verbose);
            doctor(&cfg)
        }
        Command::Run(cfg) => {
            phoneclip::set_verbose(cfg.verbose);
            let code = run(&cfg);
            let _ = std::io::stdout().flush();
            // Exit explicitly: server threads are detached and must not keep
            // the process alive. The kernel closes the listening socket.
            std::process::exit(i32::from(code));
        }
    }
}

fn fail(cfg: &Config, summary: &str, detail: &str) -> u8 {
    eprintln!("phoneclip: {summary}: {detail}");
    notify(cfg.notifications, summary, detail, true);
    EXIT_ERROR
}

fn run(cfg: &Config) -> u8 {
    let t0 = phoneclip::started();

    let _lock = match desktop::acquire_instance_lock(&desktop::lock_name()) {
        Ok(Some(l)) => l,
        Ok(None) => {
            eprintln!("phoneclip: a capture session is already running");
            notify(
                cfg.notifications,
                "Phone capture already running",
                "Use the open QR code.",
                false,
            );
            return EXIT_RUNNING;
        }
        Err(e) => return fail(cfg, "Cannot start phoneclip", &e.to_string()),
    };

    let clipboard = Clipboard::from_env();
    if std::env::var_os(clipboard::ENV_OVERRIDE).is_none() {
        if desktop::which("wl-copy").is_none() {
            return fail(
                cfg,
                "wl-clipboard is not installed",
                "Install it with: sudo pacman -S wl-clipboard",
            );
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return fail(
                cfg,
                "No Wayland session",
                "WAYLAND_DISPLAY is not set; wl-copy needs it.",
            );
        }
    }

    let selection = match pick_address(cfg) {
        Ok(s) => s,
        Err(e) => return fail(cfg, "No usable network", &e),
    };
    let listener = match TcpListener::bind((selection.bind, cfg.port)) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            return fail(
                cfg,
                "Port unavailable",
                &format!("port {} is already in use", cfg.port),
            );
        }
        Err(e) => return fail(cfg, "Cannot listen", &format!("{}: {e}", selection.bind)),
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(cfg.port);
    let host = cfg
        .advertise
        .clone()
        .unwrap_or_else(|| network::url_host(selection.bind));
    let host_port = format!("{host}:{port}");
    vlog!(
        "listening on {}:{port} (interface {}), advertised as {host_port}",
        network::url_host(selection.bind),
        selection.iface.as_deref().unwrap_or("?")
    );

    let session = match Session::new(cfg.timeout, cfg.multiple) {
        Ok(s) => Arc::new(s),
        Err(e) => return fail(cfg, "Cannot create session", &e.to_string()),
    };
    let url = format!(
        "http://{host_port}{}",
        server::session_path(session.token())
    );

    let server_cfg = Arc::new(server::Config {
        host: host_port,
        max_upload: (cfg.max_upload_mb * 1_000_000) as usize,
        preview: cfg.preview,
        image: imaging::Options {
            max_pixels: cfg.max_megapixels * 1_000_000,
            max_dimension: (!cfg.preserve_quality).then_some(cfg.max_dimension),
            output: cfg.clipboard_format,
            ..imaging::Options::default()
        },
        clipboard: clipboard.clone(),
        max_connections: 16,
    });

    let controller = Controller::new(&session);

    #[cfg(feature = "gui")]
    if cfg.qr_mode == QrMode::Window {
        match phoneclip::gui::Ui::new(&url, clipboard.clone(), cfg.theme, cfg.accent) {
            Ok(ui) => {
                if let Err(e) = server::spawn(listener, session.clone(), server_cfg, ui.notifier())
                {
                    return fail(cfg, "Cannot start server", &e.to_string());
                }
                vlog!("session ready in {:?}", t0.elapsed());
                let outcome = ui.run(session.clone(), controller);
                return finish(cfg, outcome);
            }
            Err(e) => {
                vlog!("QR window unavailable ({e}); using terminal");
                if !std::io::stdout().is_terminal() {
                    return fail(cfg, "Cannot open QR window", &e.to_string());
                }
            }
        }
    }
    #[cfg(not(feature = "gui"))]
    if cfg.qr_mode == QrMode::Window {
        vlog!("built without window support; using terminal");
    }

    let (tx, rx) = mpsc::channel();
    let notifier: Notify = Arc::new(move |ev| {
        let _ = tx.send(ev);
    });
    if let Err(e) = server::spawn(listener, session.clone(), server_cfg, notifier) {
        return fail(cfg, "Cannot start server", &e.to_string());
    }
    vlog!("session ready in {:?}", t0.elapsed());
    let outcome = run_terminal(cfg, &url, &session, controller, rx);
    finish(cfg, outcome)
}

fn pick_address(cfg: &Config) -> Result<network::Selection, String> {
    let req = Request {
        bind: cfg.bind,
        interface: cfg.interface.clone(),
        tailscale_only: cfg.tailscale_only,
    };
    let ifaces = network::interfaces().map_err(|e| format!("cannot list interfaces: {e}"))?;
    let default = network::default_route_iface();
    network::select(&ifaces, default.as_deref(), &req).map_err(|e| e.to_string())
}

fn run_terminal(
    cfg: &Config,
    url: &str,
    session: &Session,
    mut ctl: Controller,
    rx: mpsc::Receiver<Event>,
) -> Outcome {
    let tty = std::io::stdout().is_terminal();
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "{}", qr::render_terminal(&qr::encode(url)));
    let _ = writeln!(out, "\nScan with your phone camera, or open:\n  {url}\n");
    let _ = out.flush();
    drop(out);
    notify(
        cfg.notifications,
        "Phone capture ready",
        "Scan the QR code in your terminal.",
        false,
    );

    let status_line = |ctl: &Controller| {
        if tty {
            let left = ctl.remaining(Instant::now()).as_secs();
            print!(
                "\r\x1b[2K{}  ({}:{:02} left, Ctrl+C to cancel)",
                ctl.status,
                left / 60,
                left % 60
            );
            let _ = std::io::stdout().flush();
        }
    };
    status_line(&ctl);
    let outcome = loop {
        // Wake once per second only to redraw the countdown on a TTY.
        let wait = if tty {
            Duration::from_secs(1)
        } else {
            ctl.remaining(Instant::now())
                .max(Duration::from_millis(200))
        };
        match rx.recv_timeout(wait) {
            Ok(ev) => {
                if let Some(o) = ctl.on_event(&ev) {
                    break o;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Outcome::Failed("server stopped".into());
            }
        }
        if let Some(o) = ctl.on_tick(Instant::now(), session.upload_in_progress()) {
            break o;
        }
        status_line(&ctl);
    };
    if tty {
        println!("\r\x1b[2K{}", ctl.status);
    }
    outcome
}

fn finish(cfg: &Config, outcome: Outcome) -> u8 {
    let n = cfg.notifications;
    match outcome {
        Outcome::Copied(1) => {
            notify(
                n,
                "Image copied to clipboard",
                "Paste it with Ctrl+V.",
                false,
            );
            println!("Image copied to clipboard.");
            0
        }
        Outcome::Copied(k) => {
            notify(
                n,
                &format!("{k} images copied"),
                "The last one is on the clipboard.",
                false,
            );
            println!("{k} images copied; the last one is on the clipboard.");
            0
        }
        Outcome::Expired(_) => {
            notify(
                n,
                "Capture session expired",
                "Start a new one to try again.",
                false,
            );
            eprintln!("phoneclip: session expired");
            EXIT_EXPIRED
        }
        Outcome::Cancelled => {
            eprintln!("phoneclip: cancelled");
            EXIT_CANCELLED
        }
        Outcome::Failed(msg) => fail(cfg, "Image transfer failed", &msg),
    }
}

fn doctor(cfg: &Config) -> ExitCode {
    let mut ok = true;
    let color = std::io::stdout().is_terminal();
    let mut check = |good: bool, required: bool, what: String| {
        let (tag, code) = match (good, required) {
            (true, _) => (" ok ", 32),
            (false, true) => ("FAIL", 31),
            (false, false) => ("warn", 33),
        };
        let tag = if color {
            format!("\x1b[{code}m{tag}\x1b[0m")
        } else {
            tag.to_string()
        };
        println!("[{tag}] {what}");
        ok &= good || !required;
    };

    println!("phoneclip {}\n", env!("CARGO_PKG_VERSION"));
    match desktop::which("wl-copy") {
        Some(p) => check(true, true, format!("wl-copy: {}", p.display())),
        None => check(
            false,
            true,
            "wl-copy not found (sudo pacman -S wl-clipboard)".into(),
        ),
    }
    let wl = std::env::var("WAYLAND_DISPLAY").ok();
    check(
        wl.is_some(),
        true,
        format!("WAYLAND_DISPLAY: {}", wl.as_deref().unwrap_or("not set")),
    );
    check(
        std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some(),
        false,
        "Hyprland session detected".into(),
    );
    match desktop::which("notify-send") {
        Some(_) => check(
            true,
            false,
            format!(
                "notify-send available (notifications {})",
                if cfg.notifications { "on" } else { "off" }
            ),
        ),
        None => check(
            false,
            false,
            "notify-send not found (optional: sudo pacman -S libnotify)".into(),
        ),
    }
    check(
        cfg!(feature = "gui"),
        false,
        if cfg!(feature = "gui") {
            "QR window: built in"
        } else {
            "QR window: not built in (terminal-only build)"
        }
        .into(),
    );

    match config::default_config_path() {
        Some(p) if p.exists() => check(true, false, format!("config: {} (loaded)", p.display())),
        Some(p) => check(
            true,
            false,
            format!("config: {} (not present, using defaults)", p.display()),
        ),
        None => check(
            false,
            false,
            "config: cannot determine path ($HOME unset)".into(),
        ),
    }

    match network::interfaces() {
        Ok(ifaces) => {
            let default = network::default_route_iface();
            println!(
                "\nInterfaces (default route: {}):",
                default.as_deref().unwrap_or("none")
            );
            let hidden = ifaces
                .iter()
                .filter(|i| !i.loopback && (network::is_virtual(&i.name) || i.addr.is_ipv6()))
                .count();
            for i in ifaces.iter().filter(|i| {
                !i.loopback && (cfg.verbose || !(network::is_virtual(&i.name) || i.addr.is_ipv6()))
            }) {
                let mut tags = Vec::new();
                if !i.up {
                    tags.push("down");
                }
                if network::is_tailscale(i) {
                    tags.push("tailscale");
                }
                if network::is_virtual(&i.name) {
                    tags.push("virtual, ignored");
                }
                println!("  {:<16} {:<40} {}", i.name, i.addr, tags.join(", "));
            }
            if hidden > 0 && !cfg.verbose {
                println!("  ({hidden} IPv6/container addresses hidden; use -v to list them)");
            }
            println!();
            match pick_address(cfg) {
                Ok(sel) => {
                    check(
                        true,
                        true,
                        format!(
                            "selected address: {} ({})",
                            sel.bind,
                            sel.iface.as_deref().unwrap_or("?")
                        ),
                    );
                    match TcpListener::bind((sel.bind, cfg.port)) {
                        Ok(l) => check(
                            true,
                            true,
                            format!(
                                "can listen on port {}",
                                l.local_addr().map(|a| a.port()).unwrap_or(0)
                            ),
                        ),
                        Err(e) => check(
                            false,
                            true,
                            format!("cannot listen on {}:{}: {e}", sel.bind, cfg.port),
                        ),
                    }
                }
                Err(e) => check(false, true, e),
            }
        }
        Err(e) => check(false, true, format!("cannot list interfaces: {e}")),
    }

    match desktop::acquire_instance_lock(&desktop::lock_name()) {
        Ok(Some(_)) => check(true, false, "no other session running".into()),
        Ok(None) => check(
            false,
            false,
            "a capture session is running right now".into(),
        ),
        Err(e) => check(false, false, format!("instance lock: {e}")),
    }

    let fw: Vec<&str> = ["ufw", "firewall-cmd", "nft", "iptables"]
        .into_iter()
        .filter(|b| desktop::which(b).is_some())
        .collect();
    if !fw.is_empty() {
        println!(
            "\nFirewall tools present ({}). If the phone cannot load the page, allow a fixed port \
             (e.g. `port = 8765` in the config) from your LAN. See README → Firewall.",
            fw.join(", ")
        );
    }
    if cfg.clipboard_format == OutputFormat::Original {
        println!(
            "\nNote: clipboard_format = \"original\" — JPEG pastes may not work in Chromium/Electron apps."
        );
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(EXIT_ERROR)
    }
}
