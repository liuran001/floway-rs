//! The images of an edit, for upstreams that only take what is in the request.
//! Port of `resolveOpenAIImagesEditsSourcesToInline`.

use floway_json::{Text, Unspiller, encode_base64, string};
use floway_protocols::common::media_type::MediaType;
use floway_protocols::common::{FileContent, UploadedFile, parse_base64_image_data_url};
use floway_protocols::openai_images::ImagesEditsSource;
use floway_translate::InputError;
use floway_translate::images::InlineImage;
use floway_upstream_runtime::OperationError;

use super::input_error;
use crate::pipelines::common::Services;
use crate::pipelines::common::external_image::{ExternalImage, ExternalImageError, ExternalImageFetcher};
use crate::pipelines::common::image_bytes::{sniff, sniff_base64};

fn invalid(message: String, param: String) -> OperationError {
    input_error(InputError {
        message,
        param: Some(param),
        code: Some("invalid_value".to_owned()),
    })
}

/// The type of an image that somebody states, if it is one of images.
fn stated_type(mime_type: &str) -> Option<String> {
    let parsed = MediaType::parse(mime_type).filter(MediaType::is_image)?;
    Some(parsed.essence().to_owned())
}

async fn of_upload(services: &Services, file: &UploadedFile, index: usize) -> Result<InlineImage, OperationError> {
    let stated = stated_type(&file.media_type);
    let (mime_type, data) = match &file.content {
        FileContent::Bytes(bytes) => {
            let mime_type = sniff(bytes).map(str::to_owned).or(stated);
            (mime_type, encode_base64(bytes).into())
        }
        FileContent::LazyBase64 { text, .. } if stated.is_some() => (stated, text.clone()),
        FileContent::LazyBase64 { text, .. } => {
            let image = text.clone();
            let sniffed = services.read_files(move |files| sniff_base64(&image, files)).await;
            let sniffed = sniffed.map_err(OperationError::Internal)?;
            (sniffed.map(str::to_owned), text.clone())
        }
    };
    let mime_type = mime_type.ok_or_else(|| {
        let message = format!("images[{index}] has unsupported image MIME type '{}'.", file.media_type);
        invalid(message, format!("images[{index}]"))
    })?;
    Ok(InlineImage { mime_type, data })
}

/// An image of which a data URL holds the bytes. `None` if only all of the URL
/// says what it is.
fn of_lazy_url(url: &Text, index: usize) -> Option<Result<InlineImage, OperationError>> {
    let matched = url.match_inline_data_url_prefix()?;
    let image = stated_type(&matched.mime_type).map(|mime_type| InlineImage {
        mime_type,
        data: matched.rest,
    });
    Some(image.ok_or_else(|| {
        let message = format!(
            "images[{index}] has unsupported non-image MIME type '{}'.",
            matched.mime_type
        );
        invalid(message, format!("images[{index}].image_url"))
    }))
}

fn of_data_url(url: &str, index: usize) -> Result<InlineImage, OperationError> {
    let parsed = parse_base64_image_data_url(url).ok_or_else(|| {
        let message = format!("images[{index}] image_url is not a valid base64 image data URL.");
        invalid(message, format!("images[{index}].image_url"))
    })?;
    Ok(InlineImage {
        mime_type: parsed.mime_type,
        data: parsed.base64.into(),
    })
}

fn describe(error: &ExternalImageError) -> String {
    match error {
        ExternalImageError::Http(status) => format!("HTTP {status}"),
        ExternalImageError::TooLarge(limit) => format!("exceeded {limit} byte limit"),
        ExternalImageError::Transport(error) => error.to_string(),
        ExternalImageError::InvalidUrl => "invalid-url".to_owned(),
        ExternalImageError::InvalidRedirect(_) => "invalid-redirect".to_owned(),
        ExternalImageError::EmptyBody => "empty-body".to_owned(),
        ExternalImageError::Timeout => "timeout".to_owned(),
    }
}

/// `resolveOpenAIImagesEditsSourcesToInline`.
pub async fn inline_images(
    services: &Services,
    sources: &[ImagesEditsSource],
) -> Result<Vec<InlineImage>, OperationError> {
    let fetcher = ExternalImageFetcher::with_defaults(services.environment.external_resources.clone());
    let mut images = Vec::with_capacity(sources.len());
    for (index, source) in sources.iter().enumerate() {
        let reference = match source {
            ImagesEditsSource::Upload(file) => {
                images.push(of_upload(services, file, index).await?);
                continue;
            }
            ImagesEditsSource::Inline(reference) | ImagesEditsSource::Reference(reference) => reference,
        };
        let Some(url) = reference.get("image_url").and_then(|url| url.as_text()).cloned() else {
            let message = "Translated image targets do not support 'file_id' image references.";
            return Err(invalid(message.to_owned(), format!("images[{index}].file_id")));
        };
        let url = match url {
            Text::Inline(url) => url,
            lazy @ Text::Lazy(_) => {
                if let Some(image) = of_lazy_url(&lazy, index) {
                    images.push(image?);
                    continue;
                }
                let read = services
                    .read_files(move |files| Unspiller::new(files).text(&lazy))
                    .await;
                read.map_err(|error| OperationError::Internal(error.into()))?
            }
        };
        let scheme = string::trim(&url).get(..5);
        if scheme.is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:")) {
            images.push(of_data_url(&url, index)?);
            continue;
        }

        let param = || format!("images[{index}].image_url");
        let ExternalImage { media_type, data } = fetcher.fetch(&url).await.map_err(|error| {
            let detail = describe(&error);
            invalid(
                format!("Failed to fetch images[{index}] reference URL: {detail}."),
                param(),
            )
        })?;
        let sniffed = sniff(&data).map(str::to_owned);
        let mime_type = sniffed.or_else(|| stated_type(&media_type?)).ok_or_else(|| {
            let message = format!("Fetched images[{index}] reference URL did not contain a supported image.");
            invalid(message, param())
        })?;
        images.push(InlineImage {
            mime_type,
            data: encode_base64(&data).into(),
        });
    }
    Ok(images)
}
