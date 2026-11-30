//! Memory-bound checks. Kept in their own test binary (own process) so the
//! peak-RSS measurement is not disturbed by other tests.

use std::io::Cursor;

use image::codecs::png::PngEncoder;
use image::{DynamicImage, ImageBuffer, ImageEncoder, Rgb};
use phoneclip::imaging::{Options, process};

fn vm_hwm_kb() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    s.lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .and_then(|v| v.trim().trim_end_matches(" kB").trim().parse().ok())
        .unwrap()
}

#[test]
fn iccp_decompression_bomb_is_bounded() {
    // 256 MiB of zeros as an ICC profile deflates to ~256 KiB.
    let png = {
        let mut out = Vec::new();
        let mut enc = PngEncoder::new(Cursor::new(&mut out));
        enc.set_icc_profile(vec![0u8; 256 << 20]).unwrap();
        let img = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(4, 4, Rgb([1u8, 2, 3])));
        img.write_with_encoder(enc).unwrap();
        out
    };
    assert!(png.len() < 4 << 20, "bomb should be small: {}", png.len());

    // Reset the peak-RSS counter, then measure only `process`.
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    let before = vm_hwm_kb();
    let _ = process(png, &Options::default()); // may succeed with the profile dropped
    let grew_mb = (vm_hwm_kb() - before) / 1024;
    assert!(
        grew_mb < 100,
        "peak RSS grew by {grew_mb} MB while parsing the bomb"
    );
}
