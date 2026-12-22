//! Port of `upstreams/chatgpt/runtime/src/responses-output.ts`.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Result, bail};
use floway_json::{Json, ObjectExt as _};

/// `createChatGPTResponsesOutputRestorer`: ChatGPT can end messages and
/// compactions by `response.output_item.done` and leave them out of the
/// response at the end, since Codex does not look there. They are put back by
/// their `output_index`. Those that are stated are known by their ids, as their
/// places say nothing once some are missing.
/// <https://github.com/openai/codex/blob/0a2eb4696c/codex-rs/codex-api/src/sse/responses.rs#L357-L362>
/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/public/openapi/openapi.json#L2864-L2889>
#[derive(Default)]
pub struct OutputRestorer {
    closed: BTreeMap<u64, Json>,
    indices: HashMap<String, u64>,
    ids: HashMap<u64, String>,
}

fn text<'j>(item: &'j Json, key: &str) -> Option<&'j str> {
    item.get(key).and_then(Json::as_str)
}

impl OutputRestorer {
    pub fn restore(&mut self, mut event: Json) -> Result<Json> {
        match text(&event, "type") {
            Some("response.output_item.added") => self.item(&event, false)?,
            Some("response.output_item.done") => self.item(&event, true)?,
            Some("response.completed" | "response.incomplete" | "response.failed") => {
                let response = event.as_object_mut().and_then(|event| event.get_mut("response"));
                if let Some(response) = response.and_then(Json::as_object_mut) {
                    let stated = response.get("output").and_then(Json::as_array).unwrap_or_default();
                    if self.closed.iter().any(|(index, item)| is_omitted(stated, *index, item)) {
                        let output = self.output(stated)?;
                        response.set("output", output);
                    }
                }
            }
            _ => {}
        }
        Ok(event)
    }

    fn item(&mut self, event: &Json, is_closed: bool) -> Result<()> {
        let index = event.get("output_index").and_then(Json::as_index);
        let (Some(index), Some(item)) = (index, event.get("item")) else {
            return Ok(());
        };
        if let Some(id) = text(item, "id") {
            if let Some(other) = self.indices.get(id).filter(|other| **other != index) {
                bail!("ChatGPT output item {id} has conflicting output_index values {other} and {index}");
            }
            if let Some(other) = self.ids.get(&index).filter(|other| *other != id) {
                bail!("ChatGPT output_index {index} has conflicting item IDs {other} and {id}");
            }
            self.indices.insert(id.to_owned(), index);
            self.ids.insert(index, id.to_owned());
        }
        if is_closed {
            self.closed.insert(index, item.clone());
        }
        Ok(())
    }

    fn output(&self, stated: &[Json]) -> Result<Vec<Json>> {
        let mut output: BTreeMap<u64, Option<&Json>> = self.closed.keys().map(|index| (*index, None)).collect();
        for item in stated {
            let id = text(item, "id");
            let Some(index) = id.and_then(|id| self.indices.get(id)) else {
                let name = id.or_else(|| text(item, "type")).unwrap_or("undefined");
                bail!(
                    "ChatGPT terminal output item {name} has no observed output_index; cannot restore omitted output"
                );
            };
            if output.insert(*index, Some(item)).flatten().is_some() {
                bail!("ChatGPT terminal output repeats output_index {index}");
            }
        }
        let items = output.into_iter().enumerate().map(|(place, (index, item))| {
            if index != place as u64 {
                bail!("ChatGPT terminal output is missing output_index {place}");
            }
            Ok(item.unwrap_or_else(|| &self.closed[&index]).clone())
        });
        items.collect()
    }
}

/// Whether the item that ended at `index` is not among the `stated` ones.
fn is_omitted(stated: &[Json], index: u64, item: &Json) -> bool {
    let id = text(item, "id");
    if id.is_some() {
        return !stated.iter().any(|stated| text(stated, "id") == id);
    }
    let Some(stated) = stated.get(index as usize) else {
        return true;
    };
    text(stated, "id").is_some() || text(stated, "type") != text(item, "type")
}

#[cfg(test)]
mod tests {
    use floway_json::json;

    use super::*;

    fn item(kind: &str, id: Option<&str>) -> Json {
        json!({ "type": kind, "id"?: id })
    }

    fn done(index: u64, item: &Json) -> Json {
        json!({ "type": "response.output_item.done", "output_index": index, "item": item.clone() })
    }

    fn completed(output: Vec<Json>) -> Json {
        json!({ "type": "response.completed", "response": json!({ "output": output }) })
    }

    #[test]
    fn puts_back_what_was_left_out() {
        let (message, call) = (item("message", Some("msg_1")), item("function_call", Some("fc_1")));
        let mut restorer = OutputRestorer::default();
        restorer.restore(done(1, &call)).unwrap();
        restorer.restore(done(0, &message)).unwrap();
        let restored = restorer.restore(completed(vec![call.clone()])).unwrap();
        assert_eq!(restored, completed(vec![message.clone(), call.clone()]));
        let whole = completed(vec![message, call]);
        assert_eq!(restorer.restore(whole.clone()).unwrap(), whole);
    }

    #[test]
    fn refuses_to_guess() {
        let mut restorer = OutputRestorer::default();
        restorer.restore(done(1, &item("compaction", None))).unwrap();
        let error = restorer.restore(completed(Vec::new())).unwrap_err();
        assert_eq!(error.to_string(), "ChatGPT terminal output is missing output_index 0");
        let error = restorer
            .restore(completed(vec![item("message", Some("x"))]))
            .unwrap_err();
        assert!(error.to_string().contains("item x has no observed output_index"));
        restorer.restore(done(2, &item("message", Some("a")))).unwrap();
        let error = restorer.restore(done(3, &item("message", Some("a")))).unwrap_err();
        assert!(error.to_string().contains("conflicting output_index values 2 and 3"));
    }
}
