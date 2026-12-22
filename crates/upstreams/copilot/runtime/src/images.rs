//! Makes the images inside of requests no larger than what models look at.
//! Port of `lib/image-compression.ts` and `stages/compress-images.ts` in
//! `upstreams/copilot/runtime/src/pipelines/chat/common`.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use bytes::Bytes;
use floway_images::{ImageDimensions, SizeCaps, dimensions_from_bytes, fit_within};
use floway_json::{Json, Text, Unspiller, decode_forgiving_base64, encode_base64, json};
use floway_protocols::common::parse_base64_image_data_url;
use floway_upstream_runtime::services::UpstreamServices;
use futures_util::future::try_join_all;

/// Where something is in a payload.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    Key(&'static str),
    At(usize),
}

pub type Path = Vec<Step>;

fn find<'j>(payload: &'j Json, path: &[Step]) -> Option<&'j Json> {
    path.iter().try_fold(payload, |value, step| match step {
        Step::Key(key) => value.get(key),
        Step::At(at) => value.as_array()?.get(*at),
    })
}

fn find_mut<'j>(payload: &'j mut Json, path: &[Step]) -> Option<&'j mut Json> {
    path.iter().try_fold(payload, |value, step| match step {
        Step::Key(key) => value.as_object_mut()?.get_mut(*key),
        Step::At(at) => value.as_array_mut()?.get_mut(*at),
    })
}

/// How a protocol states an image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Spelling {
    /// The `source` of an image of Anthropic's, of the type `base64`.
    Source,
    DataUrl,
}

impl Spelling {
    fn text(self, image: &Json) -> Result<Text> {
        let text = match self {
            Self::Source => image.get("data"),
            Self::DataUrl => Some(image),
        };
        let text = text.and_then(Json::as_text);
        Ok(text.context("Image compressor received an image without data")?.clone())
    }

    fn webp(self, bytes: &[u8]) -> Json {
        let base64 = encode_base64(bytes);
        match self {
            Self::Source => json!({ "type": "base64", "media_type": "image/webp", "data": base64 }),
            Self::DataUrl => format!("data:image/webp;base64,{base64}").into(),
        }
    }
}

struct Image {
    bytes: Bytes,
    target: Option<ImageDimensions>,
}

/// `compressImageDataUrlToWebp`, up to where it is made another image. What is
/// no image inside of the URL stays, as Copilot is to judge it.
fn decode(text: &str, spelling: Spelling, caps: SizeCaps) -> Result<Option<Image>> {
    let base64 = match spelling {
        Spelling::Source => text,
        Spelling::DataUrl => match parse_base64_image_data_url(text) {
            Some(url) => url.base64,
            None => return Ok(None),
        },
    };
    let bytes = decode_forgiving_base64(base64)?;
    let target = dimensions_from_bytes(&bytes).map(|source| fit_within(source, caps));
    Ok(Some(Image {
        bytes: bytes.into(),
        target,
    }))
}

/// Makes the images at `paths` WebP that fits into `caps`. One that is there
/// several times, as screenshots in a long conversation are, is made once.
pub async fn compress(
    services: &UpstreamServices,
    payload: &mut Json,
    paths: Vec<Path>,
    spelling: Spelling,
    caps: SizeCaps,
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let texts = paths.iter().map(|path| {
        let image = find(payload, path).context("An image is where it was found")?;
        spelling.text(image)
    });
    let texts: Vec<Text> = texts.collect::<Result<_>>()?;
    let files = services.files.clone();
    let read = move || -> Result<_> {
        let mut files = Unspiller::new(&files);
        let mut known: HashMap<Arc<str>, usize> = HashMap::new();
        let mut images = Vec::new();
        let mut which = Vec::with_capacity(texts.len());
        for text in &texts {
            let text = files.text(text)?;
            let at = match known.get(&text) {
                Some(at) => *at,
                None => {
                    images.push(decode(&text, spelling, caps)?);
                    known.insert(text, images.len() - 1);
                    images.len() - 1
                }
            };
            which.push(at);
        }
        Ok((images, which))
    };
    let (images, which) = tokio::task::spawn_blocking(read).await??;
    let made = images.into_iter().map(async |image| match image {
        Some(Image { bytes, target }) => {
            let webp = services.images.compress_to_webp(bytes, target).await?;
            anyhow::Ok(Some(spelling.webp(&webp)))
        }
        None => Ok(None),
    });
    let made = try_join_all(made).await?;
    for (path, at) in paths.iter().zip(which) {
        if let (Some(webp), Some(image)) = (&made[at], find_mut(payload, path)) {
            *image = webp.clone();
        }
    }
    Ok(())
}

/// `targetSizeForOpenAIResponsesChat`: beyond which size a model of Responses
/// or Chat Completions throws pixels away, as measured.
///
/// - gpt-4o and gpt-4.1 look at tiles of what fits into 2048 pixels, with a
///   short edge of 768.
/// - gpt-5-mini looks at patches, but of no longer a short edge either.
/// - gpt-5.4 and later look at some 2500 patches of 32 pixels. So do models
///   that are not known, as that is the most any does.
/// - Gemini states no limit. That of the long edge is for what it costs.
pub fn caps_for_responses_or_chat(model: &str) -> SizeCaps {
    let is_small_4_1 = |rest: &str| {
        let rest = rest.strip_prefix('-').unwrap_or(rest);
        rest.starts_with("mini") || rest.starts_with("nano")
    };
    let has_short_edge = model.starts_with("gpt-4o")
        || model.starts_with("gpt-5-mini")
        || model.strip_prefix("gpt-4.1").is_some_and(|rest| !is_small_4_1(rest));
    let is_gemini = model.starts_with("gemini");
    SizeCaps {
        max_long_edge: Some(2048.0),
        max_short_edge: (!is_gemini && has_short_edge).then_some(768.0),
        max_area: (!is_gemini && !has_short_edge).then_some(2_560_000.0),
    }
}
