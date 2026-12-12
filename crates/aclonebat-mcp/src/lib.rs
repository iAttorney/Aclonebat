use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use aclonebat_core::{DocumentSession, PdfSaveMode, SemanticEditOp};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: String,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

/// Runs a 100% local MCP server over stdin/stdout (JSON-RPC 2.0).
/// Zero network sockets are opened.
pub fn run_stdio_server() -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut sessions: HashMap<String, DocumentSession> = HashMap::new();
    let mut next_id: u64 = 1;

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }

        let req: JsonRpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(err) => {
                write_response(
                    &mut stdout,
                    json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("parse error: {err}") }
                    }),
                )?;
                continue;
            }
        };

        // Notifications have no id and expect no reply.
        let Some(id) = req.id else {
            continue;
        };

        let response = match req.method.as_str() {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "aclonebat-mcp", "version": env!("CARGO_PKG_VERSION") }
                }
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_definitions() }
            }),
            "tools/call" => handle_tool_call(&req.params, &mut sessions, &mut next_id, id),
            other => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not found: {other}") }
            }),
        };

        write_response(&mut stdout, response)?;
    }

    Ok(())
}

fn handle_tool_call(
    params: &Value,
    sessions: &mut HashMap<String, DocumentSession>,
    next_id: &mut u64,
    id: Value,
) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);

    let result = match name {
        "open_pdf" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            DocumentSession::open(path).map(|session| {
                let doc_id = format!("doc_{}", *next_id);
                *next_id += 1;
                let info = session.info();
                sessions.insert(doc_id.clone(), session);
                json!({ "doc_id": doc_id, "info": info })
            })
        }
        "inspect_page" => {
            let doc_id = args.get("doc_id").and_then(Value::as_str).unwrap_or("");
            let page = args.get("page").and_then(Value::as_u64).unwrap_or(1) as u32;
            let format = args.get("format").and_then(Value::as_str).unwrap_or("json");
            match sessions.get_mut(doc_id) {
                Some(session) => session.inspect_page(page).map(|dom| {
                    if format == "markdown" {
                        json!({ "page": page, "markdown": dom.to_annotated_markdown() })
                    } else {
                        json!(dom)
                    }
                }),
                None => return tool_error(id, format!("unknown doc_id: {doc_id}")),
            }
        }
        "search_pdf" => {
            let doc_id = args.get("doc_id").and_then(Value::as_str).unwrap_or("");
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            match sessions.get_mut(doc_id) {
                Some(session) => session.search(query).map(|hits| json!({ "hits": hits })),
                None => return tool_error(id, format!("unknown doc_id: {doc_id}")),
            }
        }
        "apply_edits" => {
            let doc_id = args.get("doc_id").and_then(Value::as_str).unwrap_or("");
            let page = args.get("page").and_then(Value::as_u64).unwrap_or(1) as u32;
            let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
            let ops: Vec<SemanticEditOp> = match serde_json::from_value(
                args.get("ops").cloned().unwrap_or_else(|| json!([])),
            ) {
                Ok(v) => v,
                Err(e) => return tool_error(id, format!("invalid ops: {e}")),
            };
            match sessions.get_mut(doc_id) {
                Some(session) => session.apply_edits(page, &ops, dry_run).map(|rep| json!(rep)),
                None => return tool_error(id, format!("unknown doc_id: {doc_id}")),
            }
        }
        "undo" => {
            let doc_id = args.get("doc_id").and_then(Value::as_str).unwrap_or("");
            let page = args.get("page").and_then(Value::as_u64).unwrap_or(1) as u32;
            match sessions.get_mut(doc_id) {
                Some(session) => session.undo(page).map(|()| json!({ "undone_page": page })),
                None => return tool_error(id, format!("unknown doc_id: {doc_id}")),
            }
        }
        "render_preview" => {
            let doc_id = args.get("doc_id").and_then(Value::as_str).unwrap_or("");
            let page = args.get("page").and_then(Value::as_u64).unwrap_or(1) as u32;
            let dpi = args.get("dpi").and_then(Value::as_f64).unwrap_or(150.0) as f32;
            let output_path = args.get("output_path").and_then(Value::as_str).unwrap_or("");
            match sessions.get_mut(doc_id) {
                Some(session) => match session.render_page_png(page, dpi, None) {
                    Ok(bytes) => match std::fs::write(output_path, &bytes) {
                        Ok(()) => Ok(json!({ "rendered": output_path, "bytes": bytes.len() })),
                        Err(e) => return tool_error(id, format!("failed to write PNG: {e}")),
                    },
                    Err(e) => Err(e),
                },
                None => return tool_error(id, format!("unknown doc_id: {doc_id}")),
            }
        }
        "redact" => {
            let doc_id = args.get("doc_id").and_then(Value::as_str).unwrap_or("");
            let page = args.get("page").and_then(Value::as_u64).unwrap_or(1) as u32;
            let patterns: Vec<String> = args
                .get("patterns")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let label = args.get("label").and_then(Value::as_str);
            match sessions.get_mut(doc_id) {
                Some(session) => session
                    .redact_page(page, &[], &patterns, label)
                    .map(|rep| json!(rep)),
                None => return tool_error(id, format!("unknown doc_id: {doc_id}")),
            }
        }
        "detect_scan" => {
            let doc_id = args.get("doc_id").and_then(Value::as_str).unwrap_or("");
            let page = args.get("page").and_then(Value::as_u64).unwrap_or(1) as u32;
            match sessions.get(doc_id) {
                Some(session) => session.detect_scan(page).map(|scan| json!(scan)),
                None => return tool_error(id, format!("unknown doc_id: {doc_id}")),
            }
        }
        "save_pdf" => {
            let doc_id = args.get("doc_id").and_then(Value::as_str).unwrap_or("");
            let output_path = args.get("output_path").and_then(Value::as_str).unwrap_or("");
            let mode = match args.get("mode").and_then(Value::as_str).unwrap_or("incremental") {
                "compact" => PdfSaveMode::Compact,
                _ => PdfSaveMode::Incremental,
            };
            match sessions.get_mut(doc_id) {
                Some(session) => session.save(output_path, mode).map(|report| {
                    json!({
                        "saved": output_path,
                        "mode_used": report.mode_used,
                        "warnings": report.warnings
                    })
                }),
                None => return tool_error(id, format!("unknown doc_id: {doc_id}")),
            }
        }
        other => return tool_error(id, format!("unknown tool: {other}")),
    };

    match result {
        Ok(payload) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": payload.to_string() }]
            }
        }),
        Err(err) => tool_error(id, err.to_string()),
    }
}

fn tool_error(id: Value, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "isError": true,
            "content": [{ "type": "text", "text": message }]
        }
    })
}

fn write_response(stdout: &mut io::Stdout, value: Value) -> Result<()> {
    writeln!(stdout, "{value}")?;
    stdout.flush()?;
    Ok(())
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "open_pdf",
            "description": "Open a local PDF file into an Aclonebat session.",
            "inputSchema": {
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }
        },
        {
            "name": "inspect_page",
            "description": "Dissect a PDF page into its Semantic DOM with stable node IDs (json or markdown).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc_id": { "type": "string" },
                    "page": { "type": "integer", "minimum": 1 },
                    "format": { "type": "string", "enum": ["json", "markdown"] }
                },
                "required": ["doc_id", "page"]
            }
        },
        {
            "name": "search_pdf",
            "description": "Search text across all pages and return matching Semantic DOM node IDs and bounding boxes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc_id": { "type": "string" },
                    "query": { "type": "string" }
                },
                "required": ["doc_id", "query"]
            }
        },
        {
            "name": "apply_edits",
            "description": "Apply transactional semantic edits to a page DOM with optional dry-run validation.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc_id": { "type": "string" },
                    "page": { "type": "integer", "minimum": 1 },
                    "dry_run": { "type": "boolean" },
                    "ops": { "type": "array" }
                },
                "required": ["doc_id", "page", "ops"]
            }
        },
        {
            "name": "undo",
            "description": "Undo the most recent DOM edit transaction on a page.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc_id": { "type": "string" },
                    "page": { "type": "integer", "minimum": 1 }
                },
                "required": ["doc_id", "page"]
            }
        },
        {
            "name": "render_preview",
            "description": "Render a page locally via PDFium to a PNG file for visual verification.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc_id": { "type": "string" },
                    "page": { "type": "integer", "minimum": 1 },
                    "dpi": { "type": "number" },
                    "output_path": { "type": "string" }
                },
                "required": ["doc_id", "page", "output_path"]
            }
        },
        {
            "name": "redact",
            "description": "Physically excise matching text from a PDF page content stream and verify 0 residual matches.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc_id": { "type": "string" },
                    "page": { "type": "integer", "minimum": 1 },
                    "patterns": { "type": "array", "items": { "type": "string" } },
                    "label": { "type": "string" }
                },
                "required": ["doc_id", "page", "patterns"]
            }
        },
        {
            "name": "detect_scan",
            "description": "Detect whether a PDF page is a raster scan requiring offline OCR.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc_id": { "type": "string" },
                    "page": { "type": "integer", "minimum": 1 }
                },
                "required": ["doc_id", "page"]
            }
        },
        {
            "name": "save_pdf",
            "description": "Save the document locally to output_path (incremental or compact mode).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc_id": { "type": "string" },
                    "output_path": { "type": "string" },
                    "mode": { "type": "string", "enum": ["incremental", "compact"] }
                },
                "required": ["doc_id", "output_path"]
            }
        }
    ])
}
