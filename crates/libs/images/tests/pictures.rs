//! Images against what sharp makes of them, see
//! `scripts/golden/pictures.mts`.

use floway_images::{ImageDimensions, compress_to_webp, dimensions_from_bytes};
use floway_json::decode_canonical_base64;
use image::ImageFormat;
use serde::Deserialize;

const COLUMNS: u32 = 6;
const ROWS: u32 = 4;

/// Those of which only the size is compared, as sharp gets them wrong: it
/// squeezes a picture that is both cropped and turned into the edges it had
/// before, and moves a drawing of which only the width is known.
const DISTORTED: [&str; 2] = ["clop_irot_imor.avif", "of no height.svg"];

/// So also those in the colors of print, which libvips knows more exactly.
const INKS: [&str; 2] = ["in four inks.tiff", "in four inks.jpeg"];

/// Decoders interpolate colors differently, and renderers the edges of shapes.
const TOLERANCE: f64 = 12.0;

#[derive(Deserialize)]
struct Made {
    size: (u32, u32),
    parts: Vec<[f64; 4]>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    input: String,
    size: Option<(u32, u32)>,
    original: Option<Made>,
    small: Option<Made>,
}

/// The mean color of each part of an image, as it looks on black.
fn parts(webp: &[u8]) -> Made {
    let image = image::load_from_memory_with_format(webp, ImageFormat::WebP)
        .unwrap()
        .into_rgba8();
    let (width, height) = image.dimensions();
    let mut sums = vec![[0.0; 5]; (COLUMNS * ROWS) as usize];
    for (x, y, pixel) in image.enumerate_pixels() {
        let sum = &mut sums[(y * ROWS / height * COLUMNS + x * COLUMNS / width) as usize];
        let [red, green, blue, alpha] = pixel.0.map(f64::from);
        let seen = |color: f64| color * alpha / 255.0;
        for (sum, value) in sum.iter_mut().zip([seen(red), seen(green), seen(blue), alpha, 1.0]) {
            *sum += value;
        }
    }
    let mean = |[red, green, blue, alpha, count]: [f64; 5]| [red, green, blue, alpha].map(|sum| sum / count);
    Made {
        size: (width, height),
        parts: sums.into_iter().map(mean).collect(),
    }
}

fn differences(case: &Case, input: &[u8], target: Option<ImageDimensions>, expected: Option<&Made>) -> Vec<String> {
    let (made, expected) = match (compress_to_webp(input, target), expected) {
        (Err(_), None) => return Vec::new(),
        (Err(error), Some(_)) => return vec![format!("is refused: {error:#}")],
        (Ok(_), None) => return vec!["is not refused".to_owned()],
        (Ok(made), Some(expected)) => (parts(&made), expected),
    };
    if made.size != expected.size {
        return vec![format!("is {:?} rather than {:?}", made.size, expected.size)];
    }
    if DISTORTED.contains(&case.name.as_str()) || INKS.contains(&case.name.as_str()) {
        return Vec::new();
    }
    let pairs = made.parts.iter().zip(&expected.parts).enumerate();
    let far = pairs.filter(|(_, (made, expected))| {
        let mut channels = made.iter().zip(*expected);
        channels.any(|(made, expected)| (made - expected).abs() > TOLERANCE)
    });
    far.map(|(at, (made, expected))| format!("part {at} is {made:.0?} rather than {expected:.0?}"))
        .collect()
}

#[test]
fn pictures_are_read_alike() {
    let cases: Vec<Case> = serde_json::from_str(include_str!("pictures.generated.json")).unwrap();
    let mut wrong = Vec::new();
    for case in &cases {
        let input = decode_canonical_base64(&case.input).unwrap();
        let size = dimensions_from_bytes(&input).map(|size| (size.width, size.height));
        // `image-size` forgets that an image is turned.
        let turned = case.size.map(|(width, height)| (height, width));
        if size != case.size && !(case.name.contains("irot") && size == turned) {
            wrong.push(format!("{}: read as {size:?} rather than {:?}", case.name, case.size));
        }
        let mut compare = |target, expected: Option<&Made>| {
            let found = differences(case, &input, target, expected);
            wrong.extend(found.into_iter().map(|found| format!("{} {found}", case.name)));
        };
        compare(None, case.original.as_ref());
        if case.size.is_some() {
            let target = ImageDimensions { width: 40, height: 40 };
            compare(Some(target), case.small.as_ref());
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
