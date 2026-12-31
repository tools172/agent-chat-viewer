use std::path::{Path, PathBuf};

use crate::models::{ChatEvent, ContentBlock, EventType};
use crate::providers::base::{ChatProvider, ParseError};

/// Provider for Claude Code chat records.
///
/// Claude Code stores sessions as JSONL files under:
/// `~/.claude/projects/<project-name>/<session-uuid>.jsonl`
///
/// Metadata is stored in `~/.claude/history.jsonl`
pub struct ClaudeCodeProvider {
    base_dir: PathBuf,
}

impl Default for ClaudeCodeProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeCodeProvider {
    pub fn new() -> Self {
        let home = dirs_next().unwrap_or_else(|| PathBuf::from("."));
        let base_dir = home.join(".claude").join("projects");
        Self { base_dir }
    }

    /// Get the home directory
    fn home_dir() -> PathBuf {
        dirs_next().unwrap_or_else(|| PathBuf::from("."))
    }

    /// Parse a raw JSON value into a ChatEvent
    fn parse_raw_event(value: &serde_json::Value) -> Result<ChatEvent, ParseError> {
        let event_type_str = value["type"]
            .as_str()
            .ok_or_else(|| ParseError::MissingField("type".to_string()))?;

        // Determine EventType. Unrecognized top-level types are telemetry /
        // bookkeeping noise (api-request, api-request-blob, queue-operation,
        // tools-used, atis-latch, …) and carry no user-visible conversation.
        // Some of them embed `message.content` prompt snapshots, so parsing
        // them would surface big duplicate blocks in the conversation view.
        let mut event_type = match event_type_str {
            "user" => EventType::User,
            "assistant" => EventType::Assistant,
            "system" => EventType::System,
            "attachment" => EventType::Attachment,
            "mode" => EventType::Mode,
            "permission-mode" => EventType::PermissionMode,
            "file-history-snapshot" => EventType::FileHistorySnapshot,
            "last-prompt" => EventType::LastPrompt,
            "ai-title" => EventType::AiTitle,
            _ => return Err(ParseError::Skipped),
        };

        let uuid = value["uuid"].as_str().unwrap_or("unknown").to_string();

        let parent_uuid = value["parentUuid"].as_str().map(|s| s.to_string());

        let timestamp = value["timestamp"].as_str().unwrap_or("").to_string();

        let session_id = value["sessionId"].as_str().map(|s| s.to_string());

        // Parse content blocks from the message
        let mut content = Self::parse_content(value);

        // Claude Code records system-injected context as `type: "user"` lines
        // (slash-command metadata, expanded skill bodies, reminders, local
        // command output, compaction summaries, background task notifications,
        // interrupt markers, …). Reclassify those as System so they are hidden
        // by default and never mistaken for human input. Only apply this when
        // the event is text-only; tool-result events must stay User so the
        // "工具结果" filter controls them.
        if event_type == EventType::User {
            let text_only = content
                .iter()
                .all(|block| matches!(block, ContentBlock::Text { .. }));
            if text_only {
                let raw_text = collect_text_blocks(&content);
                if is_non_human_user_event(value, &raw_text) {
                    event_type = EventType::System;
                }
            }

            // Clean provider-specific metadata from text blocks
            content = clean_user_content(content);
            if content.is_empty() {
                return Err(ParseError::Skipped);
            }
        }

        Ok(ChatEvent {
            uuid,
            parent_uuid,
            event_type,
            timestamp,
            content,
            session_id,
        })
    }

    /// Extract content blocks from the event JSON
    fn parse_content(value: &serde_json::Value) -> Vec<ContentBlock> {
        let mut blocks = Vec::new();

        // Check for message.content array (assistant messages)
        if let Some(content_arr) = value["message"]["content"].as_array() {
            for item in content_arr {
                let content_type = item["type"].as_str().unwrap_or("");
                match content_type {
                    "text" => {
                        if let Some(text) = item["text"].as_str() {
                            blocks.push(ContentBlock::Text {
                                text: text.to_string(),
                            });
                        }
                    }
                    "thinking" => {
                        if let Some(thinking) = item["thinking"].as_str() {
                            blocks.push(ContentBlock::Thinking {
                                thinking: thinking.to_string(),
                                signature: item["signature"].as_str().unwrap_or("").to_string(),
                            });
                        }
                    }
                    "tool_use" => {
                        blocks.push(ContentBlock::ToolUse {
                            tool_id: item["id"].as_str().unwrap_or("").to_string(),
                            tool_name: item["name"].as_str().unwrap_or("").to_string(),
                            tool_input: item["input"].clone(),
                        });
                    }
                    "tool_result" => {
                        let content_str = parse_tool_result_content(&item["content"]);

                        blocks.push(ContentBlock::ToolResult {
                            tool_use_id: item["tool_use_id"].as_str().unwrap_or("").to_string(),
                            content: content_str,
                            is_error: item["is_error"].as_bool().unwrap_or(false),
                        });
                    }
                    _ => {}
                }
            }
        }

        // For user messages without structured content (plain user input)
        if blocks.is_empty() {
            if let Some(text) = value["message"]["content"].as_str() {
                blocks.push(ContentBlock::Text {
                    text: text.to_string(),
                });
            }
        }

        blocks
    }
}

/// XML tags Claude Code wraps around injected context/metadata in `user`
/// messages. Blocks are removed entirely; the remaining text is human input.
const CLAUDE_CODE_METADATA_TAGS: &[&str] = &[
    "ide_selection",
    "ide_opened_file",
    "ide_diagnostics",
    "local-command-caveat",
    "local-command-stdout",
    "local-command-stderr",
    "command-name",
    "command-message",
    "command-args",
    "skill-format",
    "system-reminder",
    "task-notification",
    "user-prompt-submit-hook",
    "bash-input",
    "bash-stdout",
    "bash-stderr",
    "bash-exit-code",
    "terminal",
    "browser_instruction",
    "agent-message",
    "teammate-message",
];

/// Determine whether a JSON value is a text block with no meaningful content.
fn is_empty_text_block(value: &serde_json::Value) -> bool {
    value.get("type").and_then(|v| v.as_str()) == Some("text")
        && value
            .get("text")
            .and_then(|v| v.as_str())
            .is_none_or(|text| text.trim().is_empty())
}

/// Normalize a `tool_result.content` value for storage in `ContentBlock`.
///
/// Claude Code may send `content` as a string, an array of content blocks, or
/// an object. Empty arrays / arrays containing only empty text blocks are
/// normalized to `None` so the "隐藏空结果" filter can recognize them instead
/// of treating the serialized `"[]"` / `[{"type":"text","text":""}]` as content.
fn parse_tool_result_content(raw: &serde_json::Value) -> Option<String> {
    match raw {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(items) => {
            if items.is_empty() || items.iter().all(is_empty_text_block) {
                None
            } else {
                serde_json::to_string(raw).ok()
            }
        }
        serde_json::Value::Object(obj) => {
            if obj.is_empty() || is_empty_text_block(raw) {
                None
            } else {
                serde_json::to_string(raw).ok()
            }
        }
        _ => None,
    }
}

/// Collect all text blocks of an event, joined by newlines.
fn collect_text_blocks(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Apply user-text cleaning to every text block, dropping blocks that become
/// empty. Non-text blocks (tool_use / tool_result / thinking) are preserved.
fn clean_user_content(content: Vec<ContentBlock>) -> Vec<ContentBlock> {
    content
        .into_iter()
        .filter_map(|block| {
            if let ContentBlock::Text { text } = &block {
                let cleaned = clean_claude_code_user_text(text);
                if cleaned.is_empty() {
                    return None; // pure annotation block → discard
                }
                return Some(ContentBlock::Text { text: cleaned });
            }
            Some(block)
        })
        .collect()
}

/// Decide whether a `type: "user"` line actually carries human-authored input.
///
/// Claude Code stores system-injected context in the user stream. The explicit
/// transcript flags are the primary signal; text heuristics cover events and
/// older file versions that lack those flags.
fn is_non_human_user_event(value: &serde_json::Value, raw_text: &str) -> bool {
    if value["isMeta"].as_bool() == Some(true)
        || value["turnCompanion"].as_bool() == Some(true)
        || value["isCompactSummary"].as_bool() == Some(true)
        || value["isVisibleInTranscriptOnly"].as_bool() == Some(true)
        || value["isSidechain"].as_bool() == Some(true)
    {
        return true;
    }

    // Real user input is marked with `origin.kind` when present. Other kinds
    // (e.g. `task-notification`) are generated by the harness.
    if let Some(kind) = value["origin"]["kind"].as_str() {
        if kind != "human" {
            return true;
        }
    }
    if let Some(kind) = value["turnOrigin"].as_str() {
        // `sdk` is used by Claude machine mode (`claude -p`) and SDK-driven
        // desktop prompts for genuine human input. Only explicit non-human
        // origins (`task_notification`, `scheduled`, `system`, `peer`, …)
        // should be hidden.
        if !matches!(kind, "human" | "sdk") {
            return true;
        }
    }
    if value["promptSource"].as_str() == Some("system") {
        return true;
    }

    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let cleaned = strip_claude_code_metadata_blocks(trimmed);
    // Run marker checks on the cleaned text too, so a metadata-prefixed
    // synthetic marker (e.g. `<system-reminder>…\n[Request interrupted…]`)
    // is still recognized. Fall back to the raw text when cleaning emptied it.
    let marker_text = if cleaned.is_empty() {
        trimmed
    } else {
        cleaned.as_str()
    };
    if has_synthetic_user_marker(marker_text) {
        return true;
    }

    // Messages consisting solely of injected metadata blocks (e.g. a bare
    // `<system-reminder>` or `<local-command-stdout>`).
    cleaned.is_empty()
}

/// Markers that Claude Code places at the start of synthetic `type: "user"`
/// messages (or after metadata blocks are stripped).
fn has_synthetic_user_marker(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("<task-notification>")
        || text.starts_with("[SYSTEM NOTIFICATION - NOT USER INPUT]")
        || text.starts_with("This session is being continued")
        || text.starts_with("[Request interrupted by user")
        || text.starts_with("[Tool call ")
        || text.starts_with("[Agent call ")
        || text.starts_with("Caveat:")
        || text.starts_with("Stop hook feedback")
        || text.starts_with("SubagentStop hook feedback")
}

/// Find the byte offset of `<tag` at or after `from` (allowing attributes and
/// self-closing syntax).
fn find_open_tag(text: &str, tag: &str, from: usize) -> Option<usize> {
    let needle = format!("<{}", tag);
    let mut offset = from;
    while let Some(rel) = text[offset..].find(&needle) {
        let start = offset + rel;
        let after = text[start + needle.len()..].chars().next();
        if matches!(
            after,
            Some('>') | Some(' ') | Some('\t') | Some('\n') | Some('\r') | Some('/')
        ) {
            return Some(start);
        }
        offset = start + needle.len();
    }
    None
}

/// Find the end offset of the closing tag matching an already-opened `<tag>`,
/// respecting nested blocks of the same tag.
fn find_matching_close(text: &str, open_end: usize, tag: &str) -> Option<usize> {
    let close = format!("</{}>", tag);
    let mut depth = 1usize;
    let mut pos = open_end;
    loop {
        let next_close = text[pos..].find(&close).map(|rel| pos + rel);
        let next_open = find_open_tag(text, tag, pos);
        match (next_open, next_close) {
            (Some(open), Some(close_start)) if open < close_start => {
                let gt = text[open..].find('>')?;
                depth += 1;
                pos = open + gt + 1;
            }
            (_, Some(close_start)) => {
                depth -= 1;
                let end = close_start + close.len();
                if depth == 0 {
                    return Some(end);
                }
                pos = end;
            }
            _ => return None,
        }
    }
}

/// Find a metadata block whose opening tag starts at the beginning of a line
/// (ignoring indentation). Limiting matching to line-start openings keeps
/// literal tag examples quoted mid-sentence in a human message from being
/// stripped.
fn find_metadata_block(text: &str, tag: &str) -> Option<(usize, usize)> {
    let mut offset = 0;
    while let Some(start) = find_open_tag(text, tag, offset) {
        offset = start + tag.len() + 2;
        let line_prefix = text[..start].rsplit('\n').next().unwrap_or("");
        if !line_prefix.trim().is_empty() {
            continue;
        }
        let Some(open_rel) = text[start..].find('>') else {
            continue;
        };
        let open_end = start + open_rel + 1;
        if let Some(end) = find_matching_close(text, open_end, tag) {
            return Some((start, end));
        }
        // Some Claude Code parsers treat end-of-text as closing an unclosed
        // metadata block (e.g. truncated local-command output). Only do this
        // when the opening tag begins the entire message and no closing tag
        // exists anywhere later, to avoid consuming trailing human prose.
        let close = format!("</{}>", tag);
        if text[..start].trim().is_empty() && !text[open_end..].contains(&close) {
            return Some((start, text.len()));
        }
    }
    None
}

/// Remove all paired metadata XML blocks (`<tag ...>...</tag>`) from text.
fn strip_claude_code_metadata_blocks(text: &str) -> String {
    let mut result = text.to_string();
    loop {
        let mut earliest: Option<(usize, usize)> = None;
        for tag in CLAUDE_CODE_METADATA_TAGS {
            if let Some((start, end)) = find_metadata_block(&result, tag) {
                if earliest.is_none_or(|(s, _)| start < s) {
                    earliest = Some((start, end));
                }
            }
        }
        match earliest {
            Some((start, end)) => result.replace_range(start..end, ""),
            None => break,
        }
    }
    result.trim().to_string()
}

/// Clean Claude Code user message text by removing XML metadata tags.
///
/// Claude Code prepends/appends context tags to the actual user input:
/// - `<ide_selection>...</ide_selection>` — IDE text selection
/// - `<ide_opened_file>...</ide_opened_file>` — files opened in IDE
/// - `<local-command-caveat>...</local-command-caveat>` — local command notice
/// - `<local-command-stdout>...</local-command-stdout>` — local command output
/// - `<command-name>...</command-name>` — command name
/// - `<command-message>...</command-message>` — command message
/// - `<command-args>...</command-args>` — command arguments
/// - `<skill-format>...</skill-format>` — skill invocation metadata
/// - `<system-reminder>...</system-reminder>` — injected context reminders
/// - `<task-notification>...</task-notification>` — background task notices
fn clean_claude_code_user_text(text: &str) -> String {
    strip_claude_code_metadata_blocks(text)
}

impl ChatProvider for ClaudeCodeProvider {
    fn name(&self) -> &'static str {
        "claude_code"
    }

    fn display_name(&self) -> &'static str {
        "Claude Code"
    }

    fn default_base_dir(&self) -> PathBuf {
        self.base_dir.clone()
    }

    fn parse_event(&self, line: &str) -> Result<ChatEvent, ParseError> {
        let value: serde_json::Value = serde_json::from_str(line)?;
        Self::parse_raw_event(&value)
    }

    fn detect_format(&self, path: &Path) -> bool {
        // Claude Code stores data under ~/.claude/projects/
        let home = Self::home_dir();
        let claude_projects = home.join(".claude").join("projects");
        path.starts_with(&claude_projects)
    }

    fn metadata_path(&self) -> Option<PathBuf> {
        Some(Self::home_dir().join(".claude").join("history.jsonl"))
    }

    fn detect_by_content(&self, first_lines: &str) -> bool {
        // Claude Code sessions start with user/assistant/system type
        if let Some(first_line) = first_lines.lines().find(|l| !l.trim().is_empty()) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(first_line) {
                if let Some(event_type) = value["type"].as_str() {
                    return matches!(event_type, "user" | "assistant" | "system");
                }
            }
        }
        false
    }

    fn clean_display_text(&self, text: &str) -> String {
        clean_claude_code_user_text(text)
    }

    fn detect_client_from_text(&self, text: &str) -> &'static str {
        if text.contains("<ide_selection>") || text.contains("<ide_opened_file>") {
            "vscode"
        } else {
            "cli"
        }
    }

    fn extract_raw_user_text(&self, value: &serde_json::Value) -> Option<String> {
        // Plain user message: message.content as string
        if let Some(text) = value["message"]["content"].as_str() {
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
        // Structured content: message.content[0].text
        if let Some(text) = value["message"]["content"][0]["text"].as_str() {
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
        None
    }
}

/// Helper to get the user's home directory (cross-platform)
fn dirs_next() -> Option<PathBuf> {
    // Windows
    if let Ok(home) = std::env::var("USERPROFILE") {
        return Some(PathBuf::from(home));
    }
    // Unix
    if let Ok(home) = std::env::var("HOME") {
        return Some(PathBuf::from(home));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_user_message() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"parentUuid":null,"isSidechain":false,"promptId":"test","type":"user","message":{"role":"user","content":"Hello, Claude"},"uuid":"u1","timestamp":"2026-06-09T10:00:00Z","sessionId":"s1"}"#;

        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::User);
        assert_eq!(event.uuid, "u1");
        assert_eq!(event.content.len(), 1);
        match &event.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "Hello, Claude"),
            _ => panic!("Expected Text block"),
        }
    }

    #[test]
    fn test_parse_assistant_with_thinking() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"parentUuid":"u1","isSidechain":false,"message":{"id":"msg1","type":"message","role":"assistant","model":"claude-opus-4-8","content":[{"type":"thinking","thinking":"The user says hello.","signature":"sig1"},{"type":"text","text":"Hello! How can I help you today?"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":20}},"type":"assistant","uuid":"u2","timestamp":"2026-06-09T10:00:01Z","sessionId":"s1"}"#;

        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::Assistant);
        assert_eq!(event.content.len(), 2);

        match &event.content[0] {
            ContentBlock::Thinking {
                thinking,
                signature,
            } => {
                assert_eq!(thinking, "The user says hello.");
                assert_eq!(signature, "sig1");
            }
            _ => panic!("Expected Thinking block"),
        }
        match &event.content[1] {
            ContentBlock::Text { text } => {
                assert_eq!(text, "Hello! How can I help you today?");
            }
            _ => panic!("Expected Text block"),
        }
    }

    #[test]
    fn test_parse_tool_use() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"parentUuid":"u1","isSidechain":false,"message":{"id":"msg2","type":"message","role":"assistant","model":"claude-opus-4-8","content":[{"type":"tool_use","id":"call_001","name":"Read","input":{"file_path":"/test/file.txt"}}],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":30}},"type":"assistant","uuid":"u3","timestamp":"2026-06-09T10:00:02Z","sessionId":"s1"}"#;

        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.content.len(), 1);
        match &event.content[0] {
            ContentBlock::ToolUse {
                tool_id,
                tool_name,
                tool_input,
            } => {
                assert_eq!(tool_id, "call_001");
                assert_eq!(tool_name, "Read");
                assert_eq!(tool_input["file_path"], "/test/file.txt");
            }
            _ => panic!("Expected ToolUse block"),
        }
    }

    #[test]
    fn test_parse_tool_result() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"parentUuid":"u3","isSidechain":false,"promptId":"test","type":"user","message":{"role":"user","content":[{"tool_use_id":"call_001","type":"tool_result","content":"File contents here"}]},"uuid":"u4","timestamp":"2026-06-09T10:00:03Z","sessionId":"s1"}"#;

        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::User);
        match &event.content[0] {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                assert_eq!(tool_use_id, "call_001");
                assert_eq!(content.as_deref(), Some("File contents here"));
                assert!(!is_error);
            }
            _ => panic!("Expected ToolResult block"),
        }
    }

    #[test]
    fn test_parse_empty_tool_result_arrays_are_empty() {
        let provider = ClaudeCodeProvider::new();
        for content_json in [
            "[]",
            r#"[{"type":"text","text":""}]"#,
            r#"[{"type":"text","text":"   "}]"#,
            r#"{"type":"text","text":""}"#,
        ] {
            let line = format!(
                r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"call_001","content":{}}}]}},"uuid":"u4","timestamp":"2026-06-09T10:00:03Z","sessionId":"s1"}}"#,
                content_json
            );
            let event = provider.parse_event(&line).unwrap();
            match &event.content[0] {
                ContentBlock::ToolResult { content, .. } => assert!(
                    content.is_none(),
                    "expected empty for {}, got {:?}",
                    content_json,
                    content
                ),
                _ => panic!("Expected ToolResult block"),
            }
        }
    }

    #[test]
    fn test_parse_non_empty_tool_result_array_preserved() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_001","content":[{"type":"image","source":{"type":"base64","data":"abc"}}]}]},"uuid":"u4","timestamp":"2026-06-09T10:00:03Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        match &event.content[0] {
            ContentBlock::ToolResult { content, .. } => assert!(content.is_some()),
            _ => panic!("Expected ToolResult block"),
        }
    }

    #[test]
    fn test_detect_by_content_user_type() {
        let provider = ClaudeCodeProvider::new();
        let content = r#"{"type":"user","message":{"role":"user","content":"Hello"},"uuid":"u-001","timestamp":"2026-06-09T10:00:00Z","sessionId":"s1"}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Hi"}]},"uuid":"u-002","timestamp":"2026-06-09T10:00:01Z","sessionId":"s1"}"#;
        assert!(provider.detect_by_content(content));
    }

    #[test]
    fn test_detect_by_content_rejects_openclaw_format() {
        let provider = ClaudeCodeProvider::new();
        let content = r#"{"type":"session","version":3,"id":"abc-123","timestamp":"2026-04-17T04:44:21.996Z","cwd":"/home/user/workspace"}"#;
        assert!(!provider.detect_by_content(content));
    }

    #[test]
    fn test_detect_by_content_empty() {
        let provider = ClaudeCodeProvider::new();
        assert!(!provider.detect_by_content(""));
    }

    // ===== clean_claude_code_user_text tests =====

    #[test]
    fn test_clean_ide_selection() {
        let input = "<ide_selection>The user selected lines 13 to 13 from file.ts:\nTomlConfig\n\nThis may or may not be related to the current task.</ide_selection>\n现在我在config.toml文件中增加local_frontend_res = 1";
        let result = clean_claude_code_user_text(input);
        assert_eq!(
            result,
            "现在我在config.toml文件中增加local_frontend_res = 1"
        );
    }

    #[test]
    fn test_clean_ide_opened_file() {
        let input = "<ide_opened_file>The user opened the file f:\\work_project\\config.toml in the IDE. This may or may not be related to the current task.</ide_opened_file>\nconfig.toml这个文件的内容符合标准格式吗？";
        let result = clean_claude_code_user_text(input);
        assert_eq!(result, "config.toml这个文件的内容符合标准格式吗？");
    }

    #[test]
    fn test_clean_mixed_tags() {
        let input = "<ide_opened_file>opened file</ide_opened_file>\n<ide_selection>selected lines</ide_selection>\n实际的问题";
        let result = clean_claude_code_user_text(input);
        assert_eq!(result, "实际的问题");
    }

    #[test]
    fn test_clean_pure_annotation_block() {
        let input = "<ide_opened_file>opened config.toml</ide_opened_file>";
        let result = clean_claude_code_user_text(input);
        assert_eq!(result, "");
    }

    #[test]
    fn test_clean_plain_text_passthrough() {
        let input = "Hello, Claude";
        let result = clean_claude_code_user_text(input);
        assert_eq!(result, "Hello, Claude");
    }

    #[test]
    fn test_parse_user_message_with_ide_metadata() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"parentUuid":null,"isSidechain":false,"promptId":"test","type":"user","message":{"role":"user","content":"<ide_opened_file>opened config.toml</ide_opened_file>\n检查这个文件"},"uuid":"u1","timestamp":"2026-06-09T10:00:00Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::User);
        assert_eq!(event.content.len(), 1);
        match &event.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "检查这个文件"),
            _ => panic!("Expected Text block"),
        }
    }

    #[test]
    fn test_parse_user_message_with_structured_content_cleaned() {
        // Structured content array with separate annotation block + real message
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"parentUuid":null,"isSidechain":false,"type":"user","message":{"role":"user","content":[{"type":"text","text":"<ide_selection>some code</ide_selection>"},{"type":"text","text":"帮我改这段代码"}]},"uuid":"u2","timestamp":"2026-06-09T10:00:00Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::User);
        // Pure annotation block should be filtered out
        assert_eq!(event.content.len(), 1);
        match &event.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "帮我改这段代码"),
            _ => panic!("Expected Text block"),
        }
    }

    // ===== 非人类 user 事件 / 未知事件过滤 tests =====

    fn parse_err(line: &str) -> ParseError {
        ClaudeCodeProvider::new()
            .parse_event(line)
            .expect_err("event should be skipped")
    }

    #[test]
    fn test_skip_unknown_bookkeeping_events() {
        let provider = ClaudeCodeProvider::new();
        for line in [
            // api-request-blob embeds a full message.content prompt snapshot.
            r#"{"type":"api-request-blob","sessionId":"s1","hash":"abc","message":{"role":"user","content":[{"type":"text","text":"snapshot"},{"type":"text","text":"duplicate"}]}}"#,
            r#"{"type":"api-request","sessionId":"s1","id":"req1"}"#,
            r#"{"type":"api-request-route","provider":"customEndpoint","sessionId":"s1"}"#,
            r#"{"type":"api-request-shape","sessionId":"s1","shape":{}}"#,
            r#"{"type":"queue-operation","operation":"enqueue","sessionId":"s1"}"#,
            r#"{"type":"atis-latch","atis":"","sessionId":"s1"}"#,
            r#"{"type":"tools-used","tools":["Bash"],"sessionId":"s1"}"#,
            r#"{"type":"cost-state","sessionId":"s1"}"#,
        ] {
            assert!(
                matches!(provider.parse_event(line), Err(ParseError::Skipped)),
                "expected skipped for line: {}",
                line
            );
        }
    }

    #[test]
    fn test_parse_meta_skill_body_maps_to_system() {
        let provider = ClaudeCodeProvider::new();
        let line = r##"{"type":"user","isMeta":true,"turnCompanion":true,"message":{"role":"user","content":[{"type":"text","text":"# Workflow authoring reference\n\nLong skill body"}]},"uuid":"m1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"##;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::System);
        match &event.content[0] {
            ContentBlock::Text { text } => {
                assert_eq!(text, "# Workflow authoring reference\n\nLong skill body")
            }
            _ => panic!("Expected Text block"),
        }
    }

    #[test]
    fn test_parse_turn_companion_without_is_meta_maps_to_system() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","turnCompanion":true,"message":{"role":"user","content":[{"type":"text","text":"Expanded skill body"}]},"uuid":"m3","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::System);
    }

    #[test]
    fn test_parse_skill_invocation_metadata_is_skipped() {
        let line = r#"{"type":"user","isMeta":true,"turnCompanion":true,"message":{"role":"user","content":"<command-message>workflow-authoring</command-message>\n<command-name>workflow-authoring</command-name>\n<skill-format>true</skill-format>"},"uuid":"m2","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        assert!(matches!(parse_err(line), ParseError::Skipped));
    }

    #[test]
    fn test_parse_human_user_with_system_reminder_keeps_question() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","origin":{"kind":"human"},"turnOrigin":"human","message":{"role":"user","content":[{"type":"text","text":"<system-reminder>\ncontext only\n</system-reminder>\n真正的问题"}]},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::User);
        assert_eq!(event.content.len(), 1);
        match &event.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "真正的问题"),
            _ => panic!("Expected Text block"),
        }
    }

    #[test]
    fn test_parse_system_reminder_only_is_skipped() {
        let line = r#"{"type":"user","message":{"role":"user","content":"<system-reminder>\n<tools-used-before-summary>Edit</tools-used-before-summary>\n</system-reminder>"},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        assert!(matches!(parse_err(line), ParseError::Skipped));
    }

    #[test]
    fn test_parse_interrupt_marker_maps_to_system() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::System);
        match &event.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "[Request interrupted by user]"),
            _ => panic!("Expected Text block"),
        }
    }

    #[test]
    fn test_parse_sdk_machine_mode_user_prompt_is_preserved() {
        // `claude -p` / SDK-driven prompts can carry turnOrigin "sdk" with no
        // origin object; they are genuine human input and must stay User.
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","entrypoint":"sdk-cli","promptSource":"sdk","turnOrigin":"sdk","message":{"role":"user","content":[{"type":"text","text":"帮我修复这个 bug"}]},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::User);
        match &event.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "帮我修复这个 bug"),
            _ => panic!("Expected Text block"),
        }
    }

    #[test]
    fn test_parse_scheduled_turn_origin_maps_to_system() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","turnOrigin":"scheduled","message":{"role":"user","content":"Scheduled task prompt"},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::System);
    }

    #[test]
    fn test_parse_hook_feedback_maps_to_system() {
        let provider = ClaudeCodeProvider::new();
        for text in [
            "Stop hook feedback:\nDo not commit yet.",
            "SubagentStop hook feedback:\nBlocked.",
            "Caveat: The messages below were generated by the user while running local commands.",
        ] {
            let content = serde_json::json!([{"type": "text", "text": text}]).to_string();
            let line = format!(
                r#"{{"type":"user","message":{{"role":"user","content":{}}},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}}"#,
                content
            );
            let event = provider.parse_event(&line).unwrap();
            assert_eq!(event.event_type, EventType::System, "text: {}", text);
        }
    }

    #[test]
    fn test_parse_user_prompt_submit_hook_is_cleaned_from_user_text() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"<user-prompt-submit-hook>lint failed</user-prompt-submit-hook>\n请继续修复"}]},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::User);
        match &event.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "请继续修复"),
            _ => panic!("Expected Text block"),
        }
    }

    #[test]
    fn test_parse_local_command_events_are_skipped() {
        for line in [
            r#"{"type":"user","message":{"role":"user","content":"<command-name>/model</command-name>\n            <command-message>model</command-message>\n            <command-args>opus</command-args>"},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#,
            r#"{"type":"user","message":{"role":"user","content":"<local-command-stdout>Set model to `opus`</local-command-stdout>"},"uuid":"u2","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#,
            r#"{"type":"user","message":{"role":"user","content":"<local-command-caveat>Caveat: local command</local-command-caveat>"},"isMeta":true,"uuid":"u3","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#,
        ] {
            assert!(
                matches!(parse_err(line), ParseError::Skipped),
                "expected skipped for line: {}",
                line
            );
        }
    }

    #[test]
    fn test_parse_task_notification_is_skipped() {
        let line = r#"{"type":"user","origin":{"kind":"task-notification"},"turnOrigin":"task_notification","promptSource":"system","message":{"role":"user","content":"<task-notification>\n<task-id>abc</task-id>\n</task-notification>"},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        assert!(matches!(parse_err(line), ParseError::Skipped));
    }

    #[test]
    fn test_parse_task_notification_without_tags_maps_to_system() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","origin":{"kind":"task-notification"},"turnOrigin":"task_notification","promptSource":"system","message":{"role":"user","content":"Background task completed."},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::System);
    }

    #[test]
    fn test_parse_compact_summary_maps_to_system() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","isCompactSummary":true,"isVisibleInTranscriptOnly":true,"message":{"role":"user","content":[{"type":"text","text":"This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n<system-reminder>\n<tools-used-before-summary>Edit</tools-used-before-summary>\n</system-reminder>\n\nSummary body"}]},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::System);
        match &event.content[0] {
            ContentBlock::Text { text } => {
                assert!(text.starts_with("This session is being continued"));
                assert!(text.contains("Summary body"));
                assert!(!text.contains("system-reminder"));
            }
            _ => panic!("Expected Text block"),
        }
    }

    #[test]
    fn test_parse_sidechain_user_prompt_maps_to_system() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"[Workflow harness — computed task] do something"},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::System);
    }

    #[test]
    fn test_parse_tool_result_user_event_stays_user() {
        // A tool-result event may have an injected reminder text block; it must
        // remain a User event so showToolResults controls it.
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_001","content":"ok"},{"type":"text","text":"<system-reminder>ctx</system-reminder>"}]},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::User);
        assert_eq!(event.content.len(), 1);
        assert!(matches!(event.content[0], ContentBlock::ToolResult { .. }));
    }

    #[test]
    fn test_clean_skill_format_tag() {
        let input = "<skill-format>true</skill-format>";
        assert_eq!(clean_claude_code_user_text(input), "");
    }

    #[test]
    fn test_clean_system_reminder_keeps_user_text() {
        let input = "<system-reminder>context</system-reminder>\n实际提问";
        assert_eq!(clean_claude_code_user_text(input), "实际提问");
    }

    #[test]
    fn test_clean_local_command_stdout() {
        let input = "<local-command-stdout>Set model to `opus`</local-command-stdout>";
        assert_eq!(clean_claude_code_user_text(input), "");
    }

    #[test]
    fn test_clean_preserves_inline_literal_tag_quote() {
        let input = "为什么聊天里会出现 <system-reminder>标签？\n<system-reminder>\ncontext\n</system-reminder>";
        assert_eq!(
            clean_claude_code_user_text(input),
            "为什么聊天里会出现 <system-reminder>标签？"
        );
    }

    #[test]
    fn test_clean_line_started_block_with_inline_suffix() {
        let input = "<ide_selection>selected code</ide_selection>实际的问题";
        assert_eq!(clean_claude_code_user_text(input), "实际的问题");
    }

    #[test]
    fn test_clean_nested_metadata_blocks() {
        let input = "<system-reminder>outer <system-reminder>inner</system-reminder> tail</system-reminder>\n实际问题";
        assert_eq!(clean_claude_code_user_text(input), "实际问题");
    }

    #[test]
    fn test_clean_unclosed_metadata_block_at_start() {
        let input = "<local-command-stdout>Set model to `opus`";
        assert_eq!(clean_claude_code_user_text(input), "");
    }

    #[test]
    fn test_clean_extra_metadata_tags() {
        let input = concat!(
            "<bash-input>git status</bash-input>\n",
            "<bash-stdout>On branch dev</bash-stdout>\n",
            "<bash-exit-code>0</bash-exit-code>\n",
            "<terminal name=\"pwsh\">PS></terminal>\n",
            "<browser_instruction>ignore</browser_instruction>\n",
            "<agent-message>hi</agent-message>\n",
            "<teammate-message teammate_id=\"t1\">do it</teammate-message>\n",
            "真正的问题",
        );
        assert_eq!(clean_claude_code_user_text(input), "真正的问题");
    }

    #[test]
    fn test_parse_extra_metadata_events_are_skipped() {
        let provider = ClaudeCodeProvider::new();
        for content in [
            "<bash-input>ls</bash-input>\n<bash-stdout>a</bash-stdout>\n<bash-exit-code>0</bash-exit-code>",
            "<terminal name=\"pwsh\">PS></terminal>",
            "<browser_instruction>ignore</browser_instruction>",
            "<agent-message>hi</agent-message>",
            "<teammate-message teammate_id=\"t1\">do it</teammate-message>",
        ] {
            let content_json = serde_json::json!([{"type": "text", "text": content}]).to_string();
            let line = format!(
                r#"{{"type":"user","message":{{"role":"user","content":{}}},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}}"#,
                content_json
            );
            assert!(
                matches!(provider.parse_event(&line), Err(ParseError::Skipped)),
                "expected skipped for content: {}",
                content
            );
        }
    }

    #[test]
    fn test_parse_metadata_prefixed_interrupt_maps_to_system() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","message":{"role":"user","content":"<system-reminder>\nctx\n</system-reminder>\n[Request interrupted by user]" },"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::System);
        match &event.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "[Request interrupted by user]"),
            _ => panic!("Expected Text block"),
        }
    }

    #[test]
    fn test_parse_tool_call_synthetic_notice_maps_to_system() {
        let provider = ClaudeCodeProvider::new();
        let line = r#"{"type":"user","message":{"role":"user","content":"[Tool call did not complete: the turn was ended to deliver the message that follows.]"},"uuid":"u1","timestamp":"2026-12-28T11:24:20Z","sessionId":"s1"}"#;
        let event = provider.parse_event(line).unwrap();
        assert_eq!(event.event_type, EventType::System);
    }
}
