use std::env;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

pub(super) fn accent() -> Option<u32> {
    let runtime = PathBuf::from(env::var_os("XDG_RUNTIME_DIR")?);
    let instance = env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let mut socket =
        UnixStream::connect(runtime.join("hypr").join(instance).join(".socket.sock")).ok()?;
    let timeout = Some(Duration::from_millis(50));
    socket.set_write_timeout(timeout).ok()?;
    socket.set_read_timeout(timeout).ok()?;
    socket
        .write_all(b"/getoption general:col.active_border")
        .ok()?;
    let mut reply = String::new();
    socket.take(1024).read_to_string(&mut reply).ok()?;
    border_color(&reply)
}

fn border_color(reply: &str) -> Option<u32> {
    // Hyprland reports gradient stops as AARRGGBB. Use the first as an opaque accent.
    let color = reply
        .lines()
        .find_map(|line| line.strip_prefix("gradient data:"))?
        .split_whitespace()
        .next()?;
    if color.len() != 8 || !color.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(color, 16)
        .ok()
        .map(|argb| argb | 0xFF00_0000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_first_stop_from_hyprland() {
        assert_eq!(
            border_color("gradient data: eededede ee747474 45deg\nset: true"),
            Some(0xFFDE_DEDE)
        );
        assert_eq!(
            border_color("gradient data: ff447799\nset: true"),
            Some(0xFF44_7799)
        );
        assert_eq!(border_color("no such option"), None);
        assert_eq!(border_color("gradient data: zzzzzzzz\nset: true"), None);
    }
}
