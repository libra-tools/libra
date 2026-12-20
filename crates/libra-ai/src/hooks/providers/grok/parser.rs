//! Pure Grok hook-envelope decoding. No source reads, state writes, or scope grants.

use chrono::Utc;
use sha2::{Digest, Sha256};

use super::super::super::{
    lifecycle::{LifecycleEvent, LifecycleEventKind, SessionHookEnvelope},
    provider::CANONICAL_DEDUP_IDENTITY_KEYS,
};

const SESSION_ID_MAX: usize = 128;
const ENCODED_CWD_MAX: usize = 255;

pub fn recognizes_grok_event(name: &str) -> bool {
    matches!(
        name,
        "Stop" | "StopCancelled" | "StopFailure" | "PreCompact" | "SessionEnd"
    )
}

pub fn parse_grok_hook_event(
    hook_event_name: &str,
    envelope: &SessionHookEnvelope,
) -> anyhow::Result<LifecycleEvent> {
    if !recognizes_grok_event(hook_event_name) {
        anyhow::bail!("unsupported grok hook event");
    }
    if envelope.session_id.trim().is_empty() || !session_id_is_safe(&envelope.session_id) {
        anyhow::bail!("grok hook session id is missing or unsafe");
    }
    let kind = match hook_event_name {
        "PreCompact" => LifecycleEventKind::Compaction,
        "SessionEnd" => LifecycleEventKind::SessionEnd,
        _ if is_shutdown_stop(hook_event_name, envelope) => LifecycleEventKind::SessionEnd,
        _ => LifecycleEventKind::TurnEnd,
    };
    // Stop already carries the finished answer. Copy that field only; do not
    // invent a prompt, read a transcript, or treat thinking as the reply.
    let assistant_message = if kind == LifecycleEventKind::TurnEnd {
        last_assistant_message(envelope)
    } else {
        None
    };
    Ok(LifecycleEvent {
        kind,
        session_id: envelope.session_id.clone(),
        session_ref: None,
        prompt: None,
        model: None,
        source: Some(serde_json::json!({
            "provider": "grok",
            "keys": CANONICAL_DEDUP_IDENTITY_KEYS,
        })),
        tool_name: None,
        tool_input: None,
        tool_response: None,
        assistant_message,
        timestamp: Utc::now(),
    })
}

fn is_shutdown_stop(hook_event_name: &str, envelope: &SessionHookEnvelope) -> bool {
    hook_event_name == "Stop"
        && envelope
            .extra
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|reason| reason.eq_ignore_ascii_case("shutdown"))
}

fn last_assistant_message(envelope: &SessionHookEnvelope) -> Option<String> {
    for key in ["last_assistant_message", "lastAssistantMessage"] {
        if let Some(serde_json::Value::String(text)) = envelope.extra.get(key) {
            return Some(text.clone());
        }
    }
    None
}

/// URL-encode `cwd` into one session-directory name.
///
/// Bytes outside RFC 3986 unreserved characters, including `/`, become `%HH`.
/// Names longer than 255 bytes become a short slug, a hyphen, and a SHA-256
/// prefix so the directory name fits.
pub fn encode_grok_cwd(cwd: &str) -> String {
    let mut encoded = String::new();
    for byte in cwd.as_bytes() {
        if is_unreserved(*byte) {
            encoded.push(*byte as char);
        } else {
            encoded.push('%');
            encoded.push(hex_digit(byte >> 4));
            encoded.push(hex_digit(byte & 0x0f));
        }
    }
    if encoded.len() <= ENCODED_CWD_MAX {
        return encoded;
    }
    let digest = format!("{:x}", Sha256::digest(cwd.as_bytes()));
    let hash = &digest[..32];
    let budget = ENCODED_CWD_MAX - 1 - hash.len();
    let mut slug = String::new();
    for byte in cwd.as_bytes() {
        if !is_unreserved(*byte) {
            continue;
        }
        if slug.len() + 1 > budget {
            break;
        }
        slug.push(*byte as char);
    }
    if slug.is_empty() {
        slug.push_str("cwd");
    }
    format!("{slug}-{hash}")
}

pub(super) fn session_id_is_safe(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= SESSION_ID_MAX
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
}

fn hex_digit(value: u8) -> char {
    char::from(b"0123456789ABCDEF"[usize::from(value)])
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use super::{
        super::super::super::lifecycle::{LifecycleEventKind, SessionHookEnvelope},
        *,
    };

    fn envelope_with_extra(extra: Map<String, Value>) -> SessionHookEnvelope {
        SessionHookEnvelope {
            hook_event_name: "Stop".to_string(),
            session_id: "sess-1".to_string(),
            cwd: "/tmp".to_string(),
            transcript_path: None,
            extra,
        }
    }

    #[test]
    fn stop_maps_snake_case_last_assistant_message() {
        let mut extra = Map::new();
        extra.insert(
            "last_assistant_message".to_string(),
            Value::String("Done.".to_string()),
        );
        extra.insert("prompt".to_string(), Value::String("ignored".to_string()));
        let event = parse_grok_hook_event("Stop", &envelope_with_extra(extra)).expect("parse");
        assert_eq!(event.kind, LifecycleEventKind::TurnEnd);
        assert_eq!(event.assistant_message.as_deref(), Some("Done."));
        assert!(event.prompt.is_none());
    }

    #[test]
    fn stop_maps_camel_case_last_assistant_message() {
        let mut extra = Map::new();
        extra.insert(
            "lastAssistantMessage".to_string(),
            Value::String("Pong".to_string()),
        );
        let event =
            parse_grok_hook_event("StopCancelled", &envelope_with_extra(extra)).expect("parse");
        assert_eq!(event.assistant_message.as_deref(), Some("Pong"));
    }

    #[test]
    fn stop_prefers_snake_case_when_both_assistant_keys_are_present() {
        let envelope: SessionHookEnvelope = serde_json::from_value(json!({
            "hookEventName": "stop",
            "sessionId": "sess-1",
            "cwd": "/tmp",
            "lastAssistantMessage": "camel",
            "hook_event_name": "Stop",
            "session_id": "sess-1",
            "last_assistant_message": "snake"
        }))
        .expect("dual-key stop payload");
        let event = parse_grok_hook_event("Stop", &envelope).expect("parse");
        assert_eq!(event.assistant_message.as_deref(), Some("snake"));
        assert!(event.prompt.is_none());
    }

    #[test]
    fn session_end_does_not_copy_last_assistant_message() {
        let mut extra = Map::new();
        extra.insert(
            "last_assistant_message".to_string(),
            Value::String("Done.".to_string()),
        );
        let mut envelope = envelope_with_extra(extra);
        envelope.hook_event_name = "SessionEnd".to_string();
        let event = parse_grok_hook_event("SessionEnd", &envelope).expect("parse");
        assert_eq!(event.kind, LifecycleEventKind::SessionEnd);
        assert!(event.assistant_message.is_none());
    }

    #[test]
    fn stop_with_reason_shutdown_maps_to_session_end() {
        let mut shutdown_extra = Map::new();
        shutdown_extra.insert("reason".to_string(), Value::String("shutdown".to_string()));
        shutdown_extra.insert(
            "last_assistant_message".to_string(),
            Value::String("ignored".to_string()),
        );
        let shutdown =
            parse_grok_hook_event("Stop", &envelope_with_extra(shutdown_extra)).expect("parse");
        assert_eq!(shutdown.kind, LifecycleEventKind::SessionEnd);
        assert!(shutdown.assistant_message.is_none());

        let mut end_turn_extra = Map::new();
        end_turn_extra.insert("reason".to_string(), Value::String("end_turn".to_string()));
        end_turn_extra.insert(
            "last_assistant_message".to_string(),
            Value::String("Done.".to_string()),
        );
        let normal =
            parse_grok_hook_event("Stop", &envelope_with_extra(end_turn_extra)).expect("parse");
        assert_eq!(normal.kind, LifecycleEventKind::TurnEnd);
        assert_eq!(normal.assistant_message.as_deref(), Some("Done."));
    }
}
