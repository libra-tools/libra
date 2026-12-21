//! MCP protocol constants, JSON-RPC framing, and the tool-error schema.
//!
//! This module is the only place MCP protocol versions, JSON-RPC error codes,
//! the frame cap, and `TOOL_ERROR_SCHEMA` are defined (GC-MC-02).

use std::sync::Arc;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::session::{DEFAULT_READONLY_ACTOR, McpWriteSession};

/// Legacy handshake versions this server accepts (ADR-MC-04).
pub const LEGACY_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18"];

/// Version echoed when the client asks for anything outside the legacy set.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";

/// Maximum accepted stdin line, excluding the trailing newline (ADR-MC-08).
pub const MAX_LINE_BYTES: usize = 256 * 1024;

pub const JSONRPC_PARSE_ERROR: i64 = -32700;
pub const JSONRPC_INVALID_REQUEST: i64 = -32600;
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;

pub const SERVER_NAME: &str = "libra";

/// Stable tool-error object. Every tool `outputSchema.anyOf` includes this.
pub fn tool_error_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["stable_code", "bridge_code", "message", "retryable"],
        "properties": {
            "stable_code": {"type": "string"},
            "bridge_code": {"type": ["string", "null"]},
            "message": {"type": "string"},
            "retryable": {"type": "boolean"},
            "reason": {"type": "string"}
        }
    })
}

/// `outputSchema` required by the 2025 legacy wire schemas: root `type` is
/// `object`, and the error shape is always one `anyOf` branch.
pub fn output_schema_with_error(success_schema: Value) -> Value {
    serde_json::json!({
        "type": "object",
        "anyOf": [success_schema, tool_error_schema()]
    })
}

pub fn negotiate_legacy_version(requested: Option<&str>) -> &'static str {
    match requested {
        Some(version) if LEGACY_PROTOCOL_VERSIONS.contains(&version) => {
            if version == "2025-06-18" {
                "2025-06-18"
            } else {
                DEFAULT_PROTOCOL_VERSION
            }
        }
        _ => DEFAULT_PROTOCOL_VERSION,
    }
}

pub fn initialize_result(protocol_version: &str) -> Value {
    serde_json::json!({
        "protocolVersion": protocol_version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {
            "name": SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

pub fn tool_success_result(structured: &Value) -> Value {
    let text = serde_json::to_string(structured).unwrap_or_else(|_| "{}".to_string());
    serde_json::json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": structured,
        "isError": false
    })
}

pub fn tool_error_result(stable_code: &str, message: &str, retryable: bool) -> Value {
    tool_error_result_reason(stable_code, message, retryable, None)
}

pub fn tool_error_result_reason(
    stable_code: &str,
    message: &str,
    retryable: bool,
    reason: Option<&str>,
) -> Value {
    let mut structured = serde_json::json!({
        "stable_code": stable_code,
        "bridge_code": Value::Null,
        "message": message,
        "retryable": retryable
    });
    if let Some(reason) = reason {
        structured["reason"] = Value::String(reason.to_string());
    }
    let text = serde_json::to_string(&structured).unwrap_or_else(|_| "{}".to_string());
    serde_json::json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": structured,
        "isError": true
    })
}

/// Structured tool-execution failure propagated from read workers and write sessions.
#[derive(Debug, Clone)]
pub struct ToolInvokeError {
    pub stable_code: &'static str,
    pub message: String,
    pub retryable: bool,
    pub reason: Option<&'static str>,
}

impl ToolInvokeError {
    pub fn with_stable_code(
        stable_code: &'static str,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            stable_code,
            message: message.into(),
            retryable,
            reason: None,
        }
    }

    pub fn workspace_lease_held(message: impl Into<String>) -> Self {
        Self {
            stable_code: "LBR-AGENT-022",
            message: message.into(),
            retryable: true,
            reason: None,
        }
    }

    pub fn workspace_lease_lost(message: impl Into<String>) -> Self {
        Self {
            stable_code: "LBR-AGENT-023",
            message: message.into(),
            retryable: false,
            reason: None,
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            stable_code: "LBR-AGENT-027",
            message: message.into(),
            retryable: false,
            reason: None,
        }
    }

    pub fn scope_mismatch(message: impl Into<String>) -> Self {
        Self {
            stable_code: "LBR-AGENT-032",
            message: message.into(),
            retryable: false,
            reason: None,
        }
    }

    pub fn digest_conflict(message: impl Into<String>) -> Self {
        Self {
            stable_code: "LBR-AGENT-033",
            message: message.into(),
            retryable: false,
            reason: None,
        }
    }

    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self {
            stable_code: "LBR-AGENT-034",
            message: message.into(),
            retryable: false,
            reason: None,
        }
    }

    pub fn denied(message: impl Into<String>) -> Self {
        Self {
            stable_code: "LBR-AGENT-035",
            message: message.into(),
            retryable: false,
            reason: None,
        }
    }

    pub fn denied_reason(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            stable_code: "LBR-AGENT-035",
            message: message.into(),
            retryable: false,
            reason: Some(reason),
        }
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self {
            stable_code: "LBR-AGENT-036",
            message: message.into(),
            retryable: true,
            reason: None,
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            stable_code: "LBR-AGENT-037",
            message: message.into(),
            retryable: false,
            reason: None,
        }
    }

    pub fn stale_fence(message: impl Into<String>) -> Self {
        Self {
            stable_code: "LBR-AGENT-038",
            message: message.into(),
            retryable: false,
            reason: None,
        }
    }

    pub fn to_tool_error_result(&self) -> Value {
        tool_error_result_reason(self.stable_code, &self.message, self.retryable, self.reason)
    }
}

pub fn jsonrpc_result(id: Value, result: Value) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

pub fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message}
    })
}

/// Whether `value` satisfies the JSON Schema subset used by MCP tool inputs.
pub fn value_matches_schema(value: &Value, schema: &Value) -> bool {
    schema_mismatch(value, schema).is_none()
}

fn schema_mismatch(value: &Value, schema: &Value) -> Option<String> {
    let Some(schema) = schema.as_object() else {
        return Some("schema is not an object".to_string());
    };
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
        if branches
            .iter()
            .any(|branch| schema_mismatch(value, branch).is_none())
        {
            return None;
        }
        return Some("value matched no anyOf branch".to_string());
    }
    if let Some(expected) = schema.get("const")
        && value != expected
    {
        return Some("value did not equal const".to_string());
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array)
        && !options.iter().any(|option| option == value)
    {
        return Some("value is not in enum".to_string());
    }
    if let Some(type_name) = schema.get("type")
        && !value_has_type(value, type_name)
    {
        return Some("value has the wrong JSON type".to_string());
    }
    if let Some(object) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required {
                let Some(name) = key.as_str() else {
                    continue;
                };
                if !object.contains_key(name) {
                    return Some(format!("missing required property {name}"));
                }
            }
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (key, child) in object {
                if let Some(child_schema) = properties.get(key) {
                    if let Some(reason) = schema_mismatch(child, child_schema) {
                        return Some(format!("{key}: {reason}"));
                    }
                } else if !additional_property_allowed(schema, child) {
                    return Some(format!("unexpected property {key}"));
                }
            }
        } else if schema.get("additionalProperties") == Some(&Value::Bool(false))
            && !object.is_empty()
        {
            return Some("object contains unexpected properties".to_string());
        }
    }
    if let Some(items) = value.as_array()
        && let Some(item_schema) = schema.get("items")
    {
        for item in items {
            if let Some(reason) = schema_mismatch(item, item_schema) {
                return Some(reason);
            }
        }
    }
    None
}

fn additional_property_allowed(schema: &Map<String, Value>, child: &Value) -> bool {
    match schema.get("additionalProperties") {
        Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) | None => true,
        Some(extra) => schema_mismatch(child, extra).is_none(),
    }
}

fn value_has_type(value: &Value, type_name: &Value) -> bool {
    if let Some(name) = type_name.as_str() {
        return matches_type_name(value, name);
    }
    type_name.as_array().is_some_and(|names| {
        names
            .iter()
            .any(|name| name.as_str().is_some_and(|n| matches_type_name(value, n)))
    })
}

fn matches_type_name(value: &Value, name: &str) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        _ => false,
    }
}

/// One stdin line after the framing layer has accepted its size.
pub enum InboundLine {
    Empty,
    Message(Vec<u8>),
    TooLarge,
}

/// Methods whose names may be copied onto a span. Anything else is `unknown`.
const KNOWN_METHODS: &[&str] = &[
    "initialize",
    "notifications/initialized",
    "notifications/cancelled",
    "ping",
    "server/discover",
    "tools/list",
    "tools/call",
];

/// Protocol era bound to a stateful connection (stdio).
///
/// `server/discover` does not commit the connection to `Modern`, so a client can
/// probe with `server/discover` and fall back to legacy `initialize` (ADR-MC-04).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionEpoch {
    Undecided,
    Legacy,
    Modern,
}

pub struct Session {
    pub initialized: bool,
    pub epoch: ConnectionEpoch,
    repository_id: String,
    actor: String,
    write_session: Option<Arc<McpWriteSession>>,
}

impl Session {
    pub fn new() -> Self {
        Self {
            initialized: false,
            epoch: ConnectionEpoch::Undecided,
            repository_id: "unavailable".to_string(),
            actor: DEFAULT_READONLY_ACTOR.to_string(),
            write_session: None,
        }
    }

    /// `repository_id` is the server-side `libra.repoid`, never a client field.
    pub fn with_repository_id(repository_id: impl Into<String>) -> Self {
        Self {
            initialized: false,
            epoch: ConnectionEpoch::Undecided,
            repository_id: repository_id.into(),
            actor: DEFAULT_READONLY_ACTOR.to_string(),
            write_session: None,
        }
    }

    /// Build a session with explicit server-side actor and optional write session.
    pub fn with_options(
        repository_id: impl Into<String>,
        actor: impl Into<String>,
        write_session: Option<Arc<McpWriteSession>>,
    ) -> Self {
        Self {
            initialized: false,
            epoch: ConnectionEpoch::Undecided,
            repository_id: repository_id.into(),
            actor: actor.into(),
            write_session,
        }
    }

    pub fn is_legacy(&self) -> bool {
        self.initialized || self.epoch == ConnectionEpoch::Legacy
    }

    pub fn is_epoch_decided(&self) -> bool {
        self.initialized || self.epoch != ConnectionEpoch::Undecided
    }

    pub fn repository_id(&self) -> &str {
        &self.repository_id
    }

    pub fn actor(&self) -> &str {
        &self.actor
    }

    pub fn allow_write(&self) -> bool {
        self.write_session.is_some()
    }

    pub fn write_session(&self) -> Option<&Arc<McpWriteSession>> {
        self.write_session.as_ref()
    }

    pub fn duplicate(&self) -> Self {
        Self {
            initialized: self.initialized,
            epoch: self.epoch,
            repository_id: self.repository_id.clone(),
            actor: self.actor.clone(),
            write_session: self.write_session.clone(),
        }
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

/// Handle one accepted line. `None` means the client gets no stdout line
/// (empty input or a notification).
pub fn handle_message(session: &mut Session, line: &InboundLine) -> Option<Value> {
    handle_message_with_rate(session, line, None)
}

/// Handle one accepted line with an optional pre-evaluated `tools/call` rate
/// decision from the transport ingress layer (`None` evaluates the process
/// limiter inline).
pub(crate) fn handle_message_with_rate(
    session: &mut Session,
    line: &InboundLine,
    rate_admitted: Option<bool>,
) -> Option<Value> {
    if matches!(line, InboundLine::Empty) {
        return None;
    }
    let fields = span_fields(line, session.allow_write());
    let span = tracing::info_span!(
        "agent.mcp.request",
        method = fields.method,
        id_hash = %fields.id_hash,
        repository_id = %session.repository_id,
        tool = tracing::field::Empty,
    );
    if let Some(tool) = fields.tool {
        span.record("tool", tool);
    }
    let _entered = span.enter();
    match line {
        InboundLine::TooLarge => Some(jsonrpc_error(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "MCP message exceeds 256 KiB; send a shorter line",
        )),
        InboundLine::Message(bytes) => handle_bytes(session, bytes, rate_admitted),
        InboundLine::Empty => None,
    }
}

struct SpanFields {
    method: &'static str,
    id_hash: String,
    tool: Option<&'static str>,
}

/// Build the sanitized `agent.mcp.request` tracing span for raw JSON-RPC bytes
/// received over HTTP or stdio (MC-22).
#[cfg(unix)]
pub(crate) fn request_span_for_bytes(
    bytes: &[u8],
    repository_id: &str,
    allow_write: bool,
) -> tracing::Span {
    let fields = span_fields_from_bytes(bytes, allow_write);
    let span = tracing::info_span!(
        "agent.mcp.request",
        method = fields.method,
        id_hash = %fields.id_hash,
        repository_id = %repository_id,
        tool = tracing::field::Empty,
    );
    if let Some(tool) = fields.tool {
        span.record("tool", tool);
    }
    span
}

/// Fields safe to put on `agent.mcp.request`. Client-controlled strings are
/// either replaced with `unknown` or reduced to a hash prefix.
fn span_fields(line: &InboundLine, allow_write: bool) -> SpanFields {
    let InboundLine::Message(bytes) = line else {
        return SpanFields {
            method: "unknown",
            id_hash: id_hash(&Value::Null),
            tool: None,
        };
    };
    span_fields_from_bytes(bytes, allow_write)
}

fn span_fields_from_bytes(bytes: &[u8], allow_write: bool) -> SpanFields {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return SpanFields {
            method: "unknown",
            id_hash: id_hash(&Value::Null),
            tool: None,
        };
    };
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        return SpanFields {
            method: "unknown",
            id_hash: id_hash(&Value::Null),
            tool: None,
        };
    };
    let Some(message) = parsed.as_object() else {
        return SpanFields {
            method: "unknown",
            id_hash: id_hash(&Value::Null),
            tool: None,
        };
    };
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .map(sanitized_method)
        .unwrap_or("unknown");
    let id_hash = message
        .get("id")
        .map(id_hash)
        .unwrap_or_else(|| id_hash(&Value::Null));
    let tool = if method == "tools/call" {
        let name = message
            .get("params")
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        Some(sanitized_tool(name, allow_write))
    } else {
        None
    };
    SpanFields {
        method,
        id_hash,
        tool,
    }
}

fn sanitized_method(method: &str) -> &'static str {
    KNOWN_METHODS
        .iter()
        .copied()
        .find(|known| *known == method)
        .unwrap_or("unknown")
}

fn sanitized_tool(name: &str, allow_write: bool) -> &'static str {
    crate::internal::ai::mcp_server::tools::registered_tools_for_mode(allow_write)
        .into_iter()
        .find(|tool| tool.name == name)
        .map(|tool| tool.name)
        .unwrap_or("unknown")
}

/// First 16 hex characters of SHA-256 over the canonical JSON encoding of `id`.
fn id_hash(id: &Value) -> String {
    let canonical = serde_json::to_vec(id).unwrap_or_else(|_| b"null".to_vec());
    let digest = Sha256::digest(&canonical);
    let mut encoded = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        encoded.push(HEX[(*byte >> 4) as usize] as char);
        encoded.push(HEX[(*byte & 0x0f) as usize] as char);
    }
    encoded
}

fn handle_bytes(session: &mut Session, bytes: &[u8], rate_admitted: Option<bool>) -> Option<Value> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            return Some(jsonrpc_error(
                Value::Null,
                JSONRPC_PARSE_ERROR,
                "MCP message is not UTF-8 JSON",
            ));
        }
    };
    let parsed: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => {
            return Some(jsonrpc_error(
                Value::Null,
                JSONRPC_PARSE_ERROR,
                "MCP message is not valid JSON",
            ));
        }
    };
    if parsed.is_array() {
        return Some(jsonrpc_error(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "MCP JSON-RPC batches are not supported",
        ));
    }
    let Some(message) = parsed.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "MCP message must be a JSON object",
        ));
    };
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(jsonrpc_error(
            request_id(message),
            JSONRPC_INVALID_REQUEST,
            "MCP message must set jsonrpc to \"2.0\"",
        ));
    }
    if !message.contains_key("id") {
        // Notifications, including `notifications/initialized` and
        // `notifications/cancelled`, produce no response.
        return None;
    }
    let id = match request_id_checked(message) {
        Ok(id) => id,
        Err(response) => return Some(response),
    };
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return Some(jsonrpc_error(
            id,
            JSONRPC_INVALID_REQUEST,
            "MCP request is missing a method string",
        ));
    };
    let params = message.get("params");

    if session.is_legacy() {
        return Some(dispatch_legacy_method(
            session,
            id,
            method,
            params,
            rate_admitted,
        ));
    }

    if session.epoch == ConnectionEpoch::Undecided
        && method == "initialize"
        && super::modern::extract_meta_protocol_version(params).is_none()
    {
        return Some(handle_initialize(session, id, params));
    }

    // Modern (2026-07-28) path: both committed Modern connections and
    // Undecided connections receiving any non-legacy-initialize request.
    if let Err(error_response) = super::modern::validate_modern_meta(&id, params) {
        return Some(error_response);
    }
    let response = dispatch_modern_method(session, id, method, params, rate_admitted);
    if session.epoch == ConnectionEpoch::Undecided
        && method != "server/discover"
        && response.get("result").is_some()
    {
        session.epoch = ConnectionEpoch::Modern;
    }
    Some(response)
}

/// Dispatch one stateless legacy HTTP request without requiring a prior
/// `initialize` handshake (ADR-MC-04).
#[cfg(unix)]
pub(crate) fn handle_stateless_legacy(
    session: &Session,
    id: Value,
    method: &str,
    params: Option<&Value>,
    rate_admitted: Option<bool>,
) -> Value {
    let mut ephemeral = session.duplicate();
    ephemeral.initialized = true;
    ephemeral.epoch = ConnectionEpoch::Legacy;
    dispatch_legacy_method(&mut ephemeral, id, method, params, rate_admitted)
}

/// Dispatch one stateless modern (`2026-07-28`) HTTP request after HTTP
/// routing headers and `_meta` have been validated (ADR-MC-04, MC-14).
#[cfg(unix)]
pub(crate) fn handle_stateless_modern(
    session: &Session,
    id: Value,
    method: &str,
    params: Option<&Value>,
    rate_admitted: Option<bool>,
) -> Value {
    dispatch_modern_method(session, id, method, params, rate_admitted)
}

fn dispatch_legacy_method(
    session: &mut Session,
    id: Value,
    method: &str,
    params: Option<&Value>,
    rate_admitted: Option<bool>,
) -> Value {
    match method {
        "initialize" => handle_initialize(session, id, params),
        "ping" => jsonrpc_result(id, serde_json::json!({})),
        "tools/list" => handle_tools_list(session.allow_write(), id, params, false),
        "tools/call" => handle_tools_call(session, id, params, rate_admitted, false),
        _ => jsonrpc_error(
            id,
            JSONRPC_METHOD_NOT_FOUND,
            "MCP method is not implemented by libra agent mcp",
        ),
    }
}

fn dispatch_modern_method(
    session: &Session,
    id: Value,
    method: &str,
    params: Option<&Value>,
    rate_admitted: Option<bool>,
) -> Value {
    match method {
        "server/discover" => jsonrpc_result(id, super::modern::discover_result()),
        "tools/list" => handle_tools_list(session.allow_write(), id, params, true),
        "tools/call" => handle_tools_call(session, id, params, rate_admitted, true),
        _ => jsonrpc_error(
            id,
            JSONRPC_METHOD_NOT_FOUND,
            "MCP method is not implemented by libra agent mcp",
        ),
    }
}

fn handle_initialize(session: &mut Session, id: Value, params: Option<&Value>) -> Value {
    let requested = params
        .and_then(|value| value.get("protocolVersion"))
        .and_then(Value::as_str);
    if params.is_some_and(|value| !value.is_object()) {
        return jsonrpc_error(
            id,
            JSONRPC_INVALID_PARAMS,
            "initialize params must be a JSON object",
        );
    }
    session.initialized = true;
    session.epoch = ConnectionEpoch::Legacy;
    jsonrpc_result(id, initialize_result(negotiate_legacy_version(requested)))
}

fn handle_tools_list(
    allow_write: bool,
    id: Value,
    params: Option<&Value>,
    is_modern: bool,
) -> Value {
    if params.is_some_and(|value| !value.is_object()) {
        return jsonrpc_error(
            id,
            JSONRPC_INVALID_PARAMS,
            "tools/list params must be a JSON object",
        );
    }
    let tools = crate::internal::ai::mcp_server::tools::tools_list_wire_for_mode(allow_write);
    let result = if is_modern {
        super::modern::modern_tools_list_result(tools)
    } else {
        serde_json::json!({ "tools": tools })
    };
    jsonrpc_result(id, result)
}

fn handle_tools_call(
    session: &Session,
    id: Value,
    params: Option<&Value>,
    rate_admitted: Option<bool>,
    is_modern: bool,
) -> Value {
    let Some(params) = params.and_then(Value::as_object) else {
        return jsonrpc_error(
            id,
            JSONRPC_INVALID_PARAMS,
            "tools/call params must be a JSON object",
        );
    };
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(
            id,
            JSONRPC_INVALID_PARAMS,
            "tools/call params.name must be a string",
        );
    };
    let arguments = match params.get("arguments") {
        None => Value::Object(Map::new()),
        Some(value) if value.is_object() => value.clone(),
        Some(_) => {
            return jsonrpc_error(
                id,
                JSONRPC_INVALID_PARAMS,
                "tools/call params.arguments must be a JSON object",
            );
        }
    };
    let allowed = rate_admitted.unwrap_or_else(super::rate::try_acquire_tool_call);
    if !allowed {
        let err_result = tool_error_result(
            "LBR-AGENT-029",
            "MCP tool call rate limit exceeded (10 calls/s, burst 20); retry shortly",
            true,
        );
        let decorated = if is_modern {
            super::modern::decorate_modern_result(err_result)
        } else {
            err_result
        };
        return jsonrpc_result(id, decorated);
    }
    match crate::internal::ai::mcp_server::tools::call_tool_with_context(
        name,
        &arguments,
        session.actor(),
        session.write_session().map(Arc::as_ref),
    ) {
        Ok(outcome) => {
            let decorated = if is_modern {
                super::modern::decorate_modern_result(outcome)
            } else {
                outcome
            };
            let response = jsonrpc_result(id, decorated);
            if let Some(finalize_fn) = crate::internal::ai::mcp_server::tools::finalize_fn_for_tool(
                name,
                session.allow_write(),
            ) {
                super::output::finalize_tool_result_with(response, |env_outcome, structured| {
                    finalize_fn(env_outcome, structured, &arguments);
                })
            } else {
                super::output::finalize_tool_result(response)
            }
        }
        Err(message) => jsonrpc_error(id, JSONRPC_INVALID_PARAMS, &message),
    }
}

pub(crate) fn request_id(message: &Map<String, Value>) -> Value {
    message.get("id").cloned().unwrap_or(Value::Null)
}

pub(crate) fn request_id_checked(message: &Map<String, Value>) -> Result<Value, Value> {
    match message.get("id") {
        Some(id @ (Value::Null | Value::String(_) | Value::Number(_))) => Ok(id.clone()),
        Some(_) => Err(jsonrpc_error(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "MCP request id must be a string, number, or null",
        )),
        None => Ok(Value::Null),
    }
}
