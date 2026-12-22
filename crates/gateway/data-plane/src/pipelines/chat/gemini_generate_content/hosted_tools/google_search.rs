//! Searching the web and its images. Port of `run-hosted-tools/google-search.ts`.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use floway_gateway_web_search::{
    BackendError, ConfiguredBackend, Coordinates, ImageResult, SearchRequest, SearchResult, UserLocation,
    extract_url_hostname, normalize_domain_entry, truncate_preserving_code_points,
};
use floway_images::{SizeCaps, dimensions_from_bytes, fit_within};
use floway_json::{Json, JsonObject, encode_base64, json, string};
use futures_util::future::join_all;

use super::grounding::{Entry, format_search_results};
use super::{Execution, ITERATION_CAP, Tool, missing_credential};
use crate::pipelines::common::Services;
use crate::pipelines::common::external_image::ExternalImageFetcher;
use crate::shared::usage::number;

const MAX_SNIPPET_LENGTH: usize = 2048;
const MAX_QUERIES: usize = 10;

/// What Vertex AI allows.
/// <https://github.com/googleapis/googleapis/blob/bc7e3baa28fbb223fa93782e130260fab8205bfc/google/cloud/aiplatform/v1beta1/tool.proto#L70-L74>
const MAX_EXCLUDED_DOMAINS: usize = 2000;

/// Vertex AI's image search shows the model 2 to 4 images per call and keeps
/// small ones of them in the signature of its `toolResponse`. More are tried
/// than are shown, so that some may be missing.
/// <https://github.com/googleapis/js-genai/blob/904d7ab12c42df6fd841e3b44f8ad0c63e828449/src/types.ts#L2989-L2995>
const MAX_IMAGES: usize = 4;
const MAX_TRIED_IMAGES: usize = 8;
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const IMAGE_TIMEOUT: Duration = Duration::from_secs(10);
const THUMBNAIL_LONG_EDGE: f64 = 768.0;

/// `GoogleSearchConfig`.
#[derive(Default)]
pub struct Config {
    /// What each search shares; its query is still empty.
    request: SearchRequest,
    pub searches_web: bool,
    pub searches_images: bool,
}

fn stated<'j>(value: &'j Json, name: &str) -> Option<&'j Json> {
    value.get(name).filter(|value| !value.is_null())
}

/// `normalizeExcludeDomains`. Like Vertex AI it takes any text, and leaves
/// out what is no domain. Of a URL it takes the host.
/// <https://github.com/googleapis/googleapis/blob/bc7e3baa28fbb223fa93782e130260fab8205bfc/google/cloud/aiplatform/v1beta1/tool.proto#L69-L74>
fn excluded_domains(entries: &[Json], field: &str) -> Result<Vec<String>, String> {
    let mut domains: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for (at, entry) in entries.iter().enumerate() {
        let entry = entry
            .as_str()
            .ok_or_else(|| format!("{field}[{at}] must be a string."))?;
        let entry = string::trim(entry);
        let scheme = entry.split_once("://").map_or("", |(scheme, _)| scheme);
        let is_url = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
        let domain = match is_url {
            true => extract_url_hostname(entry).unwrap_or_default(),
            false => entry.to_owned(),
        };
        if let Some(domain) = normalize_domain_entry(&domain)
            && seen.insert(domain.clone())
        {
            domains.push(domain);
        }
    }
    Ok(domains)
}

/// Days since the epoch of a date in the proleptic Gregorian calendar.
/// <https://howardhinnant.github.io/date_algorithms.html#days_from_civil>
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The next `width` digits of `text`.
fn digits(text: &mut &str, width: usize) -> Option<i64> {
    let (number, rest) = text.split_at_checked(width)?;
    if !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    *text = rest;
    number.parse().ok()
}

fn skip(text: &mut &str, separators: &[char]) -> Option<()> {
    *text = text.strip_prefix(separators)?;
    Some(())
}

/// `Date.parse` of a time in RFC 3339, or of a date alone, in milliseconds
/// since the epoch. Without an offset it is in UTC. As in V8, a day that its
/// month does not have is one of the next.
fn parse_time(mut text: &str) -> Option<i64> {
    let text = &mut text;
    let year = digits(text, 4)?;
    skip(text, &['-'])?;
    let month = digits(text, 2)?;
    skip(text, &['-'])?;
    let day = digits(text, 2)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if text.is_empty() {
        return Some(days * 86_400_000);
    }
    skip(text, &['T', 't', ' '])?;
    let hour = digits(text, 2)?;
    skip(text, &[':'])?;
    let minute = digits(text, 2)?;
    let (mut second, mut millisecond) = (0, 0);
    if skip(text, &[':']).is_some() {
        second = digits(text, 2)?;
        if skip(text, &['.']).is_some() {
            let length = text.bytes().take_while(u8::is_ascii_digit).count();
            let (fraction, rest) = text.split_at(length);
            *text = rest;
            millisecond = format!("{:0<3}", fraction.get(..3).unwrap_or(fraction)).parse().ok()?;
            if length == 0 {
                return None;
            }
        }
    }
    let is_midnight = hour == 24 && (minute, second, millisecond) == (0, 0, 0);
    if !(hour < 24 || is_midnight) || minute > 59 || second > 59 {
        return None;
    }
    let mut offset = 0;
    if skip(text, &['Z', 'z']).is_none() && !text.is_empty() {
        let sign = if text.starts_with('-') { -1 } else { 1 };
        skip(text, &['+', '-'])?;
        let hours = digits(text, 2)?;
        let _ = skip(text, &[':']);
        let minutes = digits(text, 2)?;
        if hours > 23 || minutes > 59 {
            return None;
        }
        offset = sign * (hours * 60 + minutes);
    }
    let minutes = (days * 24 + hour) * 60 + minute - offset;
    text.is_empty().then_some((minutes * 60 + second) * 1000 + millisecond)
}

/// `parseRfc3339Ms`.
fn time(value: Option<&Json>, field: &str) -> Result<Option<i64>, String> {
    let Some(value) = value else { return Ok(None) };
    let text = value.as_str().filter(|text| !string::trim(text).is_empty());
    let text = text.ok_or_else(|| format!("{field} must be a non-empty RFC 3339 timestamp string."))?;
    match parse_time(text) {
        Some(time) => Ok(Some(time)),
        None => Err(format!("{field} is not a valid RFC 3339 timestamp: '{text}'.")),
    }
}

impl Config {
    fn read_search(&mut self, search: &Json, field: &str) -> Result<(), String> {
        let object = |value: &Json, name: &str| match value.as_object() {
            Some(_) => Ok(()),
            None => Err(format!("{name} must be an object.")),
        };
        object(search, field)?;
        if let Some(range) = stated(search, "timeRangeFilter") {
            let field = format!("{field}.timeRangeFilter");
            object(range, &field)?;
            let after = time(range.get("startTime"), &format!("{field}.startTime"))?;
            let before = time(range.get("endTime"), &format!("{field}.endTime"))?;
            let request = &mut self.request;
            request.published_after = after.or(request.published_after);
            request.published_before = before.or(request.published_before);
            if after.zip(before).is_some_and(|(after, before)| after > before) {
                (request.published_after, request.published_before) = (None, None);
            }
        }
        if let Some(types) = stated(search, "searchTypes") {
            object(types, &format!("{field}.searchTypes"))?;
            let (web, images) = (types.get("webSearch").is_some(), types.get("imageSearch").is_some());
            if web || images {
                (self.searches_web, self.searches_images) = (web, images);
            }
        }
        if let Some(domains) = stated(search, "excludeDomains") {
            let field = format!("{field}.excludeDomains");
            let domains = domains
                .as_array()
                .ok_or_else(|| format!("{field} must be an array of domain strings."))?;
            if domains.len() > MAX_EXCLUDED_DOMAINS {
                return Err(format!("{field} accepts at most {MAX_EXCLUDED_DOMAINS} entries."));
            }
            let domains = excluded_domains(domains, &field)?;
            self.request.blocked_domains = Some(domains).filter(|domains| !domains.is_empty());
        }
        Ok(())
    }

    /// `validateAndExtractGoogleSearchConfig`.
    /// <https://github.com/googleapis/js-genai/blob/904d7ab12c42df6fd841e3b44f8ad0c63e828449/src/types.ts#L2983-L3015>
    pub fn read(tools: &[Json], retrieval: Option<&Json>) -> Result<Self, String> {
        let mut config = Self {
            searches_web: true,
            ..Self::default()
        };
        for (at, group) in tools.iter().enumerate() {
            if let Some(search) = group.get("googleSearch") {
                config.read_search(search, &format!("tools[{at}].googleSearch"))?;
            }
            if let Some(search) = group.get("googleSearchRetrieval") {
                if search.as_object().is_none() {
                    return Err(format!("tools[{at}].googleSearchRetrieval must be an object."));
                }
                config.searches_web = true;
            }
        }
        let language = retrieval
            .and_then(|it| it.get("languageCode")?.as_str())
            .map(string::trim);
        config.request.language = language.filter(|language| !language.is_empty()).map(str::to_owned);
        let place = |name| number(retrieval?.get("latLng")?.get(name));
        let coordinates = place("latitude").zip(place("longitude"));
        config.request.user_location = UserLocation {
            coordinates: coordinates.map(|(latitude, longitude)| Coordinates { latitude, longitude }),
            ..UserLocation::default()
        };
        Ok(config)
    }

    fn requests(&self, queries: &[String]) -> Vec<SearchRequest> {
        let request = |query: &String| SearchRequest {
            query: query.clone(),
            ..self.request.clone()
        };
        queries.iter().map(request).collect()
    }
}

/// - <https://github.com/asgeirtj/system_prompts_leaks/blob/a0abff29b629311822fc2b2cfd47cb3434ed2096/Google/gemini-3.1-pro-api.md#L13-L35>
/// - <https://github.com/asgeirtj/system_prompts_leaks/blob/a0abff29b629311822fc2b2cfd47cb3434ed2096/Google/gemini-4-hydrogen-neon-carbon.md#L573-L596>
pub fn declaration(tool: Tool, name: &str) -> Json {
    let (description, queries) = match tool {
        Tool::ImageSearch => (
            "Searches for images based on a list of text queries.",
            "The entities to search for.",
        ),
        _ => (
            "Search the web for relevant information when up-to-date knowledge or factual verification is needed. The results will include relevant snippets from web pages.",
            "The list of queries to issue searches with",
        ),
    };
    let queries = json!({
        "type": "ARRAY",
        "description": queries,
        "items": json!({ "type": "STRING" }),
    });
    json!({
        "name": name,
        "description": description,
        "parameters": json!({
            "type": "OBJECT",
            "properties": json!({ "queries": queries }),
            "required": vec![Json::from("queries")],
        }),
    })
}

/// `extractQueries`.
fn queries(args: Option<&JsonObject>) -> Result<Vec<String>, &'static str> {
    let Some(args) = args else {
        return Err("Arguments must be a JSON object with a non-empty `queries` array.");
    };
    let raw = args
        .get("queries")
        .filter(|it| !it.is_null())
        .or_else(|| args.get("query"));
    let raw = match raw {
        Some(raw) if raw.as_str().is_some() => std::slice::from_ref(raw),
        raw => raw.and_then(Json::as_array).unwrap_or_default(),
    };
    let mut queries: Vec<String> = Vec::new();
    for query in raw.iter().filter_map(Json::as_str).map(string::trim) {
        if !query.is_empty() && !queries.iter().any(|known| known == query) {
            queries.push(query.to_owned());
        }
        if queries.len() == MAX_QUERIES {
            break;
        }
    }
    if queries.is_empty() {
        return Err("`queries` must contain at least one non-empty search query string.");
    }
    Ok(queries)
}

/// Checks a call before it runs.
pub fn plan(tool: Tool, args: Option<&JsonObject>, turn: usize) -> Result<Vec<String>, Box<Execution>> {
    let refuse = |message: String| {
        Box::new(Execution::failed(
            tool,
            args.cloned().unwrap_or_default().into(),
            message,
        ))
    };
    if turn > ITERATION_CAP {
        return Err(refuse(match tool {
            Tool::ImageSearch => format!(
                "Image search iteration limit ({ITERATION_CAP}) reached. Answer using the images already retrieved."
            ),
            _ => format!(
                "Web search iteration limit ({ITERATION_CAP}) reached. Summarize what you have already found and answer the user directly."
            ),
        }));
    }
    queries(args).map_err(|message| refuse(message.to_owned()))
}

/// `renderWebQueryGroup`: what the model reads, and what the client learns.
fn found(result: Result<Vec<SearchResult>, BackendError>, place: &str, chunks: &mut Vec<Json>) -> Vec<Entry> {
    let results = match result {
        Ok(results) => results,
        Err(error) => {
            return vec![Entry {
                index: format!("{place}.1"),
                publication_time: None,
                snippet: format!("Search failed: {}", error.message),
                source_title: String::new(),
                url: String::new(),
            }];
        }
    };
    let entries = results.into_iter().enumerate().map(|(at, item)| {
        let domain = extract_url_hostname(&item.source);
        let title = Some(item.title).filter(|title| !title.is_empty());
        let web = json!({ "uri": item.source.as_str(), "title"?: title.as_deref(), "domain"?: domain.as_deref() });
        chunks.push(json!({ "web": web }));
        let content = item.content.unwrap_or_default();
        Entry {
            index: format!("{place}.{}", at + 1),
            publication_time: item.page_age,
            snippet: truncate_preserving_code_points(&content, MAX_SNIPPET_LENGTH).to_string(),
            source_title: title.or(domain).unwrap_or_else(|| item.source.clone()),
            url: item.source,
        }
    });
    entries.collect()
}

struct Found {
    response: Json,
    parts: Vec<Json>,
    chunks: Vec<Json>,
}

/// An image that a search found, and how the search ranked it.
struct Candidate {
    query: String,
    rank: usize,
    image: ImageResult,
}

/// The first images of each search in turn, up to `MAX_TRIED_IMAGES`.
fn candidates(found: Vec<(String, Vec<ImageResult>)>) -> Vec<Candidate> {
    let mut found: Vec<_> = found
        .into_iter()
        .map(|(query, images)| (query, images.into_iter()))
        .collect();
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for rank in 1.. {
        let mut has_more = false;
        for (query, images) in &mut found {
            let Some(image) = images.next() else { continue };
            has_more = true;
            if !seen.insert(image.image_url.clone()) {
                continue;
            }
            candidates.push(Candidate {
                query: query.clone(),
                rank,
                image,
            });
            if candidates.len() == MAX_TRIED_IMAGES {
                return candidates;
            }
        }
        if !has_more {
            break;
        }
    }
    candidates
}

/// The searches of one attempt.
pub struct Searches {
    services: Services,
    config: Config,
    images: ExternalImageFetcher,
}

impl Searches {
    pub fn new(services: Services, config: Config) -> Self {
        let fetcher = services.environment.external_resources.clone();
        Self {
            services,
            config,
            images: ExternalImageFetcher::new(fetcher, MAX_IMAGE_BYTES, IMAGE_TIMEOUT),
        }
    }

    pub async fn run(self: Arc<Self>, tool: Tool, queries: Vec<String>, turn: usize) -> Result<Execution> {
        let stated: Vec<Json> = queries.iter().map(|query| Json::from(query.as_str())).collect();
        let args = json!({ "queries": stated.clone() });
        let failed = |message: String| {
            let mut execution = Execution::failed(tool, args.clone(), message);
            execution.queries.clone_from(&stated);
            Ok(execution)
        };
        match self.services.web_search.backend().await? {
            ConfiguredBackend::Enabled(_) => {}
            ConfiguredBackend::Disabled => {
                return failed("Web search is not enabled in Floway search settings.".to_owned());
            }
            ConfiguredBackend::MissingCredential(name) => return failed(missing_credential(*name)),
        }
        let found = match tool {
            Tool::ImageSearch => self.search_images(&queries).await?,
            _ => self.search_web(&queries, turn).await?,
        };
        Ok(Execution {
            tool,
            args: args.clone(),
            response: found.response,
            response_parts: found.parts,
            tool_response: args,
            queries: stated,
            chunks: found.chunks,
            url_metadata: Vec::new(),
        })
    }

    async fn search_web(&self, queries: &[String], turn: usize) -> Result<Found> {
        let service = &self.services.web_search;
        let ConfiguredBackend::Enabled(backend) = service.backend().await? else {
            unreachable!("the backend was enabled");
        };
        let key = &self.services.caller.api_key.id;
        let requests = self.config.requests(queries);
        let results = join_all(requests.iter().map(|request| service.search(backend, key, request))).await;
        let mut chunks = Vec::new();
        let mut groups = Vec::new();
        for (at, (query, result)) in queries.iter().zip(results).enumerate() {
            let place = format!("{turn}.{}", at + 1);
            groups.push((query.as_str(), found(result, &place, &mut chunks)));
        }
        let groups = groups.iter().map(|(query, entries)| (Some(*query), entries.as_slice()));
        Ok(Found {
            response: json!({ "result": format_search_results(groups) }),
            parts: Vec::new(),
            chunks,
        })
    }

    /// `fetchCompressedImageThumbnail`, in base64.
    async fn thumbnail(&self, url: &str) -> Option<String> {
        let image = self.images.fetch(url).await.ok()?;
        let size = dimensions_from_bytes(&image.data);
        let media_type = image.media_type.unwrap_or_default().to_ascii_lowercase();
        let media_type = string::trim(media_type.split(';').next().unwrap_or_default()).to_owned();
        let is_known = matches!(
            media_type.as_str(),
            "image/jpeg" | "image/png" | "image/gif" | "image/webp"
        );
        if size.is_none() && !is_known {
            return None;
        }
        let caps = SizeCaps {
            max_long_edge: Some(THUMBNAIL_LONG_EDGE),
            ..SizeCaps::default()
        };
        let target = size.map(|size| fit_within(size, caps));
        // An image that cannot be read is as good as none.
        let webp = self
            .services
            .environment
            .images
            .compress_to_webp(image.data, target)
            .await;
        webp.ok().map(|webp| encode_base64(&webp))
    }

    async fn search_images(&self, queries: &[String]) -> Result<Found> {
        let service = &self.services.web_search;
        let ConfiguredBackend::Enabled(backend) = service.backend().await? else {
            unreachable!("the backend was enabled");
        };
        let key = &self.services.caller.api_key.id;
        let requests = self.config.requests(queries);
        let results = join_all(
            requests
                .iter()
                .map(|request| service.search_images(backend, key, request)),
        )
        .await;
        let mut errors = Vec::new();
        let mut found = Vec::new();
        for (query, result) in queries.iter().zip(results) {
            match result {
                Ok(images) => found.push((query.clone(), images)),
                Err(error) => errors.push(json!({ "query": query.as_str(), "error": error.message })),
            }
        }

        let candidates = candidates(found);
        let thumbnails = join_all(candidates.iter().map(|it| self.thumbnail(&it.image.image_url))).await;
        let has_any = thumbnails.iter().any(Option::is_some);
        let shown = candidates.into_iter().zip(thumbnails);
        // Without an image to show, the model learns at least where they are.
        let shown = shown
            .filter(|(_, thumbnail)| thumbnail.is_some() || !has_any)
            .take(MAX_IMAGES);
        let mut chunks = Vec::new();
        let mut parts: Vec<Json> = Vec::new();
        let mut entries = Vec::new();
        for (Candidate { query, rank, image }, thumbnail) in shown {
            // https://github.com/googleapis/js-genai/blob/904d7ab12c42df6fd841e3b44f8ad0c63e828449/src/types.ts#L3724-L3734
            chunks.push(json!({ "image": json!({
                "imageUri": image.image_url.as_str(),
                "sourceUri"?: image.source_url.as_deref(),
                "domain"?: image.domain.as_deref(),
                "title"?: image.title.as_deref(),
            }) }));
            // `displayName` is how the response refers to its images.
            // - https://github.com/googleapis/googleapis/blob/f7faad9042530b8788756b632ac678aa3c394301/google/cloud/aiplatform/v1beta1/tool.proto#L412-L427
            // - https://github.com/googleapis/js-genai/blob/904d7ab12c42df6fd841e3b44f8ad0c63e828449/src/types.ts#L2238-L2247
            let filename = thumbnail.map(|data| {
                let filename = format!("image_{}.webp", parts.len());
                let inline = json!({ "mimeType": "image/webp", "data": data, "displayName": filename.as_str() });
                parts.push(json!({ "inlineData": inline }));
                filename
            });
            // The fields that `google:image_search` has in `retrieved_images`.
            // https://github.com/asgeirtj/system_prompts_leaks/blob/a0abff29b629311822fc2b2cfd47cb3434ed2096/Google/nano-banana-2-api.md#L63-L86
            entries.push(json!({
                "query": query,
                "rank": rank as u64,
                "image_url": image.image_url,
                "filename"?: filename,
                "landing_page_url"?: image.source_url,
                "scene_description"?: image.description,
                "source_title"?: image.title,
            }));
        }
        Ok(Found {
            response: json!({
                "retrieved_images": entries,
                "errors"?: (!errors.is_empty()).then_some(errors),
            }),
            parts,
            chunks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each as Node.js 26 has it where local time is UTC.
    #[test]
    fn parses_times() {
        let known = [
            ("2024-01-01T00:00:00Z", 1_704_067_200_000),
            ("2024-01-01", 1_704_067_200_000),
            ("2024-01-01T10:00", 1_704_103_200_000),
            ("2024-02-31T00:00:00Z", 1_709_337_600_000),
            ("2024-01-01T24:00:00Z", 1_704_153_600_000),
            ("2024-01-01t00:00:00.1234567z", 1_704_067_200_123),
            ("2024-01-01 00:00:00.5+08:00", 1_704_038_400_500),
            ("2024-01-01T00:00:00-0130", 1_704_072_600_000),
            ("1969-12-31T23:59:59.999Z", -1),
            ("0000-03-01T00:00:00Z", -62_162_035_200_000),
        ];
        for (text, time) in known {
            assert_eq!(parse_time(text), Some(time), "{text}");
        }
        for text in [
            "",
            "x",
            "2024-13-01",
            "2024-01-32",
            "2024-01-01T10Z",
            "2024-01-01T1:00:00Z",
            "2024-01-01T00:00:60Z",
            "2024-01-01T24:00:01Z",
            "2024-01-01T00:00:00.Z",
            "2024-01-01T00:00:00,5Z",
            "2024-01-01T00:00:00+24:00",
            "2024-01-01T00:00:00 +08:00",
            "2024-01-01T00:00:00Zx",
        ] {
            assert_eq!(parse_time(text), None, "{text}");
        }
    }

    #[test]
    fn reads_the_queries_of_a_call() {
        let args = json!({ "queries": vec![Json::from(" a "), Json::from(""), 1.0.into(), "a".into(), "b".into()] });
        assert_eq!(queries(args.as_object()).unwrap(), ["a", "b"]);
        assert_eq!(
            queries(json!({ "queries": Json::Null, "query": "c" }).as_object()).unwrap(),
            ["c"]
        );
        assert!(queries(json!({}).as_object()).is_err());
        assert!(queries(None).is_err());
    }
}
