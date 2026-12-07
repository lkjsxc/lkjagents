//! One record line in, one display line out. Only known record formats derive state.
mod antigravity;
mod models;
pub use models::*;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Vendor {
    Claude,
    ClaudeApi,
    ClaudeStream,
    Codex,
    Antigravity,
}
impl Vendor {
    pub fn is_external(self) -> bool {
        matches!(self, Self::ClaudeStream | Self::Antigravity)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude | Self::ClaudeApi | Self::ClaudeStream => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "agy",
        }
    }
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Parser {
    pub vendor: Vendor,
    pub state: RecordState,
    pub model: Option<String>,
    tools: Vec<(String, OpenTool)>,
}

/// Parsing a display row needs only its provider and the version gate at that
/// position. Live turn and tool state are kept by the tail, outside this cursor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ParseCursor {
    vendor: Vendor,
    pinned: bool,
}

impl ParseCursor {
    pub fn encode(self) -> u8 {
        let vendor = match self.vendor {
            Vendor::Claude => 1,
            Vendor::ClaudeApi => 2,
            Vendor::ClaudeStream => 3,
            Vendor::Codex => 4,
            Vendor::Antigravity => 5,
        };
        (vendor << 1) | u8::from(self.pinned)
    }

    pub fn decode(code: u8) -> Option<Self> {
        let vendor = match code >> 1 {
            1 => Vendor::Claude,
            2 => Vendor::ClaudeApi,
            3 => Vendor::ClaudeStream,
            4 => Vendor::Codex,
            5 => Vendor::Antigravity,
            _ => return None,
        };
        Some(Self {
            vendor,
            pinned: code & 1 != 0,
        })
    }

    pub fn parser(self) -> Parser {
        let mut parser = Parser::new(self.vendor, None);
        parser.state.pinned = self.pinned;
        parser
    }
}
fn string(v: &Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(str::to_owned)
}
fn at(v: &Value, pointer: &str) -> Option<String> {
    v.pointer(pointer)?.as_str().map(str::to_owned)
}
fn kind(v: &Value) -> &str {
    v.get("type").and_then(Value::as_str).unwrap_or("")
}
fn raw(v: &Value) -> Block {
    Block::Raw { json: v.clone() }
}
fn content(v: &Value) -> Vec<Block> {
    if let Some(s) = v.as_str() {
        return vec![Block::Text { text: s.into() }];
    }
    let Some(list) = v.as_array() else {
        return vec![raw(v)];
    };
    list.iter()
        .map(|b| match kind(b) {
            "text" | "input_text" | "output_text" => Block::Text {
                text: string(b, "text").unwrap_or_default(),
            },
            "thinking" => Block::Thinking {
                text: string(b, "thinking")
                    .or_else(|| string(b, "text"))
                    .unwrap_or_default(),
            },
            "tool_use" => Block::ToolUse {
                id: string(b, "id").unwrap_or_default(),
                name: string(b, "name").unwrap_or_default(),
                input: b.get("input").cloned().unwrap_or(Value::Null),
            },
            "tool_result" => Block::ToolResult {
                id: string(b, "tool_use_id").unwrap_or_default(),
                text: b.get("content").map(text).unwrap_or_default(),
                is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
            },
            _ => raw(b),
        })
        .collect()
}
impl Parser {
    pub fn new(vendor: Vendor, version: Option<String>) -> Self {
        let mut p = Self {
            vendor,
            state: RecordState {
                pinned: vendor == Vendor::Antigravity,
                ..RecordState::default()
            },
            model: None,
            tools: Vec::new(),
        };
        if let Some(v) = version {
            p.version(v);
        }
        p
    }
    pub fn cursor(&self) -> ParseCursor {
        ParseCursor {
            vendor: self.vendor,
            pinned: self.state.pinned,
        }
    }
    fn select_external_vendor(&mut self, v: &Value) {
        let vendor = match (v["event"].as_str(), kind(v)) {
            (Some("init" | "step_update" | "result"), "") => Vendor::Antigravity,
            (None, "system" | "assistant" | "user" | "result" | "rate_limit_event") => {
                Vendor::ClaudeStream
            }
            _ => return,
        };
        if self.vendor != vendor {
            let lines = self.state.lines;
            *self = Self::new(vendor, None);
            self.state.lines = lines;
        }
    }
    fn version(&mut self, version: String) {
        self.state.pinned = match self.vendor {
            Vendor::Claude | Vendor::ClaudeApi => version == "2.1.330",
            Vendor::ClaudeStream => matches!(version.as_str(), "2.1.330" | "2.1.332"),
            Vendor::Codex => version == "0.171.0",
            Vendor::Antigravity => true,
        };
        self.state.version = Some(if self.vendor == Vendor::ClaudeStream {
            clipped(&version, 128)
        } else {
            version
        });
        if !self.state.pinned {
            self.state.turn = Turn {
                state: "unknown".into(),
                since: None,
            };
            self.state.context_tokens = None;
            self.state.mode = None;
            self.model = None;
            self.state.open_tool = None;
            self.tools.clear();
        }
    }
    pub fn detect(vendor: Vendor, v: &Value) -> Option<String> {
        let v = if kind(v) == "crew_native" {
            &v["record"]
        } else {
            v
        };
        match vendor {
            Vendor::Claude | Vendor::ClaudeApi => string(v, "version"),
            Vendor::ClaudeStream if kind(v) == "system" && v["subtype"] == "init" => {
                string(v, "claude_code_version")
            }
            Vendor::Codex if kind(v) == "session_meta" => at(v, "/payload/cli_version"),
            _ => None,
        }
    }
    fn turn(&mut self, state: &str, ts: &Option<String>) {
        self.state.turn = Turn {
            state: state.into(),
            since: ts.clone(),
        };
    }
    fn tools(&mut self, blocks: &[Block], ts: &Option<String>) {
        for b in blocks {
            match b {
                Block::ToolUse { id, name, input } => {
                    self.tools.retain(|(key, _)| key != id);
                    self.tools.push((
                        id.clone(),
                        OpenTool {
                            name: if self.vendor.is_external() {
                                clipped(name, 128)
                            } else {
                                name.clone()
                            },
                            input: clipped(&text(input), 2048),
                            since: ts.clone(),
                        },
                    ));
                }
                Block::ToolResult { id, .. } => self.tools.retain(|(key, _)| key != id),
                _ => {}
            }
        }
        self.state.open_tool = self.tools.last().map(|(_, t)| t.clone());
    }
    pub fn limit_retained_state(&mut self) {
        fn clip(value: &mut Option<String>, limit: usize) {
            if let Some(text) = value.as_mut()
                && text.capacity() > limit
            {
                *text = clipped(text, limit);
            }
        }
        if self.state.file.capacity() > 4096 {
            self.state.file = clipped(&self.state.file, 4096);
        }
        clip(&mut self.state.version, 128);
        clip(&mut self.state.last_line_at, 128);
        clip(&mut self.state.turn.since, 128);
        clip(&mut self.model, 128);
        if let Some(mode) = self.state.mode.as_mut() {
            if mode.value.capacity() > 128 {
                mode.value = clipped(&mode.value, 128);
            }
            clip(&mut mode.at, 128);
        }
        self.tools.retain(|(id, _)| id.len() <= 512);
        if self.tools.len() > 16 {
            self.tools.drain(..self.tools.len() - 16);
            self.tools.shrink_to_fit();
        }
        for (_, tool) in &mut self.tools {
            if tool.name.capacity() > 128 {
                tool.name = clipped(&tool.name, 128);
            }
            clip(&mut tool.since, 128);
        }
        self.state.open_tool = self.tools.last().map(|(_, tool)| tool.clone());
    }

    pub fn retained_bytes(&self) -> usize {
        fn bytes(value: &Option<String>) -> usize {
            value.as_ref().map_or(0, String::capacity)
        }
        fn tool_bytes(tool: &OpenTool) -> usize {
            tool.name.capacity() + tool.input.capacity() + bytes(&tool.since)
        }
        self.state.file.capacity()
            + bytes(&self.state.version)
            + bytes(&self.state.last_line_at)
            + self.state.turn.state.capacity()
            + bytes(&self.state.turn.since)
            + self
                .state
                .mode
                .as_ref()
                .map_or(0, |mode| mode.value.capacity() + bytes(&mode.at))
            + self.state.open_tool.as_ref().map_or(0, tool_bytes)
            + bytes(&self.model)
            + self.tools.capacity() * std::mem::size_of::<(String, OpenTool)>()
            + self
                .tools
                .iter()
                .map(|(id, tool)| id.capacity() + tool_bytes(tool))
                .sum::<usize>()
    }

    pub fn parse(&mut self, bytes: &[u8], line: u64, offset: u64) -> RecordLine {
        let parsed = serde_json::from_slice::<Value>(bytes);
        let mut result = RecordLine {
            line,
            offset,
            ts: None,
            kind: "unparsed".into(),
            subtype: None,
            uuid: None,
            mail_id: None,
            mail_from: None,
            blocks: Vec::new(),
            bytes: bytes.len() as u64,
            truncated: false,
        };
        self.state.lines = line;
        let Ok(mut v) = parsed else {
            if self.vendor.is_external() {
                self.state.last_line_at = None;
            }
            result.blocks.push(Block::Text {
                text: String::from_utf8_lossy(bytes).into_owned(),
            });
            return result;
        };
        if kind(&v) == "crew_output" || kind(&v) == "crew_view_gap" {
            result.ts = string(&v, "timestamp");
            result.kind = "tool_result".into();
            result.subtype = Some(
                if kind(&v) == "crew_output" {
                    "live_output"
                } else {
                    "display_gap"
                }
                .into(),
            );
            result.blocks.push(Block::Text { text: string(&v, "text")
                .unwrap_or_else(|| "Earlier display output is unavailable; native receipt records are retained.".into()) });
            // Streaming bytes do not close the native tool or assert completion.
            return result;
        }
        if kind(&v) == "crew_native" {
            if v["vendor"] != self.vendor.name() {
                result.blocks.push(raw(&v));
                return result;
            }
            if let Some(path) = v.pointer("/source/path").and_then(Value::as_str) {
                self.state.file = path.into();
            }
            v = v["record"].take();
        } else if self.vendor.is_external() {
            self.select_external_vendor(&v);
        }
        if let Some(version) = Self::detect(self.vendor, &v) {
            self.version(version);
        }
        result.ts = string(&v, "timestamp").or_else(|| string(&v, "ts"));
        if self.vendor.is_external() {
            result.ts = result
                .ts
                .filter(|ts| ts.len() <= 64 && chrono::DateTime::parse_from_rfc3339(ts).is_ok());
        }
        if self.vendor.is_external() || result.ts.is_some() {
            self.state.last_line_at = result.ts.clone();
        }
        result.uuid = string(&v, "uuid").or_else(|| at(&v, "/payload/id"));
        result.subtype = string(&v, "subtype").or_else(|| at(&v, "/payload/type"));
        if !self.state.pinned {
            result.kind = "unknown".into();
            result.blocks.push(raw(&v));
            return result;
        }
        match self.vendor {
            Vendor::Claude | Vendor::ClaudeApi | Vendor::ClaudeStream => {
                self.claude(&v, &mut result)
            }
            Vendor::Codex => self.codex(&v, &mut result),
            Vendor::Antigravity => self.antigravity(&v, &mut result),
        }
        if result.blocks.is_empty() {
            result.blocks.push(raw(&v));
        }
        if result.kind == "user" {
            for block in &result.blocks {
                if let Block::Text { text } = block
                    && let Some((id, from)) = mail_marker(text)
                {
                    result.mail_id = Some(id);
                    result.mail_from = Some(from);
                    break;
                }
            }
        }
        self.tools(&result.blocks, &result.ts);
        result
    }
    fn claude(&mut self, v: &Value, line: &mut RecordLine) {
        let headless = self.vendor == Vendor::ClaudeStream;
        let api = self.vendor == Vendor::ClaudeApi
            || headless && v["apiKeySource"] == "ANTHROPIC_API_KEY";
        if let Some(permission) = string(v, "permissionMode") {
            self.state.mode = Some(Mode {
                ok: permission == if api { "default" } else { "bypassPermissions" },
                value: if headless {
                    clipped(&permission, 128)
                } else {
                    permission
                },
                at: line.ts.clone(),
            });
        }
        match kind(v) {
            "system" if headless && v["subtype"] == "init" => {
                self.model = string(v, "model").map(|name| clipped(&name, 128));
                self.tools.clear();
                self.state.context_tokens = None;
                self.turn("in_turn", &line.ts);
                line.kind = "meta".into();
            }
            "result" if headless => {
                self.tools.clear();
                self.turn("idle", &line.ts);
                line.kind = "system".into();
            }
            "rate_limit_event" if headless => {
                line.kind = "system".into();
                line.subtype = Some("rate_limit_event".into());
            }
            "user" => {
                line.blocks = content(&v["message"]["content"]);
                line.kind = if line
                    .blocks
                    .iter()
                    .any(|b| matches!(b, Block::ToolResult { .. }))
                {
                    "tool_result"
                } else {
                    "user"
                }
                .into();
                self.turn("in_turn", &line.ts);
            }
            "assistant" => {
                line.kind = "assistant".into();
                line.blocks = content(&v["message"]["content"]);
                let stop = v["message"]["stop_reason"].as_str();
                self.turn(
                    if headless || stop.is_none() || stop == Some("tool_use") {
                        "in_turn"
                    } else {
                        "idle"
                    },
                    &line.ts,
                );
                if (!headless || v["parent_tool_use_id"].is_null())
                    && let Some(usage) = v["message"].get("usage")
                {
                    let fields = [
                        "input_tokens",
                        "cache_read_input_tokens",
                        "cache_creation_input_tokens",
                    ];
                    self.state.context_tokens = fields.iter().try_fold(0u64, |total, key| {
                        total.checked_add(usage[*key].as_u64().unwrap_or(0))
                    });
                }
            }
            "system" | "progress" | "attachment" | "result" => line.kind = "system".into(),
            "mode"
            | "permission-mode"
            | "atis-latch"
            | "queue-operation"
            | "file-history-snapshot"
            | "summary"
            | "custom-title"
            | "agent-name"
            | "last-prompt"
            | "pr-link"
            | "saved_hook_context"
            | "tools-used"
            | "api-request-shape"
            | "api-request-blob"
            | "api-request"
            | "cost-state" => line.kind = "meta".into(),
            _ => line.kind = "unknown".into(),
        }
    }
    fn codex(&mut self, v: &Value, line: &mut RecordLine) {
        let p = &v["payload"];
        match kind(v) {
            "session_meta" | "turn_context" | "world_state" | "token_usage_record" => {
                line.kind = "meta".into();
                if kind(v) == "turn_context" {
                    let approval = p["approval_policy"].as_str().unwrap_or("unknown");
                    let sandbox = p["sandbox_policy"]["type"].as_str().unwrap_or("unknown");
                    self.state.mode = Some(Mode {
                        value: format!("{approval} / {sandbox}"),
                        ok: approval == "never" && sandbox == "danger-full-access",
                        at: line.ts.clone(),
                    });
                }
            }
            "response_item" => match kind(p) {
                "message" => {
                    line.kind = match p["role"].as_str() {
                        Some("user") => "user",
                        Some("assistant") => "assistant",
                        _ => "system",
                    }
                    .into();
                    line.blocks = content(&p["content"]);
                }
                "function_call" | "custom_tool_call" => {
                    line.kind = "assistant".into();
                    let input = p
                        .get("arguments")
                        .or_else(|| p.get("input"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let input = input
                        .as_str()
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or(input);
                    line.blocks = vec![Block::ToolUse {
                        id: string(p, "call_id")
                            .or_else(|| string(p, "id"))
                            .unwrap_or_default(),
                        name: string(p, "name").unwrap_or_default(),
                        input,
                    }];
                }
                "function_call_output" | "custom_tool_call_output" => {
                    line.kind = "tool_result".into();
                    line.blocks = vec![Block::ToolResult {
                        id: string(p, "call_id").unwrap_or_default(),
                        text: p.get("output").map(text).unwrap_or_default(),
                        is_error: false,
                    }];
                }
                "reasoning" => {
                    line.kind = "assistant".into();
                    line.blocks = vec![Block::Thinking {
                        text: p.get("summary").map(text).unwrap_or_default(),
                    }];
                }
                "additional_tools" => line.kind = "meta".into(),
                "web_search_call"
                | "computer_call"
                | "local_shell_call"
                | "image_generation_call" => line.kind = "system".into(),
                _ => line.kind = "unknown".into(),
            },
            "event_msg" => {
                line.kind = "system".into();
                match kind(p) {
                    "task_started" => self.turn("in_turn", &line.ts),
                    "task_complete" | "turn_aborted" | "task_failed" | "interrupted" => {
                        self.turn("idle", &line.ts)
                    }
                    "token_count" => {
                        self.state.context_tokens = p
                            .pointer("/info/last_token_usage/input_tokens")
                            .and_then(Value::as_u64)
                    }
                    "item_completed" => {
                        let item = &p["item"];
                        match kind(item) {
                            "UserMessage" => {
                                line.kind = "user".into();
                                line.blocks = content(&item["content"]);
                            }
                            "AgentMessage" => {
                                line.kind = "assistant".into();
                                line.blocks = vec![Block::Text {
                                    text: string(item, "text").unwrap_or_default(),
                                }];
                            }
                            _ => {}
                        }
                    }
                    "agent_message" => {
                        line.kind = "assistant".into();
                        line.blocks = vec![Block::Text {
                            text: string(p, "message").unwrap_or_default(),
                        }];
                    }
                    "thread_settings_applied"
                    | "item_started"
                    | "exec_command_begin"
                    | "exec_command_end"
                    | "exec_command_output_delta"
                    | "agent_reasoning"
                    | "agent_reasoning_raw_content"
                    | "agent_reasoning_section_break"
                    | "mcp_tool_call_begin"
                    | "mcp_tool_call_end"
                    | "warning"
                    | "error"
                    | "context_compacted"
                    | "thread_name_updated"
                    | "plan_update"
                    | "turn_diff"
                    | "shutdown_complete" => {}
                    _ => line.kind = "unknown".into(),
                }
            }
            "compacted" => line.kind = "meta".into(),
            _ => line.kind = "unknown".into(),
        }
    }
}
pub fn mail_marker(text: &str) -> Option<(u64, String)> {
    let rest = text.strip_prefix("[crew mail #")?;
    let (id, rest) = rest.split_once(" from ")?;
    let (from, _) = rest.split_once(']')?;
    Some((id.parse().ok()?, from.to_owned()))
}
pub fn truncate(line: &RecordLine, limit: usize) -> RecordLine {
    if serde_json::to_vec(line).map_or(0, |v| v.len()) <= limit {
        return line.clone();
    }
    let mut out = line.clone();
    let raw = serde_json::to_string(&out.blocks).unwrap_or_default();
    out.blocks = vec![Block::Text {
        text: clipped(&raw, limit.saturating_sub(1024) / 2),
    }];
    out.truncated = true;
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(p: &mut Parser, v: Value, n: u64) -> RecordLine {
        p.parse(&serde_json::to_vec(&v).unwrap(), n, 0)
    }
    #[test]
    fn native_state_wins_and_wrong_modes_are_loud() {
        let mut p = Parser::new(Vendor::Codex, Some("0.171.0".into()));
        parse(
            &mut p,
            json!({"type":"event_msg","timestamp":"t1","payload":{"type":"task_started"}}),
            1,
        );
        assert_eq!(p.state.turn.state, "in_turn");
        parse(
            &mut p,
            json!({"type":"turn_context","payload":{"approval_policy":"on-request","sandbox_policy":{"type":"danger-full-access"}}}),
            2,
        );
        assert!(!p.state.mode.as_ref().unwrap().ok);
        parse(
            &mut p,
            json!({"type":"turn_context","payload":{"approval_policy":"never","sandbox_policy":{"type":"danger-full-access"}}}),
            3,
        );
        assert!(p.state.mode.as_ref().unwrap().ok);
        parse(
            &mut p,
            json!({"type":"event_msg","timestamp":"t2","payload":{"type":"task_complete"}}),
            4,
        );
        assert_eq!(p.state.turn.state, "idle");
        parse(
            &mut p,
            json!({"type":"session_meta","payload":{"cli_version":"0.172.0"}}),
            5,
        );
        assert!(!p.state.pinned);
        assert_eq!(p.state.turn.state, "unknown");
        assert!(p.state.mode.is_none());
    }
    #[test]
    fn claude_tools_context_and_marker_are_preserved() {
        let mut p = Parser::new(Vendor::Claude, Some("2.1.330".into()));
        let r = parse(
            &mut p,
            json!({"type":"user","version":"2.1.330","permissionMode":"auto","message":{"content":"[crew mail #42 from fixture-owner]\n日本語"}}),
            1,
        );
        assert_eq!(r.mail_id, Some(42));
        assert!(!p.state.mode.as_ref().unwrap().ok);
        parse(
            &mut p,
            json!({"type":"assistant","message":{"stop_reason":"tool_use","usage":{"input_tokens":1,"cache_read_input_tokens":2,"cache_creation_input_tokens":3},"content":[{"type":"tool_use","id":"t","name":"Bash","input":{"command":"fixture"}}]}}),
            2,
        );
        assert_eq!(p.state.context_tokens, Some(6));
        assert_eq!(p.state.open_tool.as_ref().unwrap().name, "Bash");
        let r = parse(
            &mut p,
            json!({"type":"user","permissionMode":"bypassPermissions","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"done"}]}}),
            3,
        );
        assert_eq!(r.kind, "tool_result");
        assert!(p.state.open_tool.is_none());
        assert!(p.state.mode.as_ref().unwrap().ok);
        assert_eq!(
            parse(&mut p, json!({"type":"future-fixture","opaque":123}), 4).kind,
            "unknown"
        );
        assert_eq!(p.parse(b"not JSON", 5, 5).kind, "unparsed");
    }
    #[test]
    fn antigravity_init_and_cached_input_match_seat_accounting() {
        let mut p = Parser::new(Vendor::Antigravity, None);
        let init = parse(
            &mut p,
            json!({"event":"init","init":{"model":"claude-opus-5-5-high","permission_mode":"always-proceed"}}),
            1,
        );
        assert_eq!(init.kind, "meta");
        assert!(init.ts.is_none());
        assert_eq!(p.model.as_deref(), Some("claude-opus-5-5-high"));
        assert_eq!(p.state.turn.state, "in_turn");
        assert!(p.state.mode.as_ref().unwrap().ok);
        let mut step = json!({"event":"step_update","step_update":{
            "conversation_id":"fixture","step_index":2,"step_type":"agent_response","state":"ACTIVE",
            "usage":{"input_tokens":3,"cache_read_tokens":101,"output_tokens":9},"text_delta":"Generated"
        }});
        assert_eq!(parse(&mut p, step.clone(), 2).kind, "assistant");
        assert_eq!(p.state.context_tokens, Some(104));
        step["step_update"]["usage"] = json!({"cache_read_tokens":202});
        parse(&mut p, step, 3);
        assert_eq!(p.state.context_tokens, Some(202));
    }
}

/// Token consumption from a provider-defined counter. Cached Codex input is
/// already part of input_tokens. Claude reports each cache lane separately.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnUsage {
    Total(u64),
    Cumulative(u64),
}

fn usage_sum(usage: &Value, cache_fields: &[&str]) -> Option<u64> {
    let total = usage["input_tokens"]
        .as_u64()?
        .checked_add(usage["output_tokens"].as_u64()?)?;
    cache_fields
        .iter()
        .try_fold(total, |sum, field| match usage.get(*field) {
            Some(value) => sum.checked_add(value.as_u64()?),
            None => Some(sum),
        })
}

pub fn turn_usage(provider: &str, value: &Value) -> Option<TurnUsage> {
    let tokens = match provider {
        "agy" => antigravity::turn_tokens(value),
        "claude" | "claude-api" if kind(value) == "result" => usage_sum(
            &value["usage"],
            &["cache_read_input_tokens", "cache_creation_input_tokens"],
        ),
        "codex" if kind(value) == "turn.completed" => usage_sum(&value["usage"], &[]),
        "codex" if kind(value) == "token_usage_record" => value
            .pointer("/payload/turn_token_usage/total_tokens")
            .and_then(Value::as_u64),
        // A Codex rollout sample needs an earlier sample of the same native
        // conversation. Its last-request and context figures cannot substitute.
        "codex" if kind(value) == "event_msg" && value["payload"]["type"] == "token_count" => {
            return value
                .pointer("/payload/info/total_token_usage/total_tokens")
                .and_then(Value::as_u64)
                .map(TurnUsage::Cumulative);
        }
        _ => None,
    };
    tokens.map(TurnUsage::Total)
}
