//! Stateless MCP Streamable HTTP JSON-RPC 2.0 dispatcher.

use serde_json::{Value, json};

use crate::invoker::{CancelSignal, TransferAccess};
use crate::tools::{self, ToolDispatchError};

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_CANCELLED: i64 = -32000;

/// Response produced for a `POST /mcp` JSON-RPC payload.
#[derive(Debug, Clone, PartialEq)]
pub enum McpHttpOutcome {
    /// One or more JSON-RPC responses serialized as a single object or batch array.
    Json(Value),
    /// Parse error body (returned with HTTP 400).
    ParseError(Value),
    /// All incoming messages were notifications (returned with HTTP 202 and empty body).
    Accepted,
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn result_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

/// Parses and executes a single JSON-RPC 2.0 request or batch array against `access`.
pub async fn handle_bytes(
    body: &[u8],
    access: &TransferAccess,
    cancel: CancelSignal,
) -> McpHttpOutcome {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(val) => val,
        Err(err) => {
            return McpHttpOutcome::ParseError(error_response(
                Value::Null,
                ERR_PARSE,
                format!("Parse error: {err}"),
            ));
        }
    };

    match parsed {
        Value::Object(_) => match handle_one(parsed, access, cancel).await {
            Some(resp) => McpHttpOutcome::Json(resp),
            None => McpHttpOutcome::Accepted,
        },
        Value::Array(items) if !items.is_empty() => {
            let mut responses = Vec::new();
            for item in items {
                if let Some(resp) = handle_one(item, access, cancel.clone()).await {
                    responses.push(resp);
                }
            }
            if responses.is_empty() {
                McpHttpOutcome::Accepted
            } else {
                McpHttpOutcome::Json(Value::Array(responses))
            }
        }
        _ => McpHttpOutcome::Json(error_response(
            Value::Null,
            ERR_INVALID_REQUEST,
            "Invalid Request",
        )),
    }
}

async fn handle_one(
    message: Value,
    access: &TransferAccess,
    cancel: CancelSignal,
) -> Option<Value> {
    let Value::Object(mut obj) = message else {
        return Some(error_response(
            Value::Null,
            ERR_INVALID_REQUEST,
            "Invalid Request",
        ));
    };

    let has_id = obj.contains_key("id");
    let id = obj.remove("id").unwrap_or(Value::Null);
    if has_id && !matches!(id, Value::String(_) | Value::Number(_) | Value::Null) {
        return Some(error_response(
            Value::Null,
            ERR_INVALID_REQUEST,
            "Invalid Request id",
        ));
    }

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(error_response(id, ERR_INVALID_REQUEST, "Invalid jsonrpc version"));
    }

    let Some(method) = obj.get("method").and_then(Value::as_str).map(str::to_owned) else {
        return Some(error_response(id, ERR_INVALID_REQUEST, "Missing method"));
    };

    let params = obj.remove("params").unwrap_or(Value::Null);

    // Notifications (no `id`) never produce a JSON-RPC response body.
    if !has_id || method.starts_with("notifications/") {
        return None;
    }

    let response = match method.as_str() {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                DEFAULT_PROTOCOL_VERSION
            };
            result_response(
                id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": "mpt-transfer-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            )
        }
        "ping" => result_response(id, json!({})),
        "tools/list" => result_response(
            id,
            json!({
                "tools": tools::tool_definitions()
            }),
        ),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str).map(str::to_owned) else {
                return Some(error_response(
                    id,
                    ERR_INVALID_PARAMS,
                    "tools/call requires a string 'name' parameter.",
                ));
            };
            let arguments = params
                .as_object()
                .and_then(|map| map.get("arguments"))
                .cloned()
                .unwrap_or_else(|| json!({}));

            match tools::call_tool(access, &name, arguments, cancel).await {
                Ok(tool_result) => result_response(id, tool_result.to_mcp_json()),
                Err(ToolDispatchError::InvalidParams(msg)) => {
                    error_response(id, ERR_INVALID_PARAMS, msg)
                }
                Err(ToolDispatchError::Cancelled) => {
                    error_response(id, ERR_CANCELLED, "Request cancelled.")
                }
            }
        }
        _ => error_response(
            id,
            ERR_METHOD_NOT_FOUND,
            format!("Method not found: {method}"),
        ),
    };

    Some(response)
}
