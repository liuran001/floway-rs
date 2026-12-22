//! The assignments that a setup script begins with, in its own language. Port
//! of `gateway/agent-setup/runtime/src/render.ts`.
//!
//! Whatever comes from outside goes into a single-quoted literal, out of which
//! no quote, space or metacharacter of a shell can break. That is what keeps
//! an API key's name or a model id from running. Floway does not write its own
//! address: the dashboard hands it to the shell that runs the script.

use crate::configuration::{AgentSetupConfiguration, resolve_agent_setup_provider};
use crate::scripts::{ScriptAgent, ScriptLanguage, setup_script_body};

pub struct SetupScript<'s> {
    pub agent: ScriptAgent,
    pub language: ScriptLanguage,
    pub api_key: &'s str,
    pub api_key_name: &'s str,
    pub configuration: &'s AgentSetupConfiguration,
    /// Where Pi and OMP get their extension.
    pub extension_path: &'s str,
}

/// A NUL can be in no word of a shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("cannot render a value containing a NUL character")]
pub struct NulError;

/// What a variable is set to. In a shell all of them are texts, and an empty
/// one says "remove what is managed".
#[derive(Clone, Copy)]
enum Setting<'s> {
    Text(&'s str),
    Optional(Option<&'s str>),
    Number(Option<u64>),
    Flag(bool),
    Choice(Option<bool>),
}

use Setting::{Choice, Flag, Number, Optional, Text};

impl<'s> From<&'s Option<String>> for Setting<'s> {
    fn from(text: &'s Option<String>) -> Self {
        Optional(text.as_deref())
    }
}

/// Between single quotes, where `quote` stands for one of them.
fn literal(value: &str, quote: &str) -> Result<String, NulError> {
    match value.contains('\0') {
        true => Err(NulError),
        false => Ok(format!("'{}'", value.replace('\'', quote))),
    }
}

fn shell_word(setting: Setting<'_>) -> Result<String, NulError> {
    let text = match setting {
        Text(text) => text.to_owned(),
        Optional(text) => text.unwrap_or_default().to_owned(),
        Number(number) => number.map_or_else(String::new, |number| number.to_string()),
        Flag(is_on) => if is_on { "1" } else { "" }.to_owned(),
        Choice(choice) => choice.map_or_else(String::new, |is_on| is_on.to_string()),
    };
    literal(&text, r"'\''")
}

fn powershell_value(setting: Setting<'_>) -> Result<String, NulError> {
    let value = match setting {
        Text(text) | Optional(Some(text)) => return literal(text, "''"),
        Number(Some(number)) => number.to_string(),
        Flag(is_on) | Choice(Some(is_on)) => format!("${is_on}"),
        Optional(None) | Number(None) | Choice(None) => "$null".to_owned(),
    };
    Ok(value)
}

/// `$SetupApiKey` of `SETUP_API_KEY`.
fn powershell_name(name: &str) -> String {
    let mut pascal = String::from("$");
    for word in name.split('_') {
        let (first, rest) = word.split_at(1);
        pascal.push_str(first);
        pascal.push_str(&rest.to_ascii_lowercase());
    }
    pascal
}

impl SetupScript<'_> {
    /// The variables by the names they have in a shell.
    fn settings(&self) -> Vec<(&'static str, Setting<'_>)> {
        let AgentSetupConfiguration {
            claude_code: claude,
            codex,
            pi,
            omp,
            ..
        } = self.configuration;
        match self.agent {
            ScriptAgent::Claude => vec![
                ("SETUP_CLAUDE_MODEL", (&claude.model).into()),
                ("SETUP_CLAUDE_DEFAULT_FABLE_MODEL", (&claude.default_fable_model).into()),
                ("SETUP_CLAUDE_DEFAULT_OPUS_MODEL", (&claude.default_opus_model).into()),
                (
                    "SETUP_CLAUDE_DEFAULT_SONNET_MODEL",
                    (&claude.default_sonnet_model).into(),
                ),
                ("SETUP_CLAUDE_DEFAULT_HAIKU_MODEL", (&claude.default_haiku_model).into()),
                ("SETUP_CLAUDE_EFFORT_LEVEL", (&claude.effort_level).into()),
                ("SETUP_CLAUDE_CLEANUP_PERIOD_DAYS", Number(claude.cleanup_period_days)),
                (
                    "SETUP_CLAUDE_OPT_OUT_AI_ATTRIBUTION",
                    Flag(claude.opt_out_ai_attribution),
                ),
                ("SETUP_CLAUDE_DISABLE_AUTO_MEMORY", Flag(claude.disable_auto_memory)),
                ("SETUP_CLAUDE_DISABLE_AGENT_VIEW", Flag(claude.disable_agent_view)),
                ("SETUP_CLAUDE_DISABLE_ARTIFACT", Flag(claude.disable_artifact)),
                ("SETUP_CLAUDE_MODEL_DISCOVERY", Flag(claude.model_discovery)),
            ],
            ScriptAgent::Codex => vec![
                ("SETUP_CODEX_MODEL", (&codex.model).into()),
                ("SETUP_CODEX_REASONING_EFFORT", (&codex.reasoning_effort).into()),
            ],
            ScriptAgent::Pi => vec![
                ("SETUP_PI_MODEL", (&pi.model).into()),
                ("SETUP_EXTENSION_PATH", Text(self.extension_path)),
                ("SETUP_PI_PROVIDER", Text(resolve_agent_setup_provider(&pi.provider))),
                ("SETUP_PI_RETRY_ENABLED", Choice(pi.retry.enabled)),
                ("SETUP_PI_MAX_RETRIES", Number(pi.retry.max_retries)),
                ("SETUP_PI_THINKING_LEVEL", (&pi.thinking_level).into()),
            ],
            ScriptAgent::Omp => vec![
                ("SETUP_OMP_MODEL", (&omp.model).into()),
                ("SETUP_EXTENSION_PATH", Text(self.extension_path)),
                ("SETUP_OMP_PROVIDER", Text(resolve_agent_setup_provider(&omp.provider))),
                ("SETUP_OMP_RETRY_ENABLED", Choice(omp.retry.enabled)),
                ("SETUP_OMP_MAX_RETRIES", Number(omp.retry.max_retries)),
            ],
        }
    }

    /// The whole script. It turns tracing off first, so that a shell that
    /// prints what it runs does not print the API key.
    pub fn render(&self) -> Result<String, NulError> {
        // A label must not bring a terminal's escape sequences along.
        let is_control = |c: char| matches!(c, '\u{1}'..='\u{1f}' | '\u{7f}');
        let key_name = self.api_key_name.replace(is_control, " ");
        let key = [
            ("SETUP_API_KEY", Text(self.api_key)),
            ("SETUP_API_KEY_NAME", Text(&key_name)),
        ];
        let settings = key.into_iter().chain(self.settings());
        let body = setup_script_body(self.agent, self.language);
        let mut script = String::with_capacity(4096 + body.map(str::len).iter().sum::<usize>());
        match self.language {
            ScriptLanguage::Sh => {
                script.push_str("set +x\n");
                for (name, setting) in settings {
                    script.extend([name, "=", &shell_word(setting)?, "\n"]);
                }
            }
            ScriptLanguage::Ps1 => {
                script.push_str("Set-PSDebug -Off\n");
                for (name, setting) in settings {
                    script.extend([&powershell_name(name), " = ", &powershell_value(setting)?, "\n"]);
                }
            }
        }
        script.extend(body);
        Ok(script)
    }
}
