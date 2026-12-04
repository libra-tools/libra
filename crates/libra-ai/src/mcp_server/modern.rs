//! MCP `2026-07-28` modern protocol era definitions, `_meta` validation,
//! `server/discover`, and HTTP header value decoding (plan-20261019 MC-14,
//! ADR-MC-04).
//!
//! All modern protocol constants live here (GC-MC-02 single source of truth).

use base64::Engine as _;
use serde_json::Value;

use super::protocol::{
    JSONRPC_INVALID_PARAMS, LEGACY_PROTOCOL_VERSIONS, SERVER_NAME, jsonrpc_error,
};

/// Current modern MCP protocol revision supported by this server.
pub const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";

/// Modern (stateless per-request `_meta`) protocol versions supported.
pub const MODERN_PROTOCOL_VERSIONS: &[&str] = &[MODERN_PROTOCOL_VERSION];

/// All MCP protocol versions supported by this server, newest first.
/// Returned by `server/discover` and `UnsupportedProtocolVersionError` (`-32022`).
pub const ALL_SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2026-07-28", "2025-11-25", "2025-06-18"];

/// JSON-RPC error code for Streamable HTTP header/body mismatch or missing
/// required modern routing headers (`HeaderMismatchError`).
pub const JSONRPC_HEADER_MISMATCH: i64 = -32020;

/// JSON-RPC error code when the requested protocol version is unsupported
/// (`UnsupportedProtocolVersionError`).
pub const JSONRPC_UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// Per-request `_meta` key declaring the protocol version.
pub const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";

/// Per-request `_meta` key declaring client capabilities for the request.
pub const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";

/// Per-response `_meta` key identifying the server implementation.
pub const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

/// Polymorphic `resultType` value for completed synchronous results.
pub const RESULT_TYPE_COMPLETE: &str = "complete";

/// Cache scope advertised on modern `server/discover` and `tools/list` results.
pub const CACHE_SCOPE_PRIVATE: &str = "private";

/// Exact lowercase prefix for Base64-encoded `Mcp-Name` / `Mcp-Param-*` headers.
pub const BASE64_SENTINEL_PREFIX: &str = "=?base64?";

/// Exact suffix for Base64-encoded `Mcp-Name` / `Mcp-Param-*` headers.
pub const BASE64_SENTINEL_SUFFIX: &str = "?=";

/// Returns `true` when `version` is a supported modern protocol version.
pub fn is_modern_version(version: &str) -> bool {
    MODERN_PROTOCOL_VERSIONS.contains(&version)
}

/// Returns `true` when `version` is a supported legacy protocol version.
pub fn is_legacy_version(version: &str) -> bool {
    LEGACY_PROTOCOL_VERSIONS.contains(&version)
}

/// Returns `true` when `version` is supported in either era.
pub fn is_supported_version(version: &str) -> bool {
    is_modern_version(version) || is_legacy_version(version)
}

/// `_meta` object included on modern responses with `io.modelcontextprotocol/serverInfo`.
pub fn server_info_meta() -> Value {
    serde_json::json!({
        META_SERVER_INFO: {
            "name": SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

/// Result payload for `server/discover` (`DiscoverResult` in `schema-2026-07-28.json`).
pub fn discover_result() -> Value {
    serde_json::json!({
        "resultType": RESULT_TYPE_COMPLETE,
        "supportedVersions": ALL_SUPPORTED_PROTOCOL_VERSIONS,
        "capabilities": {"tools": {"listChanged": false}},
        "ttlMs": 0,
        "cacheScope": CACHE_SCOPE_PRIVATE,
        "_meta": server_info_meta()
    })
}

/// Result payload for modern `tools/list` (`ListToolsResult` in `schema-2026-07-28.json`).
pub fn modern_tools_list_result(tools: Vec<Value>) -> Value {
    serde_json::json!({
        "resultType": RESULT_TYPE_COMPLETE,
        "tools": tools,
        "ttlMs": 0,
        "cacheScope": CACHE_SCOPE_PRIVATE,
        "_meta": server_info_meta()
    })
}

/// Decorate a JSON result object with modern `resultType: "complete"` and
/// `_meta["io.modelcontextprotocol/serverInfo"]`.
pub fn decorate_modern_result(mut result: Value) -> Value {
    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "resultType".to_string(),
            Value::String(RESULT_TYPE_COMPLETE.to_string()),
        );
        obj.insert("_meta".to_string(), server_info_meta());
    }
    result
}

/// Build an `UnsupportedProtocolVersionError` (`-32022`) JSON-RPC error response.
pub fn unsupported_protocol_version_error(id: Value, requested: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": JSONRPC_UNSUPPORTED_PROTOCOL_VERSION,
            "message": "Unsupported protocol version",
            "data": {
                "supported": ALL_SUPPORTED_PROTOCOL_VERSIONS,
                "requested": requested
            }
        }
    })
}

/// Build a `HeaderMismatchError` (`-32020`) JSON-RPC error response.
pub fn header_mismatch_error(id: Value, message: &str) -> Value {
    jsonrpc_error(id, JSONRPC_HEADER_MISMATCH, message)
}

/// Extract `params._meta["io.modelcontextprotocol/protocolVersion"]` when present
/// as a string.
pub fn extract_meta_protocol_version(params: Option<&Value>) -> Option<&str> {
    params
        .and_then(Value::as_object)
        .and_then(|p| p.get("_meta"))
        .and_then(Value::as_object)
        .and_then(|m| m.get(META_PROTOCOL_VERSION))
        .and_then(Value::as_str)
}

/// Validate required per-request modern `_meta` fields (`protocolVersion` and
/// `clientCapabilities`) and confirm the declared version is a supported modern
/// version.
///
/// Missing/non-object `params`, missing/non-object `_meta`, missing/non-string
/// `io.modelcontextprotocol/protocolVersion`, or missing/non-object
/// `io.modelcontextprotocol/clientCapabilities` fail with JSON-RPC `-32602`.
/// An unsupported `protocolVersion` fails with JSON-RPC `-32022`.
pub fn validate_modern_meta<'a>(id: &Value, params: Option<&'a Value>) -> Result<&'a str, Value> {
    let Some(params_obj) = params.and_then(Value::as_object) else {
        return Err(jsonrpc_error(
            id.clone(),
            JSONRPC_INVALID_PARAMS,
            "modern MCP requests require a params object with _meta",
        ));
    };
    let Some(meta_obj) = params_obj.get("_meta").and_then(Value::as_object) else {
        return Err(jsonrpc_error(
            id.clone(),
            JSONRPC_INVALID_PARAMS,
            "modern MCP requests require params._meta object",
        ));
    };
    let Some(version) = meta_obj.get(META_PROTOCOL_VERSION).and_then(Value::as_str) else {
        return Err(jsonrpc_error(
            id.clone(),
            JSONRPC_INVALID_PARAMS,
            "modern MCP requests require params._meta[\"io.modelcontextprotocol/protocolVersion\"] string",
        ));
    };
    if !meta_obj
        .get(META_CLIENT_CAPABILITIES)
        .is_some_and(Value::is_object)
    {
        return Err(jsonrpc_error(
            id.clone(),
            JSONRPC_INVALID_PARAMS,
            "modern MCP requests require params._meta[\"io.modelcontextprotocol/clientCapabilities\"] object",
        ));
    }
    if !is_modern_version(version) {
        return Err(unsupported_protocol_version_error(id.clone(), version));
    }
    Ok(version)
}

/// Decode an HTTP `Mcp-Name` (or `Mcp-Param-*`) header value according to the
/// MCP `2026-07-28` Streamable HTTP Base64 sentinel encoding rule:
/// `=?base64?{Base64EncodedValue}?=` (exact lowercase markers).
pub fn decode_mcp_header_value(raw: &str) -> Result<String, &'static str> {
    if let Some(rest) = raw.strip_prefix(BASE64_SENTINEL_PREFIX) {
        let Some(encoded) = rest.strip_suffix(BASE64_SENTINEL_SUFFIX) else {
            return Err("malformed base64 MCP header sentinel: missing closing '?='");
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| "malformed base64 payload in MCP header")?;
        String::from_utf8(bytes).map_err(|_| "decoded MCP header value is not valid UTF-8")
    } else {
        Ok(raw.to_string())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn decode_plain_and_base64_mcp_header_values() {
        assert_eq!(
            decode_mcp_header_value("libra_status").expect("plain"),
            "libra_status"
        );
        // Base64("libra_status") = "bGlicmFfc3RhdHVz"
        assert_eq!(
            decode_mcp_header_value("=?base64?bGlicmFfc3RhdHVz?=").expect("encoded"),
            "libra_status"
        );
        // Malformed base64 inside sentinel must fail
        assert!(decode_mcp_header_value("=?base64?***invalid***?=").is_err());
        // Missing closing marker must fail
        assert!(decode_mcp_header_value("=?base64?bGlicmFfc3RhdHVz").is_err());
        // Invalid UTF-8 bytes after base64 decode must fail
        assert!(decode_mcp_header_value("=?base64?/w==?=").is_err());
        // Case-sensitive sentinel prefix: uppercase is treated as plain value, not decoded
        assert_eq!(
            decode_mcp_header_value("=?BASE64?bGlicmFfc3RhdHVz?=").expect("case-sensitive"),
            "=?BASE64?bGlicmFfc3RhdHVz?="
        );
    }

    #[test]
    fn validate_modern_meta_checks_required_fields_and_version() {
        let id = json!(1);
        let ok_params = json!({
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        });
        assert_eq!(
            validate_modern_meta(&id, Some(&ok_params)).expect("valid meta"),
            "2026-07-28"
        );

        let missing_caps = json!({
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28"
            }
        });
        let err = validate_modern_meta(&id, Some(&missing_caps)).expect_err("missing caps");
        assert_eq!(err["error"]["code"], JSONRPC_INVALID_PARAMS);

        let missing_ver = json!({
            "_meta": {
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        });
        let err = validate_modern_meta(&id, Some(&missing_ver)).expect_err("missing ver");
        assert_eq!(err["error"]["code"], JSONRPC_INVALID_PARAMS);

        let bad_ver = json!({
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "1900-01-01",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        });
        let err = validate_modern_meta(&id, Some(&bad_ver)).expect_err("unsupported ver");
        assert_eq!(err["error"]["code"], JSONRPC_UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(err["error"]["data"]["requested"], "1900-01-01");
        assert_eq!(
            err["error"]["data"]["supported"],
            json!(["2026-07-28", "2025-11-25", "2025-06-18"])
        );
    }
}
