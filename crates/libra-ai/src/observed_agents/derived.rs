//! Back-derive [`ToolCallRecord`] entries from a captured agent
//! session's `normalized_events` stream.
//!
//! Phase 4.3 (entire.md §14.4 item 3). The hook runtime appends a
//! projection-friendly summary of each lifecycle event onto
//! `SessionState.metadata["normalized_events"]`. The actual
//! normalized event schema (see `hooks::runtime::append_normalized_event`)
//! is:
//!
//! ```json
//! {
//!   "provider": "claude",
//!   "provider_session_id": "provider-session",
//!   "kind": "tool_use",         // LifecycleEventKind::ToolUse
//!   "timestamp": "2026-05-05T10:00:00+00:00",
//!   "prompt": null,
//!   "tool_name": "Read",
//!   "tool_input": {"path": "README.md"},
//!   "tool_response": {"content": "..."},
//!   "assistant_message": null,
//!   "turn_id": "turn-1",
//!   "tool_use_id": "tool-1",
//!   "has_model": false,
//!   "has_tool_input": true,
//!   "has_tool_response": true
//! }
//! ```
//!
//! There is no `pre_tool_use` / `post_tool_use` distinction at the
//! lifecycle layer — those are HookEvent envelope kinds upstream.
//! Each lifecycle `tool_use` event represents one envelope, and the
//! `has_tool_input` / `has_tool_response` flags encode whether the
//! envelope was the pre or post side. We turn each `tool_use` event
//! into one [`ToolCallRecord`].
//!
//! Mapping rules:
//! - `kind == "tool_use"` qualifies; everything else is skipped.
//! - `action`:
//!   - `"call"` when both `has_tool_input` and `has_tool_response`
//!     are true (a complete envelope captured both sides).
//!   - `"invoke_only"` when only `has_tool_input` is true.
//!   - `"observe_only"` when only `has_tool_response` is true.
//!   - `"unspecified"` when neither flag is true (rare — would happen
//!     if a future provider emits a tool_use event with no payload).
//! - `success` here means "the response side of the envelope was
//!   observed" — NOT "the tool call returned without error". The
//!   captured normalized stream does not preserve the response
//!   payload, so we cannot inspect the actual success/error code; v2
//!   adapters can re-parse the per-agent transcript for that. We set
//!   it to `true` only when `has_tool_response` is true, on the
//!   conservative grounds that a tool whose response was never
//!   captured cannot be considered successful.
//! - `paths_read` / `paths_written` / `arguments_json` / `summary` /
//!   `diffs` are left empty: the normalized stream stores
//!   `tool_name` plus boolean flags, not the raw envelope.
//!
//! Per-envelope vs per-logical-call:
//! - Both `PreToolUse` and `PostToolUse` Claude/Gemini hook
//!   envelopes map to `LifecycleEventKind::ToolUse` (see
//!   `hooks::providers::claude::parser::map_kind`). Since DR-00
//!   (plan-20260713) `CLAUDE_HOOK_FORWARD_MAP` in `claude/settings.rs`
//!   registers **both** `PreToolUse` and `PostToolUse`. Note that the
//!   installed Claude hooks capture via the AgentTraces path
//!   (`agent_session` liveness only — they do NOT populate this
//!   normalized `tool_use` stream or `tool_use_count`); this derived
//!   builder is exercised by the AiIntent/derived consumers, where a
//!   pre/post pair yields one record per envelope (see below).
//! - The schema does NOT carry a `tool_use_id`, so if a future
//!   provider DOES register both pre- and post-hooks, this function
//!   would emit two records per call. That outcome is documented in
//!   the trace as `invoke_only` (pre) followed by `observe_only`
//!   (post), preserving the audit trail. Pairing requires either a
//!   correlation id or a heuristic match — both are deferred to v2
//!   when adapter contracts harden.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
};

use serde_json::Value;

use super::{
    adapter::AgentKind,
    builtin::{
        hermes::{HermesNormalizeStatus, HermesReadLimits, HermesScope, normalize_hermes_jsonl},
        pi::{PiNormalizeLimits, normalize_pi_turns},
    },
    coverage::{
        CanonValue, Completeness, NormalizedTurn, SemanticRecord, normalize_claude_transcript,
        normalize_codex_reasoning_rollout, normalize_codex_rollout, normalize_opencode_export,
        parse_canon_value,
    },
};
use crate::internal::ai::{session::SessionState, tool_call_record::ToolCallRecord};

/// Walk `session.metadata["normalized_events"]` and return one
/// [`ToolCallRecord`] per `tool_use` lifecycle event. Returns an empty
/// vec when the session has no normalized events or none are
/// tool-use events.
pub fn derive_tool_call_records(session: &SessionState) -> Vec<ToolCallRecord> {
    let Some(Value::Array(events)) = session.metadata.get("normalized_events") else {
        return Vec::new();
    };

    let mut out: Vec<ToolCallRecord> = Vec::new();
    for event in events {
        let Some(kind) = event.get("kind").and_then(Value::as_str) else {
            continue;
        };
        if kind != "tool_use" {
            continue;
        }
        let tool_name = event
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let has_input = event
            .get("has_tool_input")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_response = event
            .get("has_tool_response")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let action = match (has_input, has_response) {
            (true, true) => "call",
            (true, false) => "invoke_only",
            (false, true) => "observe_only",
            (false, false) => "unspecified",
        };
        out.push(ToolCallRecord {
            tool_name,
            action: action.to_string(),
            arguments_json: None,
            paths_read: Vec::new(),
            paths_written: Vec::new(),
            success: has_response,
            summary: None,
            diffs: Vec::new(),
        });
    }
    out
}

fn canon_to_serde_value(value: &CanonValue) -> Value {
    match value {
        CanonValue::Null => Value::Null,
        CanonValue::Bool(b) => Value::Bool(*b),
        CanonValue::Int(i) => Value::Number((*i).into()),
        CanonValue::Float(bits) => {
            serde_json::Number::from_f64(f64::from_bits(*bits)).map_or(Value::Null, Value::Number)
        }
        CanonValue::Str(s) => Value::String(s.clone()),
        CanonValue::Array(items) => Value::Array(items.iter().map(canon_to_serde_value).collect()),
        CanonValue::Object(map) => {
            let mut obj = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                obj.insert(k.clone(), canon_to_serde_value(v));
            }
            Value::Object(obj)
        }
    }
}

fn extract_candidate_paths(input: &CanonValue) -> Vec<String> {
    let CanonValue::Object(map) = input else {
        return Vec::new();
    };
    const PATH_KEYS: &[&str] = &[
        "file_path",
        "filePath",
        "path",
        "target_file",
        "target_path",
        "target",
        "file",
        "filename",
        "directory",
        "dir_path",
        "dirPath",
        "TargetFile",
        "AbsolutePath",
    ];
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for key in PATH_KEYS {
        if let Some(CanonValue::Str(s)) = map.get(*key)
            && !s.is_empty()
            && seen.insert(s.clone())
        {
            out.push(s.clone());
        }
    }
    for key in ["paths", "files"] {
        if let Some(CanonValue::Array(items)) = map.get(key) {
            for item in items {
                if let CanonValue::Str(s) = item
                    && !s.is_empty()
                    && seen.insert(s.clone())
                {
                    out.push(s.clone());
                }
            }
        }
    }
    out
}

fn classify_tool_paths(tool_name: &str, input: &CanonValue) -> (Vec<String>, Vec<String>) {
    let paths = extract_candidate_paths(input);
    if paths.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let lower = tool_name.to_ascii_lowercase();
    let is_write = matches!(
        lower.as_str(),
        "write"
            | "write_file"
            | "edit"
            | "edit_file"
            | "multiedit"
            | "multi_edit"
            | "apply_patch"
            | "patch"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "write_to_file"
            | "create_file"
            | "delete_file"
            | "remove_file"
            | "notebookedit"
            | "notebook_edit"
    );
    if is_write {
        return (Vec::new(), paths);
    }
    let is_read = matches!(
        lower.as_str(),
        "read"
            | "read_file"
            | "view"
            | "view_file"
            | "view_file_outline"
            | "view_code_item"
            | "cat"
            | "glob"
            | "grep"
            | "grep_search"
            | "search"
            | "find_by_name"
            | "list_dir"
            | "ls"
            | "list_files"
    );
    if is_read {
        return (paths, Vec::new());
    }
    (Vec::new(), Vec::new())
}

fn summarize_tool_result(content: &str) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    const MAX_SUMMARY_CHARS: usize = 240;
    let first_line = trimmed.lines().next().unwrap_or(trimmed).trim();
    let source = if first_line.is_empty() {
        trimmed
    } else {
        first_line
    };
    let mut out = String::new();
    for (idx, ch) in source.chars().enumerate() {
        if idx >= MAX_SUMMARY_CHARS {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    Some(out)
}

/// Derive [`ToolCallRecord`] entries by pairing `SemanticRecord::ToolCall` and
/// `SemanticRecord::ToolResult` across normalized turns from a captured session.
pub fn derive_tool_call_records_from_turns(turns: &[NormalizedTurn]) -> Vec<ToolCallRecord> {
    let mut records: Vec<ToolCallRecord> = Vec::new();
    let mut pending_by_id: HashMap<String, VecDeque<usize>> = HashMap::new();
    let mut pending_unkeyed: VecDeque<usize> = VecDeque::new();
    let mut paired: HashSet<usize> = HashSet::new();

    for turn in turns {
        for record in &turn.records {
            match record {
                SemanticRecord::ToolCall {
                    call_id,
                    input,
                    name,
                } => {
                    let (paths_read, paths_written) = classify_tool_paths(name, input);
                    let arguments_json = match input {
                        CanonValue::Null => None,
                        other => Some(canon_to_serde_value(other)),
                    };
                    let idx = records.len();
                    records.push(ToolCallRecord {
                        tool_name: name.clone(),
                        action: "invoke_only".to_string(),
                        arguments_json,
                        paths_read,
                        paths_written,
                        success: false,
                        summary: None,
                        diffs: Vec::new(),
                    });
                    if let Some(id) = call_id.as_deref().filter(|id| !id.is_empty()) {
                        pending_by_id
                            .entry(id.to_string())
                            .or_default()
                            .push_back(idx);
                    }
                    pending_unkeyed.push_back(idx);
                }
                SemanticRecord::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => {
                    let matched_idx = call_id
                        .as_deref()
                        .filter(|id| !id.is_empty())
                        .and_then(|id| {
                            pending_by_id.get_mut(id).and_then(|q| {
                                while let Some(idx) = q.pop_front() {
                                    if !paired.contains(&idx) {
                                        return Some(idx);
                                    }
                                }
                                None
                            })
                        })
                        .or_else(|| {
                            if call_id.is_some() {
                                None
                            } else {
                                while let Some(idx) = pending_unkeyed.pop_front() {
                                    if !paired.contains(&idx) {
                                        return Some(idx);
                                    }
                                }
                                None
                            }
                        });
                    if let Some(idx) = matched_idx {
                        paired.insert(idx);
                        if let Some(rec) = records.get_mut(idx) {
                            rec.action = "call".to_string();
                            rec.success = !*is_error;
                            rec.summary = summarize_tool_result(content);
                        }
                    } else {
                        records.push(ToolCallRecord {
                            tool_name: String::new(),
                            action: "observe_only".to_string(),
                            arguments_json: None,
                            paths_read: Vec::new(),
                            paths_written: Vec::new(),
                            success: !*is_error,
                            summary: summarize_tool_result(content),
                            diffs: Vec::new(),
                        });
                    }
                }
                SemanticRecord::User { .. }
                | SemanticRecord::Assistant { .. }
                | SemanticRecord::Reasoning { .. } => {}
            }
        }
    }
    records
}

fn parse_safe_turn_projection_line(line: &[u8]) -> Option<NormalizedTurn> {
    let value = parse_canon_value(line).ok()?;
    let CanonValue::Object(map) = value else {
        return None;
    };
    if !map.contains_key("schema_version") || !map.contains_key("agent_kind") {
        return None;
    }
    let logical_turn_key = map.get("logical_turn_key")?.as_str()?.to_string();
    let ordinal = match map.get("ordinal") {
        Some(CanonValue::Int(n)) if *n >= 0 => *n as usize,
        _ => return None,
    };
    let completeness = match map.get("completeness").and_then(CanonValue::as_str) {
        Some("incomplete") => Completeness::Incomplete,
        _ => Completeness::Complete,
    };
    let CanonValue::Array(items) = map.get("records")? else {
        return None;
    };
    let mut records = Vec::new();
    for item in items {
        let Some(kind) = item.get("type").and_then(CanonValue::as_str) else {
            continue;
        };
        match kind {
            "tool_call" => {
                let name = item
                    .get("name")
                    .and_then(CanonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                let call_id = item
                    .get("call_id")
                    .and_then(CanonValue::as_str)
                    .map(str::to_string);
                let input = item.get("input").cloned().unwrap_or(CanonValue::Null);
                records.push(SemanticRecord::ToolCall {
                    call_id,
                    input,
                    name,
                });
            }
            "tool_result" | "tool_error" => {
                let call_id = item
                    .get("call_id")
                    .and_then(CanonValue::as_str)
                    .map(str::to_string);
                let content = item
                    .get("content")
                    .and_then(CanonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                records.push(SemanticRecord::ToolResult {
                    call_id,
                    content,
                    is_error: kind == "tool_error",
                });
            }
            _ => {}
        }
    }
    Some(NormalizedTurn {
        logical_turn_key,
        ordinal,
        completeness,
        started_at: None,
        ended_at: None,
        records,
    })
}

/// Returns `true` when `bytes` begins with a `safe_turn_projection` JSON line
/// (emitted for imported session checkpoints).
pub fn is_safe_turn_projection_transcript(bytes: &[u8]) -> bool {
    bytes
        .split(|b| *b == b'\n')
        .find(|line| !line.iter().all(u8::is_ascii_whitespace))
        .and_then(parse_safe_turn_projection_line)
        .is_some()
}

/// Normalize a checkpoint transcript slice (either `safe_turn_projection` lines
/// or a redacted provider-native transcript) into [`NormalizedTurn`]s.
pub fn normalize_checkpoint_transcript_turns(
    kind: AgentKind,
    provider_session_id: &str,
    working_dir: &str,
    bytes: &[u8],
) -> Vec<NormalizedTurn> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Vec::new();
    }
    let mut projection_turns = Vec::new();
    let mut saw_projection = false;
    for line in bytes.split(|b| *b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if let Some(turn) = parse_safe_turn_projection_line(line) {
            saw_projection = true;
            projection_turns.push(turn);
        } else if !saw_projection {
            break;
        }
    }
    if saw_projection {
        return projection_turns;
    }
    match kind {
        AgentKind::ClaudeCode => normalize_claude_transcript(bytes),
        AgentKind::Codex => normalize_codex_reasoning_rollout(bytes)
            .map(|(turns, _)| turns)
            .unwrap_or_else(|| normalize_codex_rollout(bytes)),
        AgentKind::OpenCode => normalize_opencode_export(bytes),
        AgentKind::Pi => {
            normalize_pi_turns(bytes, PiNormalizeLimits::default()).unwrap_or_default()
        }
        AgentKind::Hermes => {
            let scope = HermesScope {
                session_id: provider_session_id.to_string(),
                profile: "default".to_string(),
                repo_root: PathBuf::from(working_dir),
            };
            match normalize_hermes_jsonl(bytes, &scope, &HermesReadLimits::default()) {
                HermesNormalizeStatus::Ready(normalized) => normalized.turns,
                HermesNormalizeStatus::Unavailable => Vec::new(),
            }
        }
        AgentKind::Grok
        | AgentKind::Gemini
        | AgentKind::Cursor
        | AgentKind::Copilot
        | AgentKind::FactoryAi => Vec::new(),
    }
}

/// Derive [`ToolCallRecord`] entries from stored checkpoint transcript bytes for
/// any supported provider or `safe_turn_projection` payload.
pub fn derive_tool_call_records_from_transcript(
    kind: AgentKind,
    provider_session_id: &str,
    working_dir: &str,
    bytes: &[u8],
) -> Vec<ToolCallRecord> {
    let turns =
        normalize_checkpoint_transcript_turns(kind, provider_session_id, working_dir, bytes);
    derive_tool_call_records_from_turns(&turns)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fixture_session(events: Vec<Value>) -> SessionState {
        let mut session = SessionState::new("/tmp/fixture");
        session
            .metadata
            .insert("normalized_events".to_string(), Value::Array(events));
        session
    }

    #[test]
    fn returns_empty_when_no_normalized_events_present() {
        let session = SessionState::new("/tmp/fixture");
        assert!(derive_tool_call_records(&session).is_empty());
    }

    #[test]
    fn returns_empty_when_normalized_events_has_no_tool_use_kinds() {
        let session = fixture_session(vec![
            json!({"kind": "session_start", "timestamp": "2026-05-05T10:00:00Z"}),
            json!({"kind": "turn_start", "timestamp": "2026-05-05T10:01:00Z"}),
        ]);
        assert!(derive_tool_call_records(&session).is_empty());
    }

    /// The full envelope (input + response captured) — typical Claude
    /// PostToolUse hook envelope. action="call", success=true.
    #[test]
    fn full_envelope_maps_to_call_with_success() {
        let session = fixture_session(vec![json!({
            "provider": "claude",
            "kind": "tool_use",
            "timestamp": "2026-05-05T10:00:00Z",
            "prompt": null,
            "tool_name": "Read",
            "assistant_message": null,
            "has_model": false,
            "has_tool_input": true,
            "has_tool_response": true,
        })]);
        let records = derive_tool_call_records(&session);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tool_name, "Read");
        assert_eq!(records[0].action, "call");
        assert!(records[0].success);
    }

    /// Pre-only envelope: invoke_only, success=false. The agent
    /// started the tool call but the post-envelope never landed
    /// (hook dropout / agent crash).
    #[test]
    fn input_only_envelope_marks_invoke_only_and_unsuccessful() {
        let session = fixture_session(vec![json!({
            "kind": "tool_use",
            "tool_name": "Bash",
            "timestamp": "2026-05-05T10:00:00Z",
            "has_tool_input": true,
            "has_tool_response": false,
        })]);
        let records = derive_tool_call_records(&session);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tool_name, "Bash");
        assert_eq!(records[0].action, "invoke_only");
        assert!(!records[0].success);
    }

    /// Post-only envelope: observe_only, success=true. Pre-envelope
    /// dropped but the response landed.
    #[test]
    fn response_only_envelope_marks_observe_only_and_succeeds() {
        let session = fixture_session(vec![json!({
            "kind": "tool_use",
            "tool_name": "Edit",
            "timestamp": "2026-05-05T10:00:00Z",
            "has_tool_input": false,
            "has_tool_response": true,
        })]);
        let records = derive_tool_call_records(&session);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tool_name, "Edit");
        assert_eq!(records[0].action, "observe_only");
        assert!(records[0].success);
    }

    /// Defensive case: tool_use event with neither flag set. We still
    /// emit a record (so the audit trail is honest) marked
    /// `unspecified` and unsuccessful.
    #[test]
    fn no_flags_envelope_marks_unspecified() {
        let session = fixture_session(vec![json!({
            "kind": "tool_use",
            "tool_name": "Mystery",
            "timestamp": "2026-05-05T10:00:00Z",
        })]);
        let records = derive_tool_call_records(&session);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tool_name, "Mystery");
        assert_eq!(records[0].action, "unspecified");
        assert!(!records[0].success);
    }

    /// One record per event, in event order.
    #[test]
    fn order_is_event_order_with_one_record_per_tool_use() {
        let session = fixture_session(vec![
            json!({
                "kind": "tool_use",
                "tool_name": "First",
                "has_tool_input": true,
                "has_tool_response": true,
            }),
            json!({"kind": "session_start"}),
            json!({
                "kind": "tool_use",
                "tool_name": "Second",
                "has_tool_input": true,
                "has_tool_response": false,
            }),
        ]);
        let records = derive_tool_call_records(&session);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].tool_name, "First");
        assert_eq!(records[0].action, "call");
        assert_eq!(records[1].tool_name, "Second");
        assert_eq!(records[1].action, "invoke_only");
    }

    /// When both `PreToolUse` and `PostToolUse` envelopes reach this
    /// builder — since DR-00, `claude/settings.rs::CLAUDE_HOOK_FORWARD_MAP`
    /// registers both (installed Claude capture uses the AgentTraces path,
    /// so this normalized stream is the AiIntent/derived consumer) — the
    /// runtime emits two `tool_use` normalized events for one logical
    /// call: one with `has_tool_input=true` and one with
    /// `has_tool_response=true`. This test pins the documented
    /// per-envelope behavior so a regression to silent merging or
    /// silent dropping fails loudly. v2 is expected to introduce
    /// pairing once adapter contracts carry a correlation id.
    #[test]
    fn pre_then_post_envelopes_emit_two_records_documenting_v1_limitation() {
        let session = fixture_session(vec![
            json!({
                "kind": "tool_use",
                "tool_name": "Bash",
                "has_tool_input": true,
                "has_tool_response": false,
            }),
            json!({
                "kind": "tool_use",
                "tool_name": "Bash",
                "has_tool_input": false,
                "has_tool_response": true,
            }),
        ]);
        let records = derive_tool_call_records(&session);
        assert_eq!(records.len(), 2, "v1 emits one record per envelope");
        assert_eq!(records[0].action, "invoke_only");
        assert!(!records[0].success);
        assert_eq!(records[1].action, "observe_only");
        assert!(records[1].success);
    }

    /// True end-to-end: drives the actual `runtime::append_normalized_event`
    /// writer (the same function the live hook ingestion path uses)
    /// and then asserts the derivation reads it correctly. If the
    /// runtime schema changes — a key is added, removed, renamed, or
    /// retyped — and the derivation isn't updated in lockstep, this
    /// test fails loudly. There is no parallel JSON fixture to drift.
    #[test]
    fn integration_with_hook_runtime_normalized_event_schema() {
        use chrono::Utc;

        use crate::internal::ai::hooks::{
            lifecycle::{LifecycleEvent, LifecycleEventKind},
            runtime::append_normalized_event,
        };

        let event = LifecycleEvent {
            kind: LifecycleEventKind::ToolUse,
            session_id: "sess-1".to_string(),
            session_ref: None,
            prompt: None,
            model: None,
            source: None,
            tool_name: Some("Bash".to_string()),
            tool_input: Some(json!({"cmd": "ls"})),
            tool_response: Some(json!({"out": "ok"})),
            assistant_message: None,
            timestamp: Utc::now(),
        };
        let mut session = SessionState::new("/tmp/fixture");
        append_normalized_event(&mut session, &event, "claude");

        let records = derive_tool_call_records(&session);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tool_name, "Bash");
        assert_eq!(records[0].action, "call");
        assert!(records[0].success);
    }

    #[test]
    fn derive_from_turns_pairs_call_ids_and_classifies_paths() {
        use std::collections::BTreeMap;

        let mut read_input = BTreeMap::new();
        read_input.insert(
            "file_path".to_string(),
            CanonValue::Str("src/main.rs".to_string()),
        );
        let mut edit_input = BTreeMap::new();
        edit_input.insert(
            "path".to_string(),
            CanonValue::Str("src/lib.rs".to_string()),
        );
        edit_input.insert("new_string".to_string(), CanonValue::Str("ok".to_string()));

        let turns = vec![
            NormalizedTurn {
                logical_turn_key: "turn-1".to_string(),
                ordinal: 0,
                completeness: Completeness::Complete,
                started_at: None,
                ended_at: None,
                records: vec![
                    SemanticRecord::ToolCall {
                        call_id: Some("call_read".to_string()),
                        name: "Read".to_string(),
                        input: CanonValue::Object(read_input),
                    },
                    SemanticRecord::ToolCall {
                        call_id: Some("call_edit".to_string()),
                        name: "Edit".to_string(),
                        input: CanonValue::Object(edit_input),
                    },
                    // Intentionally out-of-order results matched by call_id.
                    SemanticRecord::ToolResult {
                        call_id: Some("call_edit".to_string()),
                        content: "edit failed: permission denied".to_string(),
                        is_error: true,
                    },
                    SemanticRecord::ToolResult {
                        call_id: Some("call_read".to_string()),
                        content: "fn main() {}\nline2".to_string(),
                        is_error: false,
                    },
                ],
            },
            NormalizedTurn {
                logical_turn_key: "turn-2".to_string(),
                ordinal: 1,
                completeness: Completeness::Incomplete,
                started_at: None,
                ended_at: None,
                records: vec![
                    SemanticRecord::ToolCall {
                        call_id: Some("call_pending".to_string()),
                        name: "Bash".to_string(),
                        input: CanonValue::Null,
                    },
                    SemanticRecord::ToolResult {
                        call_id: Some("call_orphan".to_string()),
                        content: "orphan output".to_string(),
                        is_error: false,
                    },
                ],
            },
        ];

        let records = derive_tool_call_records_from_turns(&turns);
        assert_eq!(records.len(), 4);

        assert_eq!(records[0].tool_name, "Read");
        assert_eq!(records[0].action, "call");
        assert!(records[0].success);
        assert_eq!(records[0].paths_read, vec!["src/main.rs"]);
        assert!(records[0].paths_written.is_empty());
        assert_eq!(records[0].summary.as_deref(), Some("fn main() {}"));

        assert_eq!(records[1].tool_name, "Edit");
        assert_eq!(records[1].action, "call");
        assert!(!records[1].success);
        assert!(records[1].paths_read.is_empty());
        assert_eq!(records[1].paths_written, vec!["src/lib.rs"]);
        assert_eq!(
            records[1].summary.as_deref(),
            Some("edit failed: permission denied")
        );

        assert_eq!(records[2].tool_name, "Bash");
        assert_eq!(records[2].action, "invoke_only");
        assert!(!records[2].success);
        assert!(records[2].arguments_json.is_none());

        assert_eq!(records[3].tool_name, "");
        assert_eq!(records[3].action, "observe_only");
        assert!(records[3].success);
        assert_eq!(records[3].summary.as_deref(), Some("orphan output"));
    }

    #[test]
    fn normalize_checkpoint_transcript_handles_safe_turn_projection_lines() {
        let projection = concat!(
            r#"{"schema_version":1,"agent_kind":"opencode","session_id":"ses_1","logical_turn_key":"turn:0","ordinal":0,"completeness":"complete","records":[{"type":"user","content":"read readme"},{"type":"tool_call","call_id":"c1","name":"read","input":{"filePath":"README.md"}},{"type":"tool_result","call_id":"c1","content":"hello world","is_error":false}]}"#,
            "\n",
            r#"{"schema_version":1,"agent_kind":"opencode","session_id":"ses_1","logical_turn_key":"turn:1","ordinal":1,"completeness":"incomplete","records":[{"type":"tool_call","call_id":"c2","name":"write_file","input":{"file_path":"out.txt"}}]}"#,
            "\n",
        );

        assert!(is_safe_turn_projection_transcript(projection.as_bytes()));
        assert!(!is_safe_turn_projection_transcript(
            b"{\"type\":\"user\"}\n"
        ));

        let turns = normalize_checkpoint_transcript_turns(
            AgentKind::OpenCode,
            "ses_1",
            "/tmp/repo",
            projection.as_bytes(),
        );
        assert_eq!(turns.len(), 2);
        let records = derive_tool_call_records_from_turns(&turns);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].tool_name, "read");
        assert_eq!(records[0].action, "call");
        assert!(records[0].success);
        assert_eq!(records[0].summary.as_deref(), Some("hello world"));
        assert_eq!(records[1].tool_name, "write_file");
        assert_eq!(records[1].action, "invoke_only");
        assert_eq!(records[1].paths_written, vec!["out.txt"]);
    }
}
