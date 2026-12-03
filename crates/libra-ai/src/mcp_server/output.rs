//! Tool-result envelope (plan-20261019 MC-16, GC-MC-03).
//!
//! `structuredContent` is scrubbed, serialized, passed through
//! `review::redact_untrusted`, parsed again, and scrubbed once more.
//! Scrubbing first keeps a JSON `\u` escape from gluing to a following secret.
//! `content[0].text` is rebuilt from that scrubbed value so it cannot keep a
//! pre-scrub encoding.
//! A failure becomes tool error `LBR-AGENT-034`. The original bytes are never
//! returned.

use serde_json::Value;

use super::protocol;

/// Redact a JSON-RPC response when its `result` is a tool result.
///
/// Handshake and `ping` results have no `structuredContent` and are unchanged.
/// A tool result's text copy is rebuilt from the scrubbed `structuredContent`.
pub fn finalize_tool_result(message: Value) -> Value {
    let Some(result) = message.get("result").cloned() else {
        return message;
    };
    if result.get("structuredContent").is_none() {
        return message;
    }
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let mut finished = match redact_tool_result(&result) {
        Ok(clean) => {
            let mut message = message;
            let Some(object) = message.as_object_mut() else {
                return protocol::jsonrpc_result(
                    id,
                    protocol::tool_error_result(
                        "LBR-AGENT-034",
                        "tool result could not be replaced; the original result was discarded",
                        false,
                    ),
                );
            };
            object.insert("result".to_string(), clean);
            message
        }
        Err(reason) => {
            return protocol::jsonrpc_result(
                id,
                protocol::tool_error_result("LBR-AGENT-034", &reason, false),
            );
        }
    };
    if response_exceeds_limit(&finished) && !truncate_diff_patches_to_fit(&mut finished) {
        return protocol::jsonrpc_result(
            id,
            protocol::tool_error_result("LBR-AGENT-028", "MCP tool result exceeds 256 KiB", false),
        );
    }
    finished
}

/// Full JSON-RPC responses larger than 256 KiB are refused. The measurement
/// includes both `structuredContent` and the rebuilt `content[0].text`.
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// Read tools stop after 30 seconds. The caller returns `LBR-AGENT-036`.
pub const READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

pub enum ReadStop {
    Deadline,
    Stopped,
}

/// Run `work` on another thread and stop waiting at [`READ_DEADLINE`].
///
/// The worker is not cancelled. The caller must not return its output.
pub fn with_read_deadline<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ReadStop> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(work());
    });
    match receiver.recv_timeout(READ_DEADLINE) {
        Ok(value) => Ok(value),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(ReadStop::Deadline),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(ReadStop::Stopped),
    }
}

fn response_exceeds_limit(message: &Value) -> bool {
    match serde_json::to_vec(message) {
        Ok(bytes) => bytes.len() > MAX_RESPONSE_BYTES,
        Err(_) => true,
    }
}

/// If `message` is a diff tool result (`structuredContent` carries a `truncated`
/// boolean and a `files` array), omit file patches from the back until the full
/// serialized JSON-RPC response fits within [`MAX_RESPONSE_BYTES`], marking
/// `truncated = true` and rebuilding `content[0].text` (GC-MC-03 / MC-05).
///
/// Returns `true` when the truncated response fits within the cap, or `false`
/// if the result is not truncatable or still exceeds the cap after omitting all
/// patches (in which case the caller falls back to `LBR-AGENT-028`).
fn truncate_diff_patches_to_fit(message: &mut Value) -> bool {
    let is_truncatable_diff = message
        .get("result")
        .and_then(|r| r.get("structuredContent"))
        .and_then(Value::as_object)
        .is_some_and(|sc| {
            sc.get("truncated").is_some_and(Value::is_boolean)
                && sc.get("files").is_some_and(Value::is_array)
        });
    if !is_truncatable_diff {
        return false;
    }

    let file_count = message["result"]["structuredContent"]["files"]
        .as_array()
        .map_or(0, Vec::len);

    for idx in (0..file_count).rev() {
        let had_patch = message["result"]["structuredContent"]["files"][idx]
            .get("patch")
            .is_some_and(Value::is_string);
        if !had_patch {
            continue;
        }
        if let Some(entry) = message["result"]["structuredContent"]["files"][idx].as_object_mut() {
            entry.insert("patch".to_string(), Value::Null);
            entry.insert("patch_omitted".to_string(), Value::Bool(true));
            entry.insert(
                "omitted_reason".to_string(),
                Value::String("budget".to_string()),
            );
        }
        if let Some(sc) = message["result"]["structuredContent"].as_object_mut() {
            sc.insert("truncated".to_string(), Value::Bool(true));
        }
        let Ok(text) = serde_json::to_string(&message["result"]["structuredContent"]) else {
            return false;
        };
        if let Some(result_obj) = message["result"].as_object_mut() {
            result_obj.insert(
                "content".to_string(),
                serde_json::json!([{ "type": "text", "text": text }]),
            );
        }
        if !response_exceeds_limit(message) {
            return true;
        }
    }

    !response_exceeds_limit(message)
}

fn redact_tool_result(result: &Value) -> Result<Value, String> {
    let Some(structured) = result.get("structuredContent") else {
        return Err(
            "tool result is missing structuredContent; the original result was discarded"
                .to_string(),
        );
    };
    // JSON would encode ESC as `\u001b`. That trailing `b` glues to a following
    // token and the redactor's word boundary misses it. Scrub first.
    let scrubbed = scrub_json(structured.clone());
    let bytes = serde_json::to_vec(&scrubbed).map_err(|_| {
        "tool result could not be serialized for redaction; the original result was discarded"
            .to_string()
    })?;
    let (redacted, _) = crate::internal::ai::review::redact_untrusted(&bytes);
    let parsed: Value = serde_json::from_str(&redacted).map_err(|_| {
        "tool result redaction did not produce JSON; the original result was discarded".to_string()
    })?;
    let clean = scrub_json(parsed);
    let text = serde_json::to_string(&clean).map_err(|_| {
        "tool result could not be serialized after redaction; the original result was discarded"
            .to_string()
    })?;
    let mut rebuilt = result.clone();
    let Some(object) = rebuilt.as_object_mut() else {
        return Err(
            "tool result was not a JSON object; the original result was discarded".to_string(),
        );
    };
    object.insert("structuredContent".to_string(), clean);
    object.insert(
        "content".to_string(),
        serde_json::json!([{ "type": "text", "text": text }]),
    );
    Ok(rebuilt)
}

fn scrub_json(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(crate::internal::ai::review::scrub_controls(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(scrub_json).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| {
                    (
                        crate::internal::ai::review::scrub_controls(&key),
                        scrub_json(item),
                    )
                })
                .collect(),
        ),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn text_copy_is_rebuilt_from_scrubbed_structured_content() {
        let secret = format!("{}_{}", "ghp", "abcdefghijklmnopqrstuvwxyz0123456789");
        let structured = json!({"text": format!("a\u{001b}{secret}")});
        let message =
            protocol::jsonrpc_result(json!(2), protocol::tool_success_result(&structured));
        let clean = finalize_tool_result(message);
        let result = &clean["result"];
        let text = result["content"][0]["text"].as_str().expect("content text");
        let decoded: Value = serde_json::from_str(text).expect("text is json");
        assert_eq!(&decoded, &result["structuredContent"]);
        let rendered = serde_json::to_string(&clean).expect("render response");
        assert!(!rendered.contains(&secret));
        assert!(!rendered.contains('\u{001b}'));
        let decoded_text = decoded["text"].as_str().expect("echo text");
        assert!(!decoded_text.contains('\u{001b}'));
        assert!(decoded_text.contains('\u{FFFD}'));
    }

    #[test]
    fn diff_result_exceeding_cap_truncates_patches_instead_of_erroring() {
        let structured = json!({
            "mode": "worktree",
            "old_ref": null,
            "new_ref": null,
            "files_changed": 2,
            "insertions": 200,
            "deletions": 0,
            "limit": 1000,
            "files_omitted": 0,
            "truncated": false,
            "warnings": [],
            "files": [
                {
                    "path": "a.txt",
                    "status": "modified",
                    "insertions": 100,
                    "deletions": 0,
                    "rename_from": null,
                    "binary": false,
                    "patch": "+a\n".repeat(25_000),
                    "patch_omitted": false
                },
                {
                    "path": "b.txt",
                    "status": "modified",
                    "insertions": 100,
                    "deletions": 0,
                    "rename_from": null,
                    "binary": false,
                    "patch": "+b\n".repeat(25_000),
                    "patch_omitted": false
                }
            ]
        });
        let message =
            protocol::jsonrpc_result(json!(2), protocol::tool_success_result(&structured));
        let clean = finalize_tool_result(message);
        assert_eq!(clean["result"]["isError"], false);
        assert_eq!(clean["result"]["structuredContent"]["truncated"], true);
        assert_eq!(
            clean["result"]["structuredContent"]["files"][1]["patch_omitted"],
            true
        );
        assert_eq!(
            clean["result"]["structuredContent"]["files"][1]["omitted_reason"],
            "budget"
        );
        let serialized = serde_json::to_vec(&clean).expect("serialize");
        assert!(serialized.len() <= MAX_RESPONSE_BYTES);
    }
}
