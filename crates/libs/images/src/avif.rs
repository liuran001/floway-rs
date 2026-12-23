//! AVIF, which sharp reads with libheif.

use anyhow::{Result, anyhow};
use av1oxide::Error;
use av1oxide::avif::{self, AvifDecodeConfig};

use crate::{ImageDimensions, MAX_PIXELS, Picture};

fn config() -> AvifDecodeConfig {
    AvifDecodeConfig {
        max_pixels: MAX_PIXELS,
        ..AvifDecodeConfig::default()
    }
}

/// The decoder's own words are Turkish, so a client gets others.
fn failure(error: &Error) -> anyhow::Error {
    tracing::debug!("An AVIF image cannot be decoded: {error}");
    match error {
        Error::Unsupported(_) => anyhow!("The AVIF image uses a feature that is not supported"),
        Error::SizeOverflow { .. } | Error::BudgetExceeded { .. } | Error::AllocationFailed { .. } => {
            anyhow!("The AVIF image is too large")
        }
        _ => anyhow!("The AVIF image is damaged"),
    }
}

pub fn is_avif(bytes: &[u8]) -> bool {
    avif::probe(bytes)
}

/// The size of the picture as it is shown: cropped and turned as the file says.
pub fn dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    let info = avif::parse_info_with(bytes, &config()).ok()?;
    Some(ImageDimensions {
        width: info.width,
        height: info.height,
    })
}

pub fn decode(bytes: &[u8]) -> Result<Picture> {
    let config = config();
    let profile = avif::parse_info_with(bytes, &config)
        .map_err(|error| failure(&error))?
        .icc_profile;
    let decoded = avif::decode_with(bytes, &config).map_err(|error| failure(&error))?;
    let (width, height, has_alpha) = (decoded.width(), decoded.height(), decoded.has_alpha());
    let pixels = match has_alpha {
        true => decoded.to_rgba8().map(|image| image.pixels),
        false => decoded.to_rgb8().map(|image| image.pixels),
    };
    Ok(Picture {
        size: ImageDimensions { width, height },
        pixels: pixels.map_err(|error| failure(&error))?,
        has_alpha,
        profile,
    })
}
