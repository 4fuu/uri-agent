//! Image detection, resizing, and normalization for tool results.

use crate::plugin::ModelToolImage;
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::{DynamicImage, ImageFormat, ImageReader, Limits, imageops::FilterType};
use std::io::Cursor;

pub(crate) const MAX_IMAGE_INPUT_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_IMAGE_BASE64_BYTES: usize = 4_500_000;

const MAX_IMAGE_DIMENSION: u32 = 2_000;
const MAX_DECODE_DIMENSION: u32 = 20_000;
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ImageKind {
    Jpeg,
    Png,
    Gif,
    Webp,
    Bmp,
}

impl ImageKind {
    pub(crate) fn detect(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\xff\xd8\xff") {
            Some(Self::Jpeg)
        } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some(Self::Webp)
        } else if bytes.starts_with(b"BM") && bytes.len() >= 26 {
            Some(Self::Bmp)
        } else {
            None
        }
    }

    pub(crate) fn mime_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
            Self::Bmp => "image/bmp",
        }
    }

    fn format(self) -> ImageFormat {
        match self {
            Self::Jpeg => ImageFormat::Jpeg,
            Self::Png => ImageFormat::Png,
            Self::Gif => ImageFormat::Gif,
            Self::Webp => ImageFormat::WebP,
            Self::Bmp => ImageFormat::Bmp,
        }
    }
}

#[derive(Debug)]
pub(crate) struct PreparedImage {
    pub image: ModelToolImage,
    pub bytes: usize,
    pub width: u32,
    pub height: u32,
    pub original_width: u32,
    pub original_height: u32,
    pub resized: bool,
    pub converted_from: Option<&'static str>,
}

pub(crate) fn image_note(display: &str, prepared: &PreparedImage) -> String {
    let mut output = format!(
        "Read image {display} ({}, {} bytes).\n",
        prepared.image.mime_type, prepared.bytes
    );
    if let Some(converted_from) = prepared.converted_from {
        output.push_str(&format!(
            "[Image converted from {converted_from} to {}.]\n",
            prepared.image.mime_type
        ));
    }
    if prepared.resized {
        let scale = prepared.original_width as f64 / prepared.width.max(1) as f64;
        output.push_str(&format!(
            "[Image: original {}x{}, displayed at {}x{}. Multiply coordinates by {:.2} to map to original image.]\n",
            prepared.original_width,
            prepared.original_height,
            prepared.width,
            prepared.height,
            scale
        ));
    }
    output
}

pub(crate) fn prepare_image(bytes: &[u8], declared_mime: Option<&str>) -> Result<PreparedImage> {
    if bytes.is_empty() {
        bail!("image data is empty");
    }
    if bytes.len() > MAX_IMAGE_INPUT_BYTES {
        bail!(
            "image is above the {} MiB input limit",
            MAX_IMAGE_INPUT_BYTES / (1024 * 1024)
        );
    }
    let Some(kind) = ImageKind::detect(bytes) else {
        if declared_mime.is_some_and(|mime| mime.starts_with("image/")) {
            bail!("image bytes are not a supported image (PNG, JPEG, GIF, WebP, BMP)");
        }
        bail!("not a supported image (PNG, JPEG, GIF, WebP, BMP)");
    };
    let (width, height) = image_dimensions(bytes, kind)?;
    let encoded_len = base64_encoded_len(bytes.len());
    if kind != ImageKind::Bmp
        && width <= MAX_IMAGE_DIMENSION
        && height <= MAX_IMAGE_DIMENSION
        && encoded_len <= MAX_IMAGE_BASE64_BYTES
    {
        return Ok(PreparedImage {
            image: ModelToolImage {
                data: BASE64.encode(bytes),
                mime_type: kind.mime_type().to_string(),
            },
            bytes: bytes.len(),
            width,
            height,
            original_width: width,
            original_height: height,
            resized: false,
            converted_from: None,
        });
    }

    let decoded = decode_image(bytes, kind)?;
    let original_width = decoded.width();
    let original_height = decoded.height();
    let (mut target_width, mut target_height) = fit_dimensions(original_width, original_height);
    let converted_from = (kind == ImageKind::Bmp).then_some(kind.mime_type());

    loop {
        let resized = if target_width == original_width && target_height == original_height {
            decoded.clone()
        } else {
            decoded.resize(target_width, target_height, FilterType::Lanczos3)
        };

        let png = encode_png(&resized)?;
        if base64_encoded_len(png.len()) <= MAX_IMAGE_BASE64_BYTES {
            return Ok(prepared(
                png,
                "image/png",
                resized.width(),
                resized.height(),
                original_width,
                original_height,
                converted_from,
            ));
        }

        for quality in [80, 60, 40] {
            let jpeg = encode_jpeg(&resized, quality)?;
            if base64_encoded_len(jpeg.len()) <= MAX_IMAGE_BASE64_BYTES {
                return Ok(prepared(
                    jpeg,
                    "image/jpeg",
                    resized.width(),
                    resized.height(),
                    original_width,
                    original_height,
                    converted_from,
                ));
            }
        }

        if target_width <= 64 || target_height <= 64 {
            bail!(
                "image cannot be reduced below the {} MiB limit",
                MAX_IMAGE_BASE64_BYTES / (1024 * 1024)
            );
        }
        target_width = (target_width * 3 / 4).max(1);
        target_height = (target_height * 3 / 4).max(1);
    }
}

fn prepared(
    bytes: Vec<u8>,
    mime_type: &str,
    width: u32,
    height: u32,
    original_width: u32,
    original_height: u32,
    converted_from: Option<&'static str>,
) -> PreparedImage {
    PreparedImage {
        image: ModelToolImage {
            data: BASE64.encode(&bytes),
            mime_type: mime_type.to_string(),
        },
        bytes: bytes.len(),
        width,
        height,
        original_width,
        original_height,
        resized: width != original_width || height != original_height,
        converted_from,
    }
}

fn image_dimensions(bytes: &[u8], kind: ImageKind) -> Result<(u32, u32)> {
    ImageReader::with_format(Cursor::new(bytes), kind.format())
        .into_dimensions()
        .context("cannot read image dimensions")
}

fn decode_image(bytes: &[u8], kind: ImageKind) -> Result<DynamicImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), kind.format());
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    reader.decode().context("cannot decode image")
}

fn fit_dimensions(width: u32, height: u32) -> (u32, u32) {
    let width = width.max(1);
    let height = height.max(1);
    if width <= MAX_IMAGE_DIMENSION && height <= MAX_IMAGE_DIMENSION {
        return (width, height);
    }
    let scale =
        (MAX_IMAGE_DIMENSION as f64 / width as f64).min(MAX_IMAGE_DIMENSION as f64 / height as f64);
    (
        ((width as f64 * scale).round() as u32).max(1),
        ((height as f64 * scale).round() as u32).max(1),
    )
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .context("cannot encode image as PNG")?;
    Ok(bytes)
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality);
    encoder
        .encode_image(image)
        .context("cannot encode image as JPEG")?;
    Ok(bytes)
}

fn base64_encoded_len(raw_len: usize) -> usize {
    raw_len.div_ceil(3) * 4
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = RgbImage::from_fn(width, height, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        });
        encode_png(&DynamicImage::ImageRgb8(image)).unwrap()
    }

    #[test]
    fn detects_supported_signatures() {
        assert_eq!(ImageKind::detect(&png(2, 2)), Some(ImageKind::Png));
        assert_eq!(
            ImageKind::detect(b"\xff\xd8\xff\xe0rest"),
            Some(ImageKind::Jpeg)
        );
        assert_eq!(ImageKind::detect(b"GIF89a...."), Some(ImageKind::Gif));
        assert_eq!(
            ImageKind::detect(b"RIFF1234WEBP...."),
            Some(ImageKind::Webp)
        );
        assert_eq!(
            ImageKind::detect(b"BM000000000000000000000000"),
            Some(ImageKind::Bmp)
        );
        assert_eq!(ImageKind::detect(b"not an image"), None);
    }

    #[test]
    fn small_images_pass_through_without_resizing() {
        let bytes = png(32, 16);
        let prepared = prepare_image(&bytes, None).unwrap();
        assert_eq!(prepared.image.mime_type, "image/png");
        assert_eq!((prepared.width, prepared.height), (32, 16));
        assert!(!prepared.resized);
        assert_eq!(BASE64.decode(prepared.image.data).unwrap(), bytes);
    }

    #[test]
    fn large_images_are_resized_below_the_dimension_limit() {
        let bytes = png(2_400, 1_200);
        let prepared = prepare_image(&bytes, None).unwrap();
        assert!(prepared.width <= MAX_IMAGE_DIMENSION);
        assert!(prepared.height <= MAX_IMAGE_DIMENSION);
        assert!(prepared.resized);
        assert!(prepared.image.data.len() <= MAX_IMAGE_BASE64_BYTES);
    }

    #[test]
    fn bmp_images_are_converted_to_png() {
        let mut bytes = Vec::new();
        DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 2, Rgb([0, 255, 0])))
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Bmp)
            .unwrap();
        let prepared = prepare_image(&bytes, Some("image/bmp")).unwrap();
        assert_eq!(prepared.image.mime_type, "image/png");
        assert_eq!(prepared.converted_from, Some("image/bmp"));
    }

    #[test]
    fn rejects_declared_images_with_unsupported_bytes() {
        let error = prepare_image(b"not an image", Some("image/png")).unwrap_err();
        assert!(error.to_string().contains("not a supported image"));
    }
}
