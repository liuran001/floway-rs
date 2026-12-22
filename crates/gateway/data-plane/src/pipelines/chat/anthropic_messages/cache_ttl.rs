//! Port of `anthropic-messages/lib/cache-ttl.ts`: the lifetime that a client's
//! settings give to what it has cached.

use floway_json::{Json, JsonObject, ObjectExt};

/// - <https://github.com/anthropics/anthropic-sdk-typescript/blob/3f13f60335f8bcf91a782785f4f16e4267c999ad/src/resources/beta/beta.ts#L1109>
/// - <https://platform.claude.com/docs/en/build-with-claude/prompt-caching#1-hour-cache-duration>
const EXTENDED_CACHE_TTL_BETA: &str = "extended-cache-ttl-2025-04-11";

/// Whether an object has a breakpoint, and whether its lifetime is another.
#[derive(Clone, Copy, Default)]
struct Found {
    breakpoint: bool,
    other: bool,
}

impl Found {
    fn or(self, other: Self) -> Self {
        Self {
            breakpoint: self.breakpoint || other.breakpoint,
            other: self.other || other.other,
        }
    }
}

struct Lifetime {
    is_hour: bool,
}

impl Lifetime {
    fn find(&self, holder: &JsonObject) -> Found {
        let control = holder.get("cache_control").and_then(Json::as_object);
        let Some(control) = control.filter(|it| it.get("type").and_then(Json::as_str) == Some("ephemeral")) else {
            return Found::default();
        };
        let ttl = control.get("ttl");
        Found {
            breakpoint: true,
            other: if self.is_hour {
                ttl.and_then(Json::as_str) != Some("1h")
            } else {
                ttl.is_some()
            },
        }
    }

    fn rewrite(&self, holder: &mut JsonObject) -> bool {
        let found = self.find(holder);
        if found.other
            && let Some(control) = holder.get_mut("cache_control").and_then(Json::as_object_mut)
        {
            if self.is_hour {
                control.set("ttl", "1h");
            } else {
                // Five minutes is the default. Without the member, upstreams
                // that refuse one accept the breakpoint.
                // https://platform.claude.com/docs/en/build-with-claude/prompt-caching
                control.shift_remove("ttl");
            }
        }
        found.breakpoint
    }

    /// What `block` has, or an item of the tool result it is.
    fn find_in(&self, block: &Json) -> Found {
        let own = |block: &Json| block.as_object().map(|block| self.find(block)).unwrap_or_default();
        let nested = tool_result_content(block).unwrap_or_default().iter().map(own);
        nested.fold(own(block), Found::or)
    }

    fn rewrite_in(&self, block: &mut Json) {
        let is_tool_result = tool_result_content(block).is_some();
        let Some(block) = block.as_object_mut() else { return };
        self.rewrite(block);
        if is_tool_result {
            let content = block.get_mut("content").and_then(Json::as_array_mut);
            for item in content.into_iter().flatten().filter_map(Json::as_object_mut) {
                self.rewrite(item);
            }
        }
    }

    /// Rewrites `blocks` if one has to be another, and says whether any has a
    /// breakpoint.
    fn rewrite_all(&self, blocks: Option<&mut Json>) -> bool {
        let Some(blocks) = blocks else { return false };
        let stated = blocks.as_array().unwrap_or_default();
        let found = stated
            .iter()
            .map(|block| self.find_in(block))
            .fold(Found::default(), Found::or);
        if found.other {
            for block in blocks.as_array_mut().into_iter().flatten() {
                self.rewrite_in(block);
            }
        }
        found.breakpoint
    }
}

fn tool_result_content(block: &Json) -> Option<&[Json]> {
    let is_tool_result = block.get("type").and_then(Json::as_str) == Some("tool_result");
    block.get("content")?.as_array().filter(|_| is_tool_result)
}

/// `overrideAnthropicMessagesCacheTtl`, with `ttl` as the setting has it.
pub fn override_cache_ttl(payload: &mut JsonObject, anthropic_beta: &mut Vec<String>, ttl: &str) {
    if ttl == "off" {
        return;
    }
    let lifetime = Lifetime { is_hour: ttl == "1h" };
    let mut breakpoint = lifetime.rewrite(payload);
    for name in ["tools", "system"] {
        breakpoint |= lifetime.rewrite_all(payload.get_mut(name));
    }
    let messages = payload.get_mut("messages").and_then(Json::as_array_mut);
    for message in messages.into_iter().flatten().filter_map(Json::as_object_mut) {
        breakpoint |= lifetime.rewrite_all(message.get_mut("content"));
    }
    if lifetime.is_hour && breakpoint && !anthropic_beta.iter().any(|beta| beta == EXTENDED_CACHE_TTL_BETA) {
        anthropic_beta.push(EXTENDED_CACHE_TTL_BETA.to_owned());
    }
}
