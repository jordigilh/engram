//! JSON-RPC result builders kept separate from transport so both can be tested
//! without a listener.

use serde_json::{json, Value};

/// Legacy handshake revision. Kept so existing clients negotiate exactly as
/// before; modern requests are handled per-request (see below).
pub const LEGACY_PROTOCOL_VERSION: &str = "2024-11-05";
/// Backwards-compatible name used by the legacy `initialize` path.
pub const PROTOCOL_VERSION: &str = LEGACY_PROTOCOL_VERSION;
/// Current per-request revision the gateway advertises in `server/discover`.
pub const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";
pub const SUPPORTED_MODERN_VERSIONS: &[&str] = &[MODERN_PROTOCOL_VERSION];
pub const SERVER_NAME: &str = "engram-gateway";
pub const SERVER_VERSION: &str = "0.0.1";

/// MCP request-cancelled error code (JSON-RPC application error range).
pub const REQUEST_CANCELLED: i64 = -32800;
pub const METHOD_NOT_FOUND: i64 = -32601;
/// Parse error (invalid JSON).
pub const PARSE_ERROR: i64 = -32700;
/// Invalid JSON-RPC request envelope.
pub const INVALID_REQUEST: i64 = -32600;
/// Invalid params, including a missing required request `_meta` field.
pub const INVALID_PARAMS: i64 = -32602;
/// Internal error for modern typed failures that have no protocol code.
pub const INTERNAL_ERROR: i64 = -32603;
/// Header/body mismatch or missing standard header.
pub const HEADER_MISMATCH: i64 = -32020;
/// Unsupported per-request protocol revision.
pub const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

pub const PROTOCOL_VERSION_META_KEY: &str = "io.modelcontextprotocol/protocolVersion";
pub const SERVER_INFO_META_KEY: &str = "io.modelcontextprotocol/serverInfo";

/// How a POST is classified before dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Era {
    /// `initialize`-based handshake path, including header-carrying legacy
    /// clients that send no body `_meta`.
    Legacy,
    /// Modern per-request envelope (`_meta` protocol version present).
    Modern,
    /// A header names a modern revision but the body envelope is missing.
    MissingEnvelope,
}

/// Whether a protocol header value names a legacy (pre-2026) revision.
///
/// The installed client sends `MCP-Protocol-Version` on legacy requests even
/// though the body has no `_meta`; only the date range distinguishes a legacy
/// header from a modern-intent request that lost its envelope.
pub fn is_legacy_version(value: &str) -> bool {
    is_protocol_date(value) && value < MODERN_PROTOCOL_VERSION
}

fn is_protocol_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes.iter().enumerate().all(|(index, byte)| {
            if index == 4 || index == 7 {
                *byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
}

/// Classify a request without trusting a header alone.
pub fn classify_era(method: &str, header_version: Option<&str>, meta_version: Option<&str>) -> Era {
    if method == "initialize" {
        return Era::Legacy;
    }
    if meta_version.is_some() {
        return Era::Modern;
    }
    match header_version {
        None => Era::Legacy,
        Some(version) if is_legacy_version(version) => Era::Legacy,
        Some(_) => Era::MissingEnvelope,
    }
}

/// Legacy `initialize` result. Kept byte-for-byte so 2024-11-05 clients keep
/// working.
pub fn initialize_result(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": LEGACY_PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION }
        }
    })
}

/// `server/discover` result. Modern clients cache this, so it carries the
/// required `ttlMs`/`cacheScope` hints.
pub fn discover_result(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "resultType": "complete",
            "supportedVersions": SUPPORTED_MODERN_VERSIONS,
            "capabilities": { "tools": {} },
            "_meta": {
                "io.modelcontextprotocol/serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION
                }
            },
            "ttlMs": 0,
            "cacheScope": "private"
        }
    })
}

/// Decorate a modern result object in place.
///
/// `resultType` and server identity are required/suggested for every modern
/// result; `ttlMs`/`cacheScope` are required only for cacheable operations
/// (`server/discover`, `tools/list`, ...).
pub fn modernize_result(result: &mut Value, cacheable: bool) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    object.insert("resultType".into(), json!("complete"));
    let meta = object.entry("_meta").or_insert_with(|| json!({}));
    if !meta.is_object() {
        *meta = json!({});
    }
    if let Some(meta) = meta.as_object_mut() {
        meta.insert(
            SERVER_INFO_META_KEY.into(),
            json!({ "name": SERVER_NAME, "version": SERVER_VERSION }),
        );
    }
    if cacheable {
        object.insert("ttlMs".into(), json!(0));
        object.insert("cacheScope".into(), json!("private"));
    }
}

/// Decorate a complete JSON-RPC response payload (`{result: ...}`).
pub fn modernize_payload(payload: &mut Value, cacheable: bool) {
    if let Some(result) = payload.get_mut("result") {
        modernize_result(result, cacheable);
    }
}

pub fn tools_list_result(id: Value, tools: &[Value]) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "tools": tools }
    })
}

pub fn request_cancelled_error(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": REQUEST_CANCELLED,
            "message": "Request cancelled"
        }
    })
}

pub fn method_not_found_error(id: Value, method: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": METHOD_NOT_FOUND,
            "message": format!("Method not found: {method}")
        }
    })
}

pub fn header_mismatch_error(id: Value, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": HEADER_MISMATCH,
            "message": message.into()
        }
    })
}

pub fn unsupported_protocol_version_error(id: Value, requested: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": UNSUPPORTED_PROTOCOL_VERSION,
            "message": "Unsupported protocol version",
            "data": {
                "supported": SUPPORTED_MODERN_VERSIONS,
                "requested": requested
            }
        }
    })
}

pub fn invalid_params_error(id: Value, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": INVALID_PARAMS,
            "message": message.into()
        }
    })
}

pub fn internal_error_error(id: Value, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": INTERNAL_ERROR,
            "message": message.into()
        }
    })
}

pub fn invalid_request_error(id: Value, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": INVALID_REQUEST,
            "message": message.into()
        }
    })
}

pub fn parse_error(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": PARSE_ERROR,
            "message": "Parse error"
        }
    })
}

/// Decode the Streamable HTTP `Mcp-Name` sentinel encoding.
///
/// The spec requires servers to decode `=?base64?<value>?=` before comparing
/// it with the body value.
#[allow(clippy::result_unit_err)]
pub fn decode_mcp_name(value: &str) -> Result<String, ()> {
    let Some(inner) = value
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="))
    else {
        return Ok(value.to_string());
    };
    decode_base64(inner)
}

fn decode_base64(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(());
    }
    let padding = bytes.iter().rev().take_while(|&&byte| byte == b'=').count();
    if padding > 2 {
        return Err(());
    }
    let data_chars = bytes.len() - padding;
    let expected_data_mod = match padding {
        0 => 0,
        1 => 3,
        2 => 2,
        _ => return Err(()),
    };
    if data_chars % 4 != expected_data_mod {
        return Err(());
    }
    let mut output = Vec::with_capacity(bytes.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for &byte in &bytes[..data_chars] {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(()),
        } as u32;
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    if bits >= 6 || (bits > 0 && buffer & ((1 << bits) - 1) != 0) {
        return Err(());
    }
    String::from_utf8(output).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_keeps_the_legacy_handshake_contract() {
        let result = initialize_result(json!(1));
        assert_eq!(result["jsonrpc"], "2.0");
        assert_eq!(result["id"], 1);
        assert_eq!(result["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(result["result"]["capabilities"]["tools"], json!({}));
        assert_eq!(result["result"]["serverInfo"]["name"], "engram-gateway");
        assert_eq!(result["result"]["serverInfo"]["version"], "0.0.1");
    }

    #[test]
    fn discover_advertises_the_modern_revision_and_cache_hints() {
        let result = discover_result(json!("discover"));
        assert_eq!(result["result"]["resultType"], "complete");
        assert_eq!(result["result"]["supportedVersions"], json!(["2026-07-28"]));
        assert_eq!(result["result"]["capabilities"]["tools"], json!({}));
        assert_eq!(
            result["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "engram-gateway"
        );
        assert_eq!(result["result"]["ttlMs"], 0);
        assert_eq!(result["result"]["cacheScope"], "private");
    }

    #[test]
    fn modernize_marks_cacheable_results_and_preserves_existing_meta() {
        let mut result = json!({
            "tools": [],
            "_meta": { "engram_freshness": { "catalog_state": "ready" } }
        });
        modernize_result(&mut result, true);
        assert_eq!(result["resultType"], "complete");
        assert_eq!(
            result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "engram-gateway"
        );
        assert_eq!(
            result["_meta"]["engram_freshness"]["catalog_state"],
            "ready"
        );
        assert_eq!(result["ttlMs"], 0);
        assert_eq!(result["cacheScope"], "private");
    }

    #[test]
    fn modernize_leaves_non_cacheable_results_without_cache_hints() {
        let mut result = json!({ "content": [], "isError": false });
        modernize_result(&mut result, false);
        assert_eq!(result["resultType"], "complete");
        assert!(result.get("ttlMs").is_none());
        assert!(result.get("cacheScope").is_none());
    }

    #[test]
    fn unsupported_version_lists_the_supported_set() {
        let error = unsupported_protocol_version_error(json!(1), "1900-01-01");
        assert_eq!(error["error"]["code"], -32022);
        assert_eq!(error["error"]["data"]["supported"], json!(["2026-07-28"]));
        assert_eq!(error["error"]["data"]["requested"], "1900-01-01");
    }

    #[test]
    fn header_mismatch_uses_the_mcp_code() {
        let error = header_mismatch_error(json!(1), "Mcp-Method missing");
        assert_eq!(error["error"]["code"], -32020);
        assert_eq!(error["error"]["message"], "Mcp-Method missing");
    }

    #[test]
    fn error_builders_echo_the_request_id() {
        assert_eq!(invalid_params_error(json!(7), "x")["id"], 7);
        assert_eq!(invalid_request_error(json!("r"), "x")["id"], "r");
        assert_eq!(parse_error(json!(3))["error"]["code"], -32700);
        assert_eq!(
            method_not_found_error(json!(1), "ping")["error"]["code"],
            -32601
        );
    }

    #[test]
    fn classification_prefers_the_body_envelope() {
        assert_eq!(
            classify_era("initialize", Some("2024-11-05"), None),
            Era::Legacy
        );
        assert_eq!(classify_era("tools/list", None, None), Era::Legacy);
        assert_eq!(
            classify_era("tools/list", Some("2024-11-05"), None),
            Era::Legacy
        );
        assert_eq!(
            classify_era("tools/list", Some("2024-10-07"), None),
            Era::Legacy
        );
        assert_eq!(
            classify_era("tools/list", None, Some("2026-07-28")),
            Era::Modern
        );
        assert_eq!(
            classify_era("tools/list", Some("2026-07-28"), None),
            Era::MissingEnvelope
        );
        assert_eq!(
            classify_era("tools/list", Some("not-a-date"), None),
            Era::MissingEnvelope
        );
    }

    #[test]
    fn decodes_plain_and_sentinel_names() {
        assert_eq!(decode_mcp_name("recall").unwrap(), "recall");
        assert_eq!(decode_mcp_name("=?base64?cmVjYWxs?=").unwrap(), "recall");
        assert_eq!(
            decode_mcp_name("=?base64?SGVsbG8sIOS4lueVjA==?=").unwrap(),
            "Hello, 世界"
        );
        assert!(decode_mcp_name("=?base64?not-base64?=").is_err());
        assert!(decode_mcp_name("=?base64?cmVjYWxs?=x").is_ok());
    }

    #[test]
    fn rejects_malformed_base64() {
        assert!(decode_mcp_name("=?base64?YQ=?=").is_err());
        assert!(decode_mcp_name("=?base64?YQ==?=").is_ok());
        assert!(decode_mcp_name("=?base64?YWI=?=").is_ok());
        assert!(decode_mcp_name("=?base64?YWI==?=").is_err());
        assert!(decode_mcp_name("=?base64?====?=").is_err());
    }

    #[test]
    fn tools_list_preserves_order_and_definitions() {
        let tools = vec![json!({"name": "alpha"}), json!({"name": "beta"})];
        let result = tools_list_result(json!("req-1"), &tools);
        assert_eq!(result["result"]["tools"][0]["name"], "alpha");
        assert_eq!(result["result"]["tools"][1]["name"], "beta");
    }

    #[test]
    fn cancellation_uses_the_mcp_code() {
        let result = request_cancelled_error(json!(42));
        assert_eq!(result["error"]["code"], -32800);
    }
}
