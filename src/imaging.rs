//! Upload validation and (only when needed) conversion.
//!
//! Content is identified by magic bytes; the client's filename and
//! Content-Type are ignored. PNG uploads are passed through byte-for-byte
//! after a streaming validation. JPEG/WebP are converted losslessly to PNG
//! by default, because `image/png` is the only image type that Chromium,
//! Electron apps (Discord, Slack) and Firefox all accept on paste.

use std::fmt;
use std::io::Cursor;

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Png,
    Jpeg,
    Webp,
    Heif,
}

impl Kind {
    pub fn mime(self) -> &'static str {
        match self {
            Kind::Png => "image/png",
            Kind::Jpeg => "image/jpeg",
            Kind::Webp => "image/webp",
            Kind::Heif => "image/heic",
        }
    }
}

/// Identify an image by its signature.
pub fn sniff(d: &[u8]) -> Option<Kind> {
    if d.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(Kind::Png)
    } else if d.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(Kind::Jpeg)
    } else if d.len() >= 12 && &d[0..4] == b"RIFF" && &d[8..12] == b"WEBP" {
        Some(Kind::Webp)
    } else if d.len() >= 12 && &d[4..8] == b"ftyp" {
        const HEIF_BRANDS: [&[u8; 4]; 8] = [
            b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"mif1", b"msf1",
        ];
        HEIF_BRANDS
            .iter()
            .any(|b| &d[8..12] == *b)
            .then_some(Kind::Heif)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// Always put `image/png` on the clipboard (lossless; best paste support).
    Png,
    /// Keep the uploaded encoding (JPEG stays JPEG). Fewer apps accept it.
    Original,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Reject images with more pixels than this (decompression-bomb guard).
    pub max_pixels: u64,
    /// Reject images wider or taller than this.
    pub max_side: u32,
    pub output: OutputFormat,
    /// Downscale so the longest side is at most this. `None` keeps full size.
    pub max_dimension: Option<u32>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            max_pixels: 50_000_000,
            max_side: 16_384,
            output: OutputFormat::Png,
            max_dimension: None,
        }
    }
}

#[derive(Debug)]
pub enum Payload {
    /// Upload bytes, offered unchanged.
    Bytes(Vec<u8>),
    /// Decoded pixels, PNG-encoded straight into the clipboard pipe so the
    /// encoded image never exists as a second full-size buffer.
    Image(DynamicImage),
}

#[derive(Debug)]
pub struct Processed {
    pub payload: Payload,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
    pub converted: bool,
}

impl Processed {
    /// Write the clipboard bytes to `w`; returns the number of bytes written.
    pub fn write_to(&self, w: &mut dyn std::io::Write) -> std::io::Result<u64> {
        match &self.payload {
            Payload::Bytes(b) => {
                w.write_all(b)?;
                Ok(b.len() as u64)
            }
            Payload::Image(img) => {
                let mut counter = Counter {
                    inner: std::io::BufWriter::with_capacity(256 << 10, w),
                    n: 0,
                };
                encode_png_into(img, &mut counter).map_err(std::io::Error::other)?;
                std::io::Write::flush(&mut counter)?;
                Ok(counter.n)
            }
        }
    }

    /// The clipboard bytes as one buffer (tests and tools).
    pub fn to_vec(&self) -> Vec<u8> {
        let mut v = Vec::new();
        self.write_to(&mut v).expect("writing to a Vec cannot fail");
        v
    }
}

struct Counter<W: std::io::Write> {
    inner: W,
    n: u64,
}

impl<W: std::io::Write> std::io::Write for Counter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.n += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ImageError {
    Unsupported(&'static str),
    TooLarge { width: u32, height: u32 },
    Malformed,
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImageError::Unsupported(why) => f.write_str(why),
            ImageError::TooLarge { width, height } => {
                write!(
                    f,
                    "image dimensions {width}x{height} exceed the configured limit"
                )
            }
            ImageError::Malformed => f.write_str("image data is corrupt or truncated"),
        }
    }
}

/// Allocation budget while reading image headers and metadata.
const HEADER_ALLOC: u64 = 16 << 20;

fn check_dims(w: u32, h: u32, o: &Options) -> Result<(), ImageError> {
    if w == 0
        || h == 0
        || w > o.max_side
        || h > o.max_side
        || u64::from(w) * u64::from(h) > o.max_pixels
    {
        return Err(ImageError::TooLarge {
            width: w,
            height: h,
        });
    }
    Ok(())
}

fn limits(o: &Options) -> Limits {
    let mut l = Limits::default();
    l.max_image_width = Some(o.max_side);
    l.max_image_height = Some(o.max_side);
    // RGBA16 is the widest layout these decoders produce, plus slack.
    l.max_alloc = Some(o.max_pixels.saturating_mul(8).saturating_add(64 << 20));
    l
}

/// Validate and, if required, convert an upload. Takes ownership so the
/// pass-through path returns the same buffer with no copy.
pub fn process(data: Vec<u8>, o: &Options) -> Result<Processed, ImageError> {
    let kind = sniff(&data).ok_or(ImageError::Unsupported("not a PNG, JPEG or WebP image"))?;
    let format = match kind {
        Kind::Heif => {
            return Err(ImageError::Unsupported(
                "HEIC/HEIF is not supported; set the phone camera to \"Most Compatible\" or upload a JPEG",
            ));
        }
        Kind::Png => ImageFormat::Png,
        Kind::Jpeg => ImageFormat::Jpeg,
        Kind::Webp => ImageFormat::WebP,
    };

    // Header-only dimension check before any pixel allocation. Header
    // parsing can still inflate metadata (e.g. a PNG iCCP chunk), so it gets
    // a small allocation budget of its own.
    let mut header = ImageReader::with_format(Cursor::new(&data[..]), format);
    let mut header_limits = Limits::default();
    header_limits.max_alloc = Some(HEADER_ALLOC);
    header.limits(header_limits);
    let (w, h) = header
        .into_dimensions()
        .map_err(|_| ImageError::Malformed)?;
    check_dims(w, h, o)?;

    let needs_resize = o.max_dimension.is_some_and(|m| w.max(h) > m);
    let passthrough = !needs_resize && (kind == Kind::Png || o.output == OutputFormat::Original);

    if passthrough {
        if kind == Kind::Png {
            validate_png_streaming(&data, o)?;
        }
        return Ok(Processed {
            payload: Payload::Bytes(data),
            mime: kind.mime(),
            width: w,
            height: h,
            converted: false,
        });
    }

    let mut img = decode_oriented(&data, format, o)?;
    drop(data); // the upload buffer is no longer needed
    if let Some(m) = o
        .max_dimension
        .filter(|m| img.width().max(img.height()) > *m)
    {
        img = img.resize(m, m, image::imageops::FilterType::Lanczos3);
    }
    let (width, height) = (img.width(), img.height());
    Ok(Processed {
        payload: Payload::Image(img),
        mime: "image/png",
        width,
        height,
        converted: true,
    })
}

/// Decode every row (CRC + zlib integrity) holding only two rows in memory.
fn validate_png_streaming(data: &[u8], o: &Options) -> Result<(), ImageError> {
    let limits = png::Limits {
        bytes: HEADER_ALLOC as usize * 4,
    };
    let mut reader = png::Decoder::new_with_limits(Cursor::new(data), limits)
        .read_info()
        .map_err(|_| ImageError::Malformed)?;
    let info = reader.info();
    check_dims(info.width, info.height, o)?;
    while reader
        .next_row()
        .map_err(|_| ImageError::Malformed)?
        .is_some()
    {}
    reader.finish().map_err(|_| ImageError::Malformed)
}

/// Decode with limits and apply EXIF orientation, so the pasted pixels look
/// the way the phone showed them.
fn decode_oriented(
    data: &[u8],
    format: ImageFormat,
    o: &Options,
) -> Result<DynamicImage, ImageError> {
    let mut reader = ImageReader::with_format(Cursor::new(data), format);
    reader.limits(limits(o));
    let mut decoder = reader.into_decoder().map_err(|_| ImageError::Malformed)?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(|_| ImageError::Malformed)?;
    img.apply_orientation(orientation);
    Ok(img)
}

/// Lossless PNG with fast deflate: encoding speed matters more than a few
/// percent of size for a clipboard transfer.
pub fn encode_png_into(img: &DynamicImage, w: &mut impl std::io::Write) -> image::ImageResult<()> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    img.write_with_encoder(PngEncoder::new_with_quality(
        w,
        CompressionType::Fast,
        FilterType::Adaptive,
    ))
}

pub fn encode_png(img: &DynamicImage) -> Vec<u8> {
    let mut out = Vec::new();
    encode_png_into(img, &mut out).expect("writing to a Vec cannot fail");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb};

    fn sample(w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(ImageBuffer::from_fn(w, h, |x, y| {
            Rgb([x as u8, y as u8, 7])
        }))
    }

    fn jpeg(img: &DynamicImage) -> Vec<u8> {
        let mut v = Vec::new();
        img.write_to(&mut Cursor::new(&mut v), ImageFormat::Jpeg)
            .unwrap();
        v
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\nxxxx"), Some(Kind::Png));
        assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE0]), Some(Kind::Jpeg));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some(Kind::Webp));
        assert_eq!(sniff(b"\0\0\0\x18ftypheic\0\0\0\0"), Some(Kind::Heif));
        assert_eq!(sniff(b"\0\0\0\x18ftypisom\0\0\0\0"), None);
        assert_eq!(sniff(b"<html>"), None);
        assert_eq!(sniff(b""), None);
    }

    #[test]
    fn png_passes_through_unchanged() {
        let png = encode_png(&sample(20, 10));
        let out = process(png.clone(), &Options::default()).unwrap();
        assert_eq!(out.to_vec(), png);
        assert_eq!(out.mime, "image/png");
        assert!(!out.converted);
        assert_eq!((out.width, out.height), (20, 10));
    }

    #[test]
    fn jpeg_converted_to_png_by_default() {
        let out = process(jpeg(&sample(16, 8)), &Options::default()).unwrap();
        assert_eq!(out.mime, "image/png");
        assert!(out.converted);
        assert_eq!(sniff(&out.to_vec()), Some(Kind::Png));
        assert_eq!((out.width, out.height), (16, 8));
    }

    #[test]
    fn jpeg_original_mode_passes_through() {
        let j = jpeg(&sample(16, 8));
        let o = Options {
            output: OutputFormat::Original,
            ..Options::default()
        };
        let out = process(j.clone(), &o).unwrap();
        assert_eq!(out.to_vec(), j);
        assert_eq!(out.mime, "image/jpeg");
    }

    #[test]
    fn webp_converted() {
        let mut v = Vec::new();
        sample(8, 8)
            .write_to(&mut Cursor::new(&mut v), ImageFormat::WebP)
            .unwrap();
        let out = process(v, &Options::default()).unwrap();
        assert_eq!(out.mime, "image/png");
    }

    /// Insert an EXIF APP1 segment with the given orientation after SOI.
    fn with_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"MM\0\x2a\0\0\0\x08"); // big-endian TIFF, IFD at 8
        tiff.extend_from_slice(&1u16.to_be_bytes()); // 1 entry
        tiff.extend_from_slice(&0x0112u16.to_be_bytes()); // Orientation tag
        tiff.extend_from_slice(&3u16.to_be_bytes()); // SHORT
        tiff.extend_from_slice(&1u32.to_be_bytes()); // count
        tiff.extend_from_slice(&orientation.to_be_bytes());
        tiff.extend_from_slice(&[0, 0]);
        tiff.extend_from_slice(&0u32.to_be_bytes()); // next IFD
        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend_from_slice(&tiff);
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn exif_orientation_applied() {
        let j = with_orientation(&jpeg(&sample(16, 8)), 6); // rotate 90° CW
        let out = process(j, &Options::default()).unwrap();
        assert_eq!((out.width, out.height), (8, 16));
    }

    #[test]
    fn oversized_dimensions_rejected_before_decode() {
        // Valid PNG header + IHDR claiming 100000x100000, no pixel data.
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = b"IHDR".to_vec();
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        let crc = crc32(&ihdr);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&crc.to_be_bytes());
        for (kind, body) in [(&b"IDAT"[..], &b"\x78\x9c"[..]), (b"IEND", b"")] {
            let mut chunk = kind.to_vec();
            chunk.extend_from_slice(body);
            png.extend_from_slice(&(body.len() as u32).to_be_bytes());
            png.extend_from_slice(&chunk);
            png.extend_from_slice(&crc32(&chunk).to_be_bytes());
        }
        let err = process(png, &Options::default()).unwrap_err();
        assert!(matches!(err, ImageError::TooLarge { .. }), "{err:?}");
    }

    #[test]
    fn pixel_budget_enforced() {
        let o = Options {
            max_pixels: 100,
            ..Options::default()
        };
        let err = process(encode_png(&sample(20, 10)), &o).unwrap_err();
        assert_eq!(
            err,
            ImageError::TooLarge {
                width: 20,
                height: 10
            }
        );
    }

    #[test]
    fn truncated_png_rejected() {
        let png = encode_png(&sample(64, 64));
        let cut = png[..png.len() / 2].to_vec();
        assert_eq!(
            process(cut, &Options::default()).unwrap_err(),
            ImageError::Malformed
        );
    }

    #[test]
    fn corrupt_jpeg_rejected() {
        let mut j = jpeg(&sample(64, 64));
        j.truncate(40);
        assert_eq!(
            process(j, &Options::default()).unwrap_err(),
            ImageError::Malformed
        );
    }

    #[test]
    fn non_images_rejected() {
        assert!(matches!(
            process(b"GIF89a....".to_vec(), &Options::default()),
            Err(ImageError::Unsupported(_))
        ));
        assert!(matches!(
            process(b"\0\0\0\x18ftypheic\0\0\0\0".to_vec(), &Options::default()),
            Err(ImageError::Unsupported(_))
        ));
    }

    #[test]
    fn resize_when_requested() {
        let o = Options {
            max_dimension: Some(10),
            ..Options::default()
        };
        let out = process(encode_png(&sample(40, 20)), &o).unwrap();
        assert_eq!((out.width, out.height), (10, 5));
        assert!(out.converted);
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in data {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
        }
        !c
    }
}
