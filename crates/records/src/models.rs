use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Thinking {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        id: String,
        text: String,
        is_error: bool,
    },
    Raw {
        json: Value,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordLine {
    pub line: u64,
    pub offset: u64,
    pub ts: Option<String>,
    pub kind: String,
    pub subtype: Option<String>,
    pub uuid: Option<String>,
    pub mail_id: Option<u64>,
    pub mail_from: Option<String>,
    pub blocks: Vec<Block>,
    pub bytes: u64,
    pub truncated: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Turn {
    pub state: String,
    pub since: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OpenTool {
    pub name: String,
    pub input: String,
    pub since: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Mode {
    pub value: String,
    pub ok: bool,
    pub at: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RecordState {
    pub file: String,
    pub version: Option<String>,
    pub pinned: bool,
    pub lines: u64,
    pub last_line_at: Option<String>,
    pub turn: Turn,
    pub open_tool: Option<OpenTool>,
    pub context_tokens: Option<u64>,
    pub mode: Option<Mode>,
}
impl Default for RecordState {
    fn default() -> Self {
        Self {
            file: String::new(),
            version: None,
            pinned: false,
            lines: 0,
            last_line_at: None,
            turn: Turn {
                state: "unknown".into(),
                since: None,
            },
            open_tool: None,
            context_tokens: None,
            mode: None,
        }
    }
}
pub fn clipped(text: &str, limit: usize) -> String {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}
pub fn text(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}
