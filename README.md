# Aclonebat

A **100% local, zero-network, memory-safe PDF editor** written in Rust — built for both humans (Tauri v2 desktop app) and LLMs/agents (CLI + local stdio MCP server).

## Highlights
- **Zero Network / 100% Local**: `aclonebat-core` has zero HTTP, socket, or telemetry dependencies.
- **One Core, Three Surfaces**:
  - **Desktop GUI** (`apps/desktop`): Tauri v2 + PDFium rendering, direct in-box text editing, X-Ray Semantic DOM overlay (`X`), Move Mode (`M`), `Ctrl+Scroll` zoom, `Ctrl+F` search, `Ctrl+Z` undo, and `Ctrl+K` command palette.
  - **CLI** (`aclonebat`): `info`, `inspect` (JSON / annotated Markdown), `search`, `render`, and `mcp`.
  - **Local Stdio MCP Server** (`aclonebat mcp`): Exposes `open_pdf`, `inspect_page`, `search_pdf`, `apply_edits`, `undo`, `redact`, `detect_scan`, `render_preview`, and `save_pdf`.
- **Clean PDF Dissection & Editing**:
  - COS parsing & prefix-preserving incremental saves (`lopdf`), `/ToUnicode` CMap & `/Widths` decoding, path/rule & Form XObject extraction, ruled & whitespace table detection, two-column reading order, true physical redaction (forces compact rewrite), and transactional undo.

## Workspace Layout
- `crates/aclonebat-core` — PDF engine (`pdf`, `font`, `content`, `rewrite`, `dissect`, `session`, `render`).
- `crates/aclonebat-cli` — `aclonebat` CLI + `aclonebat mcp` stdio server.
- `apps/desktop` — Tauri v2 desktop shell (`src-tauri/`) + zero-dependency local frontend (`dist/`).
- `ARCHITECTURE.md` — System design and clean-room architecture notes.
- `AGENTS.md` — Coding standards, lint policy, and verification commands.

## Build & Run

### Prerequisites
- Rust toolchain (edition 2024) + MSVC Build Tools on Windows.
- Local [PDFium](https://github.com/bblanchon/pdfium-binaries) shared library (`pdfium.dll` / `libpdfium.so` / `libpdfium.dylib`) placed next to the executable or pointed to via `ACLONEBAT_PDFIUM_LIB`.

### CLI & MCP
```bash
cargo build --release --workspace
./target/release/aclonebat info path/to/file.pdf
./target/release/aclonebat inspect path/to/file.pdf --page 1 --format markdown
./target/release/aclonebat mcp
```

### Desktop App
```bash
cargo build --release --manifest-path apps/desktop/src-tauri/Cargo.toml
# Place pdfium.dll next to apps/desktop/src-tauri/target/release/aclonebat-desktop.exe
```

## Verification
```bash
cargo test --workspace
cargo clippy --workspace --all-targets
cargo clippy --manifest-path apps/desktop/src-tauri/Cargo.toml --all-targets
node apps/desktop/tests/dense.mjs
node apps/desktop/tests/release.mjs path/to/sample.pdf
```
