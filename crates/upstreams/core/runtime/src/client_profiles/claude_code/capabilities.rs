//! Model- and body-shape capability rules that decide which Claude Code betas,
//! default fields and system-prompt placements a request may carry.
//!
//! The rules are ported from CLIProxyAPI `main` (Claude Code 2.1.351
//! measurements, no Floway capture is involved):
//! <https://raw.githubusercontent.com/router-for-me/CLIProxyAPI/main/internal/runtime/executor/claude_executor_request.go>
//! <https://raw.githubusercontent.com/router-for-me/CLIProxyAPI/main/internal/runtime/executor/helps/claude_request_summary.go>
//! <https://raw.githubusercontent.com/router-for-me/CLIProxyAPI/main/internal/util/claude_model.go>
//!
//! Unknown and future model IDs are treated optimistically as modern models
//! (they accept a `role=system` turn); only Claude 3 and 4 generations, which
//! reject it, are listed as legacy.

use floway_json::Json;

/// `claudeCanonicalModel`: lowercase, trimmed, without a provider prefix.
fn canonical(model: &str) -> String {
    let lower = model.trim().to_ascii_lowercase();
    match lower.rfind('/') {
        Some(slash) => lower[slash + 1..].to_owned(),
        None => lower,
    }
}

/// Whether `model` is the id `name` itself, a dated/suffixed variant of it
/// (`name-...`) or one of its context variants (`name[1m]`).
fn is_model(model: &str, name: &str) -> bool {
    model
        .strip_prefix(name)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-') || rest.starts_with('['))
}

/// Which Claude generation a model id belongs to, computed once per request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelClass {
    pub haiku: bool,
    pub haiku_55: bool,
    pub opus_55: bool,
    pub opus_56: bool,
    pub sonnet_5: bool,
    pub sonnet_55: bool,
    pub sonnet_56: bool,
    pub fable_51: bool,
    pub fable_52: bool,
    pub mythos_timing: bool,
    /// Claude 3/4 generations reject a mid-conversation `role=system` turn.
    pub legacy_system_reminder: bool,
}

impl ModelClass {
    pub fn of(model: &str) -> Self {
        let m = canonical(model);
        let haiku_55 = is_model(&m, "claude-haiku-5-5") || is_model(&m, "claude-haiku-5.5");
        let sonnet_55 = is_model(&m, "claude-sonnet-5-5");
        let sonnet_56 = is_model(&m, "claude-sonnet-5-6");
        Self {
            haiku: m.contains("haiku"),
            haiku_55,
            opus_55: is_model(&m, "claude-opus-5-5"),
            opus_56: is_model(&m, "claude-opus-5-6"),
            sonnet_5: !sonnet_55 && !sonnet_56 && is_model(&m, "claude-sonnet-5"),
            sonnet_55,
            sonnet_56,
            fable_51: is_model(&m, "claude-fable-5-1") || is_model(&m, "claude-fable-5.1"),
            fable_52: is_model(&m, "claude-fable-5-2") || is_model(&m, "claude-fable-5.2"),
            mythos_timing: m.starts_with("claude-mythos-5-1")
                || m.starts_with("claude-mythos-5-2")
                || m.starts_with("claude-mythos-5.2"),
            legacy_system_reminder: m.starts_with("claude-3")
                || m.starts_with("claude-opus-4")
                || m.starts_with("claude-sonnet-4")
                || m.starts_with("claude-haiku-4"),
        }
    }

    /// `claudeModelHasPerTurnEffort`: the catalog `per_turn_effort` models.
    pub fn has_per_turn_effort(self) -> bool {
        self.opus_55
            || self.opus_56
            || self.fable_51
            || self.fable_52
            || self.sonnet_55
            || self.sonnet_56
            || self.haiku_55
    }

    /// `claudeModelHasPerTurnTiming`.
    pub fn has_per_turn_timing(self) -> bool {
        !self.haiku_55 && (self.has_per_turn_effort() || self.mythos_timing)
    }

    /// `claudeModelUsesProgressDisplay`: the CLI models that send
    /// `thinking.display=updates`.
    pub fn uses_progress_display(self) -> bool {
        self.opus_55
            || self.opus_56
            || self.fable_51
            || self.fable_52
            || self.sonnet_5
            || self.sonnet_55
            || self.sonnet_56
            || self.haiku_55
    }

    /// Whether the model takes `output_config.effort`, `diagnostics` and the
    /// other 5.x request fields Floway fills in by default.
    pub fn accepts_modern_defaults(self) -> bool {
        self.has_per_turn_effort() || self.sonnet_5
    }
}

/// Request-shape facts the beta assembly and the default-field rules read,
/// gathered in one walk over the body.
#[derive(Debug, Default, Clone)]
pub struct RequestSummary<'a> {
    pub has_body: bool,
    pub model: &'a str,
    pub thinking_type: &'a str,
    pub thinking_display: &'a str,
    pub has_block_binding: bool,
    pub speed_fast: bool,
    pub has_diagnostics_object: bool,
    pub has_thread_object: bool,
    pub has_safeguards: bool,
    pub has_fallbacks: bool,
    pub has_fallback_credit_token: bool,
    pub output_config_timing: bool,
    pub structured_output: bool,
    pub has_1h_ttl: bool,
    pub has_evict_on_complete: bool,
    pub has_advisor_tool: bool,
    pub uses_advanced_tool_use: bool,
    pub has_inline_tool_addition: bool,
    pub has_message_clear_at: bool,
    pub has_message_timing: bool,
    pub quota_probe: bool,
    pub title_helper: bool,
    pub subagent_body: bool,
}

fn cache_control_flags(node: Option<&Json>, summary: &mut RequestSummary<'_>) {
    let Some(cc) = node.and_then(Json::as_object) else {
        return;
    };
    if cc.get("ttl").and_then(Json::as_str) == Some("1h") {
        summary.has_1h_ttl = true;
    }
    if cc.contains_key("evict_on_complete") {
        summary.has_evict_on_complete = true;
    }
}

fn is_probe_text(text: &str) -> bool {
    matches!(text.trim(), "quota" | "test" | "." | "probe")
}

/// `isClaudeProbeRequestFromFields`: Claude Code's `max_tokens=1` connectivity
/// probe.
fn is_quota_probe(obj: &floway_json::JsonObject) -> bool {
    if obj.get("max_tokens").and_then(Json::as_f64) != Some(1.0) {
        return false;
    }
    if obj
        .get("tools")
        .and_then(Json::as_array)
        .is_some_and(|tools| !tools.is_empty())
    {
        return false;
    }
    let Some(messages) = obj.get("messages").and_then(Json::as_array) else {
        return true;
    };
    let [only] = messages else {
        return messages.is_empty();
    };
    if only.get("role").and_then(Json::as_str) != Some("user") {
        return false;
    }
    match only.get("content") {
        Some(content) if content.as_str().is_some() => content.as_str().is_some_and(is_probe_text),
        Some(content) => {
            let Some(parts) = content.as_array() else {
                return false;
            };
            let mut non_reminder = 0;
            let mut matched = false;
            for part in parts {
                let text = part.get("text").and_then(Json::as_str).unwrap_or("").trim();
                if text.contains("<system-reminder>") {
                    continue;
                }
                non_reminder += 1;
                if is_probe_text(text) || (text == "Hi" && part.get("cache_control").is_some()) {
                    matched = true;
                }
            }
            non_reminder == 1 && matched
        }
        None => false,
    }
}

impl<'a> RequestSummary<'a> {
    pub fn scan(payload: Option<&'a Json>) -> Self {
        let Some(obj) = payload.and_then(Json::as_object) else {
            return Self::default();
        };
        let mut s = Self {
            has_body: true,
            model: obj.get("model").and_then(Json::as_str).unwrap_or(""),
            ..Self::default()
        };
        if let Some(thinking) = obj.get("thinking").and_then(Json::as_object) {
            s.thinking_type = thinking.get("type").and_then(Json::as_str).unwrap_or("");
            s.thinking_display = thinking.get("display").and_then(Json::as_str).unwrap_or("");
            s.has_block_binding = thinking.contains_key("block_binding");
        }
        s.speed_fast = obj
            .get("speed")
            .and_then(Json::as_str)
            .is_some_and(|speed| speed.trim().eq_ignore_ascii_case("fast"));
        s.has_diagnostics_object = obj.get("diagnostics").is_some_and(|d| d.as_object().is_some());
        s.has_thread_object = obj.get("thread").is_some_and(|t| t.as_object().is_some());
        s.has_safeguards = obj.contains_key("safeguards");
        s.has_fallbacks = obj.contains_key("fallbacks");
        s.has_fallback_credit_token = obj.contains_key("fallback_credit_token");
        if let Some(config) = obj.get("output_config").and_then(Json::as_object) {
            s.output_config_timing = config.contains_key("timing");
            s.structured_output = config
                .get("format")
                .and_then(|format| format.get("type"))
                .and_then(Json::as_str)
                == Some("json_schema");
            let props = config
                .get("format")
                .and_then(|format| format.get("schema"))
                .and_then(|schema| schema.get("properties"))
                .and_then(Json::as_object);
            s.title_helper = props.is_some_and(|props| props.len() == 1 && props.contains_key("title"));
        }
        cache_control_flags(obj.get("cache_control"), &mut s);
        if let Some(tools) = obj.get("tools").and_then(Json::as_array) {
            for tool in tools {
                let Some(tool) = tool.as_object() else { continue };
                if let Some(kind) = tool.get("type").and_then(Json::as_str) {
                    let kind = kind.trim().to_ascii_lowercase();
                    s.has_advisor_tool |= kind.starts_with("advisor_");
                    s.uses_advanced_tool_use |= kind.starts_with("tool_search_tool_");
                }
                s.uses_advanced_tool_use |= tool.get("defer_loading").is_some_and(Json::is_truthy)
                    || tool.contains_key("input_examples")
                    || tool.contains_key("allowed_callers");
                cache_control_flags(tool.get("cache_control"), &mut s);
            }
        }
        if let Some(blocks) = obj.get("system").and_then(Json::as_array) {
            for (index, block) in blocks.iter().enumerate() {
                cache_control_flags(block.get("cache_control"), &mut s);
                if index == 0
                    && block
                        .get("text")
                        .and_then(Json::as_str)
                        .is_some_and(|text| text.contains("cc_is_subagent=true"))
                {
                    s.subagent_body = true;
                }
            }
        }
        if let Some(messages) = obj.get("messages").and_then(Json::as_array) {
            for message in messages {
                let Some(message) = message.as_object() else { continue };
                s.has_message_clear_at |= message.contains_key("clear_at");
                s.has_message_timing |= message
                    .get("output_config")
                    .and_then(Json::as_object)
                    .is_some_and(|config| config.contains_key("timing"));
                let Some(blocks) = message.get("content").and_then(Json::as_array) else {
                    continue;
                };
                for block in blocks {
                    cache_control_flags(block.get("cache_control"), &mut s);
                    let kind = block.get("type").and_then(Json::as_str).unwrap_or("");
                    if kind.trim().eq_ignore_ascii_case("tool_addition")
                        && block.get("tool").and_then(|tool| tool.get("definition")).is_some()
                    {
                        s.has_inline_tool_addition = true;
                    }
                    if kind == "tool_result"
                        && let Some(inner) = block.get("content").and_then(Json::as_array)
                    {
                        for item in inner {
                            cache_control_flags(item.get("cache_control"), &mut s);
                        }
                    }
                }
            }
        }
        if let Some(user_id) = obj
            .get("metadata")
            .and_then(|metadata| metadata.get("user_id"))
            .and_then(Json::as_str)
            && user_id.contains("\"parent_session_id\"")
        {
            s.subagent_body = true;
        }
        s.quota_probe = is_quota_probe(obj);
        s
    }

    pub fn is_probe_or_helper(&self) -> bool {
        self.quota_probe || self.title_helper
    }
}

#[cfg(test)]
mod tests {
    use floway_json::json;

    use super::*;

    #[test]
    fn classifies_model_generations() {
        assert!(ModelClass::of("claude-opus-5-5").opus_55);
        assert!(ModelClass::of("anthropic/claude-sonnet-5-6[1m]").sonnet_56);
        assert!(ModelClass::of("claude-sonnet-5").sonnet_5);
        assert!(!ModelClass::of("claude-sonnet-5-5").sonnet_5);
        assert!(ModelClass::of("claude-haiku-5-5").haiku_55);
        assert!(ModelClass::of("claude-opus-4-6").legacy_system_reminder);
        assert!(ModelClass::of("claude-3-5-haiku-20241022").legacy_system_reminder);
        assert!(ModelClass::of("claude-haiku-4-5-20251001").legacy_system_reminder);
        assert!(!ModelClass::of("claude-fable-5-2").legacy_system_reminder);
        assert!(!ModelClass::of("some-future-model").legacy_system_reminder);
        assert!(ModelClass::of("claude-opus-5-6").accepts_modern_defaults());
        assert!(!ModelClass::of("claude-opus-4-6").accepts_modern_defaults());
        assert!(!ModelClass::of("claude-haiku-4-5").accepts_modern_defaults());
    }

    #[test]
    fn summary_reads_body_shape_in_one_walk() {
        let payload = json!({
            "model": "claude-opus-5-6",
            "speed": "fast",
            "thinking": json!({ "type": "adaptive", "display": "updates", "block_binding": json!({}) }),
            "diagnostics": json!({ "previous_message_id": Json::Null }),
            "tools": json!([
                json!({ "type": "advisor_20260301", "name": "advisor" }),
                json!({ "name": "t", "defer_loading": true, "cache_control": json!({ "type": "ephemeral", "ttl": "1h" }) }),
            ]),
            "messages": json!([json!({
                "role": "user",
                "clear_at": 3.0,
                "content": json!([json!({ "type": "tool_addition", "tool": json!({ "definition": json!({}) }) })]),
            })]),
        });
        let s = RequestSummary::scan(Some(&payload));
        assert!(s.speed_fast && s.has_diagnostics_object && s.has_block_binding);
        assert!(s.has_advisor_tool && s.uses_advanced_tool_use && s.has_1h_ttl);
        assert!(s.has_inline_tool_addition && s.has_message_clear_at);
        assert_eq!((s.thinking_type, s.thinking_display), ("adaptive", "updates"));
        assert!(!s.quota_probe && !s.title_helper && !s.subagent_body);
    }

    #[test]
    fn detects_quota_probe_and_subagent() {
        let probe = json!({
            "model": "claude-haiku-4-5",
            "max_tokens": 1.0,
            "messages": json!([json!({ "role": "user", "content": "quota" })]),
        });
        assert!(RequestSummary::scan(Some(&probe)).quota_probe);
        let sub = json!({
            "metadata": json!({ "user_id": "{\"device_id\":\"d\",\"parent_session_id\":\"p\"}" }),
        });
        assert!(RequestSummary::scan(Some(&sub)).subagent_body);
    }
}
