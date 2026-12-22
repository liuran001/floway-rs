//! The selected API key and the preferences of each agent, as they are stored
//! in `agent_setup.configuration_json` and as the dashboard sends them. Port
//! of `gateway/agent-setup/shared/src/configuration.ts`.
//!
//! No model removes the one Floway manages. No thinking level of Pi and no
//! retry preference of Pi and OMP leave the agent's own settings as they are.
//! Model ids and Codex efforts are whatever the operator writes, though never
//! empty, which would pass for none, and without NUL, which no argument of a
//! shell can hold.

use std::sync::LazyLock;

use anyhow::anyhow;
use floway_schema::{Schema, boolean, literal_number, number, one_of, strict_object, string, union};
use serde::{Deserialize, Serialize};

use crate::{DEFAULT_AGENT_SETUP_PROVIDER, PI_THINKING_LEVELS};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSetupConfiguration {
    pub api_key_id: String,
    pub claude_code: ClaudeCode,
    pub codex: Codex,
    pub pi: Pi,
    pub omp: Omp,
}

/// Every flag is an opt-out but the last: `false` leaves the setting out and
/// so Claude Code's default in force.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeCode {
    pub model: Option<String>,
    pub default_fable_model: Option<String>,
    pub default_opus_model: Option<String>,
    pub default_sonnet_model: Option<String>,
    pub default_haiku_model: Option<String>,
    /// The setting `effortLevel`. A closed list, unlike Codex's efforts, which
    /// its upstreams own.
    /// <https://docs.claude.com/en/docs/claude-code/settings>
    pub effort_level: Option<String>,
    /// One of a few long times.
    /// <https://code.claude.com/docs/en/settings#available-settings>
    pub cleanup_period_days: Option<u64>,
    /// <https://code.claude.com/docs/en/settings#attribution-settings>
    pub opt_out_ai_attribution: bool,
    /// <https://code.claude.com/docs/en/settings#available-settings>
    pub disable_auto_memory: bool,
    pub disable_agent_view: bool,
    /// Claude Code reads `enableArtifact: false` from v2.1.242 on and the
    /// deprecated `disableArtifact: true` before, so both are written.
    /// <https://code.claude.com/docs/en/settings-reference#enableartifact>
    pub disable_artifact: bool,
    pub model_discovery: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Codex {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Retry {
    pub enabled: Option<bool>,
    pub max_retries: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pi {
    pub model: Option<String>,
    pub provider: String,
    pub thinking_level: Option<String>,
    pub retry: Retry,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Omp {
    pub model: Option<String>,
    pub provider: String,
    pub retry: Retry,
}

/// `resolveAgentSetupProvider`.
pub fn resolve_agent_setup_provider(provider: &str) -> &str {
    if provider.is_empty() {
        DEFAULT_AGENT_SETUP_PROVIDER
    } else {
        provider
    }
}

fn opaque_text() -> Schema {
    let holds_nul = |value: &serde_json::Value| value.as_str().is_some_and(|text| text.contains('\0'));
    string()
        .min_length(1)
        .refine(move |value| !holds_nul(value), "must not contain a NUL character")
        .nullable()
}

fn provider() -> Schema {
    let named = string().min_length(1).max_length(64).regex("^[a-z0-9][a-z0-9._-]*$");
    union(vec![named, one_of(&[""])])
}

fn retry() -> Schema {
    strict_object(vec![
        ("enabled", boolean().nullable()),
        ("maxRetries", number().int().non_negative().nullable()),
    ])
}

/// `agentSetupConfigurationSchema`.
pub fn agent_setup_configuration() -> Schema {
    let days = [180.0, 365.0, 99_999.0].map(literal_number).into();
    let claude_code = strict_object(vec![
        ("model", opaque_text()),
        ("defaultFableModel", opaque_text()),
        ("defaultOpusModel", opaque_text()),
        ("defaultSonnetModel", opaque_text()),
        ("defaultHaikuModel", opaque_text()),
        ("effortLevel", one_of(&["low", "medium", "high", "xhigh"]).nullable()),
        ("cleanupPeriodDays", union(days).nullable()),
        ("optOutAiAttribution", boolean()),
        ("disableAutoMemory", boolean()),
        ("disableAgentView", boolean()),
        ("disableArtifact", boolean()),
        ("modelDiscovery", boolean()),
    ]);
    let codex = strict_object(vec![("model", opaque_text()), ("reasoningEffort", opaque_text())]);
    let pi = strict_object(vec![
        ("model", opaque_text()),
        ("provider", provider()),
        ("thinkingLevel", one_of(&PI_THINKING_LEVELS).nullable()),
        ("retry", retry()),
    ]);
    let omp = strict_object(vec![
        ("model", opaque_text()),
        ("provider", provider()),
        ("retry", retry()),
    ]);
    strict_object(vec![
        ("apiKeyId", string().min_length(1)),
        ("claudeCode", claude_code),
        ("codex", codex),
        ("pi", pi),
        ("omp", omp),
    ])
}

impl AgentSetupConfiguration {
    /// `defaultAgentSetupConfiguration`: Claude Code finds the models itself
    /// and nothing else is chosen, so that a lease needs no model list.
    pub fn new(api_key_id: String) -> Self {
        Self {
            api_key_id,
            claude_code: ClaudeCode {
                model: None,
                default_fable_model: None,
                default_opus_model: None,
                default_sonnet_model: None,
                default_haiku_model: None,
                effort_level: None,
                cleanup_period_days: None,
                opt_out_ai_attribution: false,
                disable_auto_memory: false,
                disable_agent_view: false,
                disable_artifact: false,
                model_discovery: true,
            },
            codex: Codex::default(),
            pi: Pi::default(),
            omp: Omp::default(),
        }
    }

    /// Reads the JSON of a record.
    pub fn read(json: &str) -> anyhow::Result<Self> {
        static SCHEMA: LazyLock<Schema> = LazyLock::new(agent_setup_configuration);
        let value = SCHEMA
            .parse(Some(floway_json::parse_as_js(json)?))
            .map_err(|issue| anyhow!("agent_setup.configuration_json is malformed: {}", issue.message))?;
        Ok(serde_json::from_value(value.unwrap_or_default())?)
    }
}
