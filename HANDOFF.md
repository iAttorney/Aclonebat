# Handoff — audit fixes (branch `fix/audit-perf-ux`)

## Done on this branch (builds, `cargo test --workspace` + clippy green)
1. `7d7a9f2` **Shared contract** — `PdeElement::Path(PathElement)`, `in_form` on `TextRun`/`ImagePlacement`,
   `PdePageContent.{crop_box, rotation}`, `NodeKind::{TableCell, Graphic}`, `PageDom.{view_box, rotation}`.
   Producers still emit the old shapes (crop_box = media_box, rotation 0, no paths yet).
2. `18cbae3` (merged) **Redaction**: removes image/form `Do`s and paths inside rects, `q…Q` isolation,
   plan/verify cover all node kinds, no panics on bad indices. New: `select_excisions`,
   `redact_page_content_with_patterns`, `RedactionPlan.needs_form_excision`.
   - TODO in core: call `redact_page_content_with_patterns` (pass patterns) instead of `redact_page_content`.
   - TODO: after any redaction, force a full (Compact) save — incremental would keep redacted bytes.

## Unfinished work — WIP commits on worktree branches (unverified, may not compile)
| Area | Branch / worktree | WIP commit |
|---|---|---|
| PDE extraction + write-back | `worktree-agent-a1219e0439f916e79` (`.claude/worktrees/agent-a1219e0439f916e79`) | `ce290a0` — new `pde/src/interp.rs`, `pde/src/font.rs`, cos geometry edits |
| Backend core/render/save/Tauri | `worktree-agent-a9cf7a0b62bf26458` | `becbc1b` — core rewrite in progress (~1.1k lines), render, cos save |
| Dissection tables/rules/perf | `worktree-agent-ac166537f4e00ddf6` | `6709f02` — new `rules.rs`, `tables.rs`, `graphics.rs`, `lines.rs` (not wired into lib.rs yet) |
| Frontend | `worktree-agent-ae219531abe278a9c` | `f6dd5e9` — app.js/index.html reworked; **CSS not done yet** |

Resume each by checking out its branch, running `cargo test --workspace` / `node --check apps/desktop/dist/app.js`,
finishing the remaining items below, then merging into `fix/audit-perf-ux`.

## Remaining task specs (per area)
**PDE** (`pde/lib.rs`, `move_ops.rs`, cos page-geometry fns only):
path extraction with q/Q + cm stack (skip `W n` clips); Form XObject recursion (`/Subtype`, `/Matrix`, own resources,
depth/cycle guard, nested elements `in_form=true`, op_index = page `Do`); image bbox = unit square × full CTM;
text bbox via Tm×CTM with Tz/Tc/Tw/Ts and real `/Widths`/CID `/W` (replace `chars×size×0.55`); fix TJ kern scale;
inherited MediaBox/CropBox/Rotate → fill `crop_box`/`rotation`; single-pass
`apply_page_op_edits(doc, page, &PageOpEdits{replacements: Vec<(Vec<usize>,String)>, deletions: Vec<usize>, moves: Vec<(Vec<usize>,f32,f32)>}) -> Result<Vec<String>, PdeError>`
(indices vs original stream; per-line distribution; encode through font Encoding/ToUnicode, `PdeError::Unencodable` instead of garbage);
fix move_ops `Td(+d) op Td(-d)` losing the advance.

**Dissection** (`dissect/**`, `ocr/**`): rules from paths (thin rects ≤2pt) as hard barriers; ruled-grid tables →
`Table` (text None, cells grid, ops = cells + border paths) followed by `TableCell` children `{table_id}/r{i}c{j}`;
whitespace tables tolerant of wrapped cells; aggregate other paths into ≤64 `Graphic` nodes, drop page backgrounds;
form-derived nodes get empty `source_op_indices` (read-only); paths never enlarge text bboxes;
`detect_gutter` O(S³) → projection sweep; rstar for overlap/trim/merge; compute segments once.

**Backend** (core, render, edit lib/reflow, cos save, mcp, cli, src-tauri):
keep `self.cos` pristine, build edited doc per `revision` from DOM diff (fixes stacked moves / broken undo);
derive move deltas from (x0, y1) so text edits don't move text; cache Pdfium (OnceLock) + loaded doc per revision,
fast PNG, LRU render cache, crop origin fix; Tauri commands async + `spawn_blocking`, `Arc<Mutex<..>>`,
`render_page_png` returns `tauri::ipc::Response` (ArrayBuffer), remove `render_live_preview_png`, add
`page_undo_depth(page)`, `save_pdf` refuses output == source ("Refusing to overwrite the original PDF…"),
`tauri-plugin-dialog` for `pick_pdf_file`; real incremental save (original bytes are a prefix);
core redaction: plan from original DOM, refuse with pending edits, re-baseline after; cap undo depth.

**Frontend** (`apps/desktop/dist/*`): remove `.page-wrap` width transition; CSS `transform: scale()` zoom
preview anchored at cursor, commit after idle; DPI from displayed size × devicePixelRatio (clamp, ~40MP cap);
request tokens for render/page load; smooth Ctrl+wheel (`exp(-deltaY·k)`); delegated overlay listeners +
id→element Map; **no z-index raise on hover** (made nested boxes unclickable); tables click-through, cells
selectable; graphics faint and only interactive in Move mode; map via `view_box` + rotation; `X` instead of
Tab for X-Ray; nested table cells in inspector; lazy JSON view; undo button via `page_undo_depth`;
read-only nodes disable Apply/Move; overwrite-refusal message in save menu.

## Original audit (for context)
Root causes: render path re-binds PDFium + re-parses file + PNG as JSON number array + sync main-thread commands;
live preview mutates base doc and re-applies edits; hover z-index; no path awareness in dissection; Form
XObjects treated as images; "incremental" save is a full rewrite; CropBox/Rotate ignored.
