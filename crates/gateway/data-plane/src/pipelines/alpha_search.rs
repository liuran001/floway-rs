//! OpenAI Codex' search. Port of `pipelines/search/alpha-search`.

use std::sync::Arc;

use anyhow::Error;
use floway_gateway_catalog::{GatewayModelCandidate, ModelQuery, enumerate_model_candidates};
use floway_gateway_web_search::{
    Operation, ResponseLength, SearchFilters, SearchSession, UserLocation, assert_local_web_search_support,
    max_results_for_context_size,
};
use floway_http::HttpHeaders;
use floway_json::{Json, JsonObject, json};
use floway_protocols::common::{BufferedHttpBody, HttpRequestBody, OpenAIErrorExtra};
use floway_protocols::openai_alpha_search::CONTEXT_SIZES;
use floway_upstream_runtime::ops::{AlphaSearch, OperationOk, OperationResult};
use floway_upstream_runtime::{OperationError, ResponseHead};
use floway_upstream_shared::endpoints::ModelKind;
use futures_util::future::try_join_all;

use super::common::errors::render_operation_error;
use super::common::openai_errors::{local_api_error, openai_unsupported_upstream, refuse, wrap_api_error};
use super::common::{Attempted, InboundRequest, InboundResponse, Services, dispatch, run_failover};

/// The messages of `zod`, which clients of the TypeScript server got.
mod checks {
    use floway_json::Json;

    pub type Check = Result<(), String>;

    fn type_name(value: &Json) -> &'static str {
        match value {
            Json::Null => "null",
            Json::Bool(_) => "boolean",
            Json::Number(_) => "number",
            Json::Text(_) => "string",
            Json::Array(_) => "array",
            Json::Object(_) => "object",
        }
    }

    fn expected(what: &str, value: &Json) -> String {
        format!("Invalid input: expected {what}, received {}", type_name(value))
    }

    pub fn string(value: &Json) -> Check {
        matches!(value, Json::Text(_))
            .then_some(())
            .ok_or_else(|| expected("string", value))
    }

    pub fn boolean(value: &Json) -> Check {
        matches!(value, Json::Bool(_))
            .then_some(())
            .ok_or_else(|| expected("boolean", value))
    }

    /// A whole number that is not negative.
    pub fn count(value: &Json) -> Check {
        let number = value.as_f64().ok_or_else(|| expected("number", value))?;
        if number.fract() != 0.0 {
            return Err(expected("int", value));
        }
        if number < 0.0 {
            return Err("Too small: expected number to be >=0".to_owned());
        }
        Ok(())
    }

    fn is_one_of(value: &Json, options: &[&str]) -> bool {
        value.as_str().is_some_and(|text| options.contains(&text))
    }

    pub fn one_of(value: &Json, options: &[&str]) -> Check {
        if is_one_of(value, options) {
            return Ok(());
        }
        let options: Vec<_> = options.iter().map(|option| format!("\"{option}\"")).collect();
        Err(match &options[..] {
            [only] => format!("Invalid input: expected {only}"),
            options => format!("Invalid option: expected one of {}", options.join("|")),
        })
    }

    pub fn list(value: &Json, check: impl Fn(&Json) -> Check) -> Check {
        let items = value.as_array().ok_or_else(|| expected("array", value))?;
        items.iter().try_for_each(check)
    }

    /// A field and its check.
    pub type Field<'c> = (&'c str, &'c dyn Fn(&Json) -> Check);

    /// An object whose fields, where there are any, pass their checks. It may
    /// have others.
    pub fn object(value: &Json, fields: &[Field<'_>]) -> Check {
        if value.as_object().is_none() {
            return Err(expected("object", value));
        }
        fields
            .iter()
            .filter_map(|(name, check)| Some(check(value.get(name)?)))
            .collect()
    }

    pub fn access(value: &Json) -> Check {
        (matches!(value, Json::Bool(_)) || is_one_of(value, &["cached", "indexed", "live"]))
            .then_some(())
            .ok_or_else(|| "Invalid input".to_owned())
    }
}

/// `alphaSearchRequestSchema`. The commands are left to whoever runs them.
/// <https://github.com/openai/codex/blob/2f19a57704fb7b1db032bc38cf995034254eaebb/codex-rs/codex-api/src/search.rs#L215-L295>
fn validate(body: &Json) -> Result<(), String> {
    use checks::{access, boolean, count, list, object, one_of, string};
    let domains = |value: &Json| list(value, string);
    let filters = |value: &Json| object(value, &[("allowed_domains", &domains), ("blocked_domains", &domains)]);
    let approximate = |value: &Json| one_of(value, &["approximate"]);
    let location = |value: &Json| {
        object(
            value,
            &[
                ("type", &approximate),
                ("city", &string),
                ("region", &string),
                ("country", &string),
                ("timezone", &string),
            ],
        )
    };
    let size = |value: &Json| one_of(value, &CONTEXT_SIZES);
    let images = |value: &Json| object(value, &[("max_results", &count), ("caption", &boolean)]);
    let caller = |value: &Json| one_of(value, &["direct", "shell", "code_interpreter"]);
    let callers = |value: &Json| list(value, caller);
    let settings = |value: &Json| {
        object(
            value,
            &[
                ("filters", &filters),
                ("user_location", &location),
                ("search_context_size", &size),
                ("image_settings", &images),
                ("allowed_callers", &callers),
                ("external_web_access", &access),
            ],
        )
    };
    let commands = |value: &Json| object(value, &[]);
    object(
        body,
        &[("id", &string), ("commands", &commands), ("settings", &settings)],
    )
}

/// `resolvePassthroughCandidates`: the model that an operator chose for the
/// searches of all.
async fn passthrough_candidates(services: &Services) -> anyhow::Result<Vec<GatewayModelCandidate>> {
    let config = &services.web_search.config().await?.passthrough_open_ai_search;
    let allowed = services.caller.api_key.upstream_ids.as_deref();
    if !config.enabled || allowed.is_some_and(|allowed| !allowed.contains(&config.upstream_id)) {
        return Ok(Vec::new());
    }
    let (caller, config) = (services.caller.clone(), config.clone());
    let query = move |repo: floway_gateway_repo::Ctx<'_>| {
        let upstream = std::slice::from_ref(&config.upstream_id);
        let mut found = enumerate_model_candidates(
            repo,
            &ModelQuery {
                subject: &caller.user,
                upstream_ids: Some(upstream),
                randomize_upstreams: false,
                model: &config.model,
                kind: ModelKind::Generation,
            },
        )?
        .candidates;
        found.retain(|candidate| candidate.upstream.id == config.upstream_id);
        Ok(found)
    };
    services.repo().call(query).await
}

/// `alphaSearchPassthroughBranch`: has the chosen upstream search. Codex'
/// search and the hosted web search of OpenAI Responses share it.
pub async fn pass_through(
    services: &Services,
    headers: &HttpHeaders,
    mut payload: JsonObject,
) -> OperationResult<BufferedHttpBody> {
    let candidates = passthrough_candidates(services)
        .await
        .map_err(OperationError::Internal)?;
    if candidates.is_empty() {
        if let Some(dump) = &services.dump {
            dump.gateway_error();
        }
        // The model is private, so nobody learns why there is none.
        return Err(local_api_error(
            404,
            "Search model not found.",
            OpenAIErrorExtra::default(),
        ));
    }
    let mut forwarded = headers.clone();
    forwarded.retain(|name| name.eq_ignore_ascii_case("x-codex-turn-metadata"));
    let headers = Arc::new(forwarded);
    payload.shift_remove("model");
    let payload = Json::from(payload);
    let attempt = |candidate| {
        let (headers, payload) = (&headers, payload.clone());
        async move {
            let unsupported = openai_unsupported_upstream;
            let exchange = dispatch::<AlphaSearch>(services, &candidate, headers, payload, unsupported).await;
            Attempted::from(exchange.outcome)
        }
    };
    run_failover(services, candidates, attempt).await
}

/// `filtersFromSettings`.
fn filters(settings: Option<&Json>) -> SearchFilters {
    let field = |of: &str, name: &str| settings?.get(of)?.get(name);
    let domains = |name| {
        let domains = field("filters", name)?.as_array()?.iter();
        Some(domains.filter_map(Json::as_str).map(str::to_owned).collect())
    };
    let size = settings.and_then(|settings| settings.get("search_context_size")?.as_str());
    let country = field("user_location", "country").and_then(Json::as_str);
    SearchFilters {
        allowed_domains: domains("allowed_domains"),
        blocked_domains: domains("blocked_domains"),
        user_location: UserLocation {
            country: country.map(str::to_owned),
            ..UserLocation::default()
        },
        max_results: max_results_for_context_size(size),
    }
}

/// `executeLocalAlphaSearchStage`: searches with the configured backend.
async fn search(services: &Services, payload: &JsonObject) -> anyhow::Result<String> {
    let commands = payload.get("commands").and_then(Json::as_object);
    if let Some(Err(unsupported)) = commands.map(assert_local_web_search_support) {
        return Ok(unsupported.to_string());
    }
    let operations = Operation::parse(commands).unwrap_or_default();
    if operations.is_empty() {
        let message =
            "No web search commands were provided. Populate at least one of `search_query`, `open`, or `find`.";
        return Ok(message.to_owned());
    }
    let length = commands.and_then(|commands| commands.get("response_length"));
    let session = SearchSession::new(
        services.web_search.clone(),
        &services.caller.api_key.id,
        filters(payload.get("settings")),
        false,
        ResponseLength::read(length),
    );
    let pages = session.fetch(&operations).await?;
    let blocks = operations
        .iter()
        .map(|operation| session.execute_to_text(operation, &pages));
    Ok(try_join_all(blocks).await?.join("\n\n"))
}

pub async fn alpha_search(services: Services, request: InboundRequest) -> Result<InboundResponse, Error> {
    let HttpRequestBody::Json(mut body) = request.body else {
        return Ok(refuse(&services, "Malformed JSON in request body"));
    };
    if let Err(message) = validate(&body) {
        return Ok(refuse(&services, &message));
    }
    let payload = body.as_object_mut().map(std::mem::take).unwrap_or_default();
    let config = services.web_search.config().await?;
    let response = if config.passthrough_open_ai_search.enabled {
        pass_through(&services, &request.headers, payload).await
    } else {
        let output = search(&services, &payload).await?;
        Ok(OperationOk {
            head: ResponseHead {
                status: 200,
                headers: HttpHeaders::from_iter([("content-type", "application/json")]),
            },
            body: BufferedHttpBody::Json(json!({ "encrypted_output": Json::Null, "output": output })),
        })
    };
    match response {
        Ok(OperationOk { head, body }) => Ok(InboundResponse::buffered(head, body)),
        Err(error) => {
            let (head, body) = render_operation_error(error, wrap_api_error)?;
            Ok(InboundResponse::json(head, body))
        }
    }
}
