# Aclonebat — Architecture & Clean-Room Design Specification

**Aclonebat** is a 100% local, zero-network, memory-safe PDF editor and document engine written in **Rust**, designed to match and surpass Adobe Acrobat DC's PDF dissection and editing capabilities while being **easier for humans to use** and **first-class for LLMs and coding agents**.

---

## Part 1: Deep-Dive — How Acrobat DC Actually Reconstructs & Edits PDFs

Static REA and `.rdata` RTTI analysis of Adobe Acrobat DC's [MakeAccessible.api](file:///C:/Program%20Files/Adobe/Acrobat%20DC/Acrobat/plug_ins/MakeAccessible.api) (6.8 MB), [TouchUp.api](file:///C:/Program%20Files/Adobe/Acrobat%20DC/Acrobat/plug_ins/TouchUp.api) (11.8 MB), and [Acrobat.dll](file:///C:/Program%20Files/Adobe/Acrobat%20DC/Acrobat/Acrobat.dll) (85.9 MB) reveals that Acrobat solves the "PDF is fixed-layout, not editable" problem through **two distinct reconstruction pipelines** sitting above its low-level `COS → PDModel → PDE` stack:

### 1.1 The Layout Dissection Pipeline (`MakeAccessible.api` — `gg*` Engine)
When a PDF is untagged (or poorly tagged), Acrobat runs a 6-stage geometric + ML pipeline to turn raw positioned glyphs and vector paths into a logical document tree:

1. **Noise & Artifact Filtering**: Strips invisible/covered/white/background vector graphics (`ggRmvWhiteGraphics`, `ggRmvBkgdGraphics`, `ggRmvCoveredGraphics`, `ggRmvInvGraphics`), watermarks (`ggRemoveWatermarks`), and line numbers (`ggRmvLineNumbers`); computes clipping spans (`ggCreateClipSpans`); detects pages needing OCR (`ggNeedOCR`, `ggGatherOCRData`).
2. **Primitive Normalization**: Expands and merges fragmented text runs (`ggInitialExpandTextRuns` → `ggCompressTextRuns`), fixes kerning splits (`ggCheckKerning`), normalizes mid-word font changes (`ggFixFontChanges`), strips duplicate spaces (`ggRemoveExtraSpaces`), and resolves end-of-line hyphens (`ggModifyHyphen`).
3. **Word, Line, & Sentence Grouping**: Reconstructs words (`ggCreateWords`, `ggAddWordBreaks`), breaks/sorts/orders text lines (`ggBreakLines`, `ggCorrectTextLine`, `ggSortLines`, `ggOrderTextLines`), handles typographic edge cases like drop caps (`ggDropCapKS`, `ggRaisedCapKS`) and CJK ruby/warichu (`ggFindRubyWarichu`).
4. **Spatial Segmentation (Columns, Tables, Figures)**:
   - Detects orthogonal vector rules and borders (`ggOrthogonalLines`, `ggComplexBorder`, `ggGrid`) for ruled tables (`ggCreateTableFromCoords`, `ggMakeRowsAndCells`, `ggCreateRegionsInTableCells`).
   - Detects **borderless (whitespace) tables** via column-alignment heuristics (`ggFindWSTableKS` → `ggGroupWSTableKS` → `ggCreateWSTableKS`).
   - Detects columns and regions (`ggFindTextSeparators`, `ggFindRegions`, `columnSet`, `ggColumnInfo`) assisted by a tensor-based page segmentation model (`M::ggPageSegTensor`, `ggClassScores`).
5. **Cross-Page Semantics**: Compares pagination across pages (`ggComparePagination`) to classify repeating headers, footers, and page numbers as artifacts (`ggFindPageNumKS`, `ggFindDocArtifacts`, `ggMarginArtifacts`), while inferring heading hierarchy (`ggHeadingSequence`), lists (`ggList`), TOCs (`ggFindTOCKS`), and form fields (`ggAnalyzeForm`, `ggRecFormField`).
6. **Reading Order & Tag Writing**: Orders regions/figures/annotations (`ggOrderAreas`, `ggOrderRegions`, `ggOrderFigures`) and writes `/StructTreeRoot` via `InfStructWriter` → `PDSWrite`.

### 1.2 The Live Editing & Write-Back Engine (`TouchUp.api`)
When the user enters **Edit PDF**, `TouchUp.api` builds an interactive, mutable DOM over the page's `PDEContent`:

- **Editable DOM Hierarchy**: `DocumentDomNode → PageDomNode → SectionDomNode → {ColDomNode, AsideDomNode, TableDomNode, ListDomNode, ParagraphDomNode, ImageDomNode, CompositeDomNode}`, spatially indexed by `PageRectTree` (`UPageRectTree`) + `BBoxContentFilter`.
- **Two Separate Editors**:
  - **Text Editor (`PDFTextEditor` + `jfTextEditor`)**: Wraps each editable text block in a live rich-text frame (`TextWrapLayout::{TextBlock, Paragraph, Line, LogicalRun, Run}`, `jfTextFrame`, `jfTextLayoutDriver`, `jfTextFrameCaret`). Uses **HarfBuzz** + **FriBidi** + **ICU 71** + **Adobe WorldReady/Optyca** (`OptycaImpl`, `WR_TUPDeComposer`) for complex script shaping, BiDi, and line wrapping.
  - **Object Editor (`PDFObjectEditor`)**: Handles image/vector transforms, cropping, clipping, replacement, and inline-vs-floating transitions (`MakeInlineUndoData`, `MakeFloatingUndoData`, `CropObjectsUndoData`, `TextBoxMatrixOpUndoData`).
- **The Hardest Part — Font & Encoding Translation**: Embedded PDF fonts are usually **subsetted** (containing only the glyphs originally used on the page) with custom encodings. `TouchUp.api` uses `WRToUnicodeTranslatorImpl` to decode PDF glyph IDs to Unicode for editing, and `WRFromUnicodeTranslatorImpl` + `AcroFontService` + `SystemFontList` + `FontDBAccessor` to re-encode edited Unicode back to glyphs — falling back to a metric-matched system font when newly typed characters aren't in the PDF's subset.
- **Transactional Write-Back**: `PDEWriteManager` serializes modified `DomNode`s back into `PDEContent` (`PDFEditWrite` / `PagePDEContent` HFTs), updating the page's `/Contents` stream, `/Resources`, and `/StructTreeRoot`, while `SelectionSerializer` maintains granular undo/redo records.

---

## Part 2: Language Choice — Rust vs. Go

**Recommendation: Rust.**

| Requirement | Rust | Go |
| :--- | :--- | :--- |
| **Memory safety on untrusted PDFs** | Compile-time memory safety, zero GC pauses on 1,000-page COS graphs | Memory safe, but GC pressure on millions of small COS/glyph objects |
| **Font parsing, shaping & subsetting** | Best-in-class pure-Rust stack: `read-fonts`, `write-fonts`, `subsetter` (Typst), `harfrust`/`rustybuzz`, `parley`, `unicode-bidi` | `go-text/typesetting` exists, but lacks mature pure-Go font subsetting and rich-text layout |
| **PDF rendering (local)** | Pure-Rust `hayro` + `vello`/`tiny-skia`, or statically linked local `pdfium-render` | Requires CGo to MuPDF/PDFium with per-call CGo overhead |
| **Local offline OCR / ML layout** | `ort` (local ONNX Runtime: DocLayout-YOLO, PaddleOCR) or pure-Rust `ocrs` | Requires CGo wrappers |
| **Single binary GUI + CLI + MCP** | Cargo workspace shares `aclonebat-core` across Native GUI (`egui`/`GPUI`/Tauri v2), CLI, and local stdio MCP (`rmcp`) | Good for CLI/MCP, weaker native desktop GUI ecosystem |
| **Zero-network guarantee** | Enforceable at compile time (no HTTP/network crates in `Cargo.toml`) | Possible, though stdlib `net/http` is always linked |

---

## Part 3: Aclonebat System Architecture

### 3.1 Core Design Principles
1. **100% Local, Zero Network**: `aclonebat-core` has **zero network dependencies**. No telemetry, no cloud fonts, no account logins, no background updaters.
2. **One Core, Three Surfaces**: A single Rust engine (`aclonebat-core`) powers the **Desktop GUI**, the **CLI**, and the **Local MCP Server**. Every action a human can perform in the UI is an identical, deterministic operation an LLM can invoke via CLI or MCP.
3. **Stable Semantic Addressing**: Both humans and LLMs operate on a clean, typed **Semantic Document DOM** with deterministic IDs (e.g., `p1/b3`, `p1/t0/r2/c1`, `p1/img0`), eliminating raw PDF coordinate guesswork.
4. **Transactional & Non-Destructive**: All edits execute inside explicit transactions with full undo/redo, layout-overflow diagnostics, visual before/after PNG verification, and **incremental PDF save** by default (untouched pages remain byte-for-byte intact).

### 3.2 High-Level Architecture Diagram

```mermaid
flowchart TD
    subgraph Surfaces["Three First-Class Interfaces (Zero Network)"]
        GUI["aclonebat-ui<br/>Tauri v2 Direct-Manipulation GUI<br/>(OS WebView2, Zero Bundled Chromium)"]
        CLI["aclonebat-cli<br/>Composable JSON/Markdown CLI<br/>(--json, --dry-run, batch patches)"]
        MCP["aclonebat-mcp<br/>Local Stdio MCP Server (rmcp)<br/>Resources + Tools + Visual Diffs"]
    end

    subgraph Core["aclonebat-core (Pure Rust Workspace)"]
        TX["Transaction & Undo Manager<br/>Command Log, Snapshots, Diffs"]
        DOM["Layer 4: Semantic Edit DOM<br/>Document → Page → Section/Col/Para/Table/List/Image<br/>Spatial R-Tree Index (rstar)"]
        DIS["Dissector Engine<br/>Geometric Heuristics + Optional Local ONNX Layout<br/>+ Offline OCR (ocrs / ONNX)"]
        EDT["Live Edit & Layout Engine<br/>parley + harfrust + unicode-bidi<br/>Font Matcher & Subsetter (write-fonts / subsetter)"]
        PDE["Layer 3: PDE Display List<br/>Mutable Content Stream Tree<br/>Text, Path, Image, FormXObj, Clip, MarkedContent"]
        PD["Layer 2: PDModel<br/>Pages, Fonts, ColorSpaces, Annots, Forms,<br/>StructTree, Redaction Exciser"]
        COS["Layer 1: COS Engine<br/>Streaming Lexer/Parser, XRef, Object Graph,<br/>Incremental & Compact Writer"]
        REN["Local Renderer<br/>PDFium (pdfium-render, local bundled lib)<br/>Canvas Tiles + Region PNG Snapshots"]
    end

    GUI --> TX
    CLI --> TX
    MCP --> TX
    TX --> DOM
    TX --> EDT
    DOM <--> DIS
    DOM <--> EDT
    DIS --> PDE
    EDT --> PDE
    PDE <--> PD
    PD <--> COS
    PD --> REN
    DOM -.->|"Live Edit Overlays"| REN
```

---

## Part 4: The 5-Layer Rust Workspace Layout

```text
aclonebat/
├── Cargo.toml                      # Workspace manifest
├── crates/
│   ├── aclonebat-cos/              # Layer 1: COS parser, xref, streams, incremental/full writer
│   ├── aclonebat-pd/               # Layer 2: PDDoc, PDPage, Fonts, Annots, AcroForm, StructTree, Redact
│   ├── aclonebat-pde/              # Layer 3: Content-stream interpreter -> mutable PDE display list -> writer
│   ├── aclonebat-dissect/          # Layer 4a: Geometric + optional local ONNX layout & table/column/list dissector
│   ├── aclonebat-ocr/              # Layer 4b: Offline OCR (ocrs / local ONNX) -> aligned invisible/editable text
│   ├── aclonebat-edit/             # Layer 5: Semantic DOM, R-Tree spatial index, parley/harfrust reflow, font subsetter, undo
│   ├── aclonebat-render/           # Local page/region rasterizer (PNG/RGBA tiles + overlay compositor)
│   ├── aclonebat-core/             # Unified Session/Transaction facade + JSON Patch schema
│   ├── aclonebat-cli/              # `aclonebat` CLI binary
│   ├── aclonebat-mcp/              # `aclonebat mcp` local stdio MCP server
│   └── aclonebat-ui/               # Desktop GUI (direct manipulation, zero-clutter UX)
└── tests/
    └── corpus/                     # Golden PDFs (multi-column, tables, CJK/RTL, forms, scanned, encrypted)
```

### Key Technical Solutions in Each Layer

1. **Layer 1 (`aclonebat-cos`) — Lossless Incremental Save**:
   - Tracks dirty indirect objects (`HashSet<ObjId>`).
   - Default save appends an **incremental update** (new objects + delta xref table + trailer) — fast, preserves existing digital signatures/metadata, and leaves untouched pages byte-identical.
   - "Save Compact / Optimize" runs a mark-and-sweep garbage collector (`CosGraphWalker`), deduplicates identical streams/XObjects by SHA-256, and rewrites clean cross-reference streams.

2. **Layer 3 (`aclonebat-pde`) — Round-Trip Content Stream Fidelity**:
   - Parses `/Contents` (and nested Form XObjects) into a tree of `PdeElement::{TextRun, Path, Image, Form, Shading, MarkedContent}` with full graphics state (`CTM`, clip stack, fill/stroke color, font, size, char/word spacing, rise).
   - **Targeted Rewrite**: When only one `ParagraphNode` on a page is edited, only the PDE elements belonging to that node are replaced in the page's display list; all untouched vector art, shadings, and neighboring text runs are preserved verbatim.

3. **Layer 4 (`aclonebat-dissect`) — Hybrid Dissection (Tagged + Geometric + Local ML)**:
   - **Fast Path (Tagged PDFs)**: If `/StructTreeRoot` is present and valid, maps `MCID`s directly to Semantic DOM nodes.
   - **Geometric Path (Untagged PDFs — clean-room equivalent of Acrobat's `gg*`)**:
     1. *Filter*: Discard zero-opacity, off-page, and covered background paths; detect repeating cross-page headers/footers/page numbers via page-to-page bounding-box diffing.
     2. *Glyph → Word → Line*: Merge `TJ` kerning splits using font space-width thresholds; group baseline-aligned runs into lines; detect and de-hyphenate line wraps.
     3. *Spatial Index*: Index lines, images, and orthogonal vector rules in an **`rstar` R-Tree**.
     4. *Structure*: Detect columns (vertical whitespace rivers / X-projection histograms), ruled tables (intersecting H/V lines), borderless tables (aligned tab-stop columns across ≥3 rows), lists (bullet/number regex + hanging indent), and paragraphs (leading, indent, font-style deltas).
   - **Optional Local ML Boost**: An offline ONNX model (e.g., DocLayout-YOLO via `ort`) can be toggled on for complex magazine/academic multi-column layouts, fused with the geometric boxes.

4. **Layer 5 (`aclonebat-edit`) — Reflow, Font Subsetting & True Redaction**:
   - **Reflow Engine**: Uses `parley` + `harfrust` + `unicode-bidi` to lay out edited paragraphs inside their bounding box (with configurable overflow policy: `expand_down`, `shrink_to_fit`, `reflow_column`, or `warn`).
   - **Smart Font Strategy**:
     1. If all new characters exist in the PDF's embedded font (verified via `ToUnicode` + font cmap), reuse the exact embedded font and glyph IDs.
     2. If characters are missing (common with subsetted PDFs), search local OS fonts (`fontdb`) by PostScript name / PANOSE / width metrics, substitute cleanly, and embed a **minimal subset** via `subsetter` + `ToUnicode` CMap so the resulting PDF remains searchable and portable.
   - **True Physical Redaction**: Unlike naive tools that draw a black rectangle over text, Aclonebat's redactor queries the `rstar` R-Tree for every `PdeElement` intersecting the redaction rect, **excises intersecting glyphs/runs, clips intersecting vector paths, and masks intersecting raster pixels**, then strips matching metadata/hidden text.

---

## Part 5: Human UX — Easier Than Acrobat

Acrobat hides everyday tasks behind 40+ modal "Apps" and cloud upsells. Aclonebat uses a **single, calm, direct-manipulation workspace**:

- **Zero Mode-Switching**: Open a PDF and immediately select text, click any paragraph to edit inline, drag an image to resize/crop, or press `Ctrl+K` for the command palette (Merge, Split, Redact, OCR, Compress, Export Markdown/JSON).
- **X-Ray Layer Toggle (`Tab`)**: Instantly toggle visual overlays showing the dissected Semantic DOM (paragraph boxes, table grids, reading order numbers, font badges) with one-click **Merge Boxes / Split Box / Lock Box** handles — fixing Acrobat's #1 editing annoyance.
- **Instant Local Startup**: <100ms cold start, GPU-accelerated smooth zoom/pan, zero background daemons or updaters.

---

## Part 6: LLM-Native Architecture (First-Class Agent Interface)

Aclonebat treats LLMs as **first-class users** via two local interfaces powered by `aclonebat-core`:
1. **`aclonebat` CLI** (deterministic JSON output, exit codes, stdin patch streams)
2. **`aclonebat mcp`** (local **stdio MCP server** via `rmcp` — zero ports, zero network)

### 6.1 Token-Efficient Semantic Representation
Instead of dumping 500 KB of raw PDF operators, `inspect_dom` returns a compact, addressable tree (in JSON or annotated Markdown):

```json
{
  "doc_id": "doc_9f2a",
  "pages": 12,
  "page": 1,
  "size_pt": [612.0, 792.0],
  "nodes": [
    {
      "id": "p1/h1_0",
      "kind": "heading",
      "level": 1,
      "bbox": [72.0, 700.0, 540.0, 728.0],
      "style": { "font": "Helvetica-Bold", "size": 20.0, "color": "#111111" },
      "text": "Q4 Financial Summary",
      "editable": true,
      "font_subset_complete": false
    },
    {
      "id": "p1/tbl_0",
      "kind": "table",
      "bbox": [72.0, 480.0, 540.0, 660.0],
      "rows": 4,
      "cols": 3,
      "cells": [
        { "id": "p1/tbl_0/r0c0", "text": "Region" },
        { "id": "p1/tbl_0/r0c1", "text": "Revenue" },
        { "id": "p1/tbl_0/r0c2", "text": "YoY" }
      ]
    }
  ]
}
```

### 6.2 Core MCP / CLI Tool Surface

| Tool / Command | Purpose | LLM Safety & Ergonomics |
| :--- | :--- | :--- |
| `open_pdf(path)` | Opens PDF into a local session | Returns `doc_id`, page count, outline, form fields, tagged/scanned status |
| `inspect_page(doc_id, page, format="json"\|"markdown", detail="summary"\|"full")` | Dissects page into Semantic DOM with stable `node_id`s | Token-budgeted; filterable by `bbox` or `kind` (`table`, `form`, `image`, `heading`) |
| `search_pdf(doc_id, query, regex=false)` | Finds matching text across all pages | Returns exact `node_id`, snippet, and `bbox` |
| `apply_edits(doc_id, ops[], dry_run=false)` | Applies batch semantic edits (`replace_text`, `edit_cell`, `insert_block`, `delete_node`, `move_node`, `fill_form`, `add_annot`) | Runs inside a transaction; returns **overflow warnings**, **font fallback notices**, and **shifted bboxes** |
| `redact(doc_id, targets[], label=null)` | Physically excises text/paths/images under `node_id`s, regexes, or `bbox`es | Returns verification report confirming 0 residual matching glyphs/strings |
| `ocr_pages(doc_id, pages[], lang="eng")` | Runs local offline OCR on scanned pages | Generates aligned, editable DOM nodes |
| `render_preview(doc_id, page, bbox=null, dpi=150, diff_against="original")` | Renders page or cropped region to a local PNG (or side-by-side before/after diff) | Enables **multimodal LLMs to visually verify** their own edits before saving |
| `undo(doc_id, steps=1)` / `rollback(doc_id)` | Reverts edits cleanly | Safe exploration without file corruption |
| `save_pdf(doc_id, output_path, mode="incremental"\|"compact")` | Writes modified PDF to disk | Never overwrites original unless explicitly requested |

### 6.3 Example Agent Workflow
1. Agent calls `open_pdf("invoice.pdf")` → sees 1 page, untagged, native text.
2. Agent calls `inspect_page(doc_id, 1, format="json")` → receives `p1/tbl_0/r2c2` (`"$1,200.00"`).
3. Agent calls `apply_edits(doc_id, [{ op: "replace_text", node_id: "p1/tbl_0/r2c2", text: "$1,450.00", overflow: "shrink_to_fit" }])` → returns `{ ok: true, overflow: false, font_reused: true }`.
4. Agent calls `render_preview(doc_id, 1, bbox=[300, 450, 560, 520], diff_against="original")` → visually verifies alignment & font match.
5. Agent calls `save_pdf(doc_id, "invoice_updated.pdf", mode="incremental")`.

---

## Part 7: Phased Implementation Roadmap

1. **Phase 1 — Foundation (`cos` + `pd` + `pde` + `cli`)**:
   - COS parser/incremental writer, `PdeContent` display-list extractor, text/image/path inspection, page-to-PNG local rendering.
2. **Phase 2 — Dissector & Semantic DOM (`dissect` + `mcp`)**:
   - R-Tree spatial index, word/line/paragraph/column/table/list reconstruction, stable `node_id`s, local stdio MCP server (`open_pdf`, `inspect_page`, `search_pdf`, `render_preview`).
3. **Phase 3 — Live Editing, Reflow & Font Subsetting (`edit`)**:
   - `parley` + `harfrust` text reflow, `subsetter` font fallback/embedding, targeted `PdeContent` rewrite, transactional undo/redo, true physical redaction, form filling.
4. **Phase 4 — Offline OCR & Local ML (`ocr`)**:
   - Integrate `ocrs` / `ort` (local ONNX) for scanned-page OCR and optional ML layout segmentation.
5. **Phase 5 — Desktop GUI (`ui`)**:
   - Direct-manipulation canvas, X-Ray DOM overlay, inline rich-text editing, `Ctrl+K` command palette, built-in side-by-side diff viewer.
