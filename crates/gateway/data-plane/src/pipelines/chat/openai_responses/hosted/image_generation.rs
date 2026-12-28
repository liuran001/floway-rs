//! OpenAI's image generation. Port of
//! `stages/run-hosted-tools/image-generation.ts`.
//!
//! The model writes the prompt. Floway has another model make the image, or
//! change those of the conversation.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Error, Result, anyhow, bail};
use floway_http::HttpHeaders;
use floway_images::dimensions_from_bytes;
use floway_json::{
    Json, JsonObject, ObjectExt, Text, Unspiller, decode_forgiving_base64, json, json_object,
    match_inline_data_url_prefix, string,
};
use floway_protocols::common::media_type::MediaType;
use floway_protocols::common::{BufferedHttpBody, FileContent, UploadedFile};
use floway_protocols::openai_images::{
    ImagesEditsRequest, ImagesEditsSource, is_completed_event, is_error_event, is_partial_image_event,
};
use floway_protocols::openai_responses::{GeneratedItem, ToolPath, tool_entries};
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{OperationOk, Reply};
use floway_upstream_shared::options::Support;
use futures_util::StreamExt;
use futures_util::future::try_join_all;
use futures_util::stream::{self, BoxStream};

use super::super::{TARGETS, input, kind, text};
use super::history::{Expansion, Source as CallSource};
use super::turns::random_id;
use super::{Call, HostedTool, Outcome, Progress, Refusal, Slot};
use crate::pipelines::chat::{Attempt, Protocol, pick_target};
use crate::pipelines::common::Services;
use crate::pipelines::common::errors::stream_error;
use crate::pipelines::common::external_image::{ExternalImage, ExternalImageError, ExternalImageFetcher};
use crate::pipelines::common::image_bytes::{EditFormat, edit_format, sniff};
use crate::pipelines::image::{edit_images, generate_images};

const TOOL: &str = "image_generation";
const ITEM: &str = "image_generation_call";
const DEFAULT_MODEL: &str = "gpt-image-2";
/// How many images one response may ask for.
const ATTEMPT_CAP: usize = 10;
const MAX_RATE_LIMIT_RETRIES: u32 = 2;
const RETRY_CAP_MS: f64 = 60_000.0;
const MAX_REMOTE_BYTES: usize = 50 * 1024 * 1024;

const SIZES: &[&str] = &["1024x1024", "1024x1536", "1536x1024", "auto"];
const QUALITIES: &[&str] = &["low", "medium", "high", "auto"];
const BACKGROUNDS: &[&str] = &["transparent", "opaque", "auto"];
const OUTPUT_FORMATS: &[&str] = &["png", "jpeg"];
const MODERATIONS: &[&str] = &["auto", "low"];
const ACTIONS: &[&str] = &["generate", "edit", "auto"];
const INPUT_FIDELITIES: &[&str] = &["high", "low"];

const KNOWN_FIELDS: [&str; 12] = [
    "type",
    "model",
    "size",
    "quality",
    "background",
    "output_format",
    "output_compression",
    "moderation",
    "partial_images",
    "input_fidelity",
    "input_image_mask",
    "action",
];

/// What of an item says how its image was asked for: `imageReplayInputs`.
const REPLAYED: [&str; 6] = [
    "action",
    "revised_prompt",
    "size",
    "quality",
    "output_format",
    "background",
];

fn is_declaration(tool: &Json) -> bool {
    kind(tool) == TOOL
}

fn stated<'j>(value: &'j Json, name: &str) -> Option<&'j Json> {
    value.get(name).filter(|value| !value.is_null())
}

fn is_remote(url: &str) -> bool {
    let has_scheme = |scheme: &str| {
        url.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    };
    has_scheme("http://") || has_scheme("https://")
}

fn refuse(message: impl Into<String>, param: impl Into<String>, code: &'static str) -> Refusal {
    Refusal {
        message: message.into(),
        param: Some(param.into()),
        kind: "invalid_request_error",
        code: Some(code),
    }
}

/// `ImageSource`: an image that is in the request, or was fetched.
#[derive(Clone)]
struct Image {
    /// As somebody states it.
    mime_type: String,
    content: FileContent,
}

/// `ImageSourceReference`.
enum Source {
    Here(Image),
    Remote {
        url: String,
        /// Where the request has it.
        param: String,
    },
}

/// Why a data URL is no image: the `reason` of an `InputImageDecodeResult`.
enum Undecodable {
    Format,
    Encoding,
    Type(String),
    Base64,
}

/// `parseDataUrlHeader`: the media type of a data URL, whether it says that
/// what follows is Base64, and what follows.
fn split_data_url(url: &str) -> Option<(&str, bool, &str)> {
    url.get(..5).filter(|scheme| scheme.eq_ignore_ascii_case("data:"))?;
    let (header, data) = url[5..].split_once(',')?;
    Some(match header.split_once(';') {
        None => (header, false, data),
        Some((mime_type, parameters)) => {
            let last = parameters.rsplit(';').next().unwrap_or_default();
            (mime_type, last.eq_ignore_ascii_case("base64"), data)
        }
    })
}

fn decoded(base64: &str) -> Option<FileContent> {
    let bytes = decode_forgiving_base64(base64).ok()?;
    Some(FileContent::Bytes(bytes.into()))
}

/// `tryLazyImageSource`. `None` if it has to be read to know whether it is
/// Base64.
fn spilled(base64: Text) -> Option<FileContent> {
    let Text::Lazy(lazy) = &base64 else { return None };
    let byte_length = lazy.strict_binary_base64_decoded_byte_length()?;
    Some(FileContent::LazyBase64 {
        text: base64,
        byte_length,
    })
}

/// The image of an `input_image`: `decodeInputImageDataUrl` and
/// `inspectLazyInputImageUrl`.
fn read_data_url(url: &Text) -> Result<Image, Undecodable> {
    let image_type = |stated: &str| {
        let parsed = MediaType::parse(stated).filter(MediaType::is_image);
        let parsed = parsed.ok_or_else(|| Undecodable::Type(stated.to_owned()))?;
        Ok(parsed.essence().to_owned())
    };
    match url {
        Text::Inline(url) => {
            let (stated, is_base64, data) = split_data_url(url).ok_or(Undecodable::Format)?;
            let mime_type = image_type(stated)?;
            if !is_base64 {
                return Err(Undecodable::Encoding);
            }
            let content = decoded(data).ok_or(Undecodable::Base64)?;
            Ok(Image { mime_type, content })
        }
        Text::Lazy(_) => {
            let found = url.match_inline_data_url_prefix().ok_or(Undecodable::Format)?;
            let mime_type = image_type(&found.mime_type)?;
            let content = spilled(found.rest).ok_or(Undecodable::Base64)?;
            Ok(Image { mime_type, content })
        }
    }
}

/// An image in Base64, in a data URL or not: `decodeInlineImage` and
/// `inspectLazyInlineImage`.
fn read_inline(image: &Text, fallback: &str) -> Option<Image> {
    let mime_type = |stated: Option<&str>| {
        let parsed = stated.and_then(MediaType::parse);
        parsed.map_or_else(|| fallback.to_owned(), |parsed| parsed.essence().to_owned())
    };
    match image {
        Text::Inline(text) => {
            let (stated, data) = match split_data_url(text) {
                Some((_, false, _)) => return None,
                Some((stated, true, data)) => (Some(stated), data),
                None => (None, &**text),
            };
            Some(Image {
                mime_type: mime_type(stated),
                content: decoded(data)?,
            })
        }
        Text::Lazy(_) => {
            let (stated, data) = match image.match_inline_data_url_prefix() {
                Some(found) => (Some(found.mime_type), found.rest),
                None => (None, image.clone()),
            };
            Some(Image {
                mime_type: mime_type(stated.as_deref()),
                content: spilled(data)?,
            })
        }
    }
}

/// `outputFormatMime`.
fn mime_type_of_output(item: &JsonObject) -> &'static str {
    match item.get("output_format").and_then(Json::as_str) {
        Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        _ => "image/png",
    }
}

/// Reads what is needed of the texts that were spilled into files. Images stay
/// where they are, if that suffices.
async fn unspill(services: &Services, payload: &mut JsonObject, is_declared: bool) -> Result<()> {
    let is_needed = move |parent: &JsonObject, name: &str| {
        let is_in = |kind| parent.get("type").and_then(Json::as_str) == Some(kind);
        let lazy = |value: Option<&Json>| {
            let text = value.and_then(Json::as_text);
            text.filter(|text| matches!(text, Text::Lazy(_))).cloned()
        };
        match name {
            "revised_prompt" => is_in(ITEM),
            "image_url" if is_declared && is_in("input_image") => {
                lazy(parent.get(name)).is_some_and(|url| read_data_url(&url).is_err())
            }
            "result" if is_declared && is_in(ITEM) => {
                lazy(parent.get(name)).is_some_and(|image| read_inline(&image, mime_type_of_output(parent)).is_none())
            }
            "input_image_mask" if is_declared && is_in(TOOL) => {
                let url = parent.get(name).and_then(|mask| mask.get("image_url"));
                lazy(url).is_some_and(|url| read_inline(&url, "image/png").is_none())
            }
            _ => false,
        }
    };
    let value = Json::from(payload.clone());
    if !value.contains_lazy_text() {
        return Ok(());
    }
    let read = services.read_files(move |files| Unspiller::new(files).fields(&value, &is_needed));
    if let Some(read) = read.await?.as_object() {
        *payload = read.clone();
    }
    Ok(())
}

/// `ImageGenerationConfig`.
struct Config {
    model: String,
    /// Those that both generations and edits know.
    parameters: JsonObject,
    input_fidelity: Option<Json>,
    partial_images: Option<Json>,
    action: Option<Action>,
    mask: Option<Mask>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Generate,
    Edit,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Generate => "generate",
            Self::Edit => "edit",
        }
    }
}

struct Mask {
    source: Source,
    /// What is wrong with it besides, once it was fetched.
    refusal: Option<Refusal>,
}

/// One of `allowed`, if there is one.
fn choice(tool: &Json, path: ToolPath, name: &str, allowed: &[&str]) -> Result<Option<Json>, Refusal> {
    let Some(value) = stated(tool, name) else {
        return Ok(None);
    };
    if value.as_str().is_some_and(|value| allowed.contains(&value)) {
        return Ok(Some(value.clone()));
    }
    Err(invalid_value(format!("{path}.{name}"), value, allowed))
}

/// `invalidValue`.
fn invalid_value(param: String, value: &Json, allowed: &[&str]) -> Refusal {
    let allowed: Vec<_> = allowed.iter().map(|value| format!("'{value}'")).collect();
    let message = format!(
        "Invalid value: {}. Supported values are: {}.",
        value.stringify().unwrap_or_default(),
        allowed.join(", ")
    );
    refuse(message, param, "invalid_value")
}

/// `integerInRange`.
fn integer(tool: &Json, path: ToolPath, name: &str, max: f64) -> Result<Option<Json>, Refusal> {
    let Some(value) = stated(tool, name) else {
        return Ok(None);
    };
    let param = format!("{path}.{name}");
    let shown = value.as_safe_integer().map_or_else(|| value.clone(), Json::from);
    let shown = shown.stringify().unwrap_or_default();
    match value.as_safe_integer() {
        None => {
            let message = format!("Invalid value: {shown}. Expected an integer in [0, {max}].");
            Err(refuse(message, param, "invalid_value"))
        }
        Some(number) if number < 0.0 => {
            let message = format!("Invalid value: {shown}. Expected an integer >= 0.");
            Err(refuse(message, param, "integer_below_min_value"))
        }
        Some(number) if number > max => {
            let message = format!("Invalid value: {shown}. Expected an integer <= {max}.");
            Err(refuse(message, param, "integer_above_max_value"))
        }
        Some(number) => Ok(Some(number.into())),
    }
}

/// <https://github.com/openai/openai-openapi/blob/5162af98d3147432c14680df789e8e12d4891e6b/openapi.yaml#L51524-L51539>
fn read_mask(tool: &Json, path: ToolPath) -> Result<Option<Mask>, Refusal> {
    let Some(mask) = stated(tool, "input_image_mask") else {
        return Ok(None);
    };
    let path = format!("{path}.input_image_mask");
    let no_image = || invalid_value(path.clone(), mask, &["{ image_url }"]);
    if mask.as_object().is_none() {
        return Err(no_image());
    }
    let has_file = text(mask, "file_id").is_some_and(|file| !file.is_empty());
    let refusal = has_file.then(|| {
        refuse(
            "Floway cannot resolve input_image_mask.file_id; remove file_id and provide image_url alone.",
            format!("{path}.file_id"),
            "unsupported_image_source",
        )
    });
    let url = mask.get("image_url").and_then(Json::as_text);
    let Some(url) = url.filter(|url| !url.is_empty()) else {
        return Err(refusal.unwrap_or_else(no_image));
    };
    let param = format!("{path}.image_url");
    if let Text::Inline(url) = url
        && is_remote(url)
    {
        let source = Source::Remote {
            url: url.to_string(),
            param,
        };
        return Ok(Some(Mask { source, refusal }));
    }
    let image = read_inline(url, "image/png").ok_or_else(|| {
        let message = "image_generation input_image_mask.image_url must contain valid base64 image data.";
        refuse(message, param, "invalid_value")
    })?;
    match refusal {
        Some(refusal) => Err(refusal),
        None => Ok(Some(Mask {
            source: Source::Here(image),
            refusal: None,
        })),
    }
}

impl Config {
    /// `validateHostedImageGenerationEntry`.
    /// <https://developers.openai.com/api/docs/guides/tools-image-generation>
    fn read(tool: &Json, path: ToolPath) -> Result<Self, Refusal> {
        let names = tool.as_object().into_iter().flat_map(|tool| tool.keys());
        if let Some(name) = names.into_iter().find(|name| !KNOWN_FIELDS.contains(&name.as_str())) {
            let param = format!("{path}.{name}");
            return Err(refuse(
                format!("Unknown parameter: '{param}'."),
                param,
                "unknown_parameter",
            ));
        }
        let model = match stated(tool, "model") {
            None => DEFAULT_MODEL,
            Some(model) => model.as_str().filter(|model| !model.is_empty()).ok_or_else(|| {
                let shown = model.stringify().unwrap_or_default();
                let message = format!("Invalid value: {shown}. Expected a non-empty model id.");
                refuse(message, format!("{path}.model"), "invalid_value")
            })?,
        };
        let size = choice(tool, path, "size", SIZES)?;
        let quality = choice(tool, path, "quality", QUALITIES)?;
        let background = choice(tool, path, "background", BACKGROUNDS)?;
        let output_format = choice(tool, path, "output_format", OUTPUT_FORMATS)?;
        let moderation = choice(tool, path, "moderation", MODERATIONS)?;
        let action = choice(tool, path, "action", ACTIONS)?;
        let input_fidelity = choice(tool, path, "input_fidelity", INPUT_FIDELITIES)?;
        let output_compression = integer(tool, path, "output_compression", 100.0)?;
        let partial_images = integer(tool, path, "partial_images", 3.0)?;
        Ok(Self {
            model: model.to_owned(),
            parameters: json_object! {
                "size"?: size,
                "quality"?: quality,
                "output_format"?: output_format,
                "background"?: background,
                "moderation"?: moderation,
                "output_compression"?: output_compression,
            },
            input_fidelity,
            partial_images,
            action: match action.as_ref().and_then(Json::as_str) {
                Some("generate") => Some(Action::Generate),
                Some("edit") => Some(Action::Edit),
                _ => None,
            },
            mask: read_mask(tool, path)?,
        })
    }

    fn wants_partial_images(&self) -> bool {
        self.partial_images.as_ref().and_then(Json::as_f64).unwrap_or(0.0) > 0.0
    }
}

/// `ImageSourceInspection`.
struct Inspection {
    sources: Vec<Source>,
    /// An image that only OpenAI has, which matters for edits.
    unavailable: Option<Refusal>,
}

/// Why the images of a conversation cannot be used.
enum Problem {
    /// As OpenAI refuses it.
    Refused(Refusal),
    /// Something that Floway stored is damaged.
    Broken(String),
}

impl From<Refusal> for Problem {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

/// `invalidRemoteUrlError`.
fn invalid_url(param: String) -> Refusal {
    let message = format!("Invalid '{param}'. Expected a valid URL, but got a value with an invalid format.");
    refuse(message, param, "invalid_value")
}

/// `inputImageDecodeError`.
fn undecodable(param: String, reason: Undecodable) -> Refusal {
    let actual = match reason {
        Undecodable::Format => return invalid_url(param),
        Undecodable::Encoding => "a value without the ';base64' separator.".to_owned(),
        Undecodable::Type(mime_type) => format!("unsupported MIME type '{mime_type}'."),
        Undecodable::Base64 => "an invalid base64-encoded value.".to_owned(),
    };
    let message = format!(
        "Invalid '{param}'. Expected a base64-encoded data URL with an image MIME type (e.g. 'data:image/png;base64,aW1nIGJ5dGVzIGhlcmU='), but got {actual}"
    );
    refuse(message, param, "invalid_value")
}

/// One of the images of `inspectImageSourcesWithCache`. `Err(Ok(_))` is one
/// that only OpenAI has.
fn read_input_image(image: &Json, path: &str) -> Result<Source, Result<Refusal, Refusal>> {
    let url = image.get("image_url").and_then(Json::as_text);
    let url = url.filter(|url| !url.is_empty());
    let has_file = text(image, "file_id").is_some_and(|file| !file.is_empty());
    match (url, has_file) {
        (Some(_), true) => Err(Err(refuse(
            format!(
                "Mutually exclusive parameters: '{path}'. Ensure you are only providing one of: 'file_id' or 'image_url'."
            ),
            path,
            "mutually_exclusive_parameters",
        ))),
        (None, false) => Err(Err(refuse(
            format!(
                "Missing mutually exclusive parameters: '{path}'. Ensure you are providing exactly one of: 'file_id' or 'image_url'."
            ),
            path,
            "missing_mutually_exclusive_parameters",
        ))),
        (None, true) => Err(Ok(refuse(
            "Floway cannot use file IDs as edit sources; provide an inline image data URL or set image_generation.action to 'generate'.",
            format!("{path}.file_id"),
            "unsupported_image_source",
        ))),
        (Some(url), false) => {
            let param = format!("{path}.image_url");
            if let Text::Inline(url) = url
                && is_remote(url)
            {
                return Ok(Source::Remote {
                    url: url.to_string(),
                    param,
                });
            }
            let image = read_data_url(url).map_err(|reason| Err(undecodable(param, reason)))?;
            Ok(Source::Here(image))
        }
    }
}

/// `inspectImageSourcesWithCache`: the images of a conversation, in order.
fn inspect(input: &[Json]) -> Result<Inspection, Problem> {
    let mut inspection = Inspection {
        sources: Vec::new(),
        unavailable: None,
    };
    for (index, item) in input.iter().enumerate() {
        let field = match kind(item) {
            "message" => "content",
            "function_call_output" | "custom_tool_call_output" => "output",
            ITEM => {
                let result = item.get("result").and_then(Json::as_text);
                if let (Some(result), Some(item)) = (result.filter(|result| !result.is_empty()), item.as_object()) {
                    let image = read_inline(result, mime_type_of_output(item)).ok_or_else(|| {
                        Problem::Broken(format!(
                            "Stored image_generation_call at input[{index}] contains invalid result bytes."
                        ))
                    })?;
                    inspection.sources.push(Source::Here(image));
                }
                continue;
            }
            _ => continue,
        };
        let content = item.get(field).and_then(Json::as_array).unwrap_or_default();
        let images = content.iter().enumerate();
        for (at, image) in images.filter(|(_, block)| kind(block) == "input_image") {
            match read_input_image(image, &format!("input[{index}].{field}[{at}]")) {
                Ok(source) => inspection.sources.push(source),
                Err(Ok(unavailable)) => {
                    inspection.unavailable.get_or_insert(unavailable);
                }
                Err(Err(refusal)) => return Err(refusal.into()),
            }
        }
    }
    Ok(inspection)
}

/// `resolveImageOperation`: what is to do, and with which images.
fn resolve(config: &Config, inspection: Inspection) -> Result<(Action, Vec<Source>), Problem> {
    if let Some(unavailable) = inspection.unavailable
        && config.action != Some(Action::Generate)
    {
        return Err(unavailable.into());
    }
    let has_context = !inspection.sources.is_empty() || config.mask.is_some();
    match config.action {
        Some(Action::Edit) if !has_context => Err(Problem::Refused(Refusal {
            message: "ImageGenTool action 'edit' requires an image, mask, or previous context".to_owned(),
            param: Some("input".to_owned()),
            kind: "image_generation_user_error",
            code: None,
        })),
        Some(Action::Generate) => Ok((Action::Generate, Vec::new())),
        None if !has_context => Ok((Action::Generate, Vec::new())),
        _ => Ok((Action::Edit, inspection.sources)),
    }
}

/// `RemoteImageFailure`.
enum RemoteFailure {
    Fetch(ExternalImageError),
    NoImage,
    TooLarge,
}

/// `remoteInputError`: as OpenAI words it.
fn remote_input_refusal(param: String, failure: RemoteFailure) -> Refusal {
    let status = match failure {
        RemoteFailure::Fetch(ExternalImageError::InvalidUrl) => return invalid_url(param),
        RemoteFailure::NoImage | RemoteFailure::Fetch(ExternalImageError::EmptyBody) => {
            return refuse(
                "The image data you provided does not represent a valid image. Please check your input and try again with one of the supported image formats: ['image/jpeg', 'image/png', 'image/gif', 'image/webp'].",
                "input",
                "invalid_value",
            );
        }
        RemoteFailure::Fetch(ExternalImageError::Timeout) => {
            return refuse(
                "Unable to download content from the provided URL before the timeout. Check that the URL is publicly accessible and responds promptly, or upload the file and provide a file_id instead.",
                "url",
                "invalid_value",
            );
        }
        RemoteFailure::Fetch(ExternalImageError::Http(status) | ExternalImageError::InvalidRedirect(status)) => {
            Some(status)
        }
        RemoteFailure::TooLarge
        | RemoteFailure::Fetch(ExternalImageError::TooLarge(_) | ExternalImageError::Transport(_)) => None,
    };
    let message = match status {
        None => "Error while downloading file.".to_owned(),
        Some(status) => format!("Error while downloading file. Upstream status code: {status}."),
    };
    refuse(message, "url", "invalid_value")
}

fn remote_mask_refusal(param: String, failure: &RemoteFailure) -> Refusal {
    if let RemoteFailure::Fetch(ExternalImageError::InvalidUrl) = failure {
        return invalid_url(param);
    }
    Refusal {
        message: "There was an issue with your request. Please check your inputs and try again".to_owned(),
        param: None,
        kind: "invalid_request_error",
        code: None,
    }
}

/// `createRemoteImageMaterializer`.
struct Downloads {
    fetcher: ExternalImageFetcher,
    total: usize,
    /// Where the images begin that `total` counts. The fetcher has them.
    counted: HashSet<usize>,
    images: HashMap<String, Image>,
}

impl Downloads {
    async fn fetch(&mut self, url: &str) -> Result<Image, RemoteFailure> {
        let ExternalImage { data, .. } = self.fetcher.fetch(url).await.map_err(RemoteFailure::Fetch)?;
        let mime_type = sniff(&data).filter(|_| dimensions_from_bytes(&data).is_some());
        let mime_type = mime_type.ok_or(RemoteFailure::NoImage)?;
        let place = data.as_ptr() as usize;
        if !self.counted.contains(&place) {
            if self.total + data.len() > MAX_REMOTE_BYTES {
                return Err(RemoteFailure::TooLarge);
            }
            self.total += data.len();
            self.counted.insert(place);
        }
        let image = Image {
            mime_type: mime_type.to_owned(),
            content: FileContent::Bytes(data),
        };
        self.images.insert(url.to_owned(), image.clone());
        Ok(image)
    }
}

/// `ImageError`.
struct Failure {
    kind: String,
    code: Option<String>,
    message: String,
}

impl Failure {
    fn of_backend(message: impl Into<String>) -> Self {
        Self {
            kind: "image_generation_error".to_owned(),
            code: Some("server_error".to_owned()),
            message: message.into(),
        }
    }

    /// `imageServerErrorTerminal`.
    fn internal(error: &Error) -> Self {
        Self {
            kind: "server_error".to_owned(),
            ..Self::of_backend(error.to_string())
        }
    }

    /// `imageErrorFromStreamEvent`.
    fn of_event(event: &Json) -> Self {
        let field = |name| {
            event
                .get("error")
                .and_then(|error| text(error, name))
                .map(str::to_owned)
        };
        let message = field("message").unwrap_or_else(|| "Image backend stream reported an error.".to_owned());
        let general = Self::of_backend(message);
        Self {
            kind: field("type").unwrap_or(general.kind),
            code: field("code").or(general.code),
            ..general
        }
    }

    /// `imageOutcomeFromOperationError`.
    fn of_response(status: u16, error: Option<&Json>) -> Self {
        let field = |name| error.and_then(|error| text(error, name)).map(str::to_owned);
        Self {
            kind: field("type").unwrap_or_else(|| "image_generation_error".to_owned()),
            code: field("code").or_else(|| (status >= 500).then(|| "server_error".to_owned())),
            message: field("message").unwrap_or_else(|| format!("Image backend returned HTTP {status}")),
        }
    }
}

/// `isRetryableImageError`.
fn is_retryable(code: Option<&Json>, kind: Option<&Json>) -> bool {
    const CODES: [&str; 4] = [
        "EngineOverloaded",
        "server_error",
        "image_generation_server_error",
        "image_generation_failed",
    ];
    [code, kind]
        .into_iter()
        .flatten()
        .any(|value| value.as_str().is_some_and(|value| CODES.contains(&value)))
}

/// An image, with what the backend says about it.
struct Made {
    base64: Json,
    echo: JsonObject,
}

/// `extractEcho`.
fn echo(source: &Json) -> JsonObject {
    let one_of = |name: &str, allowed: &[&str]| {
        let value = source.get(name);
        value.filter(|value| value.as_str().is_some_and(|value| allowed.contains(&value)))
    };
    json_object! {
        "output_format"?: one_of("output_format", OUTPUT_FORMATS),
        "quality"?: one_of("quality", &["low", "medium", "high"]),
        "background"?: one_of("background", &["transparent", "opaque"]),
        "size"?: source.get("size").filter(|size| size.as_str().is_some()),
    }
}

/// `extractImageOutcomeFromResult`.
fn read_result(result: &Json) -> Result<Made, Failure> {
    let first = result.get("data").and_then(Json::as_array).and_then(<[Json]>::first);
    match first
        .and_then(|first| first.get("b64_json"))
        .filter(|image| image.as_str().is_some())
    {
        Some(image) => Ok(Made {
            base64: image.clone(),
            echo: echo(result),
        }),
        None => Err(Failure::of_backend(
            "Image backend response did not contain image bytes.",
        )),
    }
}

fn replayed(item: &JsonObject) -> Json {
    let mut replay = JsonObject::new();
    for name in REPLAYED {
        if let Some(value) = item.get(name) {
            replay.set(name, value.clone());
        }
    }
    replay.into()
}

/// `imageTerminal`.
fn outcome(prompt: &str, action: Action, made: Result<Made, Failure>) -> Outcome {
    let (item, end_events): (_, &[_]) = match made {
        Ok(Made { base64, echo }) => {
            let item = json_object! {
                "type": ITEM,
                "status": "completed",
                "action": action.name(),
                "result": base64,
                "revised_prompt": prompt,
                ..&echo,
            };
            (item, &["response.image_generation_call.completed"])
        }
        Err(Failure { kind, code, message }) => {
            let error = json!({
                "message": message,
                "code": code.map_or(Json::Null, Json::from),
                "type": kind,
                "param": Json::Null,
            });
            let item = json_object! {
                "type": ITEM,
                "status": "failed",
                "result": Json::Null,
                "revised_prompt": prompt,
                "error": error,
            };
            (item, &[])
        }
    };
    Outcome {
        replay: replayed(&item),
        item,
        end_events,
    }
}

/// `parseRetryAfterMs`.
/// <https://github.com/openai/openai-python/blob/d76d8c11c1da9f97aa8a0aaee8ccd44d2bc8f5e7/src/openai/_base_client.py#L789>
fn retry_after_ms(headers: &HttpHeaders, now_ms: i64) -> Option<f64> {
    let number = |value: &str| {
        let number = string::trim(value).parse::<f64>().ok();
        number.filter(|number| number.is_finite() && *number > 0.0)
    };
    let stated = ["retry-after-ms", "x-ms-retry-after-ms"];
    let stated = stated.into_iter().find_map(|name| number(headers.get(name)?));
    stated.or_else(|| {
        let value = headers.get("retry-after")?;
        number(value).map(|seconds| seconds * 1e3).or_else(|| {
            let date = httpdate::parse_http_date(string::trim(value)).ok()?;
            let date = date.duration_since(SystemTime::UNIX_EPOCH).ok()?;
            Some(date.as_secs_f64() * 1e3 - now_ms as f64).filter(|left| *left > 0.0)
        })
    })
}

/// What the image API is asked for.
#[derive(Clone)]
enum Request {
    Generation(Json),
    Edit(ImagesEditsRequest),
}

/// A call that runs: the arguments of `runImageSubRequestWithRetries`.
struct Work {
    services: Services,
    config: Arc<Config>,
    /// The mask of `config`, wherever it was.
    mask: Option<Image>,
    prompt: String,
    action: Action,
    sources: Vec<Image>,
}

/// `prepareEditSources` for one image: a format that OpenAI edits.
/// <https://github.com/openai/openai-node/blob/ec2f57fd0d66e94782656b986d7b3eb03225369c/src/resources/images.ts#L560-L572>
async fn prepare_image(services: &Services, image: &Image) -> Result<(EditFormat, FileContent)> {
    Ok(match edit_format(services, &image.content, &image.mime_type).await? {
        Ok(format) => (format, image.content.clone()),
        Err(bytes) => {
            let webp = services.environment.images.compress_to_webp(bytes, None).await?;
            (EditFormat::Webp, FileContent::Bytes(webp))
        }
    })
}

fn upload(name: &str, (format, content): (EditFormat, FileContent)) -> ImagesEditsSource {
    ImagesEditsSource::Upload(UploadedFile {
        name: format!("{name}.{}", format.extension()),
        media_type: format.mime_type().to_owned(),
        content,
    })
}

impl Work {
    /// `buildGenerationsPayload` and `buildEditsRequest`.
    async fn request(&self) -> Result<Request> {
        let config = &self.config;
        let is_edit = self.action == Action::Edit;
        let partial_images = config.partial_images.as_ref().filter(|_| config.wants_partial_images());
        let parameters = json_object! {
            "prompt": self.prompt.as_str(),
            "n": 1.0,
            ..&config.parameters,
            "input_fidelity"?: config.input_fidelity.as_ref().filter(|_| is_edit),
            "stream"?: partial_images.map(|_| true),
            "partial_images"?: partial_images,
        };
        if !is_edit {
            return Ok(Request::Generation(parameters.into()));
        }
        let images = self.sources.iter().map(|image| prepare_image(&self.services, image));
        let mask = async {
            match &self.mask {
                Some(mask) => prepare_image(&self.services, mask).await.map(Some),
                None => Ok(None),
            }
        };
        let (mut images, mask) = tokio::try_join!(try_join_all(images), mask)?;
        if images.is_empty() {
            // The mask is the image.
            images.extend(mask.clone());
        }
        let images = images.into_iter().enumerate();
        Ok(Request::Edit(ImagesEditsRequest {
            images: images
                .map(|(index, image)| upload(&format!("image_{index}"), image))
                .collect(),
            mask: mask.map(|mask| upload("mask", mask)),
            parameters,
        }))
    }

    /// `runImageSubRequestWithRetries`.
    fn run(self) -> BoxStream<'static, Result<Progress>> {
        let (prompt, action) = (self.prompt.clone(), self.action);
        let steps = async_stream::stream! {
            let request = match self.request().await {
                Ok(request) => request,
                Err(error) => {
                    yield Err(Failure::internal(&error));
                    return;
                }
            };
            let mut retries = 0;
            loop {
                let services = self.services.sub_request();
                let headers = Arc::new(HttpHeaders::new());
                let model = self.config.model.clone();
                let response = match request.clone() {
                    Request::Generation(payload) => generate_images(&services, &headers, model, payload).await,
                    Request::Edit(request) => edit_images(&services, &headers, model, request).await,
                };
                let error = match response {
                    Ok(OperationOk { body: Reply::Body(result), .. }) => {
                        yield read_result(&result).map(Step::Made);
                        return;
                    }
                    Ok(OperationOk { body: Reply::Stream(mut events), .. }) => {
                        let incomplete = || Failure::of_backend("Image backend stream ended without a completed image.");
                        let mut made = Err(incomplete());
                        let mut has_failed = false;
                        while let Some(event) = events.next().await {
                            let event = match event {
                                Ok(event) => event.event,
                                Err(failure) => {
                                    yield Err(Failure::of_backend(stream_error(failure).to_string()));
                                    return;
                                }
                            };
                            if has_failed {
                                continue;
                            }
                            if is_partial_image_event(&event) {
                                yield Ok(Step::Partial(partial_image(&event)));
                            } else if is_completed_event(&event) {
                                let image = event.get("b64_json").filter(|image| image.as_str().is_some());
                                made = image
                                    .map(|image| Made { base64: image.clone(), echo: echo(&event) })
                                    .ok_or_else(incomplete);
                            } else if is_error_event(&event) {
                                made = Err(Failure::of_event(&event));
                                has_failed = true;
                            }
                        }
                        yield made.map(Step::Made);
                        return;
                    }
                    Err(error) => error,
                };
                let (head, body) = match error {
                    OperationError::Transport { error, .. } | OperationError::Internal(error) => {
                        yield Err(Failure::internal(&error));
                        return;
                    }
                    OperationError::Protocol { head, error } => (head, BufferedHttpBody::Json(error)),
                    OperationError::Raw { head, body } => (head, body),
                };
                if head.status != 429 || retries >= MAX_RATE_LIMIT_RETRIES {
                    let error = match &body {
                        BufferedHttpBody::Json(body) => body.get("error").filter(|error| error.as_object().is_some()),
                        _ => None,
                    };
                    yield Err(Failure::of_response(head.status, error));
                    return;
                }
                let base = 1000.0 * f64::from(1u32 << retries);
                let stated = retry_after_ms(&head.headers, services.repo().now_ms());
                let delay = stated.unwrap_or_else(|| base * (1.0 + rand::random::<f64>() * 0.25));
                tokio::time::sleep(Duration::from_secs_f64(delay.min(RETRY_CAP_MS) / 1e3)).await;
                retries += 1;
            }
        };
        steps
            .map(move |step| {
                Ok(match step {
                    Ok(Step::Partial(event)) => Progress::Event(event),
                    Ok(Step::Made(made)) => Progress::Done(outcome(&prompt, action, Ok(made))),
                    Err(failure) => Progress::Done(outcome(&prompt, action, Err(failure))),
                })
            })
            .boxed()
    }
}

enum Step {
    Partial(JsonObject),
    Made(Made),
}

fn partial_image(event: &Json) -> JsonObject {
    let index = event.get("partial_image_index").and_then(Json::as_safe_integer);
    let image = event.get("b64_json").filter(|image| image.as_str().is_some());
    json_object! {
        "type": "response.image_generation_call.partial_image",
        "partial_image_index": index.unwrap_or(0.0),
        "partial_image_b64": image.cloned().unwrap_or_else(|| "".into()),
        ..&echo(event),
    }
}

/// `expandImageGenerationCall`.
fn expand(item: &JsonObject, replay: Option<&Json>) -> Result<Expansion> {
    if replay.is_some_and(|replay| replay.as_object().is_none()) {
        bail!("Invalid image generation replay data");
    }
    let field = |name: &str| item.get(name).and_then(Json::as_str);
    let id = field("id").filter(|id| !id.is_empty()).map(str::to_owned);
    let id = id.unwrap_or_else(|| random_id(GeneratedItem::ImageGenerationCall));
    let mut feedback = Vec::new();
    let output = if field("status") == Some("failed") {
        let error = item.get("error");
        let said = |name| error.and_then(|error| stated(error, name));
        let code = error.and_then(|error| error.get("code")).cloned();
        let is_retryable = is_retryable(code.as_ref(), said("type"));
        let error = json!({
            "type": said("type").cloned().unwrap_or_else(|| "image_generation_error".into()),
            "code": code.unwrap_or_else(|| "server_error".into()),
            "message": said("message").cloned().unwrap_or_else(|| "Image generation failed.".into()),
            "retryable": is_retryable,
        });
        json!({ "ok": false, "error": error })
    } else {
        let image = item.get("result").and_then(Json::as_text);
        if let Some(image) = image.filter(|image| !image.is_empty()) {
            let is_data_url = match image {
                Text::Inline(image) => match_inline_data_url_prefix(image).is_some(),
                Text::Lazy(_) => image.match_inline_data_url_prefix().is_some(),
            };
            let url = if is_data_url {
                image.clone()
            } else {
                let header = format!("data:{};base64,", mime_type_of_output(item));
                Text::concat([&Text::Inline(header.into()), image])
            };
            let content = vec![
                json!({ "type": "input_text", "text": "Generated image:" }),
                json!({ "type": "input_image", "image_url": Json::Text(url), "detail": "auto" }),
            ];
            feedback.push(json!({ "type": "message", "role": "user", "content": content }));
        }
        json!({ "ok": true, "status": "completed", "id": id.as_str() })
    };
    let call = if replay.is_some_and(|replay| *replay == replayed(item)) {
        CallSource::Replay
    } else {
        let prompt = field("revised_prompt").unwrap_or_default();
        CallSource::Synthesized {
            id: format!("cc_from_{id}"),
            arguments: json!({ "prompt": prompt }).stringify()?,
        }
    };
    Ok(Expansion {
        call,
        output: output.stringify()?.into(),
        feedback,
    })
}

pub struct ImageGeneration {
    services: Services,
    /// `None` if the tool is only in the history.
    config: Option<Arc<Config>>,
    mask: Option<Image>,
    /// What the URLs of the request name.
    downloads: HashMap<String, Image>,
    /// How many calls there were.
    attempts: AtomicUsize,
}

impl ImageGeneration {
    /// `None` if the upstream makes images itself, or nothing has to do with
    /// them.
    pub async fn prepare(attempt: Attempt<'_>, payload: &mut JsonObject) -> Result<Option<Self>, OperationError> {
        let model = &attempt.candidate.model;
        let is_native = pick_target(&TARGETS, model.endpoints) == Some(Protocol::OpenAiResponses);
        if is_native && model.options.openai_responses_image_generation != Support::Shim {
            return Ok(None);
        }
        let is_declared = tool_entries(payload).any(|(_, tool)| is_declaration(tool));
        if !is_declared && !input(payload).iter().any(|item| kind(item) == ITEM) {
            return Ok(None);
        }
        let services = attempt.services.clone();
        unspill(&services, payload, is_declared)
            .await
            .map_err(OperationError::Internal)?;
        let mut prepared = Self {
            services,
            config: None,
            mask: None,
            downloads: HashMap::new(),
            attempts: AtomicUsize::new(0),
        };
        let mut config = None;
        for (path, tool) in tool_entries(payload).filter(|(_, tool)| is_declaration(tool)) {
            config = Some(Config::read(tool, path)?);
        }
        let Some(mut config) = config else {
            return Ok(Some(prepared));
        };

        let refused = |problem| match problem {
            Problem::Refused(refusal) => OperationError::from(refusal),
            Problem::Broken(message) => OperationError::Internal(anyhow!(message)),
        };
        let inspection = inspect(input(payload)).map_err(refused)?;
        let remote = inspection.sources.iter().filter_map(|source| match source {
            Source::Remote { url, param } => Some((url.clone(), param.clone())),
            Source::Here(_) => None,
        });
        let remote: Vec<_> = remote.collect();
        resolve(&config, inspection).map_err(refused)?;

        let mut downloads = Downloads {
            fetcher: ExternalImageFetcher::with_defaults(prepared.services.environment.external_resources.clone()),
            total: 0,
            counted: HashSet::new(),
            images: HashMap::new(),
        };
        for (url, param) in remote {
            let fetched = downloads.fetch(&url).await;
            fetched.map_err(|failure| remote_input_refusal(param, failure))?;
        }
        if let Some(mask) = &mut config.mask {
            prepared.mask = Some(match &mask.source {
                Source::Here(image) => image.clone(),
                Source::Remote { url, param } => {
                    let fetched = downloads.fetch(url).await;
                    fetched.map_err(|failure| remote_mask_refusal(param.clone(), &failure))?
                }
            });
            if let Some(refusal) = mask.refusal.take() {
                return Err(refusal.into());
            }
        }
        prepared.downloads = downloads.images;
        prepared.config = Some(Arc::new(config));
        Ok(Some(prepared))
    }

    fn sources(&self, config: &Config, input: &Json) -> Result<(Action, Vec<Image>)> {
        const INVARIANT: &str = "image_generation live source invariant violated after request validation";
        let resolved = inspect(input.as_array().unwrap_or_default()).and_then(|inspection| resolve(config, inspection));
        let (action, sources) = resolved.map_err(|problem| match problem {
            Problem::Refused(refusal) => anyhow!("{INVARIANT}: {}", refusal.message),
            Problem::Broken(message) => anyhow!(message),
        })?;
        let sources = sources.into_iter().map(|source| match source {
            Source::Here(image) => Ok(image),
            Source::Remote { url, .. } => {
                let image = self.downloads.get(&url).cloned();
                image.ok_or_else(|| anyhow!("{INVARIANT}: remote image URL was not materialized"))
            }
        });
        Ok((action, sources.collect::<Result<_>>()?))
    }
}

impl HostedTool for ImageGeneration {
    fn base_name(&self) -> &'static str {
        TOOL
    }

    fn declared_as(&self) -> &'static [&'static str] {
        if self.config.is_some() { &[TOOL] } else { &[] }
    }

    fn canonical(&self, declaration: &Json) -> Json {
        declaration.clone()
    }

    fn function(&self, _: &Json, name: &str) -> Json {
        let prompt = json!({
            "type": "string",
            "description": "Detailed description of the image to generate or the edit to perform.",
        });
        let parameters = json!({
            "type": "object",
            "properties": json!({ "prompt": prompt }),
            "required": Vec::new(),
            "additionalProperties": false,
        });
        json!({
            "type": "function",
            "name": name,
            "description": "Generate an image from a text description, or edit an attached image per instructions. \
                Use it whenever the user asks for a picture, drawing, illustration, photo, diagram, or any visual, \
                or wants to modify an attached image. Generate directly without asking for confirmation, \
                and do not describe or comment on the image after generating it.",
            "parameters": parameters,
            "strict": false,
        })
    }

    fn expand(&self, item: &Json, replay: Option<&Json>) -> Result<Option<Expansion>> {
        let item = item.as_object().filter(|_| kind(item) == ITEM);
        item.map(|item| expand(item, replay)).transpose()
    }

    fn start(&self, call: Call<'_>) -> Result<Slot> {
        let Some(config) = &self.config else {
            bail!("A tool that was not declared was called");
        };
        let prompt = call.arguments.as_ref().and_then(|arguments| arguments.get("prompt"));
        let prompt = prompt.and_then(Json::as_str).unwrap_or_default().to_owned();
        let (action, sources) = self.sources(config, call.input)?;
        let run = if self.attempts.fetch_add(1, Ordering::Relaxed) >= ATTEMPT_CAP {
            let failure = Failure {
                code: Some("tool_call_budget_exhausted".to_owned()),
                ..Failure::of_backend(format!(
                    "Image generation budget ({ATTEMPT_CAP} attempts) reached for this response. Summarize and finish without another image."
                ))
            };
            let done = Progress::Done(outcome(&prompt, Action::Generate, Err(failure)));
            stream::once(async { Ok(done) }).boxed()
        } else {
            let work = Work {
                services: self.services.clone(),
                config: config.clone(),
                mask: self.mask.clone(),
                prompt,
                action,
                sources,
            };
            work.run()
        };
        Ok(Slot {
            id: random_id(GeneratedItem::ImageGenerationCall),
            kind: ITEM,
            start_events: [
                "response.image_generation_call.in_progress",
                "response.image_generation_call.generating",
            ],
            run,
        })
    }
}
