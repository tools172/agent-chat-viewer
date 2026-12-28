use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Represents a single event in a chat session
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatEvent {
    pub uuid: String,
    pub parent_uuid: Option<String>,
    pub event_type: EventType,
    pub timestamp: String,
    pub content: Vec<ContentBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// The type of a chat event
#[derive(Debug, Clone, PartialEq)]
pub enum EventType {
    User,
    Assistant,
    Developer,
    System,
    Attachment,
    Mode,
    PermissionMode,
    FileHistorySnapshot,
    LastPrompt,
    AiTitle,
    Unknown(String),
}

/// Serialize as a plain snake_case string so the frontend `EventType` union
/// (which expects `"unknown"` for unrecognized events) matches at runtime.
/// Serde's default externally-tagged representation would emit
/// `{"unknown":"..."}` for the newtype variant.
impl Serialize for EventType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(match self {
            EventType::User => "user",
            EventType::Assistant => "assistant",
            EventType::Developer => "developer",
            EventType::System => "system",
            EventType::Attachment => "attachment",
            EventType::Mode => "mode",
            EventType::PermissionMode => "permission_mode",
            EventType::FileHistorySnapshot => "file_history_snapshot",
            EventType::LastPrompt => "last_prompt",
            EventType::AiTitle => "ai_title",
            EventType::Unknown(_) => "unknown",
        })
    }
}

impl<'de> Deserialize<'de> for EventType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error as _;

        let value = serde_json::Value::deserialize(deserializer)?;
        let raw = match value {
            serde_json::Value::String(raw) => raw,
            // Backward compatibility with the previous externally-tagged
            // representation (`{"unknown":"api-request-blob"}`), e.g. when
            // reading older JSON exports.
            serde_json::Value::Object(mut map) if map.len() == 1 && map.contains_key("unknown") => {
                let raw = map
                    .remove("unknown")
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_else(|| "unknown".to_string());
                return Ok(EventType::Unknown(raw));
            }
            other => {
                return Err(D::Error::custom(format!("invalid event type: {}", other)));
            }
        };
        Ok(match raw.as_str() {
            "user" => EventType::User,
            "assistant" => EventType::Assistant,
            "developer" => EventType::Developer,
            "system" => EventType::System,
            "attachment" => EventType::Attachment,
            "mode" => EventType::Mode,
            "permission_mode" => EventType::PermissionMode,
            "file_history_snapshot" => EventType::FileHistorySnapshot,
            "last_prompt" => EventType::LastPrompt,
            "ai_title" => EventType::AiTitle,
            other => EventType::Unknown(other.to_string()),
        })
    }
}

impl std::fmt::Display for EventType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EventType::User => write!(f, "user"),
            EventType::Assistant => write!(f, "assistant"),
            EventType::Developer => write!(f, "developer"),
            EventType::System => write!(f, "system"),
            EventType::Attachment => write!(f, "attachment"),
            EventType::Mode => write!(f, "mode"),
            EventType::PermissionMode => write!(f, "permission_mode"),
            EventType::FileHistorySnapshot => write!(f, "file_history_snapshot"),
            EventType::LastPrompt => write!(f, "last_prompt"),
            EventType::AiTitle => write!(f, "ai_title"),
            EventType::Unknown(s) => write!(f, "{}", s),
        }
    }
}

/// Content blocks within an event (thinking, text, tool_use, tool_result)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "blockType", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        #[serde(default)]
        signature: String,
    },
    ToolUse {
        #[serde(rename = "toolId")]
        tool_id: String,
        #[serde(rename = "toolName")]
        tool_name: String,
        #[serde(rename = "toolInput")]
        tool_input: serde_json::Value,
    },
    ToolResult {
        #[serde(rename = "toolUseId")]
        tool_use_id: String,
        content: Option<String>,
        #[serde(rename = "isError")]
        #[serde(default)]
        is_error: bool,
    },
}

impl ContentBlock {
    /// Returns true if this block has meaningful displayable content
    pub fn has_content(&self) -> bool {
        match self {
            ContentBlock::Text { text } => !text.trim().is_empty(),
            ContentBlock::Thinking { thinking, .. } => !thinking.trim().is_empty(),
            ContentBlock::ToolUse { .. } => true, // tool use always has name+input
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                if *is_error && content.as_ref().is_none_or(|c| c.trim().is_empty()) {
                    false // empty error results have no content
                } else {
                    content.as_ref().is_some_and(|c| !c.trim().is_empty())
                }
            }
        }
    }

    /// Returns true if this is a tool result with no meaningful content
    pub fn is_empty_tool_result(&self) -> bool {
        matches!(self, ContentBlock::ToolResult { content, .. }
            if content.as_ref().is_none_or(|c| c.trim().is_empty()))
    }

    /// Returns the block type as a string
    pub fn block_type(&self) -> &str {
        match self {
            ContentBlock::Text { .. } => "text",
            ContentBlock::Thinking { .. } => "thinking",
            ContentBlock::ToolUse { .. } => "tool_use",
            ContentBlock::ToolResult { .. } => "tool_result",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_type_serializes_as_plain_string() {
        assert_eq!(serde_json::to_string(&EventType::User).unwrap(), "\"user\"");
        assert_eq!(
            serde_json::to_string(&EventType::PermissionMode).unwrap(),
            "\"permission_mode\""
        );
        assert_eq!(
            serde_json::to_string(&EventType::Unknown("api-request-blob".to_string())).unwrap(),
            "\"unknown\""
        );
    }

    #[test]
    fn test_event_type_deserializes_known_and_unknown() {
        assert_eq!(
            serde_json::from_str::<EventType>("\"assistant\"").unwrap(),
            EventType::Assistant
        );
        assert_eq!(
            serde_json::from_str::<EventType>("\"unknown\"").unwrap(),
            EventType::Unknown("unknown".to_string())
        );
        assert_eq!(
            serde_json::from_str::<EventType>("\"future_type\"").unwrap(),
            EventType::Unknown("future_type".to_string())
        );
    }

    #[test]
    fn test_event_type_deserializes_legacy_unknown_object() {
        assert_eq!(
            serde_json::from_str::<EventType>(r#"{"unknown":"api-request-blob"}"#).unwrap(),
            EventType::Unknown("api-request-blob".to_string())
        );
    }
}
