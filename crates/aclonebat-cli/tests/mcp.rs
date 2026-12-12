//! Drives the real `aclonebat mcp` binary over stdio like an MCP client.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "E2E scenarios assert step by step; a panic is the test failure"
)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use lopdf::{Document, Stream, dictionary};
use serde_json::{Value, json};

fn sample_pdf(path: &std::path::Path) {
    let mut doc = Document::with_version("1.5");
    let pages = doc.new_object_id();
    let font = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" });
    let content = b"BT /F1 12 Tf 72 700 Td (Invoice 42) Tj ET BT /F1 12 Tf 72 650 Td (Account 9876) Tj ET".to_vec();
    let contents = doc.add_object(Stream::new(dictionary! {}, content));
    let page = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages, "Contents" => contents,
        "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
    });
    doc.set_object(pages, dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 });
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", catalog);
    doc.save(path).unwrap();
}

#[test]
fn mcp_session_inspects_edits_redacts_and_saves() {
    let dir = std::env::temp_dir().join(format!("aclonebat-mcp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (input, output) = (dir.join("in.pdf"), dir.join("out.pdf"));
    sample_pdf(&input);

    let mut child = Command::new(env!("CARGO_BIN_EXE_aclonebat"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut next_id = 0;
    let mut request = |method: &str, params: Value| -> Value {
        next_id += 1;
        writeln!(stdin, "{}", json!({ "jsonrpc": "2.0", "id": next_id, "method": method, "params": params })).unwrap();
        writeln!(stdin, "{}", json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], next_id, "notifications get no reply");
        reply
    };
    let mut tool = |name: &str, arguments: Value| -> Result<Value, String> {
        let result = request("tools/call", json!({ "name": name, "arguments": arguments }))["result"].clone();
        let text = result["content"][0]["text"].as_str().unwrap().to_owned();
        if result["isError"] == true { Err(text) } else { Ok(serde_json::from_str(&text).unwrap()) }
    };

    let opened = tool("open_pdf", json!({ "path": input })).unwrap();
    let doc = opened["doc_id"].as_str().unwrap().to_owned();
    assert_eq!(opened["info"]["page_count"], 1);
    let markdown = tool("inspect_page", json!({ "doc_id": doc, "page": 1, "format": "markdown" })).unwrap();
    assert!(markdown["markdown"].as_str().unwrap().contains("<!-- p1/p0 -->\nInvoice 42"));
    let dom = tool("inspect_page", json!({ "doc_id": doc, "page": 1 })).unwrap();
    assert_eq!(dom["nodes"][0]["kind"], "paragraph");
    assert_eq!(dom["nodes"][0]["editable"], true);

    let edit = json!([{ "op": "replace_text", "node_id": "p1/p0", "text": "Invoice 43", "overflow": "auto" }]);
    let report = tool("apply_edits", json!({ "doc_id": doc, "page": 1, "ops": edit })).unwrap();
    assert_eq!(report["applied"], 1);
    let bad = json!([{ "op": "replace_text", "node_id": "p1/p0", "text": "€😀" }]);
    assert!(
        tool("apply_edits", json!({ "doc_id": doc, "page": 1, "ops": bad })).unwrap_err().contains("cannot encode")
    );
    assert!(
        tool("apply_edits", json!({ "doc_id": doc, "page": 1, "ops": [{ "op": "explode" }] }))
            .unwrap_err()
            .contains("invalid tool call")
    );
    assert!(tool("undo", json!({ "doc_id": "doc_9", "page": 1 })).unwrap_err().contains("unknown doc_id"));
    let hits = tool("search_pdf", json!({ "doc_id": doc, "query": "invoice 43" })).unwrap();
    assert_eq!(hits["hits"][0]["node_id"], "p1/p0");

    assert!(
        tool("redact", json!({ "doc_id": doc, "page": 1, "patterns": ["9876"] }))
            .unwrap_err()
            .contains("pending edits")
    );
    tool("undo", json!({ "doc_id": doc, "page": 1 })).unwrap();
    let redacted = tool("redact", json!({ "doc_id": doc, "page": 1, "patterns": ["9876"] })).unwrap();
    assert_eq!(redacted, json!({ "removed_ops": 1, "verified_clean": true }));
    let saved = tool("save_pdf", json!({ "doc_id": doc, "output_path": output })).unwrap();
    assert_eq!(saved["mode_used"], "compact");
    assert!(tool("save_pdf", json!({ "doc_id": doc, "output_path": input })).unwrap_err().contains("overwrite"));

    let tools = request("tools/list", json!({}));
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 9);
    assert_eq!(request("bogus/method", json!({}))["error"]["code"], -32601);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}
