//! phoneclip: one-shot phone-camera-to-Wayland-clipboard bridge.
//!
//! The binary (`src/main.rs`) wires these modules together; they live in a
//! library crate so integration tests can drive them directly.

pub mod clipboard;
pub mod config;
pub mod desktop;
pub mod imaging;
pub mod network;
pub mod qr;
pub mod server;
pub mod session;

#[cfg(feature = "gui")]
pub mod gui;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();

/// Process start time (first call wins; `main` calls it immediately).
pub fn started() -> Instant {
    *START.get_or_init(Instant::now)
}

static VERBOSE: AtomicBool = AtomicBool::new(false);

pub fn set_verbose(on: bool) {
    VERBOSE.store(on, Ordering::Relaxed);
}

pub fn verbose() -> bool {
    VERBOSE.load(Ordering::Relaxed)
}

/// Diagnostic logging to stderr, enabled by `--verbose`.
/// Never pass session tokens, URLs or image data to this macro.
#[macro_export]
macro_rules! vlog {
    ($($arg:tt)*) => {
        if $crate::verbose() {
            eprintln!("phoneclip: {}", format_args!($($arg)*));
        }
    };
}
