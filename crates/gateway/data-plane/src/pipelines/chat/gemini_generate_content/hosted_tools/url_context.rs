//! Reading the pages a prompt names. Port of `run-hosted-tools/url-context.ts`.

use std::collections::HashMap;

use anyhow::Result;
use floway_gateway_web_search::{ConfiguredBackend, extract_url_hostname};
use floway_json::{Json, JsonObject, json, string};
use url::Url;

use super::grounding::{Entry, format_search_results};
use super::{Execution, ITERATION_CAP, Tool, missing_credential};
use crate::pipelines::common::Services;

/// Google reads this many pages for one request.
/// <https://ai.google.dev/gemini-api/docs/url-context>
const MAX_URLS: usize = 20;
const MAX_PAGE_BYTES: usize = 65_536;

/// - <https://github.com/googleapis/googleapis/blob/f7faad9042530b8788756b632ac678aa3c394301/google/cloud/aiplatform/v1beta1/content.proto#L720-L738>
/// - <https://github.com/googleapis/js-genai/blob/904d7ab12c42df6fd841e3b44f8ad0c63e828449/src/types.ts#L755-L777>
const SUCCESS: &str = "URL_RETRIEVAL_STATUS_SUCCESS";
const ERROR: &str = "URL_RETRIEVAL_STATUS_ERROR";

/// `validateUrlContextDeclarations`.
pub fn validate(tools: &[Json]) -> Result<(), String> {
    let is_invalid = |tool: &Json| tool.get("urlContext").is_some_and(|it| it.as_object().is_none());
    match tools.iter().position(is_invalid) {
        Some(at) => Err(format!("tools[{at}].urlContext must be an object.")),
        None => Ok(()),
    }
}

/// <https://github.com/asgeirtj/system_prompts_leaks/blob/a0abff29b629311822fc2b2cfd47cb3434ed2096/Google/gemini-3.1-pro-api.md#L39-L61>
pub fn declaration(name: &str) -> Json {
    let urls = json!({
        "type": "ARRAY",
        "description": "The list of URLs to extract content from",
        "items": json!({ "type": "STRING" }),
    });
    json!({
        "name": name,
        "description": "Extract all content from the given list of URLs.",
        "parameters": json!({
            "type": "OBJECT",
            "properties": json!({ "urls": urls }),
            "required": vec![Json::from("urls")],
        }),
    })
}

fn is_http_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

/// `canonicalUrlWithoutFragment`.
fn canonical(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else {
        return raw.to_owned();
    };
    url.set_fragment(None);
    url.into()
}

/// `extractUrls`.
fn urls(args: Option<&JsonObject>) -> Result<Vec<String>, &'static str> {
    let Some(args) = args else {
        return Err("Arguments must be a JSON object with a non-empty `urls` array of HTTP(S) URLs.");
    };
    let raw = args
        .get("urls")
        .filter(|urls| !urls.is_null())
        .or_else(|| args.get("url"));
    let raw = match raw {
        Some(raw) if raw.as_str().is_some() => std::slice::from_ref(raw),
        Some(raw) if raw.as_array().is_some() => raw.as_array().unwrap_or_default(),
        _ => return Err("Missing required `urls` array of HTTP(S) URLs."),
    };
    let mut urls: Vec<String> = Vec::new();
    for url in raw.iter().filter_map(Json::as_str).map(string::trim) {
        if is_http_url(url) && !urls.iter().any(|known| known == url) {
            urls.push(url.to_owned());
        }
    }
    if urls.is_empty() {
        return Err("`urls` must contain at least one valid HTTP or HTTPS URL.");
    }
    Ok(urls)
}

/// What a call asks for: the pages to read, and how many more it named.
pub struct Batch {
    urls: Vec<String>,
    skipped: usize,
}

/// Checks a call before it runs. `fetched` counts the pages of the request.
pub fn plan(args: Option<&JsonObject>, turn: usize, fetched: &mut usize) -> Result<Batch, Box<Execution>> {
    let refuse = |args: Json, message: String| Err(Box::new(Execution::failed(Tool::UrlContext, args, message)));
    let stated = || args.cloned().unwrap_or_default().into();
    if turn > ITERATION_CAP {
        let message =
            format!("URL context iteration limit ({ITERATION_CAP}) reached. Answer using the pages already retrieved.");
        return refuse(stated(), message);
    }
    let mut urls = match urls(args) {
        Ok(urls) => urls,
        Err(message) => return refuse(stated(), message.to_owned()),
    };
    let remaining = MAX_URLS.saturating_sub(*fetched);
    if remaining == 0 {
        let message = format!(
            "URL context limit ({MAX_URLS} URLs per request) reached. Answer using the pages already retrieved."
        );
        return refuse(call_args(&urls), message);
    }
    let skipped = urls.len().saturating_sub(remaining);
    urls.truncate(remaining);
    *fetched += urls.len();
    Ok(Batch { urls, skipped })
}

fn call_args(urls: &[String]) -> Json {
    json!({ "urls": urls.iter().map(|url| Json::from(url.as_str())).collect::<Vec<_>>() })
}

fn metadata(url: &str, status: &str) -> Json {
    json!({ "retrievedUrl": url, "urlRetrievalStatus": status })
}

pub async fn run(services: &Services, batch: Batch, turn: usize) -> Result<Execution> {
    let Batch { urls, skipped } = batch;
    let args = call_args(&urls);
    let failed = |message: String| {
        let mut execution = Execution::failed(Tool::UrlContext, call_args(&urls), message);
        execution.url_metadata = urls.iter().map(|url| metadata(url, ERROR)).collect();
        execution
    };
    let backend = match services.web_search.backend().await? {
        ConfiguredBackend::Enabled(backend) => backend,
        ConfiguredBackend::Disabled => {
            let message = "URL context retrieval requires an enabled web search backend in Floway search settings.";
            return Ok(failed(message.to_owned()));
        }
        ConfiguredBackend::MissingCredential(name) => return Ok(failed(missing_credential(*name))),
    };
    let key = &services.caller.api_key.id;
    let fetched = services
        .web_search
        .fetch_pages(backend, key, &urls, Some(MAX_PAGE_BYTES))
        .await;
    let fetched = match fetched {
        Ok(fetched) => fetched,
        Err(error) => return Ok(failed(error.message)),
    };

    // A backend may name a page by where it was redirected to.
    let exact: HashMap<_, _> = fetched.pages.iter().map(|page| (page.url.as_str(), page)).collect();
    let canonicals: HashMap<_, _> = fetched.pages.iter().map(|page| (canonical(&page.url), page)).collect();
    let failures: HashMap<_, _> = fetched.failures.iter().map(|it| (it.url.as_str(), it)).collect();
    let mut entries = Vec::new();
    let mut url_metadata = Vec::new();
    let mut chunks = Vec::new();
    for (at, url) in urls.iter().enumerate() {
        let page = exact
            .get(url.as_str())
            .or_else(|| canonicals.get(&canonical(url)))
            .copied();
        let page = page.or(match fetched.pages.as_slice() {
            [page] if urls.len() == 1 => Some(page),
            _ => None,
        });
        let index = format!("{turn}.{}", at + 1);
        let Some(page) = page else {
            let failure = failures.get(url.as_str());
            let reason = failure.map(|it| it.message.as_deref().unwrap_or(it.code.as_str()));
            let reason = reason.unwrap_or("unavailable");
            // Vertex AI's `google:browse` refuses in these words.
            entries.push(Entry {
                index,
                publication_time: None,
                snippet: format!("I'm sorry. I'm not able to access the website(s) you've provided ({reason})."),
                source_title: url.clone(),
                url: url.clone(),
            });
            url_metadata.push(metadata(url, ERROR));
            continue;
        };
        let title = page.title.as_deref().filter(|title| !title.is_empty());
        let mut snippet = page.content.clone();
        if page.truncated {
            snippet += &format!("\n\n[Content truncated at {MAX_PAGE_BYTES} bytes.]");
        }
        entries.push(Entry {
            index,
            publication_time: None,
            snippet,
            source_title: title.unwrap_or(&page.url).to_owned(),
            url: page.url.clone(),
        });
        url_metadata.push(metadata(url, SUCCESS));
        let web = json!({
            "uri": page.url.as_str(),
            "title"?: title,
            "domain"?: extract_url_hostname(&page.url),
        });
        chunks.push(json!({ "web": web }));
    }
    let warning =
        (skipped > 0).then(|| format!("Skipped {skipped} URL(s) due to the {MAX_URLS}-URL per-request limit."));
    Ok(Execution {
        tool: Tool::UrlContext,
        args,
        response: json!({
            "result": format_search_results([(None, entries.as_slice())]),
            "warning"?: warning,
        }),
        response_parts: Vec::new(),
        tool_response: json!({ "urlMetadata": url_metadata.clone() }),
        queries: Vec::new(),
        chunks,
        url_metadata,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_urls_of_a_call() {
        let args =
            json!({ "urls": vec![Json::from(" https://a.b/ "), 1.0.into(), "https://a.b/".into(), "ftp://x".into()] });
        assert_eq!(urls(args.as_object()).unwrap(), ["https://a.b/"]);
        assert!(urls(json!({ "url": "https://a.b" }).as_object()).is_ok());
        assert!(urls(json!({}).as_object()).is_err());
        assert!(urls(None).is_err());
        assert_eq!(canonical("HTTPS://A.b#x"), "https://a.b/");
    }
}
