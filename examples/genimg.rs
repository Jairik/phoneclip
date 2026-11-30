//! Generate a photo-like JPEG close to a target size, for benchmarks.
//! Usage: cargo run --release --example genimg -- <bytes> <out.jpg>

use std::io::Cursor;

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};

fn render(w: u32, h: u32) -> Vec<u8> {
    let mut seed = 0x9E37_79B9u32;
    let img = RgbImage::from_fn(w, h, |x, y| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let n = (seed & 0x3F) as u8; // sensor-like noise defeats compression
        let r = ((x * 255) / w) as u8;
        let g = ((y * 255) / h) as u8;
        Rgb([
            r.wrapping_add(n),
            g.wrapping_add(n / 2),
            128u8.wrapping_add(n),
        ])
    });
    let mut out = Vec::new();
    DynamicImage::ImageRgb8(img)
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
        .unwrap();
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let target: f64 = args
        .get(1)
        .and_then(|s| s.parse().ok())
        .expect("usage: genimg <bytes> <out>");
    let path = args.get(2).expect("usage: genimg <bytes> <out>");
    let (mut w, mut h) = (1024f64, 768f64);
    let mut data = render(w as u32, h as u32);
    for _ in 0..5 {
        let f = (target / data.len() as f64).sqrt();
        w = (w * f).clamp(16.0, 16_000.0);
        h = (h * f).clamp(16.0, 12_000.0);
        data = render(w as u32, h as u32);
    }
    std::fs::write(path, &data).unwrap();
    println!("{path}: {}x{} {} bytes", w as u32, h as u32, data.len());
}
