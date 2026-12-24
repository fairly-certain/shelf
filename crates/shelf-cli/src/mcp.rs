//! Zero-dependency stdio JSON-RPC 2.0 MCP server (`shelf mcp serve`).
//!
//! Exposes bounded, policy-enforced clipboard tools (`shelf_latest`, `shelf_list`, `shelf_search`,
//! `shelf_get`, `shelf_put`, `shelf_copy`, `shelf_save`, `shelf_delete`, `shelf_status`) over
//! newline-delimited JSON-RPC without opening any network port.

use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::str::FromStr;

use serde_json::{Value, json};
use shelf_core::{AgentAction, ParsedQuery, WireErrorCode};
use shelf_protocol::ContentKind;

use crate::ops::{CmdError, ShelfOps};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
/// Maximum single JSON-RPC stdio line length (4 MiB) to prevent unbounded memory growth.
const MAX_MCP_LINE_BYTES: u64 = 4 * 1024 * 1024;

/// Runs the stdio JSON-RPC loop reading one JSON object per line from `reader` and writing
/// responses to `writer`.
pub fn serve_stdio<R: BufRead, W: Write>(
    ops: &mut ShelfOps<'_>,
    mut reader: R,
    mut writer: W,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .by_ref()
            .take(MAX_MCP_LINE_BYTES + 1)
            .read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if u64::try_from(buf.len()).unwrap_or(u64::MAX) > MAX_MCP_LINE_BYTES {
            // Drain remainder of oversized line so framing recovers cleanly.
            if !buf.ends_with(b"\n") {
                let mut sink = Vec::new();
                drop(reader.read_until(b'\n', &mut sink));
            }
            let err_resp = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"request exceeds 4 MiB line limit"}}"#;
            writer.write_all(err_resp.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.flush()?;
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = handle_jsonrpc_line(ops, trimmed) {
            let encoded = serde_json::to_string(&resp).unwrap_or_else(|_| {
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"serialize error"}}"#
                    .to_owned()
            });
            writer.write_all(encoded.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
    Ok(())
}

/// Processes a single JSON-RPC 2.0 request line, returning `None` for valid notifications.
pub fn handle_jsonrpc_line(ops: &mut ShelfOps<'_>, line: &str) -> Option<Value> {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("parse error: {err}") }
            }));
        }
    };

    let Some(obj) = req.as_object() else {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": { "code": -32600, "message": "invalid request: expected JSON object" }
        }));
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": { "code": -32600, "message": "invalid request: jsonrpc must be '2.0'" }
        }));
    }

    let id = match obj.get("id") {
        None => None,
        Some(v) if v.is_string() || v.is_number() || v.is_null() => Some(v.clone()),
        Some(_) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "invalid request: id must be string, number, or null" }
            }));
        }
    };

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": id.unwrap_or(Value::Null),
            "error": { "code": -32600, "message": "invalid request: method must be a string" }
        }));
    };

    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    // Valid notifications carry no `id` and expect no reply.
    let id = id?;

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "shelf",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),
        "ping" => Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tool_definitions() }
        })),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": "invalid params: missing string tool name" }
                }));
            };
            if !is_known_tool(name) {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": format!("unknown tool: {name}") }
                }));
            }
            let args = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(v) if v.is_object() => v.clone(),
                Some(_) => {
                    return Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32602, "message": "invalid params: arguments must be an object" }
                    }));
                }
            };
            let tool_res = dispatch_tool(ops, name, &args);
            let result = match tool_res {
                Ok(payload) => {
                    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned());
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": false
                    })
                }
                Err(err) => {
                    let text = serde_json::to_string(&err).unwrap_or_else(|_| err.to_string());
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": true
                    })
                }
            };
            Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        }
        other => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method not found: {other}") }
        })),
    }
}

fn is_known_tool(name: &str) -> bool {
    matches!(
        name,
        "shelf_latest"
            | "shelf_list"
            | "shelf_search"
            | "shelf_get"
            | "shelf_put"
            | "shelf_copy"
            | "shelf_save"
            | "shelf_delete"
            | "shelf_status"
    )
}

fn dispatch_tool(ops: &mut ShelfOps<'_>, name: &str, args: &Value) -> Result<Value, CmdError> {
    match name {
        "shelf_latest" => {
            let kind = parse_opt_kind(args)?;
            let live = args.get("live").and_then(Value::as_bool).unwrap_or(false);
            let item = ops.latest(kind, live)?;
            to_json_value(&item)
        }
        "shelf_list" => {
            let limit = parse_limit(args, 20)?;
            let offset = parse_usize(args, "offset", 0)?;
            let q = ParsedQuery {
                kind: parse_opt_kind(args)?,
                app: args
                    .get("app")
                    .and_then(Value::as_str)
                    .map(str::to_ascii_lowercase),
                saved_only: args
                    .get("saved_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                terms: Vec::new(),
                excluded_terms: Vec::new(),
            };
            let res = ops.search(&q, limit, offset, AgentAction::List, None)?;
            to_json_value(&res)
        }
        "shelf_search" => {
            let raw = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let limit = parse_limit(args, 20)?;
            let offset = parse_usize(args, "offset", 0)?;
            let q = ParsedQuery::parse(raw);
            let res = ops.search(&q, limit, offset, AgentAction::Search, Some(raw))?;
            to_json_value(&res)
        }
        "shelf_get" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("latest");
            let uti = args.get("uti").and_then(Value::as_str);
            let out_path = args.get("out_path").and_then(Value::as_str).map(Path::new);
            let meta_only = args
                .get("meta_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let res = ops.get(id, uti, out_path, meta_only, None)?;
            to_json_value(&res)
        }
        "shelf_put" => {
            let text = args.get("text").and_then(Value::as_str);
            let file_path = args.get("file_path").and_then(Value::as_str).map(Path::new);
            let copy = args.get("copy").and_then(Value::as_bool).unwrap_or(false);
            let save = args.get("save").and_then(Value::as_bool).unwrap_or(false);
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let uti = args.get("uti").and_then(Value::as_str);
            let prev_agent = ops.agent_name.clone();
            if let Some(caller) = args.get("agent").and_then(Value::as_str)
                && !caller.trim().is_empty()
            {
                ops.agent_name = caller.trim().to_owned();
            }
            let res = ops.put(text, file_path, copy, save, title, uti);
            ops.agent_name = prev_agent;
            to_json_value(&res?)
        }
        "shelf_copy" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("latest");
            let plain = args.get("plain").and_then(Value::as_bool).unwrap_or(false);
            let res = ops.copy(id, plain)?;
            to_json_value(&res)
        }
        "shelf_save" => {
            let id = args.get("id").and_then(Value::as_str).ok_or_else(|| {
                CmdError::new(WireErrorCode::InvalidArgument, "missing required field: id")
            })?;
            let saved = args.get("saved").and_then(Value::as_bool).unwrap_or(true);
            let res = ops.set_saved(id, saved)?;
            to_json_value(&res)
        }
        "shelf_delete" => {
            let id = args.get("id").and_then(Value::as_str).ok_or_else(|| {
                CmdError::new(WireErrorCode::InvalidArgument, "missing required field: id")
            })?;
            let deleted_id = ops.delete(id)?;
            Ok(json!({ "deleted_id": deleted_id }))
        }
        "shelf_status" => {
            let res = ops.status()?;
            to_json_value(&res)
        }
        other => Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            format!("unknown tool: {other}"),
        )),
    }
}

fn parse_opt_kind(args: &Value) -> Result<Option<ContentKind>, CmdError> {
    let Some(raw) = args.get("kind").and_then(Value::as_str) else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    ContentKind::from_str(raw)
        .map(Some)
        .map_err(|e| CmdError::new(WireErrorCode::InvalidArgument, e.to_string()))
}

fn parse_limit(args: &Value, default: usize) -> Result<usize, CmdError> {
    let val = parse_usize(args, "limit", default)?;
    if !(1..=200).contains(&val) {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "limit must be between 1 and 200",
        ));
    }
    Ok(val)
}

fn parse_usize(args: &Value, key: &str, default: usize) -> Result<usize, CmdError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| {
                CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("{key} must be a non-negative integer"),
                )
            }),
    }
}

fn to_json_value<T: serde::Serialize>(val: &T) -> Result<Value, CmdError> {
    serde_json::to_value(val).map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "shelf_latest",
            "description": "Return the newest clipboard item metadata. Set live=true to capture the current OS pasteboard first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["text", "code", "link", "image", "file", "colour"] },
                    "live": { "type": "boolean" }
                }
            }
        },
        {
            "name": "shelf_list",
            "description": "List recent clipboard items with optional kind, source app, and saved filters.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "offset": { "type": "integer", "minimum": 0 },
                    "kind": { "type": "string", "enum": ["text", "code", "link", "image", "file", "colour"] },
                    "app": { "type": "string" },
                    "saved_only": { "type": "boolean" }
                }
            }
        },
        {
            "name": "shelf_search",
            "description": "Instant FTS5 search over clipboard history. Supports inline filters: type:, app:, is:saved, -exclude, \"phrase\".",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "offset": { "type": "integer", "minimum": 0 }
                }
            }
        },
        {
            "name": "shelf_get",
            "description": "Read a clipboard item ('latest' or UUID). Inline text is bounded to 32 KiB; pass out_path to write images or large blobs to a file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "default": "latest" },
                    "uti": { "type": "string" },
                    "out_path": { "type": "string" },
                    "meta_only": { "type": "boolean" }
                }
            }
        },
        {
            "name": "shelf_put",
            "description": "Add text or a local file onto Shelf with agent provenance. Set copy=true to also place it onto the live OS pasteboard.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "file_path": { "type": "string" },
                    "copy": { "type": "boolean" },
                    "save": { "type": "boolean" },
                    "title": { "type": "string" },
                    "uti": { "type": "string" },
                    "agent": { "type": "string" }
                }
            }
        },
        {
            "name": "shelf_copy",
            "description": "Promote an existing Shelf item ('latest' or UUID) onto the live OS pasteboard so the user can paste immediately.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "default": "latest" },
                    "plain": { "type": "boolean" }
                }
            }
        },
        {
            "name": "shelf_save",
            "description": "Toggle the Saved / Starred flag on a Shelf item.",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": { "type": "string" },
                    "saved": { "type": "boolean", "default": true }
                }
            }
        },
        {
            "name": "shelf_delete",
            "description": "Soft-delete (tombstone) a Shelf item.",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": { "type": "string" }
                }
            }
        },
        {
            "name": "shelf_status",
            "description": "Return Shelf store stats, Accessibility permission state, live clipboard change count, and active agent policy.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::FakeClock;
    use shelf_platform::FakePlatform;
    use shelf_protocol::DeviceId;
    use shelf_store::{ShelfStore, StoreConfig};
    use std::io::Cursor;

    #[test]
    fn mcp_stdio_initialize_list_put_search_and_copy_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("mac-test"),
        )
        .unwrap();
        let fake = FakePlatform::new();

        let mut ops = ShelfOps {
            store: &mut store,
            clipboard: &fake,
            injector: &fake,
            clock: &clock,
            data_dir: dir.path().to_path_buf(),
            device_id: DeviceId::new("mac-test"),
            agent_name: "mcp".into(),
        };

        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"shelf_put","arguments":{"text":"SELECT * FROM items;","copy":true,"agent":"t3-code"}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"shelf_search","arguments":{"query":"type:code SELECT"}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"shelf_get","arguments":{"id":"latest"}}}"#,
        ]
        .join("\n");

        let mut out = Vec::new();
        serve_stdio(&mut ops, Cursor::new(input.as_bytes()), &mut out).unwrap();

        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // Notification produced no response -> 5 responses for 5 id-bearing requests.
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "shelf");
        assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 9);
        assert_eq!(lines[2]["result"]["isError"], false);

        let search_body: Value =
            serde_json::from_str(lines[3]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(search_body["count"], 1);
        assert_eq!(search_body["items"][0]["kind"], "code");

        let get_body: Value =
            serde_json::from_str(lines[4]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(get_body["text"], "SELECT * FROM items;");

        // Verify strict JSON-RPC 2.0 & MCP error codes for malformed envelopes and unknown tools.
        let bad_env = handle_jsonrpc_line(&mut ops, "[]").unwrap();
        assert_eq!(bad_env["error"]["code"], -32600);
        let bad_tool = handle_jsonrpc_line(
            &mut ops,
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"nope"}}"#,
        )
        .unwrap();
        assert_eq!(bad_tool["error"]["code"], -32602);
    }
}
