# AGENTS.md — Aclonebat Engineering Rules & Conventions

This file defines mandatory coding standards and architectural invariants for all contributors and AI coding agents working on **Aclonebat**.

## 1. Core Coding Rules
- **Keep code clean and efficient — no magical code.**
  - Prefer explicit, straightforward control flow, clear data structures, and readable function signatures over clever abstractions, macro magic, hidden global state, or implicit side effects.
  - Keep functions focused and small; avoid over-engineering or speculative layers that aren't immediately used.
  - Return structured errors (`thiserror` in libraries, `anyhow` only at binary boundaries like CLI/MCP/UI) — never silently swallow errors or `.unwrap()` on untrusted PDF input.
- **Prefer existing packages over reinventing the wheel.**
  - Before implementing non-trivial functionality (PDF parsing, compression, font parsing/subsetting, text shaping, spatial indexing, CLI parsing, MCP protocol, image encoding, OCR), check if a well-maintained Rust crate (or npm package for the Tauri frontend) already solves it cleanly.
  - Only write custom code for Aclonebat's domain logic (dissection heuristics, Semantic DOM, targeted PDE rewrite, transactional editing, and UX/LLM ergonomics).

## 2. Hard Architectural Invariants
- **100% Local, Zero Network**:
  - `aclonebat-core` and all engine crates (`cos`, `pd`, `pde`, `dissect`, `ocr`, `edit`, `render`) MUST NOT depend on any HTTP client, network socket, or telemetry crate.
  - No cloud services, no remote font downloads, no update checkers.
- **One Core, Three Surfaces**:
  - All document operations live in `aclonebat-core`.
  - `aclonebat-ui` (Tauri v2), `aclonebat-cli`, and `aclonebat-mcp` (local stdio MCP) are thin adapters over `aclonebat-core` and MUST NOT duplicate PDF logic.
- **Rendering vs. Editing Split**:
  - **PDFium (`pdfium-render`)** owns high-fidelity local page/region rasterization (viewing + LLM visual diffs).
  - **Rust engine (`lopdf` + `aclonebat-pde` + `aclonebat-edit`)** owns COS/PDE dissection, Semantic DOM, text reflow, font subsetting, true physical redaction, and incremental PDF writes.
- **Non-Destructive & Transactional**:
  - Never overwrite a user's original PDF in place unless explicitly requested.
  - Default saves use incremental PDF updates; untouched pages stay intact.
  - All edits execute through the transaction/undo layer so both humans and LLMs can preview diffs and roll back safely.

## 3. Approved Stack & Crates
- **COS / Low-Level PDF**: `lopdf`
- **Local Rendering**: `pdfium-render` (with local bundled `pdfium.dll` / `libpdfium`)
- **Spatial Indexing**: `rstar`
- **Text Shaping & Layout**: `parley`, `harfrust` (or `rustybuzz`), `unicode-bidi`, `fontdb`
- **Font Parsing & Subsetting**: `read-fonts`, `write-fonts`, `subsetter`
- **Images**: `image`
- **Local OCR / ML**: `ocrs` / `ort` (offline ONNX Runtime)
- **Serialization & Errors**: `serde`, `serde_json`, `thiserror`, `anyhow`
- **CLI**: `clap`
- **Local MCP Server**: `rmcp` (stdio transport only)
- **Desktop UI**: Tauri v2 (`tauri`)

## 4. Verification & Testing
- **Prefer end-to-end (E2E) tests over granular unit tests.**
  - Do not write unit tests for every small helper or isolated feature.
  - Focus test coverage on realistic E2E flows (e.g., open → dissect → edit/move/redact → save → reload & verify, plus desktop UI E2E checks for user interactions).
- Run `cargo test --workspace` and `cargo clippy --workspace --all-targets` before considering a change complete.
