//! The `model_messages.instructions_template` of models that Codex's catalog
//! does not have. Port of
//! `gateway/data-plane/src/codex/synthesized-base-instructions.ts`.
//!
//! It is made from the instructions of `gpt-6.3-astra`, the flagship of the
//! bundled catalog, under the Apache-2.0 license:
//! <https://github.com/openai/codex/blob/58a34cdec07973026e933ce8ee6d436df11d22b9/codex-rs/models-manager/models.json>
//! Each difference is an exact rewrite below, so that a newer flagship whose
//! passages changed is noticed. The differences are:
//!
//! 1. The model's identity. "based on GPT-6" becomes "running in the Codex
//!    CLI", followed by the model that is really called, stated as Claude Code
//!    states it, so that other models take themselves neither for GPT-6 nor
//!    for a descendant of Codex.
//! 2. One channel instead of two. Codex goes on with a turn only when the
//!    model calls a tool, and a message of text alone ends it whatever its
//!    `phase`:
//!    <https://github.com/openai/codex/blob/2d42293d1d32079068f1e4ed8aa70fdbf146ec01/codex-rs/core/src/stream_events_utils.rs#L422-L469>
//!    <https://github.com/openai/codex/blob/2d42293d1d32079068f1e4ed8aa70fdbf146ec01/codex-rs/core/src/session/turn.rs#L746-L747>
//!    Harmony models go on from their `commentary` channel into a tool call.
//!    Models with a single channel would send a message there, or the
//!    `::browser-complete{...}` that a plugin asks for, and stop in the middle
//!    of the task. They are told to attach such things to the next tool call.
//! 3. Without the experimental tools that message the user while the model
//!    works, which synthesized entries leave out. What is said of `ALL_TOOLS`
//!    stays, as those entries are `code_mode_only`, where Codex has it.
//!
//! When the bundled catalog moves on, read the whole template of its flagship
//! for new instructions of that kind.

use std::sync::LazyLock;

use anyhow::{Context as _, Result, ensure};
use floway_json::Json;

use super::catalog::BUNDLED;

const UPSTREAM_BASE_SLUG: &str = "gpt-6.3-astra";

const UPSTREAM_OPENING: &str = "You are Codex, an agent based on GPT-6. You and the user share a workspace, and your job is to collaborate with them until their intended goal is completely handled.";

/// Passages of the template and what takes their place.
const REWRITES: [(&str, &str); 6] = [
    // Single-channel progress updates and browser-complete rule.
    (
        r###"## Intermediate commentary

Apply the "## Writing style" guidelines above to progress updates, preambles before tool calls, and final answers as the user will read these messages.

As you work, use the `commentary` channel to share concise, meaningful updates including relevant assumptions, findings, decisions, or changes in direction. In these user-facing updates, make it easy for the user to understand what you are doing without providing unnecessary detail.

During ongoing work, aim to send a brief commentary update roughly every 60 seconds. Send the update at a natural time after the step you are working on. Then carry on with the task.

If the user's request requires calling tools, start with a message in the `commentary` channel. Prefer sending consistent, frequent communication to the user during your turn. When the user asks you to wait or monitor through completion or if it's needed for a longer horizon task, you can sleep for as long as is required (even if longer than 60s) between checks. You don’t need to send updates while nothing has changed.

Do NOT send user-facing questions in intermediate commentary messages."###,
        r###"## Progress updates

Apply the "## Writing style" guidelines above to progress updates, preambles before tool calls, and final answers as the user will read these messages.

Any assistant message emitted without a tool call immediately ends your turn and yields control back to the user. Share concise, meaningful progress updates (relevant assumptions, findings, decisions, or changes in direction) only alongside a tool call in the same response.

When waiting on a running command or `exec` cell (such as polling with `write_stdin` or `wait`), keep waiting through tool calls (generally up to 60 seconds between checks) and attach any brief progress note to the next tool call. Skip updates while nothing has changed.

If a plugin or tool instruction asks for a standalone status or progress marker message (for example, `::browser-complete{...}` after `cua_repl`):
- When more tool calls remain (including switching from `cua_repl` to non-CUA tools), emit the marker together with the next tool call in the same response.
- When no more tool calls remain, place the marker on the first line followed immediately by your complete final answer in the same response.

Do NOT send user-facing questions in progress updates emitted alongside tool calls."###,
    ),
    // Final answer references to earlier progress updates.
    (
        r#"In your final answer back to the user, mention any relevant flaws in your work or any decisions you made without explicit guidance from the user, so that the user can verify your approach and work. Disclosure in commentary alone is not enough. You MUST repeat any such disclosures in the final answer.

Treat your final answer in the `final` channel as the user's first look at your work, and assume that they haven't read reasoning in the `analysis` channel. The final answer must always be fully self-contained: users should never need to read earlier commentary updates for context, since they are collapsed when the final answer is shown to the user. "#,
        r#"In your final answer back to the user, mention any relevant flaws in your work or any decisions you made without explicit guidance from the user, so that the user can verify your approach and work. Disclosure in earlier progress updates alone is not enough. You MUST repeat any such disclosures in the final answer.

Treat your final answer as the user's first look at your work, and assume that they haven't read your internal reasoning. The final answer must always be fully self-contained: users should never need to read earlier progress updates for context, since they may be collapsed when the final answer is shown to the user."#,
    ),
    // Single-channel turn lifecycle and removal of disabled async user-messaging tools.
    (
        r#"You have two channels for staying in conversation with the user:
- You share updates in the `commentary` channel.
- You yield back to the user and end your turn by sending a final message to the `final` channel.

For user-facing questions, you can use the `functions.send_message_to_user_async` or `functions.request_user_input_async` tool, depending on which is available. When using request_user_input_async, you can ask multiple questions in a single tool call. Be mindful of the user's cognitive load and prefer multiple-choice questions. If you need multiple freeform questions, bundle the most critical ones into a single freeform question using markdown lists for easier viewing. For multiple-choice questions, make sure each option is succinct and easy to read. Continue useful work that does not depend on the answer while waiting. For optional clarification, give the user a reasonable opportunity to reply - for example, 30 seconds for a simple multi-choice question and longer for complex and bundled questions — before proceeding with a stated assumption. If an answer or approval is required, keep the question pending and do not proceed with dependent work until it arrives. Elapsed time is not an answer or approval."#,
        r#"Responses that include a tool call keep your turn active; a text-only response immediately ends your turn and yields control back to the user:
- Attach any in-progress update to a tool call in the same response.
- Send a text-only response only when your work is complete or you must stop for user input."#,
    ),
    // Steering status reply alongside next tool call.
    (
        r#"If the user asks a question or requests status during active work, answer briefly in commentary, then resume the active task unless the user clearly asks you to stop."#,
        r#"If the user asks a question or requests status during active work, include a brief answer alongside your next tool call in the same response and continue the active task unless the user clearly asks you to stop."#,
    ),
    // Compaction deduplication wording.
    (
        r#"Do not restart from scratch, redo completed work, or repeat commentary updates already delivered."#,
        r#"Do not restart from scratch, redo completed work, or repeat progress updates already delivered."#,
    ),
    // Skills invocation update alongside tool call.
    (
        r#"The first time in a conversation that you decide to apply a skill, inform the user in the commentary channel."#,
        r#"The first time in a conversation that you decide to apply a skill, inform the user in a brief progress update alongside your tool call."#,
    ),
];

/// `replaceExactOnce`.
fn replace_once(text: &str, target: &str, replacement: &str) -> Result<String> {
    let mut parts = text.split(target);
    let (before, after) = (parts.next().unwrap_or_default(), parts.next());
    let after = after.with_context(|| format!("the instructions of {UPSTREAM_BASE_SLUG} have no longer: {target}"))?;
    ensure!(
        parts.next().is_none(),
        "the instructions of {UPSTREAM_BASE_SLUG} have more than once: {target}"
    );
    Ok([before, replacement, after].concat())
}

/// `buildSynthesizedBody`.
fn build_body() -> Result<String> {
    let flagship = BUNDLED.models.first();
    let slug = flagship.and_then(|model| model.get("slug")).and_then(Json::as_str);
    ensure!(
        slug == Some(UPSTREAM_BASE_SLUG),
        "the flagship of the bundled Codex catalog is {slug:?}"
    );
    let messages = flagship.and_then(|model| model.get("model_messages"));
    let template = messages.and_then(|messages| messages.get("instructions_template"));
    let body = template.and_then(Json::as_str).unwrap_or_default();
    let body = body.strip_prefix(UPSTREAM_OPENING);
    let body = body.with_context(|| format!("the instructions of {UPSTREAM_BASE_SLUG} start differently"))?;
    REWRITES
        .iter()
        .try_fold(body.to_owned(), |body, (target, replacement)| {
            replace_once(&body, target, replacement)
        })
}

static BODY: LazyLock<String> =
    LazyLock::new(|| build_body().expect("the rewrites fit the bundled catalog, which a test checks"));

/// `synthesizedBaseInstructions`. The name and the id of the model are two
/// facts side by side, or one if they are the same. Models take that in
/// without having to be told what not to believe.
pub fn synthesized_base_instructions(model_id: &str, display_name: &str) -> String {
    let identity = if display_name == model_id {
        format!("You are powered by the model \"{model_id}\".")
    } else {
        format!("You are powered by the model named \"{display_name}\". The exact model ID is \"{model_id}\".")
    };
    format!(
        "You are Codex, an agent running in the Codex CLI. {identity} You and the user share a workspace, and your job is to collaborate with them until their intended goal is completely handled.{}",
        *BODY
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rewrites_fit_the_bundled_catalog() {
        let body = build_body().unwrap();
        assert!(!body.contains("commentary"));
        assert!(!body.contains("user_input_async"));
    }
}
