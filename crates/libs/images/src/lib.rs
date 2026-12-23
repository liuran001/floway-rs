//! Images that clients send, made smaller before an upstream gets them. Port of
//! `libs/platform/src/image-processor.ts` and of the encoding in
//! `platforms/node/src/sharp-image-processor.ts`.
//!
//! All formats of sharp are read.

mod avif;
mod svg;
mod tiff;

use std::io::Cursor;

use anyhow::{Result, anyhow, bail};
use bytes::Bytes;
use fast_image_resize::images::{TypedImage, TypedImageRef};
use fast_image_resize::pixels::{U8x3, U8x4};
use fast_image_resize::{PixelTrait, Resizer};
use futures_util::future::BoxFuture;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use moxcms::{ColorProfile, DataColorSpace, Layout, TransformOptions};
use webp::Encoder;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDimensions {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SizeCaps {
    pub max_long_edge: Option<f64>,
    pub max_short_edge: Option<f64>,
    pub max_area: Option<f64>,
}

/// The quality of every recompressed image. 82 is above the 75 that photos
/// are usually given, so that screenshots and texts, which are most of what
/// Copilot gets, outlast this pass and the provider's own.
///
/// - <https://developers.google.com/speed/webp/docs/cwebp>
/// - <https://platform.claude.com/docs/en/build-with-claude/vision>
/// - <https://getwebp.com/blog/screenshots-webp-settings-text-ui>
pub const WEBP_QUALITY: u8 = 82;

pub trait ImageProcessor: Send + Sync {
    /// Makes a WebP of any image, scaled down to `target` or, if its size is
    /// not known, as large as it is.
    fn compress_to_webp(&self, input: Bytes, target: Option<ImageDimensions>) -> BoxFuture<'_, Result<Bytes>>;
}

/// sharp's `limitInputPixels`.
/// <https://sharp.pixelplumbing.com/api-constructor>
const MAX_PIXELS: u64 = 0x3FFF * 0x3FFF;

/// The size of an image, from its header. `None` for what is no image.
pub fn dimensions_from_bytes(bytes: &[u8]) -> Option<ImageDimensions> {
    if avif::is_avif(bytes) {
        return avif::dimensions(bytes);
    }
    if svg::is_measurable(bytes) {
        return svg::dimensions(bytes);
    }
    let size = imagesize::blob_size(bytes).ok()?;
    Some(ImageDimensions {
        width: u32::try_from(size.width).ok()?,
        height: u32::try_from(size.height).ok()?,
    })
}

/// Scales `source` down, never up, until it is within each of `caps`: what a
/// provider does with an image, so nothing is sent that it would discard.
pub fn fit_within(source: ImageDimensions, caps: SizeCaps) -> ImageDimensions {
    let (width, height) = (f64::from(source.width), f64::from(source.height));
    let factors = [
        caps.max_long_edge.map(|cap| cap / width.max(height)),
        caps.max_short_edge.map(|cap| cap / width.min(height)),
        caps.max_area.map(|cap| (cap / (width * height)).sqrt()),
    ];
    let scale = factors.into_iter().flatten().fold(1.0, f64::min);
    if scale >= 1.0 {
        return source;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a size that is less than `source`"
    )]
    let scaled = |edge: f64| (edge * scale).round() as u32;
    ImageDimensions {
        width: scaled(width),
        height: scaled(height),
    }
}

/// `fit: 'inside'`: the largest size within `target` that keeps the shape.
fn inside(source: ImageDimensions, target: ImageDimensions) -> ImageDimensions {
    let shrink = |from: u32, to: u32| f64::from(to) / f64::from(from.max(1));
    let scale = shrink(source.width, target.width).min(shrink(source.height, target.height));
    let fitted = fit_within(
        source,
        SizeCaps {
            max_long_edge: Some(scale * f64::from(source.width.max(source.height))),
            ..SizeCaps::default()
        },
    );
    ImageDimensions {
        width: fitted.width.max(1),
        height: fitted.height.max(1),
    }
}

/// The colors of an image in the color space that readers of WebP expect.
fn to_srgb(pixels: &mut Vec<u8>, layout: Layout, profile: &[u8]) -> Result<()> {
    let source = ColorProfile::new_from_slice(profile)?;
    // The decoder has made RGB of all other colors already.
    if source.color_space != DataColorSpace::Rgb {
        return Ok(());
    }
    let srgb = ColorProfile::new_srgb();
    let transform = source.create_transform_8bit(layout, &srgb, layout, TransformOptions::default())?;
    let mut converted = vec![0; pixels.len()];
    transform.transform(pixels, &mut converted)?;
    *pixels = converted;
    Ok(())
}

/// What a decoder makes of a file: RGB or RGBA of 8 bits each.
struct Picture {
    size: ImageDimensions,
    pixels: Vec<u8>,
    has_alpha: bool,
    /// The ICC profile of its colors.
    profile: Option<Vec<u8>>,
}

/// Reads an image. One that is drawn rather than stored is made as large as
/// `target` right away.
fn read(input: &[u8], target: Option<ImageDimensions>) -> Result<Picture> {
    if avif::is_avif(input) {
        return avif::decode(input);
    }
    if svg::is_svg(input) {
        return svg::draw(input, target);
    }
    let reader = ImageReader::new(Cursor::new(input)).with_guessed_format()?;
    if reader.format().is_none() {
        bail!("Input buffer contains unsupported image format");
    }
    if reader.format() == Some(ImageFormat::Tiff)
        && let Some(picture) = tiff::decode(input)?
    {
        return Ok(picture);
    }
    let mut decoder = reader.into_decoder()?;
    let profile = decoder.icc_profile()?;
    let decoded = DynamicImage::from_decoder(decoder)?;
    let has_alpha = decoded.color().has_alpha();
    Ok(Picture {
        size: ImageDimensions {
            width: decoded.width(),
            height: decoded.height(),
        },
        pixels: match has_alpha {
            true => decoded.into_rgba8().into_raw(),
            false => decoded.into_rgb8().into_raw(),
        },
        has_alpha,
        profile,
    })
}

/// Names the type of the pixels, since `Resizer::resize` brings in the code for
/// every type there is.
fn resize<P: PixelTrait>(pixels: &[u8], source: ImageDimensions, size: ImageDimensions) -> Result<Vec<u8>> {
    let original = TypedImageRef::<P>::from_buffer(source.width, source.height, pixels)?;
    let mut resized = vec![0; size.width as usize * size.height as usize * P::size()];
    let mut target = TypedImage::<P>::from_buffer(size.width, size.height, &mut resized)?;
    Resizer::new().resize_typed(&original, &mut target, None)?;
    Ok(resized)
}

/// Encodes an image anew. This takes a while, so not on a thread that serves
/// requests.
pub fn compress_to_webp(input: &[u8], target: Option<ImageDimensions>) -> Result<Vec<u8>> {
    let Picture {
        size: source,
        mut pixels,
        has_alpha,
        profile,
    } = read(input, target)?;
    let layout = match has_alpha {
        true => Layout::Rgba,
        false => Layout::Rgb,
    };
    // A profile that cannot be read says nothing about the image.
    if let Some(profile) = profile
        && let Err(error) = to_srgb(&mut pixels, layout, &profile)
    {
        tracing::debug!("An image's color profile is ignored: {error:#}");
    }
    let size = target.map_or(source, |target| inside(source, target));
    if size != source {
        pixels = match has_alpha {
            true => resize::<U8x4>(&pixels, source, size)?,
            false => resize::<U8x3>(&pixels, source, size)?,
        };
    }
    let encoder = match has_alpha {
        true => Encoder::from_rgba(&pixels, size.width, size.height),
        false => Encoder::from_rgb(&pixels, size.width, size.height),
    };
    let encoded = encoder.encode_simple(false, f32::from(WEBP_QUALITY));
    let encoded = encoded.map_err(|error| anyhow!("The image cannot be encoded as WebP: {error:?}"))?;
    Ok(encoded.to_vec())
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use image::{Rgb, RgbImage, Rgba, RgbaImage};

    use super::*;

    fn size(width: u32, height: u32) -> ImageDimensions {
        ImageDimensions { width, height }
    }

    fn encoded(image: impl Into<DynamicImage>, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image.into().write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    #[test]
    fn survives_drawings_made_to_break_it() {
        let nested = |depth: usize, part: &str| {
            let (open, close) = (part.repeat(depth), "</g>".repeat(depth));
            format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"9\" height=\"9\">{open}<path d=\"M0 0h9v9\"/>{close}</svg>"
            )
        };
        let group = "<g opacity=\".9\" transform=\"rotate(1)\">";
        assert!(compress_to_webp(nested(250, group).as_bytes(), None).is_ok());
        for depth in [300, 1000, 100_000] {
            assert!(compress_to_webp(nested(depth, group).as_bytes(), None).is_err());
        }
        let mut bomb = GzEncoder::new(Vec::new(), Compression::fast());
        for _ in 0..80 {
            bomb.write_all(&vec![b' '; 1 << 20]).unwrap();
        }
        let refused = compress_to_webp(&bomb.finish().unwrap(), None).unwrap_err();
        assert_eq!(refused.to_string(), "The compressed SVG is too large");
    }

    #[test]
    fn scales_down_to_every_cap() {
        let caps = |long, short, area| SizeCaps {
            max_long_edge: long,
            max_short_edge: short,
            max_area: area,
        };
        assert_eq!(fit_within(size(4000, 3000), caps(None, None, None)), size(4000, 3000));
        assert_eq!(
            fit_within(size(4000, 3000), caps(Some(768.0), None, None)),
            size(768, 576)
        );
        assert_eq!(
            fit_within(size(3000, 4000), caps(Some(2048.0), Some(768.0), None)),
            size(768, 1024)
        );
        assert_eq!(
            fit_within(size(2000, 1000), caps(None, None, Some(500_000.0))),
            size(1000, 500)
        );
        assert_eq!(fit_within(size(10, 10), caps(Some(768.0), None, None)), size(10, 10));
        assert_eq!(inside(size(400, 300), size(100, 100)), size(100, 75));
        assert_eq!(inside(size(4000, 1), size(100, 1)), size(100, 1));
        assert_eq!(inside(size(40, 30), size(100, 100)), size(40, 30));
    }

    #[test]
    fn makes_webp_of_images() {
        let color = Rgb([200, 30, 60]);
        let source = RgbImage::from_pixel(64, 32, color);
        for format in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            ImageFormat::Gif,
            ImageFormat::Tiff,
            ImageFormat::WebP,
        ] {
            let bytes = encoded(source.clone(), format);
            assert_eq!(dimensions_from_bytes(&bytes), Some(size(64, 32)), "{format:?}");
            let webp = compress_to_webp(&bytes, Some(size(16, 16))).unwrap();
            let read = image::load_from_memory_with_format(&webp, ImageFormat::WebP)
                .unwrap()
                .into_rgb8();
            assert_eq!(read.dimensions(), (16, 8), "{format:?}");
            let near = read
                .get_pixel(8, 4)
                .0
                .iter()
                .zip(color.0)
                .all(|(a, b)| a.abs_diff(b) < 8);
            assert!(near, "{format:?}: {:?}", read.get_pixel(8, 4));
        }
    }

    #[test]
    fn keeps_transparency() {
        let mut source = RgbaImage::from_pixel(8, 8, Rgba([0, 0, 0, 0]));
        source.put_pixel(0, 0, Rgba([255, 255, 255, 255]));
        let webp = compress_to_webp(&encoded(source, ImageFormat::Png), None).unwrap();
        let read = image::load_from_memory(&webp).unwrap().into_rgba8();
        assert_eq!(read.dimensions(), (8, 8));
        assert_eq!((read.get_pixel(0, 0).0[3], read.get_pixel(5, 5).0[3]), (255, 0));
    }

    #[test]
    fn refuses_what_is_no_image() {
        assert_eq!(dimensions_from_bytes(b"<html>"), None);
        assert!(compress_to_webp(b"<html>", None).is_err());
        assert!(compress_to_webp(b"\x89PNG\r\n\x1a\nrest", None).is_err());
    }
}
