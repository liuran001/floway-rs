//! Port of `common/image-data-url.ts`.

use floway_json::Text;

use super::media_type::MediaType;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base64ImageDataUrl<'u> {
    pub mime_type: String,
    pub base64: &'u str,
}

/// Reads `data:image/<subtype>[;parameter]*;base64,<data>`. The data is not
/// checked.
pub fn parse_base64_image_data_url(url: &str) -> Option<Base64ImageDataUrl<'_>> {
    let scheme = url.get(..5)?;
    if !scheme.eq_ignore_ascii_case("data:") {
        return None;
    }
    let (header, base64) = url[5..].split_once(',')?;
    let (header, encoding) = header.rsplit_once(';')?;
    let mime_type = header.split(';').next().filter(|mime_type| !mime_type.is_empty())?;
    let mime_type = MediaType::parse(mime_type).filter(MediaType::is_image)?;
    encoding.eq_ignore_ascii_case("base64").then(|| Base64ImageDataUrl {
        mime_type: mime_type.essence().to_owned(),
        base64,
    })
}

pub fn is_base64_image_data_url(url: &Text) -> bool {
    match url {
        Text::Inline(url) => parse_base64_image_data_url(url).is_some(),
        Text::Lazy(_) => url
            .match_inline_data_url_prefix()
            .and_then(|matched| MediaType::parse(&matched.mime_type))
            .is_some_and(|mime_type| mime_type.is_image()),
    }
}
