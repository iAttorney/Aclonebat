//! Local MCP server over stdio (JSON-RPC 2.0, one message per line). No
//! network sockets are opened.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;

use aclonebat_core::{EditOp, Rect, Renderer, SaveMode, Session, View, encode_png};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Request {
    /// Absent for notifications, which get no reply.
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Format {
    #[default]
    Json,
    Markdown,
}

fn default_dpi() -> f32 {
    150.0
}

/// `tools/call` params: `{"name": ..., "arguments": {...}}`.
#[derive(Deserialize)]
#[serde(tag = "name", content = "arguments", rename_all = "snake_case")]
enum ToolCall {
    OpenPdf {
        path: PathBuf,
    },
    InspectPage {
        doc_id: String,
        page: u32,
        #[serde(default)]
        format: Format,
    },
    SearchPdf {
        doc_id: String,
        query: String,
    },
    ApplyEdits {
        doc_id: String,
        page: u32,
        ops: Vec<EditOp>,
        #[serde(default)]
        dry_run: bool,
    },
    Undo {
        doc_id: String,
        page: u32,
    },
    RenderPreview {
        doc_id: String,
        page: u32,
        #[serde(default = "default_dpi")]
        dpi: f32,
        output_path: PathBuf,
    },
    Redact {
        doc_id: String,
        page: u32,
        #[serde(default)]
        patterns: Vec<String>,
        #[serde(default)]
        rects: Vec<Rect>,
    },
    DetectScan {
        doc_id: String,
        page: u32,
    },
    SavePdf {
        doc_id: String,
        output_path: PathBuf,
        #[serde(default)]
        mode: SaveMode,
    },
}

#[derive(Default)]
struct Server {
    sessions: HashMap<String, Session>,
    opened: u64,
    renderer: Option<Renderer>,
}

pub fn serve() -> Result<()> {
    let mut server = Server::default();
    let mut stdout = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Request>(&line) {
            Ok(Request { id: None, .. }) => continue,
            Ok(Request { id: Some(id), method, params }) => server.handle(&id, &method, params),
            Err(e) => {
                json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("parse error: {e}") } })
            }
        };
        writeln!(stdout, "{reply}")?;
        stdout.flush()?;
    }
    Ok(())
}

impl Server {
    fn handle(&mut self, id: &Value, method: &str, params: Value) -> Value {
        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "aclonebat", "version": env!("CARGO_PKG_VERSION") },
            }),
            "tools/list" => json!({ "tools": tools() }),
            "tools/call" => {
                let outcome = serde_json::from_value::<ToolCall>(params)
                    .map_err(|e| anyhow::anyhow!("invalid tool call: {e}"))
                    .and_then(|call| self.call(call));
                match outcome {
                    Ok(payload) => json!({ "content": [{ "type": "text", "text": payload.to_string() }] }),
                    Err(e) => json!({ "isError": true, "content": [{ "type": "text", "text": e.to_string() }] }),
                }
            }
            other => {
                let error = json!({ "code": -32601, "message": format!("method not found: {other}") });
                return json!({ "jsonrpc": "2.0", "id": id, "error": error });
            }
        };
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    }

    fn session(&mut self, doc_id: &str) -> Result<&mut Session> {
        self.sessions.get_mut(doc_id).ok_or_else(|| anyhow::anyhow!("unknown doc_id: {doc_id}"))
    }

    fn call(&mut self, call: ToolCall) -> Result<Value> {
        Ok(match call {
            ToolCall::OpenPdf { path } => {
                let session = Session::open(path)?;
                self.opened += 1;
                let doc_id = format!("doc_{}", self.opened);
                let info = session.info();
                self.sessions.insert(doc_id.clone(), session);
                json!({ "doc_id": doc_id, "info": info })
            }
            ToolCall::InspectPage { doc_id, page, format } => {
                let dom = self.session(&doc_id)?.page(page)?;
                match format {
                    Format::Json => json!(dom),
                    Format::Markdown => json!({ "page": page, "markdown": dom.to_markdown() }),
                }
            }
            ToolCall::SearchPdf { doc_id, query } => json!({ "hits": self.session(&doc_id)?.search(&query)? }),
            ToolCall::ApplyEdits { doc_id, page, ops, dry_run } => {
                json!(self.session(&doc_id)?.apply(page, &ops, dry_run)?)
            }
            ToolCall::Undo { doc_id, page } => {
                self.session(&doc_id)?.undo(page)?;
                json!({ "undone_page": page })
            }
            ToolCall::RenderPreview { doc_id, page, dpi, output_path } => {
                let bytes = self.session(&doc_id)?.edited_bytes()?;
                let renderer = match &mut self.renderer {
                    Some(renderer) => renderer,
                    empty => empty.insert(Renderer::new()?),
                };
                let png = encode_png(&renderer.render(&bytes, View { page, dpi, region: None }, None)?)?;
                std::fs::write(&output_path, &png)?;
                json!({ "rendered": output_path, "bytes": png.len() })
            }
            ToolCall::Redact { doc_id, page, patterns, rects } => {
                json!(self.session(&doc_id)?.redact(page, &rects, &patterns)?)
            }
            ToolCall::DetectScan { doc_id, page } => json!(self.session(&doc_id)?.detect_scan(page)?),
            ToolCall::SavePdf { doc_id, output_path, mode } => {
                let report = self.session(&doc_id)?.save(&output_path, mode)?;
                json!({ "saved": output_path, "mode_used": report.mode_used, "warnings": report.warnings })
            }
        })
    }
}

fn tool(name: &str, description: &str, properties: &Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required },
    })
}

fn tools() -> Vec<Value> {
    let doc = json!({ "type": "string" });
    let page = json!({ "type": "integer", "minimum": 1 });
    let rect = json!({ "type": "object", "properties": {
        "x0": { "type": "number" }, "y0": { "type": "number" }, "x1": { "type": "number" }, "y1": { "type": "number" } } });
    vec![
        tool(
            "open_pdf",
            "Open a local PDF file; returns a doc_id.",
            &json!({ "path": { "type": "string" } }),
            &["path"],
        ),
        tool(
            "inspect_page",
            "Dissect a page into its Semantic DOM with stable node ids (json or markdown).",
            &json!({ "doc_id": doc, "page": page, "format": { "type": "string", "enum": ["json", "markdown"] } }),
            &["doc_id", "page"],
        ),
        tool(
            "search_pdf",
            "Search text across all pages; returns node ids and boxes.",
            &json!({ "doc_id": doc, "query": { "type": "string" } }),
            &["doc_id", "query"],
        ),
        tool(
            "apply_edits",
            "Apply one transaction of edits to a page: [{op: replace_text, node_id, text} | {op: delete_node, node_id} | {op: move_node, node_id, dx, dy}]. dry_run validates only.",
            &json!({ "doc_id": doc, "page": page, "dry_run": { "type": "boolean" }, "ops": { "type": "array" } }),
            &["doc_id", "page", "ops"],
        ),
        tool(
            "undo",
            "Undo the latest edit transaction on a page.",
            &json!({ "doc_id": doc, "page": page }),
            &["doc_id", "page"],
        ),
        tool(
            "render_preview",
            "Render the edited page with local PDFium to a PNG file.",
            &json!({ "doc_id": doc, "page": page, "dpi": { "type": "number" }, "output_path": { "type": "string" } }),
            &["doc_id", "page", "output_path"],
        ),
        tool(
            "redact",
            "Physically remove text matching patterns (and content under rects) from a page, then verify none remains.",
            &json!({ "doc_id": doc, "page": page, "patterns": { "type": "array", "items": { "type": "string" } }, "rects": { "type": "array", "items": rect } }),
            &["doc_id", "page"],
        ),
        tool(
            "detect_scan",
            "Detect whether a page is an image-only scan.",
            &json!({ "doc_id": doc, "page": page }),
            &["doc_id", "page"],
        ),
        tool(
            "save_pdf",
            "Save the edited document to output_path (incremental or compact).",
            &json!({ "doc_id": doc, "output_path": { "type": "string" }, "mode": { "type": "string", "enum": ["incremental", "compact"] } }),
            &["doc_id", "output_path"],
        ),
    ]
}
