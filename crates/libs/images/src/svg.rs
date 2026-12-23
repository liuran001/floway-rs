//! SVG, which sharp draws with librsvg and `image-size` measures by the
//! attributes of its root element.

use std::borrow::Cow;
use std::io::Read as _;
use std::sync::{Arc, LazyLock};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use flate2::read::GzDecoder;
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::fontdb::{Database, Family, Query};
use resvg::usvg::{FontdbResolver, ImageHrefResolver, Options, Resolvers, Tree};

use crate::{ImageDimensions, MAX_PIXELS, Picture, inside};

/// Where an SVG has to say that it is one.
const HEAD_BYTES: usize = 1000;

/// libvips draws at 72 dots per inch unless it is told otherwise.
/// <https://sharp.pixelplumbing.com/api-constructor>
const DOTS_PER_INCH: f32 = 72.0;

/// How deep elements may be nested. sharp refuses the same depth, a limit of
/// the XML parser of librsvg.
const MAX_DEPTH: u32 = 256;

/// The renderer calls itself for each level, and a thread that runs out of its
/// stack takes the whole process along.
const STACK_BYTES: usize = 64 << 20;

/// A compressed file can be a thousand times as large as it looks.
const MAX_DECOMPRESSED_BYTES: u64 = 64 << 20;

/// Loaded when a text is to be drawn for the first time. The faces that stand
/// in for the generic families are the first there are, as those of the
/// machine are not known beforehand.
static FONTS: LazyLock<FontdbResolver> = LazyLock::new(|| {
    FontdbResolver::new(|| {
        let mut fonts = Database::new();
        fonts.load_system_fonts();
        let knows = |fonts: &Database, family: Family| {
            let families = &[family];
            let query = Query {
                families,
                ..Query::default()
            };
            fonts.query(&query).is_some()
        };
        let first = |fonts: &Database, is_monospaced: bool| {
            let mut faces = fonts.faces().filter(|face| !is_monospaced || face.monospaced);
            faces.find_map(|face| Some(face.families.first()?.0.clone()))
        };
        if let Some(any) = first(&fonts, false) {
            if !knows(&fonts, Family::Serif) {
                fonts.set_serif_family(&any);
            }
            if !knows(&fonts, Family::SansSerif) {
                fonts.set_sans_serif_family(&any);
            }
            if !knows(&fonts, Family::Monospace) {
                fonts.set_monospace_family(first(&fonts, true).unwrap_or(any));
            }
        }
        fonts
    })
});

/// The start tag of the root element: `/<svg\s([^>"']|"[^"]*"|'[^']*')*>/`.
fn root_tag(text: &str) -> Option<&str> {
    text.match_indices("<svg").find_map(|(start, _)| {
        let tag = &text[start..];
        if !tag[4..].starts_with(char::is_whitespace) {
            return None;
        }
        let mut quote = None;
        let end = tag.char_indices().find_map(|(at, char)| {
            match quote {
                Some(open) if open == char => quote = None,
                Some(_) => {}
                None if matches!(char, '"' | '\'') => quote = Some(char),
                None if char == '>' => return Some(at),
                None => {}
            }
            None
        })?;
        Some(&tag[..=end])
    })
}

fn head(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.len().min(HEAD_BYTES)]
}

fn is_compressed(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x1f, 0x8b])
}

fn decompress(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut decompressed = Vec::new();
    let read = GzDecoder::new(bytes)
        .take(MAX_DECOMPRESSED_BYTES + 1)
        .read_to_end(&mut decompressed);
    read.context("The compressed SVG is damaged")?;
    ensure!(
        decompressed.len() as u64 <= MAX_DECOMPRESSED_BYTES,
        "The compressed SVG is too large"
    );
    Ok(decompressed)
}

/// Whether a file can be an SVG, which may be compressed. libvips looks for
/// the same in its head only, and fails on one with a long comment before.
/// <https://github.com/libvips/libvips/blob/v8.18.0/libvips/foreign/svgload.c>
pub fn is_svg(bytes: &[u8]) -> bool {
    is_compressed(bytes) || !head(bytes).contains(&0) && bytes.windows(4).any(|name| name.eq_ignore_ascii_case(b"<svg"))
}

/// Whether `image-size` takes a file for an SVG.
pub fn is_measurable(bytes: &[u8]) -> bool {
    root_tag(&String::from_utf8_lossy(head(bytes))).is_some()
}

/// The value of an attribute, spelled exactly like that or in any case.
fn attribute<'t>(tag: &'t str, name: &str, any_case: bool) -> Option<&'t str> {
    tag.char_indices()
        .filter(|(_, char)| char.is_whitespace())
        .find_map(|(at, space)| {
            let rest = &tag[at + space.len_utf8()..];
            let own = rest.get(..name.len())?;
            if !(own == name || any_case && own.eq_ignore_ascii_case(name)) {
                return None;
            }
            let rest = rest[name.len()..].strip_prefix('=')?;
            let quote = rest.chars().next().filter(|char| matches!(char, '"' | '\''))?;
            let value = &rest[1..];
            Some(&value[..value.find(quote)?]).filter(|value| !value.is_empty())
        })
}

/// `parseLength`: pixels at 96 of them per inch, as browsers count them.
fn length(text: &str) -> Option<f64> {
    let digits = text
        .find(|char: char| !(char.is_ascii_digit() || char == '.'))
        .unwrap_or(text.len());
    let (mantissa, mut unit) = text.split_at(digits);
    let mut exponent = 0;
    if let Some(rest) = unit.strip_prefix('e') {
        let digits = rest.find(|char: char| !char.is_ascii_digit()).unwrap_or(rest.len());
        if digits > 0 {
            exponent = rest[..digits].parse().ok()?;
            unit = &rest[digits..];
        }
    }
    let per_unit = match unit {
        "" | "px" => 1.0,
        "in" => 96.0,
        "cm" => 96.0 / 2.54,
        "mm" => 96.0 / 2.54 / 10.0,
        "m" => 96.0 / 2.54 * 100.0,
        "em" => 16.0,
        "ex" => 8.0,
        "pc" => 96.0 / 72.0 / 12.0,
        "pt" => 96.0 / 72.0,
        _ => return None,
    };
    let value = mantissa.parse::<f64>().ok()? * 10_f64.powi(exponent) * per_unit;
    value.is_finite().then(|| value.round())
}

/// `SVG.calculate` of `image-size`.
/// <https://github.com/image-size/image-size/blob/main/lib/types/svg.ts>
pub fn dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    let text = String::from_utf8_lossy(bytes);
    let tag = root_tag(&text)?;
    let edge = |name| {
        let stated = attribute(tag, name, false).filter(|value| !value.contains('%'));
        stated.and_then(length).filter(|edge| *edge > 0.0)
    };
    let (width, height) = match (edge("width"), edge("height")) {
        (Some(width), Some(height)) => (width, height),
        (width, height) => {
            let view_box = attribute(tag, "viewBox", true)?.trim();
            let bounds = view_box
                .split(|char: char| char == ',' || char.is_whitespace())
                .filter(|bound| !bound.is_empty());
            let mut bounds = bounds.skip(2).map(length);
            let (own_width, own_height) = (bounds.next()??, bounds.next()??);
            match (width, height) {
                (Some(width), _) => (width, (width / (own_width / own_height)).floor()),
                (_, Some(height)) => ((height * (own_width / own_height)).floor(), height),
                _ => (own_width, own_height),
            }
        }
    };
    let edge = |edge: f64| {
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "checked before")]
        let whole = (1.0..=f64::from(u32::MAX)).contains(&edge).then_some(edge as u32);
        whole
    };
    Some(ImageDimensions {
        width: edge(width)?,
        height: edge(height)?,
    })
}

/// Takes the edges out of the root element that are a share of what the image
/// stands in, as it stands in nothing. The rest says how large it is.
fn without_shares(text: &str) -> Cow<'_, str> {
    let Some(tag) = root_tag(text) else {
        return Cow::Borrowed(text);
    };
    let mut own = tag.to_owned();
    for name in ["width", "height"] {
        if let Some(value) = attribute(&own, name, false).filter(|value| value.contains('%')) {
            let share = [format!("{name}=\"{value}\""), format!("{name}='{value}'")];
            own = share.iter().fold(own.clone(), |own, share| own.replacen(share, "", 1));
        }
    }
    if own.len() == tag.len() {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.replacen(tag, &own, 1))
}

/// The size of an SVG at 72 dots per inch. One that does not state it is as
/// large as what it shows.
/// <https://github.com/libvips/libvips/blob/v8.18.0/libvips/foreign/svgload.c>
fn natural_size(text: &str, tree: &Tree) -> (f32, f32) {
    let states = |name| root_tag(text).is_some_and(|tag| attribute(tag, name, name == "viewBox").is_some());
    if !states("viewBox") && !(states("width") && states("height")) {
        let shown = tree.root().abs_stroke_bounding_box();
        if let Some(shown) = shown.filter(|shown| shown.right() > 0.0 && shown.bottom() > 0.0) {
            return (shown.right(), shown.bottom());
        }
    }
    (tree.size().width(), tree.size().height())
}

/// Only what is in the file itself is shown: a client must not see files of
/// this machine. An image in it is held to the limits of one that comes alone.
fn embedded_images() -> ImageHrefResolver<'static> {
    let resolve = ImageHrefResolver::default_data_resolver();
    ImageHrefResolver {
        resolve_data: Box::new(move |mime, data, options, resolvers| {
            let data = match is_compressed(&data) {
                true => Arc::new(decompress(&data).ok()?),
                false => data,
            };
            if let Ok(size) = imagesize::blob_size(&data)
                && size.width as u64 * size.height as u64 > MAX_PIXELS
            {
                return None;
            }
            resolve(mime, data, options, resolvers)
        }),
        resolve_string: Box::new(|_, _, _| None),
    }
}

/// Draws an SVG no larger than `target`, in one step, so that nothing is lost
/// to scaling it afterwards.
pub fn draw(bytes: &[u8], target: Option<ImageDimensions>) -> Result<Picture> {
    std::thread::scope(|scope| {
        let builder = std::thread::Builder::new().stack_size(STACK_BYTES);
        let drawing = builder.spawn_scoped(scope, || draw_here(bytes, target))?;
        drawing.join().map_err(|_| anyhow!("The SVG cannot be drawn"))?
    })
}

fn draw_here(bytes: &[u8], target: Option<ImageDimensions>) -> Result<Picture> {
    let options = Options {
        dpi: DOTS_PER_INCH,
        max_depth: MAX_DEPTH,
        ..Options::default()
    };
    let resolvers = Resolvers {
        image_href: embedded_images(),
        font: &*FONTS,
    };
    let decompressed;
    let bytes = if is_compressed(bytes) {
        decompressed = decompress(bytes)?;
        &decompressed
    } else {
        bytes
    };
    let text = String::from_utf8_lossy(bytes);
    let text = without_shares(&text);
    let tree = Tree::from_str(&text, &options, &resolvers)?;
    let (own_width, own_height) = natural_size(&text, &tree);
    let whole = |edge: f32| {
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a size")]
        let whole = edge.round().max(1.0) as u32;
        whole
    };
    let mut size = ImageDimensions {
        width: whole(own_width),
        height: whole(own_height),
    };
    if let Some(target) = target {
        size = inside(size, target);
    }
    ensure!(
        u64::from(size.width) * u64::from(size.height) <= MAX_PIXELS,
        "Input image exceeds pixel limit"
    );
    let Some(mut drawn) = Pixmap::new(size.width, size.height) else {
        bail!("The image is too large to be drawn");
    };
    #[expect(clippy::cast_precision_loss, reason = "an edge of a picture that fits into memory")]
    let scale = Transform::from_scale(size.width as f32 / own_width, size.height as f32 / own_height);
    resvg::render(&tree, scale, &mut drawn.as_mut());
    Ok(Picture {
        size,
        pixels: drawn.take_demultiplied(),
        has_alpha: true,
        profile: None,
    })
}
