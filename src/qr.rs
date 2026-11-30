//! QR encoding (qrcodegen, zero dependencies) and terminal rendering.

use qrcodegen::{QrCode, QrCodeEcc};

pub fn encode(text: &str) -> QrCode {
    // Medium ECC keeps the code small for a ~50 char URL while tolerating
    // screen glare. A URL this short can never exceed QR capacity.
    QrCode::encode_text(text, QrCodeEcc::Medium).expect("URL fits in a QR code")
}

/// Render with Unicode half blocks, two modules per character row, using
/// explicit black-on-white colours so it scans on dark terminal themes.
pub fn render_terminal(qr: &QrCode) -> String {
    const QUIET: i32 = 2;
    let size = qr.size();
    let dark = |x: i32, y: i32| qr.get_module(x, y); // out-of-range = light
    let mut s = String::new();
    let mut y = -QUIET;
    while y < size + QUIET {
        s.push_str("\x1b[38;5;16;48;5;231m");
        for x in -QUIET..size + QUIET {
            s.push(match (dark(x, y), dark(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        s.push_str("\x1b[0m\n");
        y += 2;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_session_url() {
        let qr = encode("http://192.168.100.200:65535/s/AAAAAAAAAAAAAAAAAAAAAA/");
        assert!(qr.size() >= 21);
        let t = render_terminal(&qr);
        let rows = t.lines().count() as i32;
        assert_eq!(rows, (qr.size() + 4 + 1) / 2);
    }
}
