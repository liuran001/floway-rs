//! TIFF files that keep their colors as JPEG does, in YCbCr, which the `image`
//! crate leaves out. It is what sharp and scanners write.

use std::io::Cursor;

use anyhow::{Result, bail};
use tiff::ColorType;
use tiff::decoder::{Decoder, DecodingResult};
use tiff::tags::Tag;

use crate::{ImageDimensions, Picture};

/// `None` for a file with other colors.
pub fn decode(bytes: &[u8]) -> Result<Option<Picture>> {
    let mut decoder = Decoder::new(Cursor::new(bytes))?;
    if decoder.colortype()? != ColorType::YCbCr(8) {
        return Ok(None);
    }
    let (width, height) = decoder.dimensions()?;
    let profile = decoder.get_tag_u8_vec(Tag::IccProfile).ok();
    let DecodingResult::U8(mut pixels) = decoder.read_image()? else {
        bail!("A TIFF of 8 bits has samples of another size");
    };
    if pixels.len() != width as usize * height as usize * 3 {
        bail!("A TIFF has {} bytes for {width}x{height} pixels", pixels.len());
    }
    pixels
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .for_each(|pixel| *pixel = rgb(*pixel));
    Ok(Some(Picture {
        size: ImageDimensions { width, height },
        pixels,
        has_alpha: false,
        profile,
    }))
}

/// <https://www.w3.org/Graphics/JPEG/jfif3.pdf>, "Color space"
fn rgb([y, cb, cr]: [u8; 3]) -> [u8; 3] {
    let (y, cb, cr) = (f32::from(y), f32::from(cb) - 128.0, f32::from(cr) - 128.0);
    [y + 1.402 * cr, y - 0.344_136_3 * cb - 0.714_136_3 * cr, y + 1.772 * cb].map(|part| part.round() as u8)
}
