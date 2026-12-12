# Aclonebat — End-to-End Operational Lag Audit & Handoff for Astra

**Branch**: `fix/audit-perf-ux` (HEAD `517f6b8`)  
**Benchmark repro**: `ME3252_cheat_sheet_5pt_v2.pdf` (355 KB, 2 pages, 5pt dense cheat sheet, 628 DOM nodes on page 1, ~15,000 single-glyph `TextRun`s, 1.26 MB raw `PageDom` JSON).  
**Rules**: Follow [AGENTS.md](AGENTS.md) strictly (clean, explicit, zero-magic code; prefer existing crates; 100% local / zero network; E2E-first verification).

---

## Executive Summary

Canvas hover/selection (`#hoverRing`/`#selectRing`) is now `< 3 ms` in isolation, **but real operational usage still feels laggy** across editing, moving, zooming, page switching, scrolling, and opening dialogs. Our full-stack audit identified **7 concrete bottlenecks** across Tauri IPC, Rust rendering/session locking, and frontend scroll/JSON/bitmap handling.

---

## Ranked Bottlenecks & Required Fixes

### P0-1. Single Global `Mutex<Option<DocumentSession>>` + Background Prefetch Starves User Actions
- **Where**: [apps/desktop/src-tauri/src/main.rs](apps/desktop/src-tauri/src/main.rs#L18-L167), [apps/desktop/dist/app.js](apps/desktop/dist/app.js#L644-L660)
- **Root Cause**: Every Tauri command (`inspect_page`, `render_page_png`, `apply_edits`, `undo_page`, `page_undo_depth`, `search_pdf`, `save_pdf`) acquires the same coarse `Arc<Mutex<Option<DocumentSession>>>`. 120 ms after a page loads, `scheduleNextPagePrefetch()` fires `inspect_page(page+1)` and `render_page_png(page+1)` which hold that mutex for **500–2,000 ms**, blocking foreground user actions (Apply, Move, Zoom, Undo, `page_undo_depth`) behind low-priority background work.
- **Fix**:
  1. Split session state from rendering/dissection locks (e.g., `RwLock` for read-only `CosDocument` / `dom_cache` reads, or a separate `Mutex<PdfRenderer>` + `Mutex<RenderCache>`), so `inspect_page`, `page_undo_depth`, and `apply_edits` never block behind a slow PDFium rasterization.
  2. Add **cancellation / preemption** for background prefetch (or a low-priority prefetch queue that yields immediately if a foreground `revision` or `page` changes).
  3. On `apply_edits` / `undo_page`, return the updated `UiPageDom` + `undo_depth` directly in the same response instead of making 3 separate IPC round-trips (`apply_edits` → `inspect_page` → `page_undo_depth`).

### P0-2. 1.26 MB JSON IPC Payload on Every `inspect_page` / `apply_edits` / `undo_page`
- **Where**: [apps/desktop/src-tauri/src/main.rs](apps/desktop/src-tauri/src/main.rs#L50-L62), [crates/aclonebat-dissect/src/lib.rs](crates/aclonebat-dissect/src/lib.rs#L22-L32)
- **Root Cause**: `ME3252_cheat_sheet_5pt_v2.pdf` page 1 serializes to **1,262,266 bytes (1.26 MB)** of JSON — >90% of which is `source_op_indices: Vec<usize>` (tens of thousands of per-glyph operator indices). The desktop frontend **never uses the actual indices** — it only checks `source_op_indices.length > 0` to know whether a node is editable! Every open, page switch, Apply, Move, and Undo clones, JSON-serializes, transfers, and `JSON.parse()`s 1.26 MB on the WebView2 UI thread.
- **Fix**:
  - Return a slim `UiPageDom` / `UiDomNode` DTO from Tauri commands (`editable: bool` instead of `source_op_indices: Vec<usize>`), keeping `source_op_indices` strictly inside `aclonebat-core`.
  - Expected win: IPC payload drops from **1.26 MB → ~55 KB (~22× smaller)**, cutting IPC + `JSON.parse` + Inspector JSON-view latency dramatically.

### P0-3. Full-Page High-DPI PNG Encode + Decode on Every Zoom, Edit, and Move
- **Where**: [crates/aclonebat-render/src/lib.rs](crates/aclonebat-render/src/lib.rs#L16-L245), [apps/desktop/dist/app.js](apps/desktop/dist/app.js#L554-L612)
- **Root Cause**:
  1. `MAX_OUTPUT_PIXELS = 40_000_000.0` (40 MP). On a 5pt cheat sheet zoomed to 250–350% on a HiDPI monitor, PDFium rasterizes a 15–30 MP (60–120 MB RGBA) full-page bitmap, CPU PNG-encodes all 60–120 MB (`encode_png_fast` still takes 300–900 ms on dense text), copies a 5–12 MB PNG over IPC, and forces WebView2 `Image.decode()` + GPU texture upload of the entire 60–120 MB image.
  2. When zooming or editing, the user only sees the **visible viewport**, yet we rasterize, PNG-encode, transfer, and decode the entire off-screen page.
- **Fix**:
  1. Lower full-page cap for interactive display to a sane budget (e.g., `MAX_INTERACTIVE_PIXELS = 8_000_000` ~8 MP, or max 216–288 DPI for full-page), AND/OR support **viewport-cropped rendering** (`render_page_png(page, dpi, crop_pdf_rect)`) when zoomed > 150% so PDFium only renders the visible screen region + 25% overscan!
  2. For Tauri IPC display frames, avoid PNG deflate overhead altogether (or use an ultra-fast format: raw RGBA drawn to a `<canvas>` via `ImageData` / `createImageBitmap`, or uncompressed BMP / fast JPEG) — PNG encode/decode is pure wasted CPU for an in-memory localhost IPC frame! Keep PNG encoding only for CLI `render` / MCP `render_preview`.

### P1-4. Full `CosDocument` Deep-Clone + Full PDF Serialization + PDFium Reload on Every Edit/Move
- **Where**: [crates/aclonebat-core/src/lib.rs](crates/aclonebat-core/src/lib.rs#L353-L390), [crates/aclonebat-render/src/lib.rs](crates/aclonebat-render/src/lib.rs#L247-L265)
- **Root Cause**: Every single `Apply` or `Move` bumps `revision`, invalidates `self.edited`, deep-clones the entire `lopdf::Document` (`self.cos.clone()` — every font, image, and page stream in the PDF!), re-applies all dirty pages' edits from scratch, serializes the whole PDF (`doc.to_bytes()`), and forces PDFium to drop and re-parse the entire PDF from scratch.
- **Fix**:
  - For live preview of a single edited page, build an **incremental delta** appended to the cached base PDF bytes (`base_bytes` + only the single modified page stream + delta xref) instead of deep-cloning and re-serializing every untouched font/image/page in the document!
  - Even better: keep a cached `base_bytes: Arc<Vec<u8>>` of the pristine file and only serialize the modified page's `/Contents` stream object.

### P1-5. Synchronous Scroll-Event Reflows While Editor Is Open
- **Where**: [apps/desktop/dist/app.js](apps/desktop/dist/app.js#L2658-L2659), `repositionEditor()` / `positionEditor()`
- **Root Cause**: `el.stageScroll.addEventListener("scroll", repositionEditor)` runs synchronously on every scroll event and calls `canvas.getBoundingClientRect()` + `el.stageScroll.getBoundingClientRect()` (forcing layout) on every frame while `#editPanel` is open.
- **Fix**:
  - Coalesce `repositionEditor` into a single `requestAnimationFrame` on scroll, and compute `#editPanel` position using `el.stageScroll.scrollLeft` / `scrollTop` + cached `overlayWidth` / `overlayHeight` (zero `getBoundingClientRect()` during scroll!).

### P1-6. `hitTest()` Linear Scan Over All Boxes on Every Hover Frame
- **Where**: [apps/desktop/dist/app.js](apps/desktop/dist/app.js#L834-L848)
- **Root Cause**: `hitTest()` linearly scans all `hitBoxes` (628–2,000+ boxes) on every pointer move. While rAF-throttled, on dense pages a simple 2D spatial hash grid (e.g., 16×16 bucket grid over normalized `[0..1]×[0..1]` page coords) reduces hover hit-testing from `O(N)` to `O(1)` (~3–5 candidate checks).

### P2-7. Slow PowerShell Subprocess for `Browse…` File Dialog
- **Where**: [apps/desktop/src-tauri/src/main.rs](apps/desktop/src-tauri/src/main.rs#L179-L199)
- **Root Cause**: Spawning `powershell.exe -NoProfile -STA` + loading `System.Windows.Forms` adds **500–900 ms** of lag every time the user clicks **Browse…**.
- **Fix**: Call Win32 `GetOpenFileNameW` directly via `windows-sys` (already in `Cargo.lock` — zero new crates, zero network) or `rfd` so the native Windows file picker opens in `< 10 ms`.

---

## E2E Verification Targets (Per `AGENTS.md`)

Do not add granular per-helper unit tests. Verify end-to-end on the **release build** (`cargo build --release --offline --manifest-path apps/desktop/src-tauri/Cargo.toml`, with `pdfium.dll` next to `aclonebat-desktop.exe`) and real `ME3252_cheat_sheet_5pt_v2.pdf`:
1. `cargo test --workspace --offline` and `cargo clippy --workspace --all-targets --offline` — 0 failures, 0 warnings.
2. **Real-PDF E2E latency check** (`ME3252_cheat_sheet_5pt_v2.pdf`, release mode):
   - `inspect_page` UI DTO payload `< 100 KB` (down from 1.26 MB).
   - `apply_edits` + `render_page` round-trip at 200% zoom `< 150 ms`.
   - Page 1 → Page 2 switch (with warmed cache) `< 50 ms`, and foreground edits never stall behind background prefetch.
3. **Desktop UI E2E** (`node apps/desktop/tests/dense.mjs`):
   - All assertions pass (`< 16 ms` selection, 60 FPS zoom, 0 console/CSP errors).
