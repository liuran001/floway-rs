//! OpenAI's embeddings by `batchEmbedContents`. The endpoint that is compatible
//! with OpenAI answers the same vectors, but never says how many tokens they
//! took. This one does for `gemini-embedding-2`, though not for
//! `gemini-embedding-001`.
//! <https://ai.google.dev/api/embeddings#method:-models.batchembedcontents>

use anyhow::Result;
use floway_http::HttpHeaders;
use floway_json::{Json, encode_base64, json};
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::compose::send_built;
use floway_upstream_runtime::error::OperationError;
use floway_upstream_runtime::http::{ResponseHead, UpstreamContractError};
use floway_upstream_runtime::ops::{OpenAIEmbeddings, OperationOk, UpstreamCall};
use floway_upstream_runtime::send::Exchange;
use futures_util::{StreamExt as _, stream};

use super::{method, model_id};

/// "at most 100 requests can be in one batch"
const BATCH: usize = 100;

/// How many batches of one request are under way at once.
const AT_ONCE: usize = 4;

/// Refuses a request that the Gemini API has no words for.
fn refusal(message: &str, param: &str) -> OperationError {
    let mut headers = HttpHeaders::new();
    headers.set("content-type", "application/json");
    OperationError::Protocol {
        head: ResponseHead { status: 400, headers },
        error: json!({
            "error": json!({
                "message": message,
                "type": "invalid_request_error",
                "param": param,
                "code": Json::Null,
            }),
        }),
    }
}

/// The texts to embed.
fn texts(request: &Json) -> Result<Vec<&str>, OperationError> {
    let refuse = || {
        refusal(
            "input must be a text or an array of texts; AI Studio takes no tokens",
            "input",
        )
    };
    let input = request.get("input").ok_or_else(refuse)?;
    if let Some(text) = input.as_str() {
        return Ok(vec![text]);
    }
    let texts: Option<Vec<_>> = input.as_array().ok_or_else(refuse)?.iter().map(Json::as_str).collect();
    texts.filter(|texts| !texts.is_empty()).ok_or_else(refuse)
}

/// Whether to answer with base64 rather than numbers.
fn in_base64(request: &Json) -> Result<bool, OperationError> {
    match request.get("encoding_format").filter(|format| !format.is_null()) {
        None => Ok(false),
        Some(format) => match format.as_str() {
            Some("float") => Ok(false),
            Some("base64") => Ok(true),
            _ => Err(refusal(
                "encoding_format must be \"float\" or \"base64\"",
                "encoding_format",
            )),
        },
    }
}

fn batches(call: &UpstreamCall<OpenAIEmbeddings>, texts: &[&str]) -> Result<Vec<OutboundHttpRequest>> {
    let model = format!("models/{}", model_id(&call.model.upstream_model_id));
    let dimensions = call
        .request
        .get("dimensions")
        .filter(|dimensions| !dimensions.is_null());
    let batches = texts.chunks(BATCH).map(|texts| {
        let requests = texts.iter().map(|text| {
            json!({
                "model": model.as_str(),
                "content": json!({ "parts": vec![json!({ "text": *text })] }),
                "outputDimensionality"?: dimensions,
            })
        });
        method(
            call,
            "batchEmbedContents",
            json!({ "requests": requests.collect::<Vec<_>>() }),
        )
    });
    batches.collect()
}

/// The vector of an entry of `embeddings`, as OpenAI writes it.
fn vector(embedding: &Json, in_base64: bool) -> Option<Json> {
    let values = embedding.get("values")?;
    let numbers = values.as_array()?;
    if !in_base64 {
        return Some(values.clone());
    }
    let mut bytes = Vec::with_capacity(numbers.len() * 4);
    for number in numbers {
        bytes.extend((number.as_f64()? as f32).to_le_bytes());
    }
    Some(encode_base64(&bytes).into())
}

/// The vectors of an answer to `count` texts.
fn vectors(answer: &Json, count: usize, in_base64: bool) -> Option<Vec<Json>> {
    let embeddings = answer.get("embeddings")?.as_array()?;
    let vectors: Option<Vec<_>> = embeddings
        .iter()
        .map(|embedding| vector(embedding, in_base64))
        .collect();
    vectors.filter(|vectors| vectors.len() == count)
}

fn tokens(answer: &Json) -> Option<f64> {
    answer.get("usageMetadata")?.get("promptTokenCount")?.as_f64()
}

/// Embeds all texts, in as many batches as it takes. If one fails, so does all
/// of it.
pub async fn embed(call: &UpstreamCall<OpenAIEmbeddings>) -> Exchange<OperationOk<Json>> {
    let asked = texts(&call.request).and_then(|texts| Ok((texts, in_base64(&call.request)?)));
    let (texts, in_base64) = match asked {
        Ok(asked) => asked,
        Err(refusal) => return Exchange::undialed(refusal),
    };
    let requests = match batches(call, &texts) {
        Ok(requests) => requests,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let sent = requests
        .into_iter()
        .map(|request| send_built(call, &call.request, Ok(request)));
    let mut answers = stream::iter(sent).buffered(AT_ONCE);

    let mut dial_started_at = None;
    let mut first_head = None;
    let mut data = Vec::with_capacity(texts.len());
    let mut used = Some(0.0);
    while let Some(answer) = answers.next().await {
        dial_started_at = dial_started_at.or(answer.dial_started_at);
        let failed = |error| Exchange {
            outcome: Err(error),
            dial_started_at,
        };
        let OperationOk { head, body } = match answer.outcome {
            Ok(answer) => answer,
            Err(error) => return failed(error),
        };
        let count = BATCH.min(texts.len() - data.len());
        let Some(vectors) = vectors(&body, count, in_base64) else {
            let message = format!("AI Studio answered {count} texts without an embedding for each");
            let error = UpstreamContractError::new(message, &head, String::new());
            return failed(OperationError::after_head(&head, error));
        };
        for vector in vectors {
            data.push(json!({ "object": "embedding", "index": data.len() as f64, "embedding": vector }));
        }
        used = used.zip(tokens(&body)).map(|(all, more)| all + more);
        first_head.get_or_insert(head);
    }
    let usage = used.map(|tokens| json!({ "prompt_tokens": tokens, "total_tokens": tokens }));
    Exchange {
        outcome: Ok(OperationOk {
            head: first_head.expect("at least one text is asked for"),
            body: json!({
                "object": "list",
                "data": data,
                "model": model_id(&call.model.upstream_model_id),
                "usage"?: usage,
            }),
        }),
        dial_started_at,
    }
}
