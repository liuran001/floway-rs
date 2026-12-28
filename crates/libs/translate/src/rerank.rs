//! Port of `rerank`: requests and answers between the rerank APIs of Cohere,
//! Jina, Voyage and DashScope.

use floway_json::{Json, JsonObject, ObjectExt, SpilledTextError, json, json_object};
use floway_protocols::rerank::RerankProtocol;

use crate::shared::present;

/// What is wrong with a request or an answer, or why an upstream cannot take a
/// request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct RerankError(pub String);

impl From<SpilledTextError> for RerankError {
    fn from(error: SpilledTextError) -> Self {
        Self(error.to_string())
    }
}

type Result<T> = std::result::Result<T, RerankError>;

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(RerankError(message.into()))
}

/// `CanonicalRerankRequest`. A query or a document is a text or an object.
#[derive(Debug, Clone, PartialEq)]
pub struct RerankRequest {
    pub source: RerankProtocol,
    pub model: String,
    /// The body as the client sent it.
    pub raw: JsonObject,
    pub query: Json,
    pub documents: Vec<Json>,
    top_n: Option<f64>,
    return_documents: Option<bool>,
    rank_fields: Option<Json>,
    max_chunks_per_document: Option<f64>,
    max_tokens_per_document: Option<f64>,
    priority: Option<f64>,
    truncation: Option<bool>,
    max_document_length: Option<f64>,
    return_embeddings: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
struct Ranked {
    index: f64,
    /// As the upstream spells it.
    relevance_score: Json,
    embedding: Option<Vec<Json>>,
}

/// `CanonicalRerankResponse`.
#[derive(Debug, Clone, PartialEq)]
pub struct RerankResponse {
    /// The body as the upstream sent it.
    pub raw: JsonObject,
    id: Option<String>,
    model: Option<String>,
    results: Vec<Ranked>,
    pub total_tokens: Option<f64>,
    pub search_units: Option<f64>,
}

fn required_string(body: &JsonObject, field: &str) -> Result<String> {
    match body.get(field).and_then(Json::as_str) {
        Some(value) if !value.is_empty() => Ok(value.to_owned()),
        _ => fail(format!("{field} must be a non-empty string")),
    }
}

fn boolean(value: Option<&Json>, field: &str) -> Result<Option<bool>> {
    match value.map(Json::as_bool) {
        Some(None) => fail(format!("{field} must be a boolean")),
        value => Ok(value.flatten()),
    }
}

fn finite(value: &Json) -> Option<f64> {
    value.as_number().and_then(|number| number.as_finite())
}

fn number(value: Option<&Json>, field: &str) -> Result<Option<f64>> {
    match value.map(finite) {
        Some(None) => fail(format!("{field} must be a finite number")),
        value => Ok(value.flatten()),
    }
}

fn integer(value: Option<&Json>, field: &str) -> Result<Option<f64>> {
    match value.map(Json::as_safe_integer) {
        Some(None) => fail(format!("{field} must be an integer")),
        value => Ok(value.flatten()),
    }
}

fn positive_integer(value: Option<&Json>, field: &str) -> Result<Option<f64>> {
    let is_positive = |value: &f64| *value >= 1.0;
    match value.map(|value| value.as_safe_integer().filter(is_positive)) {
        Some(None) => fail(format!("{field} must be a positive integer")),
        value => Ok(value.flatten()),
    }
}

fn is_text(value: &Json) -> bool {
    value.as_str().is_some()
}

fn string_array<'j>(value: Option<&'j Json>, field: &str) -> Result<&'j [Json]> {
    match value.and_then(Json::as_array) {
        Some(items) if !items.is_empty() && items.iter().all(is_text) => Ok(items),
        _ => fail(format!("{field} must be a non-empty array of strings")),
    }
}

fn documents(body: &JsonObject, check: impl Fn(&Json, &str) -> Result<()>) -> Result<Vec<Json>> {
    let documents = body.get("documents").and_then(Json::as_array);
    let Some(documents) = documents.filter(|documents| !documents.is_empty()) else {
        return fail("documents must be a non-empty array");
    };
    for (index, document) in documents.iter().enumerate() {
        check(document, &format!("documents[{index}]"))?;
    }
    Ok(documents.to_vec())
}

fn check_cohere_document(document: &Json, field: &str) -> Result<()> {
    let is_record = |record: &JsonObject| record.values().all(is_text);
    match is_text(document) || document.as_object().is_some_and(is_record) {
        true => Ok(()),
        false => fail(format!(
            "{field} must be a string or an object whose values are strings"
        )),
    }
}

fn check_jina_input(input: &Json, field: &str, keys: &[&str]) -> Result<()> {
    let states = |record: &JsonObject| keys.iter().any(|key| record.get(*key).is_some_and(is_text));
    match is_text(input) || input.as_object().is_some_and(states) {
        true => Ok(()),
        false => fail(format!(
            "{field} must be a string or an object with a string {} field",
            keys.join(" or ")
        )),
    }
}

/// `parseRerankRequest`.
///
/// Jina returns the documents unless told not to, Voyage only if told to, and
/// Voyage truncates by default.
/// <https://api.jina.ai/openapi.json>
/// <https://docs.voyageai.com/reference/reranker-api.md>
pub fn parse_rerank_request(source: RerankProtocol, body: &Json) -> Result<RerankRequest> {
    let Some(fields) = body.as_object() else {
        return fail("Rerank request body must be an object");
    };
    let unsupported: &[&str] = match source {
        RerankProtocol::CohereV1 => &["max_tokens_per_doc", "priority", "top_k"],
        RerankProtocol::CohereV2 => &["rank_fields", "return_documents", "max_chunks_per_doc", "top_k"],
        RerankProtocol::JinaV1 => &[
            "top_k",
            "rank_fields",
            "max_chunks_per_doc",
            "max_tokens_per_doc",
            "priority",
        ],
        RerankProtocol::VoyageV1 => &[
            "top_n",
            "rank_fields",
            "max_chunks_per_doc",
            "max_tokens_per_doc",
            "priority",
            "max_doc_length",
            "return_embeddings",
        ],
        RerankProtocol::DashscopeCompatible | RerankProtocol::DashscopeNative => {
            return fail(format!("{} is no protocol of clients", source.as_str()));
        }
    };
    let model = required_string(fields, "model")?;
    let unsupported: Vec<_> = unsupported
        .iter()
        .filter(|field| fields.contains_key(**field))
        .collect();
    if !unsupported.is_empty() {
        let unsupported: Vec<&str> = unsupported.into_iter().copied().collect();
        return fail(format!(
            "{} does not support {}",
            source.as_str(),
            unsupported.join(", ")
        ));
    }

    let mut request = RerankRequest {
        source,
        model,
        raw: fields.clone(),
        query: Json::Null,
        documents: Vec::new(),
        top_n: None,
        return_documents: None,
        rank_fields: None,
        max_chunks_per_document: None,
        max_tokens_per_document: None,
        priority: None,
        truncation: None,
        max_document_length: None,
        return_embeddings: None,
    };
    let field = |key: &str| fields.get(key);
    // `null` where the API takes it for nothing.
    let nullable = |key: &str| present(fields.get(key));
    match source {
        RerankProtocol::CohereV1 => {
            let rank_fields = field("rank_fields").map(|value| string_array(Some(value), "rank_fields"));
            request.rank_fields = rank_fields.transpose()?.map(|fields| fields.to_vec().into());
            request.top_n = positive_integer(field("top_n"), "top_n")?;
            request.return_documents = boolean(field("return_documents"), "return_documents")?;
            request.max_chunks_per_document = positive_integer(field("max_chunks_per_doc"), "max_chunks_per_doc")?;
            request.query = required_string(fields, "query")?.into();
            request.documents = documents(fields, check_cohere_document)?;
        }
        RerankProtocol::CohereV2 => {
            request.top_n = positive_integer(field("top_n"), "top_n")?;
            request.max_tokens_per_document = positive_integer(field("max_tokens_per_doc"), "max_tokens_per_doc")?;
            request.priority = integer(field("priority"), "priority")?;
            request.query = required_string(fields, "query")?.into();
            request.documents = string_array(field("documents"), "documents")?.to_vec();
        }
        RerankProtocol::VoyageV1 => {
            let return_documents = boolean(field("return_documents"), "return_documents")?;
            request.return_documents = Some(return_documents.unwrap_or(false));
            request.truncation = Some(boolean(field("truncation"), "truncation")?.unwrap_or(true));
            request.top_n = positive_integer(nullable("top_k"), "top_k")?;
            request.query = required_string(fields, "query")?.into();
            request.documents = string_array(field("documents"), "documents")?.to_vec();
        }
        _ => {
            let return_documents = boolean(nullable("return_documents"), "return_documents")?;
            request.return_documents = Some(return_documents.unwrap_or(true));
            request.top_n = positive_integer(nullable("top_n"), "top_n")?;
            request.truncation = boolean(nullable("truncation"), "truncation")?;
            request.max_document_length = positive_integer(field("max_doc_length"), "max_doc_length")?;
            request.return_embeddings = boolean(nullable("return_embeddings"), "return_embeddings")?;
            let query = field("query").unwrap_or(&Json::Null);
            check_jina_input(query, "query", &["image"])?;
            request.query = query.clone();
            request.documents = documents(fields, |document, field| {
                check_jina_input(document, field, &["text", "image"])
            })?;
        }
    }
    Ok(request)
}

/// An input for an API that only takes texts.
fn string_input(input: &Json) -> Result<Json> {
    let text = Some(input).filter(|input| is_text(input));
    match text.or_else(|| input.get("text").filter(|text| is_text(text))) {
        Some(text) => Ok(text.clone()),
        None => Ok(input.stringify()?.into()),
    }
}

impl RerankRequest {
    /// `rerankRequestIncompatibility`: why an upstream of `target` cannot take
    /// the request, if it cannot.
    pub fn incompatibility(&self, target: RerankProtocol) -> Option<&'static str> {
        let is = |protocol| target == protocol;
        let is_jina = is(RerankProtocol::JinaV1);
        let has_image = self.source == RerankProtocol::JinaV1
            && std::iter::once(&self.query)
                .chain(&self.documents)
                .any(|input| input.get("image").is_some_and(is_text));
        if has_image && !is_jina && !is(RerankProtocol::DashscopeNative) {
            return Some("image query/documents require a Jina or DashScope native target");
        }
        if !is(RerankProtocol::CohereV1) && (self.rank_fields.is_some() || self.max_chunks_per_document.is_some()) {
            return Some("rank_fields and max_chunks_per_doc require a Cohere v1 target");
        }
        if !is(RerankProtocol::CohereV2) && (self.max_tokens_per_document.is_some() || self.priority.is_some()) {
            return Some("max_tokens_per_doc and priority require a Cohere v2 target");
        }
        if !is_jina && self.max_document_length.is_some() {
            return Some("max_doc_length requires a Jina target");
        }
        if !is_jina && self.return_embeddings == Some(true) {
            return Some("return_embeddings=true requires a Jina target");
        }
        if !is_jina && !is(RerankProtocol::VoyageV1) && self.truncation == Some(false) {
            return Some("truncation=false requires a Jina or Voyage target");
        }
        None
    }

    /// `serializeRerankRequest`: the body for an upstream of `target`.
    pub fn serialize(&self, target: RerankProtocol, model: &str) -> Result<JsonObject> {
        if let Some(incompatibility) = self.incompatibility(target) {
            return fail(incompatibility);
        }
        if target == self.source {
            let mut body = self.raw.clone();
            body.set("model", model);
            return Ok(body);
        }
        let strings = || self.documents.iter().map(string_input).collect::<Result<Vec<_>>>();
        Ok(match target {
            RerankProtocol::CohereV1 => {
                let is_accepted = |document: &Json| check_cohere_document(document, "").is_ok();
                let documents = match self.documents.iter().all(is_accepted) {
                    true => self.documents.clone(),
                    false => strings()?,
                };
                json_object! {
                    "model": model,
                    "query": string_input(&self.query)?,
                    "documents": documents,
                    "top_n"?: self.top_n,
                    "rank_fields"?: self.rank_fields.as_ref(),
                    "return_documents"?: self.return_documents,
                    "max_chunks_per_doc"?: self.max_chunks_per_document,
                }
            }
            RerankProtocol::CohereV2 => json_object! {
                "model": model,
                "query": string_input(&self.query)?,
                "documents": strings()?,
                "top_n"?: self.top_n,
                "max_tokens_per_doc"?: self.max_tokens_per_document,
                "priority"?: self.priority,
            },
            RerankProtocol::JinaV1 => json_object! {
                "model": model,
                "query": &self.query,
                "documents": self.documents.clone(),
                "top_n"?: self.top_n,
                "return_documents"?: self.return_documents,
                "truncation"?: self.truncation,
                "max_doc_length"?: self.max_document_length,
                "return_embeddings"?: self.return_embeddings,
            },
            RerankProtocol::VoyageV1 => json_object! {
                "model": model,
                "query": string_input(&self.query)?,
                "documents": strings()?,
                "top_k"?: self.top_n,
                "return_documents"?: self.return_documents,
                "truncation"?: self.truncation,
            },
            RerankProtocol::DashscopeCompatible => json_object! {
                "model": model,
                "query": string_input(&self.query)?,
                "documents": strings()?,
                "top_n"?: self.top_n,
            },
            RerankProtocol::DashscopeNative => {
                let parameters = json_object! { "top_n"?: self.top_n, "return_documents"?: self.return_documents };
                json_object! {
                    "model": model,
                    "input": json!({ "query": &self.query, "documents": self.documents.clone() }),
                    "parameters"?: Some(parameters).filter(|parameters| !parameters.is_empty()),
                }
            }
        })
    }
}

fn parse_embedding(value: Option<&Json>, field: &str) -> Result<Option<Vec<Json>>> {
    let Some(value) = present(value) else { return Ok(None) };
    match value.as_array() {
        Some(numbers) if numbers.iter().all(|number| finite(number).is_some()) => Ok(Some(numbers.to_vec())),
        _ => fail(format!("{field} must be an array of finite numbers")),
    }
}

fn parse_result(value: &Json, field: &str) -> Result<Ranked> {
    if value.as_object().is_none() {
        return fail(format!("{field} must be an object"));
    }
    let index = value.get("index").and_then(Json::as_safe_integer);
    let Some(index) = index.filter(|index| *index >= 0.0) else {
        return fail(format!("{field}.index must be a non-negative integer"));
    };
    let score = value.get("relevance_score");
    let Some(relevance_score) = score.filter(|score| finite(score).is_some()).cloned() else {
        return fail(format!("{field}.relevance_score must be a finite number"));
    };
    let embedding = parse_embedding(value.get("embedding"), &format!("{field}.embedding"))?;
    let document = present(value.get("document"));
    if document.is_some_and(|document| !is_text(document) && document.as_object().is_none()) {
        return fail(format!("{field}.document must be a string or an object"));
    }
    Ok(Ranked {
        index,
        relevance_score,
        embedding,
    })
}

fn parse_results(value: Option<&Json>, field: &str) -> Result<Vec<Ranked>> {
    let Some(results) = value.and_then(Json::as_array) else {
        return fail(format!("{field} must be an array"));
    };
    let results = results.iter().enumerate();
    results
        .map(|(index, result)| parse_result(result, &format!("{field}[{index}]")))
        .collect()
}

fn list_model(body: &JsonObject) -> Result<Option<String>> {
    match body.get("object").and_then(Json::as_str) {
        Some("list") => required_string(body, "model").map(Some),
        _ => fail("object must be \"list\""),
    }
}

/// An object, or nothing where it is null.
fn object<'j>(value: Option<&'j Json>, field: &str) -> Result<Option<&'j Json>> {
    match present(value) {
        Some(value) if value.as_object().is_none() => fail(format!("{field} must be an object or null")),
        value => Ok(value),
    }
}

/// The billed tokens and search units that Cohere states.
fn cohere_usage(meta: Option<&Json>) -> Result<(Option<f64>, Option<f64>)> {
    let Some(meta) = object(meta, "meta")? else {
        return Ok((None, None));
    };
    let billed = object(meta.get("billed_units"), "meta.billed_units")?;
    let tokens = object(meta.get("tokens"), "meta.tokens")?;
    let count = |of: Option<&Json>, key: &str, field: &str| {
        let value = of.and_then(|of| of.get(key));
        number(present(value), field)
    };
    const UNITS: &str = "meta.billed_units.search_units";
    const TOKENS: &str = "meta.tokens.input_tokens";
    let units = count(billed, "search_units", UNITS)?;
    let tokens = count(tokens, "input_tokens", TOKENS)?;
    for (count, field) in [(units, UNITS), (tokens, TOKENS)] {
        if count.is_some_and(|count| count < 0.0) {
            return fail(format!("{field} must not be negative"));
        }
    }
    Ok((tokens, units))
}

fn total_tokens(usage: &Json) -> Result<f64> {
    match usage.get("total_tokens").and_then(finite) {
        None => fail("usage.total_tokens must be a finite number"),
        Some(total) if total < 0.0 => fail("usage.total_tokens must not be negative"),
        Some(total) => Ok(total),
    }
}

/// `parseRerankResponse`.
pub fn parse_rerank_response(protocol: RerankProtocol, body: &Json) -> Result<RerankResponse> {
    let Some(fields) = body.as_object() else {
        return fail("Rerank response body must be an object");
    };
    let is_cohere = matches!(protocol, RerankProtocol::CohereV1 | RerankProtocol::CohereV2);
    let (total_tokens, search_units) = match is_cohere {
        true => cohere_usage(fields.get("meta"))?,
        false => (fields.get("usage").map(total_tokens).transpose()?, None),
    };
    let (id, model, results) = match protocol {
        RerankProtocol::CohereV1 | RerankProtocol::CohereV2 => {
            let id = fields.get("id").and_then(Json::as_str).map(str::to_owned);
            (id, None, parse_results(fields.get("results"), "results")?)
        }
        RerankProtocol::JinaV1 => {
            let model = list_model(fields)?;
            (None, model, parse_results(fields.get("results"), "results")?)
        }
        RerankProtocol::VoyageV1 => {
            let model = list_model(fields)?;
            (None, model, parse_results(fields.get("data"), "data")?)
        }
        RerankProtocol::DashscopeCompatible => {
            let model = list_model(fields)?;
            let id = Some(required_string(fields, "id")?);
            (id, model, parse_results(fields.get("results"), "results")?)
        }
        RerankProtocol::DashscopeNative => {
            let output = fields.get("output").filter(|output| output.as_object().is_some());
            let Some(output) = output else {
                return fail("output must be an object");
            };
            let id = Some(required_string(fields, "request_id")?);
            (id, None, parse_results(output.get("results"), "output.results")?)
        }
    };
    Ok(RerankResponse {
        raw: fields.clone(),
        id,
        model,
        results,
        total_tokens,
        search_units,
    })
}

impl RerankResponse {
    /// `renderRerankResponse`: an answer of an upstream of `target` for the
    /// client who sent `request`.
    pub fn render(&self, target: RerankProtocol, request: &RerankRequest) -> Result<JsonObject> {
        if request.source == target {
            return Ok(self.raw.clone());
        }
        let returns_documents = request.return_documents == Some(true);
        let document = |result: &Ranked| {
            let index = Some(result.index as usize).filter(|index| *index as f64 == result.index);
            let document = index.and_then(|index| request.documents.get(index));
            let outside = || {
                let index = Json::from(result.index).stringify().unwrap_or_default();
                let message = format!("Rerank response result index {index} is outside the request documents array");
                RerankError(message)
            };
            document.ok_or_else(outside)
        };
        let results = |more: &dyn Fn(&Ranked) -> Result<JsonObject>| {
            let results = self.results.iter().map(|result| {
                let mut rendered = json_object! {
                    "index": result.index,
                    "relevance_score": &result.relevance_score,
                };
                rendered.spread(&more(result)?);
                Ok(rendered.into())
            });
            results.collect::<Result<Vec<Json>>>()
        };
        let usage = self.total_tokens.map(|tokens| json!({ "total_tokens": tokens }));
        let model = self.model.as_ref().unwrap_or(&request.model).as_str();
        match request.source {
            source @ (RerankProtocol::CohereV1 | RerankProtocol::CohereV2) => {
                let returns_documents = returns_documents && source == RerankProtocol::CohereV1;
                let results = results(&|result| {
                    let document = returns_documents.then(|| document(result)).transpose()?;
                    let document = document.map(|document| match is_text(document) {
                        true => json!({ "text": document }),
                        false => document.clone(),
                    });
                    Ok(json_object! { "document"?: document })
                })?;
                let units = self.search_units.map(|units| json!({ "search_units": units }));
                let tokens = self.total_tokens.map(|tokens| json!({ "input_tokens": tokens }));
                let meta = json_object! { "billed_units"?: units, "tokens"?: tokens };
                Ok(json_object! {
                    "id"?: self.id.as_deref(),
                    "results": results,
                    "meta"?: Some(meta).filter(|meta| !meta.is_empty()),
                })
            }
            RerankProtocol::VoyageV1 => {
                let results = results(&|result| {
                    let document = returns_documents.then(|| string_input(document(result)?));
                    Ok(json_object! { "document"?: document.transpose()? })
                })?;
                Ok(json_object! { "object": "list", "model": model, "usage"?: usage, "data": results })
            }
            _ => {
                let results = results(&|result| {
                    let document = returns_documents.then(|| document(result)).transpose()?;
                    Ok(json_object! { "document"?: document, "embedding"?: result.embedding.clone() })
                })?;
                Ok(json_object! { "model": model, "object": "list", "usage"?: usage, "results": results })
            }
        }
    }
}
