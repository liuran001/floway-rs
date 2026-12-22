//! Port of `composition/request/tool-names.ts`.

use std::collections::{HashMap, HashSet};

use super::Piece;
use crate::error::TranslateError;
use crate::ir::input::{AssistantItem, RequestHeader, ToolChoice, ToolKind, ToolSelector};
use crate::shared::utf16_prefix;

/// The names a request states its tools by, for the reader of the response.
#[derive(Debug, Clone, Default)]
pub(crate) struct ToolNames {
    pub custom: HashSet<String>,
    /// Functions whose arguments are in an envelope.
    pub enveloped: HashSet<String>,
    /// The namespace and name each name that is not its tool's own stands for.
    pub original: HashMap<String, (Option<String>, String)>,
}

impl ToolNames {
    /// The identity a wire name stands for.
    pub(crate) fn identity(&self, name: &str) -> (Option<String>, String) {
        self.original
            .get(name)
            .cloned()
            .unwrap_or_else(|| (None, name.to_owned()))
    }
}

/// `allocateToolNames`: states every tool by one bare name, for a target that
/// knows neither namespaces nor two kinds of tools.
pub(crate) fn allocate_tool_names(
    request: &mut RequestHeader,
    pieces: &mut [Piece],
) -> Result<ToolNames, TranslateError> {
    let mut declared = HashSet::new();
    for tool in &request.tools {
        if !declared.insert(&tool.selector) {
            return Err(TranslateError::input(format!(
                "Cannot translate repeated declarations of tool '{}'.",
                tool.selector.name
            )));
        }
    }
    let mut callables: Vec<ToolSelector> = request.tools.iter().map(|tool| tool.selector.clone()).collect();
    for piece in &*pieces {
        let Piece::Assistant(items) = piece else { continue };
        callables.extend(items.iter().filter_map(|item| match item {
            AssistantItem::Call(call) => Some(call.selector()),
            _ => None,
        }));
    }
    let names = assign_names(&callables);

    let mut context = ToolNames::default();
    for callable in &callables {
        let name = &names[callable];
        if callable.namespace.is_some() || *name != callable.name {
            let identity = (callable.namespace.clone(), callable.name.clone());
            context.original.insert(name.clone(), identity);
        }
    }

    let rename = |selector: &mut ToolSelector| {
        match names.get(selector) {
            Some(name) => selector.name.clone_from(name),
            None => {
                if let Some(namespace) = &selector.namespace {
                    return Err(TranslateError::input(format!(
                        "Cannot translate a selector for undeclared grouped tool '{namespace}.{}'.",
                        selector.name
                    )));
                }
            }
        }
        selector.namespace = None;
        Ok(())
    };
    match &mut request.tool_choice {
        Some(ToolChoice::Tool(selector)) => rename(selector)?,
        Some(ToolChoice::Allowed { tools, .. }) => tools.iter_mut().try_for_each(rename)?,
        _ => {}
    }
    for tool in &mut request.tools {
        rename(&mut tool.selector)?;
        if tool.selector.kind == ToolKind::Custom {
            context.custom.insert(tool.selector.name.clone());
        }
    }
    for piece in pieces {
        let Piece::Assistant(items) = piece else { continue };
        for item in items {
            if let AssistantItem::Call(call) = item {
                // Its namespace stays: the target's writer leaves it out.
                call.name.clone_from(&names[&call.selector()]);
            }
        }
    }
    Ok(context)
}

/// Chat Completions limits names to 64 ASCII characters.
/// <https://github.com/openai/openai-node/blob/61539248cbe04665de68a71e6fd878127ae4db87/src/resources/chat/completions/completions.ts>
const MAX_NAME_LENGTH: usize = 64;

/// `assignToolNames`. Names without a namespace come first, so that no alias
/// takes one from a later declaration.
fn assign_names(callables: &[ToolSelector]) -> HashMap<ToolSelector, String> {
    let bare = callables.iter().filter(|callable| callable.namespace.is_none());
    let mut taken: HashSet<String> = bare.map(|callable| callable.name.clone()).collect();
    let mut next_suffixes = HashMap::<(usize, String), usize>::new();
    let mut assigned = HashMap::<ToolSelector, String>::new();
    let mut bare_names = HashSet::new();
    for callable in callables {
        if assigned.contains_key(callable) {
            continue;
        }
        let base = match &callable.namespace {
            None if bare_names.insert(&callable.name) => {
                assigned.insert(callable.clone(), callable.name.clone());
                continue;
            }
            None => callable.name.clone(),
            Some(namespace) => {
                let scope = utf16_prefix(
                    &format!("{}_", utf16_prefix(namespace, MAX_NAME_LENGTH)),
                    MAX_NAME_LENGTH,
                );
                let rest = MAX_NAME_LENGTH - floway_json::string::length(&scope);
                ascii_name(&format!("{scope}{}", utf16_prefix(&callable.name, rest)))
            }
        };
        let mut suffix = 1;
        let name = loop {
            let ending = if suffix == 1 {
                String::new()
            } else {
                format!("_{suffix}")
            };
            let prefix = utf16_prefix(&base, MAX_NAME_LENGTH - ending.len());
            if suffix > 1 {
                let next = next_suffixes.entry((ending.len(), prefix.clone())).or_insert(suffix);
                if *next > suffix {
                    suffix = *next;
                    continue;
                }
                *next = suffix + 1;
            }
            let name = format!("{prefix}{ending}");
            if taken.insert(name.clone()) {
                break name;
            }
            suffix += 1;
        };
        assigned.insert(callable.clone(), name);
    }
    assigned
}

/// Replaces every UTF-16 code unit a tool name cannot have.
fn ascii_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
            out.push(c);
        } else {
            let units = floway_json::string::length(c.encode_utf8(&mut [0; 4]));
            out.extend(std::iter::repeat_n('_', units));
        }
    }
    out
}
