use super::{Block, Mode, Parser, RecordLine, clipped, string, text};
use serde_json::Value;

impl Parser {
    pub(super) fn antigravity(&mut self, value: &Value, line: &mut RecordLine) {
        // The NDJSON stream has no CLI version or wall-clock timestamps.
        let event = value["event"].as_str().unwrap_or("");
        line.kind = "unknown".into();
        line.subtype = string(value, "event");
        match event {
            "init" if value["init"].is_object() => {
                self.tools.clear();
                self.turn("in_turn", &line.ts);
                self.model = string(&value["init"], "model").map(|name| clipped(&name, 128));
                self.state.context_tokens = None;
                self.state.mode = string(&value["init"], "permission_mode").map(|value| Mode {
                    ok: value == "always-proceed",
                    value: clipped(&value, 128),
                    at: line.ts.clone(),
                });
                line.kind = "meta".into();
            }
            "step_update" => self.antigravity_step(&value["step_update"], line),
            "result" if value["result"]["status"].is_string() => {
                self.tools.clear();
                self.turn("idle", &line.ts);
                line.kind = "system".into();
                // The full result is available in the folded record. Text deltas already
                // displayed the response as it arrived.
                line.subtype = string(&value["result"], "status");
            }
            _ => {}
        }
    }

    fn antigravity_step(&mut self, step: &Value, line: &mut RecordLine) {
        let (Some(conversation), Some(index), Some(state @ ("ACTIVE" | "DONE"))) = (
            step["conversation_id"].as_str(),
            step["step_index"].as_u64(),
            step["state"].as_str(),
        ) else {
            return;
        };
        let step_type = step["step_type"].as_str().unwrap_or("");
        let kind = match step_type {
            "user_input" => "user",
            "agent_response" => "assistant",
            "system_message" => "system",
            "tool" if state == "ACTIVE" => "assistant",
            "tool" => "tool_result",
            _ => return,
        };
        self.turn("in_turn", &line.ts);
        let usage = &step["usage"];
        let input = usage["input_tokens"].as_u64();
        let cache = usage["cache_read_tokens"].as_u64();
        if input.is_some() || cache.is_some() {
            self.state.context_tokens = input.unwrap_or(0).checked_add(cache.unwrap_or(0));
        }
        line.kind = kind.into();
        line.subtype = Some(step_type.into());
        if step_type == "tool" {
            let id = format!("{conversation}:{index}");
            let tool = &step["tool_info"];
            line.blocks.push(if state == "ACTIVE" {
                Block::ToolUse {
                    id,
                    name: string(step, "tool_name")
                        .or_else(|| string(tool, "name"))
                        .unwrap_or_default(),
                    input: tool["parameters"].clone(),
                }
            } else {
                Block::ToolResult {
                    id,
                    text: tool.get("output").map(text).unwrap_or_default(),
                    is_error: false,
                }
            });
        } else if let Some(text) = string(step, "text_delta").filter(|text| !text.is_empty()) {
            line.blocks.push(Block::Text { text });
        }
    }
}

/// Step usage is a context observation. Only an explicit terminal usage total
/// with both input and output counters can measure an invocation.
pub(super) fn turn_tokens(value: &Value) -> Option<u64> {
    if value["event"] != "result" || !value["result"]["status"].is_string() {
        return None;
    }
    super::usage_sum(&value["result"]["usage"], &["cache_read_tokens"])
}
