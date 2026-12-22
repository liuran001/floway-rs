//! What a response states beside its output, complete as clients expect it.
//! Port of `openai-responses/lib/response-resource.ts` and of the
//! `complete-response-resource` stage.

use anyhow::ensure;
use floway_json::{Json, JsonObject, ObjectExt, Text, json, json_object};
use floway_protocols::openai_responses::is_terminal_event;
use floway_upstream_runtime::StreamFailure;

use super::kind;
use crate::pipelines::common::{Services, Transform};

/// The first value that is stated and not `null`, for a member that knows no
/// `null`.
fn stated(candidates: [Option<&Json>; 2], fallback: impl FnOnce() -> Json) -> Json {
    let stated = candidates.into_iter().flatten().find(|value| !value.is_null());
    stated.cloned().unwrap_or_else(fallback)
}

/// The first value that is stated. Of a member with a `null`, `null` says
/// something too.
fn observed(candidates: [Option<&Json>; 2]) -> Json {
    candidates.into_iter().flatten().next().cloned().unwrap_or(Json::Null)
}

fn or_null(value: &JsonObject, name: &str) -> Json {
    value.get(name).cloned().unwrap_or(Json::Null)
}

/// `completeTool`.
/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/public/openapi/openapi.json#L2141-L2192>
fn complete_tool(tool: &mut Json) {
    if kind(tool) == "function"
        && let Some(tool) = tool.as_object_mut()
    {
        for name in ["description", "parameters", "strict"] {
            if !tool.contains_key(name) {
                tool.set(name, Json::Null);
            }
        }
    }
}

/// `completeText`.
/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/public/openapi/openapi.json#L2298-L2319>
fn complete_text(text: &Json) -> Json {
    let stated = text.as_object().cloned().unwrap_or_default();
    let format = stated.get("format").filter(|format| !format.is_null()).cloned();
    let format = format.unwrap_or_else(|| json!({ "type": "text" }));
    json!({ ..&stated, "format": format })
}

/// `completeReasoning`.
/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/public/openapi/openapi.json#L2320-L2359>
fn complete_reasoning(reasoning: Json) -> Json {
    match reasoning.as_object() {
        None => reasoning,
        Some(stated) => {
            json!({ ..stated, "effort": or_null(stated, "effort"), "summary": or_null(stated, "summary") })
        }
    }
}

/// `completeUsage`: a usage always has both of its breakdowns.
/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/public/openapi/openapi.json#L2384-L2429>
pub fn complete_usage(usage: &Json) -> Json {
    let stated = usage.as_object().cloned().unwrap_or_default();
    let details = |name: &str, empty: Json| {
        let stated = stated.get(name).filter(|details| !details.is_null());
        stated.cloned().unwrap_or(empty)
    };
    json!({
        ..&stated,
        "input_tokens_details": details("input_tokens_details", json!({ "cached_tokens": 0_u64 })),
        "output_tokens_details": details("output_tokens_details", json!({ "reasoning_tokens": 0_u64 })),
    })
}

/// `ResponseResourceSources`: what a response states that its upstream did
/// not. The input of the request, which may be large, is no part of it.
pub struct ResourceDefaults {
    request: JsonObject,
    created_at: i64,
    pub stored: bool,
}

impl ResourceDefaults {
    pub fn of(payload: &JsonObject, services: &Services, stored: bool) -> anyhow::Result<Self> {
        let is_spilled = matches!(payload.get("instructions"), Some(Json::Text(Text::Lazy(_))));
        ensure!(
            !is_spilled,
            "Response resource request defaults cannot retain spilled LazyText instructions"
        );
        let members = payload.iter().filter(|(name, _)| *name != "input");
        Ok(Self {
            request: members.map(|(name, value)| (name.clone(), value.clone())).collect(),
            created_at: services.started_at.div_euclid(1000),
            stored,
        })
    }
}

/// `completeOpenAIResponsesEventResource`.
pub struct Complete {
    pub defaults: ResourceDefaults,
    pub services: Services,
}

impl Complete {
    /// `completeResponseResource`: all 31 members of a `ResponseResource`. One
    /// that the upstream leaves out is what the request said, or else the
    /// schema's default.
    /// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/public/openapi/openapi.json#L2691-L2778>
    pub fn response(&self, upstream: &JsonObject, is_over: bool) -> JsonObject {
        let request = &self.defaults.request;
        let both = |name: &str| [upstream.get(name), request.get(name)];
        let or = |name: &str, fallback: Json| stated(both(name), || fallback);
        let empty = || Json::from(JsonObject::new());
        let completed_at = is_over.then(|| self.services.repo().now_ms().div_euclid(1000));
        let mut tools = or("tools", Json::from(Vec::new()));
        for tool in tools.as_array_mut().into_iter().flatten() {
            complete_tool(tool);
        }
        json_object! {
            ..upstream,
            "created_at": self.defaults.created_at,
            "completed_at": completed_at.map_or(Json::Null, Json::from),
            "store": self.defaults.stored,
            // The ID belongs to what Floway stores for its client. Neither an
            // upstream's `null` nor its own ID may take its place.
            "previous_response_id": or_null(request, "previous_response_id"),
            "tools": tools,
            "tool_choice": or("tool_choice", "auto".into()),
            "truncation": or("truncation", "disabled".into()),
            "parallel_tool_calls": or("parallel_tool_calls", true.into()),
            "text": complete_text(&or("text", empty())),
            "top_p": or("top_p", 1_u64.into()),
            "presence_penalty": or("presence_penalty", 0_u64.into()),
            "frequency_penalty": or("frequency_penalty", 0_u64.into()),
            "top_logprobs": or("top_logprobs", 0_u64.into()),
            "temperature": or("temperature", 1_u64.into()),
            "background": or("background", false.into()),
            "service_tier": or("service_tier", "default".into()),
            "metadata": or("metadata", empty()),
            "instructions": observed(both("instructions")),
            "max_output_tokens": observed(both("max_output_tokens")),
            "max_tool_calls": observed(both("max_tool_calls")),
            "safety_identifier": observed(both("safety_identifier")),
            "prompt_cache_key": observed(both("prompt_cache_key")),
            "reasoning": complete_reasoning(observed(both("reasoning"))),
            "usage": match upstream.get("usage") {
                None | Some(Json::Null) => Json::Null,
                Some(usage) => complete_usage(usage),
            },
        }
    }

    /// `event`, with what its response has to state.
    pub fn complete(&self, mut event: Json) -> Json {
        let is_over = is_terminal_event(&event);
        if is_over
            || matches!(
                kind(&event),
                "response.queued" | "response.created" | "response.in_progress"
            )
        {
            let response = event.get("response").and_then(Json::as_object);
            let response = response.map(|response| self.response(response, is_over));
            if let (Some(response), Some(event)) = (response, event.as_object_mut()) {
                event.set("response", response);
            }
        }
        event
    }
}

impl Transform for Complete {
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        out.push(self.complete(event));
        Ok(())
    }
}
