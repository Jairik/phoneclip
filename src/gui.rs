//! The QR window: a plain xdg-toplevel drawn into a shared-memory buffer.
//!
//! No toolkit, no GPU, no font stack. The UI is a QR code, three lines of
//! text and two buttons, which a CPU blit of an 8x8 bitmap font covers.
//! It only redraws on input, server events and the 1 Hz countdown.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use font8x8::legacy::BASIC_LEGACY;
use qrcodegen::QrCode;
use smithay_client_toolkit::reexports::calloop::channel::{self, Channel};
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::{EventLoop, LoopHandle};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
use smithay_client_toolkit::reexports::client::protocol::{
    wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface,
};
use smithay_client_toolkit::reexports::client::{Connection, QueueHandle};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
        },
    },
    shell::{
        WaylandSurface,
        xdg::{
            XdgShell,
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};

use crate::clipboard::Clipboard;
use crate::server::Notify;
use crate::session::{Controller, Event, Outcome, Session};
use crate::vlog;

pub const APP_ID: &str = "phoneclip";

// Logical layout (multiplied by the output scale when drawing).
const W: u32 = 360;
const H: u32 = 520;
const QR_BOX: u32 = 280;
const QR_TOP: u32 = 56;
const BTN_Y: u32 = 452;
const BTN_H: u32 = 44;
const MARGIN: u32 = 20;
const GAP: u32 = 12;

// Keep QR contrast independent of the popup palette.
const QR_BG: u32 = 0xFFFF_FFFF;
const QR_INK: u32 = 0xFF00_0000;
const BG: u32 = 0xFF25_272A;
const FG: u32 = 0xFFF2_F0EB;
const MUTED: u32 = 0xFFAE_B4BE;
const OK: u32 = 0xFF91_D8AD;
const ERR: u32 = 0xFFF2_A3A0;
const BTN_BG: u32 = 0xFF30_343A;
const BTN_HOVER: u32 = 0xFF3B_4149;
const BTN_BORDER: u32 = 0xFF6A_717A;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Button {
    CopyLink,
    Cancel,
}

fn button_rect(b: Button) -> (u32, u32, u32, u32) {
    let w = (W - 2 * MARGIN - GAP) / 2;
    match b {
        Button::CopyLink => (MARGIN, BTN_Y, w, BTN_H),
        Button::Cancel => (MARGIN + w + GAP, BTN_Y, w, BTN_H),
    }
}

fn hit(x: f64, y: f64) -> Option<Button> {
    [Button::CopyLink, Button::Cancel].into_iter().find(|b| {
        let (bx, by, bw, bh) = button_rect(*b);
        x >= f64::from(bx) && x < f64::from(bx + bw) && y >= f64::from(by) && y < f64::from(by + bh)
    })
}

pub struct Ui {
    event_loop: EventLoop<'static, App>,
    app: App,
    sender: channel::Sender<Event>,
    channel: Channel<Event>,
}

impl Ui {
    /// Connect to the compositor and map the window. Fails fast (e.g. no
    /// Wayland session) so the caller can fall back to terminal mode.
    pub fn new(url: &str, clipboard: Clipboard) -> Result<Ui, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("wayland: {e}"))?;
        let (globals, queue) = registry_queue_init(&conn).map_err(|e| format!("wayland: {e}"))?;
        let qh = queue.handle();
        let event_loop: EventLoop<App> = EventLoop::try_new().map_err(|e| e.to_string())?;
        WaylandSource::new(conn.clone(), queue)
            .insert(event_loop.handle())
            .map_err(|e| e.to_string())?;

        let compositor = CompositorState::bind(&globals, &qh).map_err(|_| "no wl_compositor")?;
        let xdg = XdgShell::bind(&globals, &qh).map_err(|_| "no xdg_wm_base")?;
        let shm = Shm::bind(&globals, &qh).map_err(|_| "no wl_shm")?;

        let surface = compositor.create_surface(&qh);
        let window = xdg.create_window(surface, WindowDecorations::RequestServer, &qh);
        window.set_title("phoneclip");
        window.set_app_id(APP_ID);
        // min == max hints "fixed size"; tiling compositors usually float it.
        window.set_min_size(Some((W, H)));
        window.set_max_size(Some((W, H)));
        window.commit();

        let pool = SlotPool::new((W * H * 4) as usize, &shm).map_err(|e| e.to_string())?;
        let (sender, channel) = channel::channel();

        let app = App {
            registry: RegistryState::new(&globals),
            seat: SeatState::new(&globals, &qh),
            outputs: OutputState::new(&globals, &qh),
            shm,
            compositor,
            pool,
            buffer: None,
            window,
            conn,
            scale: 1,
            configured: false,
            keyboard: None,
            pointer: None,
            pointer_pos: (0.0, 0.0),
            hover: None,
            qr: crate::qr::encode(url),
            url: url.to_string(),
            clipboard,
            link_copied_until: None,
            ctl: None,
            session: None,
            outcome: None,
            first_frame_logged: false,
            loop_handle: None,
        };
        Ok(Ui {
            event_loop,
            app,
            sender,
            channel,
        })
    }

    /// A thread-safe callback for the server that wakes the event loop.
    pub fn notifier(&self) -> Notify {
        let tx = Mutex::new(self.sender.clone());
        Arc::new(move |ev| {
            if let Ok(tx) = tx.lock() {
                let _ = tx.send(ev);
            }
        })
    }

    pub fn run(self, session: Arc<Session>, ctl: Controller) -> Outcome {
        let Ui {
            mut event_loop,
            mut app,
            sender,
            channel,
        } = self;
        drop(sender); // only server-side clones remain
        app.ctl = Some(ctl);
        app.session = Some(session);
        let handle = event_loop.handle();

        let inserted = handle.insert_source(channel, |ev, _, app: &mut App| match ev {
            channel::Event::Msg(ev) => app.on_server_event(ev),
            channel::Event::Closed => {
                app.outcome
                    .get_or_insert(Outcome::Failed("server stopped".into()));
            }
        });
        if let Err(e) = inserted {
            return Outcome::Failed(format!("event loop: {e}"));
        }
        let _ = handle.insert_source(Timer::from_duration(Duration::from_secs(1)), |_, _, app| {
            app.on_tick();
            TimeoutAction::ToDuration(Duration::from_secs(1))
        });
        app.loop_handle = Some(handle);

        loop {
            if let Err(e) = event_loop.dispatch(None, &mut app) {
                return Outcome::Failed(format!("window: {e}"));
            }
            if let Some(o) = app.outcome.take() {
                // Unmap right away so the window disappears even if the
                // caller still has work (notification) to do.
                app.window.wl_surface().attach(None, 0, 0);
                app.window.commit();
                let _ = app.conn.flush();
                return o;
            }
        }
    }
}

struct App {
    registry: RegistryState,
    seat: SeatState,
    outputs: OutputState,
    shm: Shm,
    compositor: CompositorState,
    pool: SlotPool,
    buffer: Option<Buffer>,
    window: Window,
    conn: Connection,
    scale: i32,
    configured: bool,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<ThemedPointer>,
    pointer_pos: (f64, f64),
    hover: Option<Button>,
    qr: QrCode,
    url: String,
    clipboard: Clipboard,
    link_copied_until: Option<Instant>,
    ctl: Option<Controller>,
    session: Option<Arc<Session>>,
    outcome: Option<Outcome>,
    first_frame_logged: bool,
    loop_handle: Option<LoopHandle<'static, App>>,
}

impl App {
    fn on_server_event(&mut self, ev: Event) {
        if let Some(ctl) = self.ctl.as_mut()
            && let Some(o) = ctl.on_event(&ev)
        {
            self.outcome = Some(o);
            return;
        }
        self.draw();
    }

    fn on_tick(&mut self) {
        let busy = self
            .session
            .as_ref()
            .is_some_and(|s| s.upload_in_progress());
        if let Some(o) = self
            .ctl
            .as_ref()
            .and_then(|c| c.on_tick(Instant::now(), busy))
        {
            self.outcome = Some(o);
            return;
        }
        if self.link_copied_until.is_some_and(|t| Instant::now() >= t) {
            self.link_copied_until = None;
        }
        self.draw();
    }

    fn activate(&mut self, b: Button) {
        match b {
            Button::Cancel => self.outcome = Some(Outcome::Cancelled),
            Button::CopyLink => {
                if self.clipboard.copy_text(&self.url).is_ok() {
                    self.link_copied_until = Some(Instant::now() + Duration::from_secs(2));
                }
                self.draw();
            }
        }
    }

    fn draw(&mut self) {
        if !self.configured {
            return;
        }
        let s = self.scale.max(1) as u32;
        let (bw, bh) = (W * s, H * s);
        let stride = bw as i32 * 4;
        if self
            .buffer
            .as_ref()
            .is_some_and(|b| b.height() != bh as i32 || b.stride() != stride)
        {
            self.buffer = None;
        }
        if self.buffer.is_none() {
            match self
                .pool
                .create_buffer(bw as i32, bh as i32, stride, wl_shm::Format::Argb8888)
            {
                Ok((b, _)) => self.buffer = Some(b),
                Err(e) => return vlog!("buffer: {e}"),
            }
        }
        let buffer = self.buffer.as_mut().expect("buffer");
        // If the compositor still holds the last frame, draw into a new one.
        let canvas = match self.pool.canvas(buffer) {
            Some(c) => c,
            None => match self.pool.create_buffer(
                bw as i32,
                bh as i32,
                stride,
                wl_shm::Format::Argb8888,
            ) {
                Ok((b, c)) => {
                    *buffer = b;
                    c
                }
                Err(e) => return vlog!("buffer: {e}"),
            },
        };
        let mut c = Canvas {
            px: canvas,
            w: bw,
            h: bh,
            s,
        };
        c.fill(0, 0, W, H, BG);

        c.text_center("Scan with your phone", 22, 2, FG);

        // QR code with a 4-module quiet zone, integer module size.
        c.fill((W - QR_BOX) / 2, QR_TOP, QR_BOX, QR_BOX, QR_BG);
        let n = self.qr.size() as u32;
        let module_px = (QR_BOX * s) / (n + 8);
        let total = module_px * (n + 8);
        let ox = (bw - total) / 2 + 4 * module_px;
        let oy = QR_TOP * s + (QR_BOX * s - total) / 2 + 4 * module_px;
        for y in 0..n {
            for x in 0..n {
                if self.qr.get_module(x as i32, y as i32) {
                    c.fill_raw(
                        ox + x * module_px,
                        oy + y * module_px,
                        module_px,
                        module_px,
                        QR_INK,
                    );
                }
            }
        }

        let (status, color) = match &self.ctl {
            Some(ctl) if ctl.status.starts_with("Failed") => (ctl.status.clone(), ERR),
            Some(ctl) if ctl.copies() > 0 => (ctl.status.clone(), OK),
            Some(ctl) => (ctl.status.clone(), FG),
            None => ("Starting...".into(), FG),
        };
        c.text_wrapped(&status, QR_TOP + QR_BOX + 14, 2, color);

        if let Some(ctl) = &self.ctl {
            let left = ctl.remaining(Instant::now()).as_secs();
            c.text_center(
                &format!("Expires in {}:{:02}", left / 60, left % 60),
                412,
                2,
                MUTED,
            );
        }

        let copy_label = if self.link_copied_until.is_some() {
            "Copied!"
        } else {
            "Copy link"
        };
        for (b, label) in [(Button::CopyLink, copy_label), (Button::Cancel, "Cancel")] {
            let (x, y, w, h) = button_rect(b);
            c.fill(x, y, w, h, BTN_BORDER);
            c.fill(
                x + 1,
                y + 1,
                w - 2,
                h - 2,
                if self.hover == Some(b) {
                    BTN_HOVER
                } else {
                    BTN_BG
                },
            );
            let tw = text_width(label, 2);
            c.text(label, x + (w - tw) / 2, y + (h - 16) / 2, 2, FG);
        }
        c.text_center("Esc to cancel", BTN_Y + BTN_H + 10, 1, MUTED);

        let surface = self.window.wl_surface();
        surface.set_buffer_scale(s as i32);
        surface.damage_buffer(0, 0, bw as i32, bh as i32);
        if buffer.attach_to(surface).is_err() {
            return;
        }
        self.window.commit();
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            vlog!(
                "QR window first frame {:?} after start",
                crate::started().elapsed()
            );
        }
    }
}

fn text_width(t: &str, scale: u32) -> u32 {
    t.chars().count() as u32 * 8 * scale
}

/// Replace characters the 8x8 ASCII font lacks.
fn ascii(t: &str) -> String {
    t.replace('…', "...")
        .replace('✓', "")
        .chars()
        .map(|c| if c.is_ascii() { c } else { '?' })
        .collect()
}

struct Canvas<'a> {
    px: &'a mut [u8],
    w: u32,
    h: u32,
    s: u32,
}

impl Canvas<'_> {
    /// Fill a rectangle given in logical units.
    fn fill(&mut self, x: u32, y: u32, w: u32, h: u32, color: u32) {
        self.fill_raw(x * self.s, y * self.s, w * self.s, h * self.s, color);
    }

    /// Fill a rectangle given in buffer pixels.
    fn fill_raw(&mut self, x: u32, y: u32, w: u32, h: u32, color: u32) {
        let bytes = color.to_le_bytes();
        let (x1, y1) = ((x + w).min(self.w), (y + h).min(self.h));
        for row in y..y1 {
            let start = ((row * self.w + x) * 4) as usize;
            let end = ((row * self.w + x1) * 4) as usize;
            for px in self.px[start..end].as_chunks_mut::<4>().0 {
                px.copy_from_slice(&bytes);
            }
        }
    }

    fn text(&mut self, t: &str, x: u32, y: u32, scale: u32, color: u32) {
        let sc = scale * self.s;
        let (mut cx, cy) = (x * self.s, y * self.s);
        for ch in t.chars() {
            let glyph = BASIC_LEGACY[(ch as usize).min(127)];
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..8 {
                    if bits >> col & 1 == 1 {
                        self.fill_raw(cx + col * sc, cy + row as u32 * sc, sc, sc, color);
                    }
                }
            }
            cx += 8 * sc;
        }
    }

    fn text_center(&mut self, t: &str, y: u32, scale: u32, color: u32) {
        let t = ascii(t);
        let x = W.saturating_sub(text_width(&t, scale)) / 2;
        self.text(&t, x, y, scale, color);
    }

    /// Word-wrap into at most two centred lines; long text drops to scale 1.
    fn text_wrapped(&mut self, t: &str, y: u32, scale: u32, color: u32) {
        let t = ascii(t);
        let max_chars = ((W - 2 * MARGIN) / (8 * scale)) as usize;
        let mut lines: Vec<String> = Vec::new();
        for word in t.split_whitespace() {
            match lines.last_mut() {
                Some(l) if l.len() + 1 + word.len() <= max_chars => {
                    l.push(' ');
                    l.push_str(word);
                }
                _ => lines.push(word.to_string()),
            }
        }
        if lines.len() > 2 || lines.iter().any(|l| l.len() > max_chars) {
            if scale > 1 {
                return self.text_wrapped(&t, y, 1, color);
            }
            lines.truncate(3);
        }
        for (i, l) in lines.iter().enumerate() {
            let l: String = l.chars().take(max_chars).collect();
            self.text_center(&l, y + i as u32 * (8 * scale + 4), scale, color);
        }
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        f: i32,
    ) {
        if f != self.scale {
            self.scale = f;
            self.draw();
        }
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        vlog!("window closed by compositor");
        self.outcome = Some(Outcome::Cancelled);
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        _: WindowConfigure,
        _: u32,
    ) {
        // Fixed-size window: we always draw at W x H regardless of suggestion.
        self.configured = true;
        self.draw();
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = self.seat.get_keyboard(qh, &seat, None).ok();
        }
        if cap == Capability::Pointer && self.pointer.is_none() {
            // Separate surface for the cursor image; cursor-shape-v1 is used
            // instead when the compositor offers it (Hyprland does).
            let surf = self.compositor.create_surface(qh);
            self.pointer = self
                .seat
                .get_pointer_with_theme::<_, ()>(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    surf,
                    ThemeSpec::default(),
                )
                .ok();
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard
            && let Some(k) = self.keyboard.take()
        {
            k.release();
        }
        if cap == Capability::Pointer {
            self.pointer = None;
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        ev: KeyEvent,
    ) {
        match ev.keysym {
            Keysym::Escape | Keysym::q => self.outcome = Some(Outcome::Cancelled),
            Keysym::c => self.activate(Button::CopyLink),
            _ => {}
        }
    }
    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
    }
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        const BTN_LEFT: u32 = 0x110;
        for ev in events {
            if &ev.surface != self.window.wl_surface() {
                continue;
            }
            match ev.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.pointer_pos = ev.position;
                    let h = hit(ev.position.0, ev.position.1);
                    if h != self.hover || matches!(ev.kind, PointerEventKind::Enter { .. }) {
                        self.hover = h;
                        if let Some(p) = &self.pointer {
                            let icon = if h.is_some() {
                                CursorIcon::Pointer
                            } else {
                                CursorIcon::Default
                            };
                            let _ = p.set_cursor(conn, icon);
                        }
                        self.draw();
                    }
                }
                PointerEventKind::Leave { .. } => {
                    if self.hover.take().is_some() {
                        self.draw();
                    }
                }
                PointerEventKind::Release {
                    button: BTN_LEFT, ..
                } => {
                    if let Some(b) = hit(ev.position.0, ev.position.1) {
                        self.activate(b);
                    }
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_registry!(App);

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

smithay_client_toolkit::delegate_dispatch2!(App);
