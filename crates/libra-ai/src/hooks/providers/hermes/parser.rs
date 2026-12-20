//! Read only the Hermes session header. Message bodies stay unread.

use anyhow::{Result, bail};
use chrono::Utc;
use serde_json::{Map, Value};

use super::{
    super::super::lifecycle::{LifecycleEvent, LifecycleEventKind, SessionHookEnvelope},
    scope::{HermesScopeCandidate, HermesScopeDecision, HermesVerifiedWorktree, admit_receiver},
};

const ALLOWED_FIELDS: &[&str] = &[
    "source",
    "created_source",
    "user_id",
    "profile_name",
    "turn_id",
    "message_id",
    "phase",
    "outcome",
    "event_id",
];

const OBSERVERS: &[&str] = &[
    "post_llm_call",
    "on_session_end",
    "on_session_finalize",
    "on_session_reset",
    "agent_loop_stopped",
];

/// Hermes v1.0.2 local session ids are `local-` plus 64 hex digits (70
/// characters); older ids are shorter. Anything over the cap, with path
/// separators, control characters, or `..` stays out.
const MAX_SESSION_ID_LEN: usize = 128;
/// Hermes v1.0.2 `turn_id` composes two session ids and a suffix (~150).
const MAX_TURN_ID_LEN: usize = 256;
const MAX_MESSAGE_ID_LEN: usize = 256;
const MAX_EVENT_ID_LEN: usize = 1024;

/// Admit or refuse a session value before any message body is walked.
pub fn parse_hermes_scope_value(
    value: &Value,
    verified: &HermesVerifiedWorktree,
) -> HermesScopeDecision {
    let Some(object) = value.as_object() else {
        return HermesScopeDecision::Refuse("hermes scope session is not an object");
    };
    parse_hermes_scope_header(object, verified)
}

pub fn parse_hermes_scope_header(
    session: &Map<String, Value>,
    verified: &HermesVerifiedWorktree,
) -> HermesScopeDecision {
    let candidate = HermesScopeCandidate {
        platform: text_field(session.get("source")),
        created_source: text_field(session.get("created_source")),
        user_id: text_field(session.get("user_id")),
        cwd: text_field(session.get("cwd")),
        recorded_profile: text_field(session.get("profile_name")),
    };
    admit_receiver(verified, &candidate)
}

fn text_field(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    }
}

pub fn recognizes_hermes_event(name: &str) -> bool {
    OBSERVERS.contains(&name)
}

pub fn hermes_event_is_ingested(name: &str) -> bool {
    matches!(
        name,
        "post_llm_call" | "on_session_end" | "on_session_finalize" | "agent_loop_stopped"
    )
}

/// Decode one proven observer. Control hooks, subagent events, and message
/// bodies are not accepted. `on_session_end` is a turn result, not session
/// teardown. `on_session_finalize` and `agent_loop_stopped` in Hermes v1.0.2
/// may omit `turn_id`/`message_id`; those fields then fall back to the
/// session id (and the event's fixed phase).
pub fn parse_hermes_hook_event(
    hook_event_name: &str,
    envelope: &SessionHookEnvelope,
) -> Result<LifecycleEvent> {
    if !hermes_event_is_ingested(hook_event_name) {
        bail!("unsupported hermes hook event");
    }
    if envelope.transcript_path.is_some() {
        bail!("hermes hook does not accept a transcript path");
    }
    if let Some(key) = envelope
        .extra
        .keys()
        .find(|key| !ALLOWED_FIELDS.contains(&key.as_str()))
    {
        let _ = key;
        bail!("hermes hook field is not allowed");
    }
    let profile =
        text_field(envelope.extra.get("profile_name")).unwrap_or_else(|| "default".to_string());
    let verified = super::scope::verified_hook_worktree(&envelope.cwd, &profile)?;
    let decision = admit_receiver(
        &verified,
        &HermesScopeCandidate {
            platform: text_field(envelope.extra.get("source")),
            created_source: text_field(envelope.extra.get("created_source")),
            user_id: text_field(envelope.extra.get("user_id")),
            cwd: Some(envelope.cwd.clone()),
            recorded_profile: text_field(envelope.extra.get("profile_name")),
        },
    );
    if let HermesScopeDecision::Refuse(reason) = decision {
        bail!(reason);
    }
    if !valid_identity(&envelope.session_id, MAX_SESSION_ID_LEN) {
        bail!("hermes hook session id is not valid");
    }
    let boundary = matches!(
        hook_event_name,
        "on_session_finalize" | "agent_loop_stopped"
    );
    let turn_id = match text_field(envelope.extra.get("turn_id")) {
        Some(value) if !value.is_empty() => value,
        _ if boundary => envelope.session_id.clone(),
        _ => bail!("hermes hook is missing an identity field"),
    };
    if !valid_identity(&turn_id, MAX_TURN_ID_LEN) {
        bail!("hermes hook identity field is not valid");
    }
    let message_id = match text_field(envelope.extra.get("message_id")) {
        Some(value) if !value.is_empty() => value,
        _ if boundary => turn_id.clone(),
        _ => bail!("hermes hook is missing an identity field"),
    };
    if !valid_identity(&message_id, MAX_MESSAGE_ID_LEN) {
        bail!("hermes hook identity field is not valid");
    }
    let default_phase = match hook_event_name {
        "on_session_finalize" => "session",
        "agent_loop_stopped" => "interrupt",
        _ => "turn",
    };
    let phase = match text_field(envelope.extra.get("phase")) {
        Some(value) if !value.is_empty() => value,
        _ if boundary => default_phase.to_string(),
        _ => bail!("hermes hook is missing an identity field"),
    };
    if !valid_identity(&phase, 64) {
        bail!("hermes hook identity field is not valid");
    }
    let event_id = match text_field(envelope.extra.get("event_id")) {
        Some(value) if !value.is_empty() => value,
        _ => format!(
            "{}|{}|{}|{}|{}",
            envelope.session_id, turn_id, message_id, phase, hook_event_name
        ),
    };
    if !valid_identity(&event_id, MAX_EVENT_ID_LEN) {
        bail!("hermes hook identity field is not valid");
    }
    let outcome = text_field(envelope.extra.get("outcome"));
    let kind = lifecycle_kind(hook_event_name, outcome.as_deref())?;
    Ok(LifecycleEvent {
        kind,
        session_id: envelope.session_id.clone(),
        session_ref: None,
        prompt: None,
        model: None,
        source: Some(serde_json::json!({
            "provider": "hermes",
            "event_id": event_id,
            "turn_id": turn_id,
            "message_id": message_id,
            "phase": phase,
        })),
        tool_name: None,
        tool_input: None,
        tool_response: None,
        assistant_message: None,
        timestamp: Utc::now(),
    })
}

fn valid_identity(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && !value.contains("..")
        && !value.contains(['/', '\\'])
        && value
            .chars()
            .all(|character| !character.is_whitespace() && !character.is_control())
}

fn lifecycle_kind(event: &str, outcome: Option<&str>) -> Result<LifecycleEventKind> {
    match event {
        "post_llm_call" => Ok(LifecycleEventKind::TurnEnd),
        "on_session_finalize" => Ok(LifecycleEventKind::SessionEnd),
        "agent_loop_stopped" => Ok(LifecycleEventKind::TurnInterrupted),
        "on_session_end" => match outcome {
            Some("completed") => Ok(LifecycleEventKind::TurnEnd),
            Some("failed" | "interrupted") => Ok(LifecycleEventKind::TurnInterrupted),
            _ => bail!("hermes turn outcome is not recognized"),
        },
        _ => bail!("unsupported hermes hook event"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hermes_identity_accepts_v1_session_and_turn_ids() {
        let session = format!("local-{}", "a".repeat(64));
        assert_eq!(session.len(), 70);
        assert!(valid_identity(&session, MAX_SESSION_ID_LEN));
        let turn = format!("{session}:{session}:96163b06");
        assert!(valid_identity(&turn, MAX_TURN_ID_LEN));
        assert!(valid_identity("hermes-observe-1", MAX_SESSION_ID_LEN));
    }

    #[test]
    fn hermes_identity_rejects_oversized_path_and_control_values() {
        assert!(!valid_identity("", MAX_SESSION_ID_LEN));
        assert!(!valid_identity(
            &"a".repeat(MAX_SESSION_ID_LEN + 1),
            MAX_SESSION_ID_LEN
        ));
        assert!(!valid_identity(
            &"a".repeat(MAX_TURN_ID_LEN + 1),
            MAX_TURN_ID_LEN
        ));
        assert!(!valid_identity("../escape", MAX_SESSION_ID_LEN));
        assert!(!valid_identity("a/b", MAX_SESSION_ID_LEN));
        assert!(!valid_identity("a\\b", MAX_SESSION_ID_LEN));
        assert!(!valid_identity("a b", MAX_SESSION_ID_LEN));
        assert!(!valid_identity("a\nb", MAX_SESSION_ID_LEN));
    }

    #[test]
    fn hermes_lifecycle_kinds_map_finalize_and_interrupt() {
        assert_eq!(
            lifecycle_kind("on_session_finalize", None).expect("finalize kind"),
            LifecycleEventKind::SessionEnd
        );
        assert_eq!(
            lifecycle_kind("agent_loop_stopped", None).expect("interrupt kind"),
            LifecycleEventKind::TurnInterrupted
        );
        assert_eq!(
            lifecycle_kind("on_session_end", Some("completed")).expect("turn end kind"),
            LifecycleEventKind::TurnEnd
        );
        assert!(lifecycle_kind("on_session_end", Some("mystery")).is_err());
        assert!(lifecycle_kind("pre_tool_call", None).is_err());
    }
}
