"use strict";

/*
 * Aclonebat desktop frontend.
 * All document work goes through Tauri v2 commands in src-tauri/src/main.rs.
 * Without Tauri (a plain browser) the same UI runs against synthetic demo data.
 *
 * Backend commands are async and may complete out of order, so every request
 * that updates the page (DOM, bitmap, undo depth, search) carries a token and
 * stale responses are dropped.
 */

// ---------------------------------------------------------------------------
// Elements and state
// ---------------------------------------------------------------------------

const el = {
  pdfPathInput: document.getElementById("pdfPathInput"),
  openBtn: document.getElementById("openBtn"),
  browseBtn: document.getElementById("browseBtn"),
  searchInput: document.getElementById("searchInput"),
  searchBtn: document.getElementById("searchBtn"),
  searchCount: document.getElementById("searchCount"),
  searchPrevBtn: document.getElementById("searchPrevBtn"),
  searchNextBtn: document.getElementById("searchNextBtn"),
  undoBtn: document.getElementById("undoBtn"),
  prevPageBtn: document.getElementById("prevPageBtn"),
  nextPageBtn: document.getElementById("nextPageBtn"),
  pageLabel: document.getElementById("pageLabel"),
  zoomOutBtn: document.getElementById("zoomOutBtn"),
  zoomInBtn: document.getElementById("zoomInBtn"),
  zoomLabelBtn: document.getElementById("zoomLabelBtn"),
  xrayBtn: document.getElementById("xrayBtn"),
  moveBtn: document.getElementById("moveBtn"),
  inspectorBtn: document.getElementById("inspectorBtn"),
  saveBtn: document.getElementById("saveBtn"),
  saveMenu: document.getElementById("saveMenu"),
  savePathInput: document.getElementById("savePathInput"),
  saveError: document.getElementById("saveError"),
  saveIncrementalBtn: document.getElementById("saveIncrementalBtn"),
  saveCompactBtn: document.getElementById("saveCompactBtn"),
  paletteBtn: document.getElementById("paletteBtn"),
  demoBanner: document.getElementById("demoBanner"),
  pageLoading: document.getElementById("pageLoading"),
  stageScroll: document.getElementById("stageScroll"),
  emptyState: document.getElementById("emptyState"),
  pageWrap: document.getElementById("pageWrap"),
  pageImage: document.getElementById("pageImage"),
  overlayCanvas: document.getElementById("overlayCanvas"),
  hoverRing: document.getElementById("hoverRing"),
  hoverRingLabel: document.getElementById("hoverRingLabel"),
  selectRing: document.getElementById("selectRing"),
  editPanel: document.getElementById("editPanel"),
  editCloseBtn: document.getElementById("editCloseBtn"),
  editNodeId: document.getElementById("editNodeId"),
  editTextarea: document.getElementById("editTextarea"),
  editReport: document.getElementById("editReport"),
  dryRunBtn: document.getElementById("dryRunBtn"),
  applyBtn: document.getElementById("applyBtn"),
  inspector: document.getElementById("inspector"),
  inspectorCollapseBtn: document.getElementById("inspectorCollapseBtn"),
  inspectorExpandBtn: document.getElementById("inspectorExpandBtn"),
  nodeCountLabel: document.getElementById("nodeCountLabel"),
  inspectorMeta: document.getElementById("inspectorMeta"),
  viewTreeBtn: document.getElementById("viewTreeBtn"),
  viewJsonBtn: document.getElementById("viewJsonBtn"),
  treeView: document.getElementById("treeView"),
  jsonView: document.getElementById("jsonView"),
  statusMessage: document.getElementById("statusMessage"),
  docMeta: document.getElementById("docMeta"),
  paletteBackdrop: document.getElementById("paletteBackdrop"),
  paletteInput: document.getElementById("paletteInput"),
  paletteList: document.getElementById("paletteList"),
  toast: document.getElementById("toast"),
};

const BASE_PAGE_WIDTH = 760;
const MIN_ZOOM = 0.25;
const MAX_ZOOM = 4;
const ZOOM_STEP = 0.1;
// Ctrl+wheel zoom factor per normalised wheel pixel: zoom *= exp(-deltaY * k).
const WHEEL_ZOOM_SPEED = 0.0015;
const WHEEL_LINE_PX = 16;
const ZOOM_COMMIT_DELAY_MS = 150;
const LOADING_DELAY_MS = 150;
const MIN_RENDER_DPI = 36;
const MAX_RENDER_DPI = 600;
const MAX_RENDER_PIXELS = 8_000_000;
// The overlay canvas only carries the static X-Ray and search highlights, so a
// modest backing store is enough at any zoom; hover, selection and drag live in
// DOM rings and never touch a canvas.
const MAX_OVERLAY_DIM = 2048;
// A single-line textarea of this length or less always fits its comfort height.
const SINGLE_LINE_TEXT_MAX = 40;
const DRAG_THRESHOLD_PX = 2;
const DEMO_SOURCE_PATH = "C:\\Demo\\quarterly-report.pdf";
const OVERWRITE_REFUSAL_PREFIX = "Refusing to overwrite the original PDF";
const TABLE_CELL_ID = /^(.*)\/r\d+c\d+$/;
const DEFAULT_PAGE_RECT = { x0: 0, y0: 0, x1: 612, y1: 792 };
const TREE_GROUPS = [
  { kind: "heading", title: "Headings" },
  { kind: "paragraph", title: "Paragraphs" },
  { kind: "list_item", title: "List items" },
  { kind: "table", title: "Tables" },
  { kind: "image", title: "Images" },
  { kind: "graphic", title: "Graphics" },
];

const state = {
  info: null,
  sourcePath: "",
  page: 1,
  totalPages: 0,
  dom: null,
  // Incremented on every DOM replacement; used to cache derived views.
  domRevision: 0,
  nodeById: new Map(),
  selectedId: null,
  xray: false,
  moveMode: false,
  // Committed zoom: the page wrapper width is BASE_PAGE_WIDTH * zoom.
  zoom: 1,
  inspectorView: "tree",
  inspectorCollapsed: false,
  paletteOpen: false,
  paletteIndex: 0,
  renderedPage: null,
  searchHits: [],
  searchIndex: -1,
  searchQuery: "",
  // null = unknown (keep Undo enabled), otherwise the backend undo depth.
  undoDepth: 0,
  undoInFlight: false,
  editInFlight: false,
};

// Tauri v2 IPC. Outside the desktop app this is undefined and demo mode runs.
const tauriInvoke = window.__TAURI__?.core?.invoke;
const demoMode = typeof tauriInvoke !== "function";

// Request tokens: only the latest response of each kind is applied.
let domRequestSeq = 0;
let renderRequestSeq = 0;

let searchSeq = 0;

let toastTimer = null;
let loadingCount = 0;
let loadingTimer = null;
let paletteItems = [];
let dragState = null;
// Active zoom gesture (CSS transform preview), committed after an idle delay.
let zoomGesture = null;

// Rendered element lookup, rebuilt with the overlays / tree.
const overlayById = new Map();
const treeRowById = new Map();
const collapsedTables = new Set();
let treeRenderedRevision = -1;
let jsonRenderedRevision = -1;
// What the highlight classes currently reflect, so updates only touch the
// previously and newly affected elements.
let renderedSelectionId = null;
let renderedSearch = { ids: new Set(), activeId: null };
let searchIdsCache = { hits: null, page: 0, ids: new Set() };

// ---------------------------------------------------------------------------
// Tauri command wrappers
// ---------------------------------------------------------------------------

async function invokeOpenPdf(path) {
  if (demoMode) {
    return {
      version: "1.7",
      page_count: 3,
      encrypted: false,
      tagged: false,
      title: "Quarterly report (demo)",
      author: "Aclonebat demo",
    };
  }
  return tauriInvoke("open_pdf", { path });
}

async function pageCommand(command, args) {
  const bytes = await tauriInvoke(command, args);
  const stream = new Blob([bytes]).stream().pipeThrough(new DecompressionStream("gzip"));
  return new Response(stream).json();
}

function demoUpdate(page, report = null) {
  return { dom: cloneDemoDom(page), undo_depth: getDemoUndoStack(page).length, report };
}

async function invokeInspectPage(page, prefetch = false) {
  return demoMode ? demoUpdate(page) : pageCommand("inspect_page", { page, prefetch });
}

async function invokeApplyEdits(page, ops, dryRun) {
  cancelPrefetch();
  const originalInfo = state.info;
  const update = demoMode ? demoUpdate(page, applyDemoEdits(page, ops, dryRun))
    : await pageCommand("apply_edits", { page, ops, dryRun });
  if (state.info !== originalInfo) throw new Error("The open document changed during the edit.");
  if (!dryRun) installMutation(page, update);
  return update.report;
}

async function fetchFrame(page, dpi, prefetch = false, region = null) {
  if (demoMode) return renderDemoPage(page, dpi);
  const bytes = await tauriInvoke("render_page", { page, dpi, prefetch, region });
  const size = bytes.byteLength - 4;
  const width = new DataView(bytes).getUint32(size, true);
  const height = size / (4 * width);
  if (!width || !Number.isInteger(height) || height <= 0) throw new Error("Invalid display frame");
  const pixels = new ImageData(new Uint8ClampedArray(bytes, 0, size), width, height);
  // Form pages can return a full frame even for a region request.
  if (region && width === region[2] && height === region[3]) return pixels;
  const frame = document.createElement("canvas");
  frame.width = width;
  frame.height = height;
  frame.getContext("2d").putImageData(pixels, 0, 0);
  return frame;
}

async function invokeSavePdf(outputPath, compact) {
  if (demoMode) {
    throw new Error("Demo mode: saving is disabled. Open the Tauri desktop app to save a real PDF.");
  }
  return tauriInvoke("save_pdf", { outputPath, compact });
}

async function invokeUndoPage(page) {
  cancelPrefetch();
  if (demoMode) {
    undoDemoPage(page);
    return demoUpdate(page);
  }
  return pageCommand("undo_page", { page });
}

async function invokeSearchPdf(query) {
  if (demoMode) {
    return searchDemoPdf(query);
  }
  return tauriInvoke("search_pdf", { query });
}

async function invokePickPdfFile() {
  if (demoMode) {
    return null;
  }
  return tauriInvoke("pick_pdf_file");
}

// ---------------------------------------------------------------------------
// Rectangles, page geometry, and node helpers
// ---------------------------------------------------------------------------

// Rust serializes Rect as { x0, y0, x1, y1 }. Accept the [x0, y0, x1, y1]
// array shape too, so the overlay math works with either representation.
function normalizeRect(rect) {
  if (Array.isArray(rect)) {
    return {
      x0: Number(rect[0] ?? DEFAULT_PAGE_RECT.x0),
      y0: Number(rect[1] ?? DEFAULT_PAGE_RECT.y0),
      x1: Number(rect[2] ?? DEFAULT_PAGE_RECT.x1),
      y1: Number(rect[3] ?? DEFAULT_PAGE_RECT.y1),
    };
  }
  if (rect && typeof rect === "object") {
    return {
      x0: Number(rect.x0 ?? DEFAULT_PAGE_RECT.x0),
      y0: Number(rect.y0 ?? DEFAULT_PAGE_RECT.y0),
      x1: Number(rect.x1 ?? DEFAULT_PAGE_RECT.x1),
      y1: Number(rect.y1 ?? DEFAULT_PAGE_RECT.y1),
    };
  }
  return { ...DEFAULT_PAGE_RECT };
}

function normalizeRotation(value) {
  const quarter = Math.round(Number(value ?? 0) / 90);
  if (!Number.isFinite(quarter)) return 0;
  return (((quarter * 90) % 360) + 360) % 360;
}

// The displayed page is the view_box (crop box) rotated clockwise by
// `rotation`, matching how PDFium rasterizes it.
function pageGeometry(dom) {
  const box = normalizeRect(dom?.view_box ?? dom?.media_box);
  const width = box.x1 - box.x0 > 0 ? box.x1 - box.x0 : 612;
  const height = box.y1 - box.y0 > 0 ? box.y1 - box.y0 : 792;
  const rotation = normalizeRotation(dom?.rotation);
  const quarterTurn = rotation === 90 || rotation === 270;
  return {
    box,
    width,
    height,
    rotation,
    displayWidth: quarterTurn ? height : width,
    displayHeight: quarterTurn ? width : height,
  };
}

// PDF user-space point -> fraction (0..1) of the displayed page, origin top-left.
function pdfPointToDisplay(geo, x, y) {
  const u = (x - geo.box.x0) / geo.width;
  const v = (geo.box.y1 - y) / geo.height;
  switch (geo.rotation) {
    case 90:
      return { u: 1 - v, v: u };
    case 180:
      return { u: 1 - u, v: 1 - v };
    case 270:
      return { u: v, v: 1 - u };
    default:
      return { u, v };
  }
}

// Inverse of pdfPointToDisplay for a displacement: fractions of the displayed
// page width/height -> PDF points (Y up).
function displayDeltaToPdf(geo, du, dv) {
  let fu = du;
  let fv = dv;
  if (geo.rotation === 90) {
    fu = dv;
    fv = -du;
  } else if (geo.rotation === 180) {
    fu = -du;
    fv = -dv;
  } else if (geo.rotation === 270) {
    fu = -dv;
    fv = du;
  }
  return { dx: fu * geo.width, dy: -fv * geo.height };
}

function displayBox(bbox, geo) {
  const bb = normalizeRect(bbox);
  const a = pdfPointToDisplay(geo, bb.x0, bb.y0);
  const b = pdfPointToDisplay(geo, bb.x1, bb.y1);
  const left = clamp01(Math.min(a.u, b.u));
  const right = clamp01(Math.max(a.u, b.u));
  const top = clamp01(Math.min(a.v, b.v));
  const bottom = clamp01(Math.max(a.v, b.v));
  return {
    left, top, width: right - left, height: bottom - top,
  };
}

function clamp01(value) {
  if (!Number.isFinite(value)) return 0;
  return Math.min(1, Math.max(0, value));
}

function toPercent(fraction) {
  return `${(fraction * 100).toFixed(3)}%`;
}

function roundTo(value, digits) {
  const factor = 10 ** digits;
  return Math.round(value * factor) / factor;
}

function formatNumber(value) {
  const n = Number(value ?? 0);
  return Number.isFinite(n) ? String(Math.round(n * 10) / 10) : "0";
}

function formatRect(rect) {
  const r = normalizeRect(rect);
  return `${formatNumber(r.x0)}, ${formatNumber(r.y0)} to ${formatNumber(r.x1)}, ${formatNumber(r.y1)}`;
}

function nodeKind(node) {
  return String(node?.kind ?? "paragraph").toLowerCase();
}

function getNodes() {
  return Array.isArray(state.dom?.nodes) ? state.dom.nodes : [];
}

function findNode(id) {
  return id ? state.nodeById.get(id) ?? null : null;
}

function tableIdForCell(cellId) {
  const match = TABLE_CELL_ID.exec(String(cellId));
  return match ? match[1] : null;
}

// Nodes without content-stream operators (e.g. text from Form XObjects)
// are shown but cannot be edited or moved.
function isReadOnlyNode(node) {
  return node?.editable === false || node?.source_op_indices?.length === 0;
}

function nodeCapabilities(node) {
  const kind = nodeKind(node);
  const readOnly = isReadOnlyNode(node);
  const noTextKind = !["paragraph", "heading", "list_item", "table_cell"].includes(kind);
  let note = "";
  if (readOnly) {
    note = "Read-only: this content comes from a Form XObject, so it cannot be edited or moved yet.";
  } else if (kind === "table") {
    note = "Tables have no text of their own. Select a cell to edit its text, or drag the table in Move mode (M).";
  } else if (kind === "graphic") {
    note = "Vector graphics have no text. Drag them in Move mode (M).";
  } else if (kind === "image") {
    note = "Images have no editable text. Drag them in Move mode (M).";
  }
  return {
    canEditText: Boolean(node) && !readOnly && !noTextKind && typeof node.text === "string",
    canMove: Boolean(node) && !readOnly,
    note,
  };
}

function fontStyleLabel(node) {
  const style = node?.style;
  if (!style) return "No text style";
  const name = style.font_name ?? style.fontName ?? "";
  const size = style.font_size ?? style.fontSize;
  const sizeLabel = size === undefined || size === null ? "" : `${formatNumber(size)} pt`;
  return [name, sizeLabel].filter(Boolean).join(" ") || "Text";
}

function nodePreview(node) {
  const text = String(node?.text ?? "").replace(/\s+/g, " ").trim();
  if (text) return text;
  const kind = nodeKind(node);
  if (kind === "image") return "Image region, no text";
  if (kind === "graphic") return "Vector graphic, no text";
  return "No text";
}

// ---------------------------------------------------------------------------
// Status, toast, and loading helpers
// ---------------------------------------------------------------------------

function errorMessage(error) {
  return error instanceof Error ? error.message : String(error);
}

function setStatus(message, tone = "info") {
  el.statusMessage.textContent = message;
  el.statusMessage.dataset.tone = tone;
}

function showError(error, context) {
  const message = errorMessage(error);
  const full = context ? `${context}: ${message}` : message;
  setStatus(full, "error");
  showToast(full, "error");
}

function showToast(message, tone = "info") {
  el.toast.textContent = message;
  el.toast.dataset.tone = tone;
  el.toast.hidden = false;
  window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => {
    el.toast.hidden = true;
  }, 4200);
}

// Shows the loading pill only if work takes longer than LOADING_DELAY_MS, so
// fast operations do not flash it. Returns the matching "end" callback.
function beginLoading() {
  loadingCount += 1;
  if (loadingCount === 1) {
    loadingTimer = window.setTimeout(() => {
      el.pageLoading.hidden = false;
    }, LOADING_DELAY_MS);
  }
  let ended = false;
  return () => {
    if (ended) return;
    ended = true;
    loadingCount -= 1;
    if (loadingCount === 0) {
      window.clearTimeout(loadingTimer);
      el.pageLoading.hidden = true;
    }
  };
}

// ---------------------------------------------------------------------------
// Document loading and page rendering
// ---------------------------------------------------------------------------

function setDom(dom) {
  state.dom = dom;
  state.domRevision += 1;
  state.nodeById = new Map(getNodes().map((node) => [node.id, node]));
}

// Keep at most two decoded pages, including the current one. Only the
// modified page loses its raster. Demo data can be replaced by the test host.
const pages = new Map();

function rememberPage(page, update) {
  pages.delete(page);
  pages.set(page, update);
  if (pages.size > 2) pages.delete(pages.keys().next().value);
}

function activatePage(update) {
  setDom(update.dom);
  state.undoDepth = update.undo_depth;
  updateTopBar();
}

// Include both the previous and new extents. This also handles undo and
// moves of tables with children. Pad for antialiasing and glyph overhang.
function changedRegion(previous, dom) {
  const { width, height } = previous.frame;
  const geo = pageGeometry(dom);
  let left = width, top = height, right = 0, bottom = 0;
  function include(node) {
    const box = displayBox(node.bbox, geo);
    const pad = Math.ceil((node.style?.font_size || 4) * width / geo.displayWidth) + 4;
    left = Math.min(left, Math.floor(box.left * width) - pad);
    top = Math.min(top, Math.floor(box.top * height) - pad);
    right = Math.max(right, Math.ceil((box.left + box.width) * width) + pad);
    bottom = Math.max(bottom, Math.ceil((box.top + box.height) * height) + pad);
  }
  if (previous.dom.nodes.length !== dom.nodes.length) return null;
  for (let i = 0; i < dom.nodes.length; i++) {
    const before = previous.dom.nodes[i];
    const after = dom.nodes[i];
    if (before.id !== after.id) return null;
    const a = before.bbox, b = after.bbox;
    if (before.text === after.text && a.x0 === b.x0 && a.y0 === b.y0 &&
        a.x1 === b.x1 && a.y1 === b.y1) continue;
    include(before);
    include(after);
    // Replacement advances can shift later glyphs along the same line.
    if (before.text !== after.text) {
      if (geo.rotation === 90 || geo.rotation === 270) {
        top = 0;
        bottom = height;
      } else {
        left = 0;
        right = width;
      }
    }
  }
  left = Math.max(left, 0);
  top = Math.max(top, 0);
  right = Math.min(right, width);
  bottom = Math.min(bottom, height);
  if (left >= right || top >= bottom) return [];
  return [left, top, right - left, bottom - top];
}

function installMutation(page, update) {
  cancelPrefetch();
  const previous = pages.get(page);
  if (!demoMode && previous?.frame && page === state.page && previous.dpi === computeRenderDpi()) {
    const region = changedRegion(previous, update.dom);
    if (region?.length) {
      update.patch = { region, frame: previous.frame, dpi: previous.dpi };
    } else if (region) {
      update.frame = previous.frame;
      update.dpi = previous.dpi;
    }
  }
  rememberPage(page, update);
  if (page !== state.page) return;
  domRequestSeq++;
  renderRequestSeq++;
  activatePage(update);
}

async function reloadDom(page) {
  cancelPrefetch();
  const token = ++domRequestSeq;
  const cached = !demoMode && pages.get(page);
  const update = cached || await invokeInspectPage(page);
  if (token !== domRequestSeq || page !== state.page) return false;
  rememberPage(page, update);
  activatePage(update);
  return true;
}

async function loadDocument(path) {
  const endLoading = beginLoading();
  try {
    const info = await invokeOpenPdf(path);
    cancelPrefetch();
    pages.clear();
    state.info = info;
    state.sourcePath = path;
    state.totalPages = getTotalPages(info);
    state.page = 1;
    state.undoDepth = 0;
    collapsedTables.clear();
    clearSearch({ clearInput: true });
    el.savePathInput.value = suggestedOutputPath();
    hideSaveError();
    updateDocMeta();
    const loaded = await loadCurrentPage();
    if (!loaded) return;
    if (demoMode) {
      setStatus("Demo document loaded. Outside Tauri, PDF commands use synthetic data.", "info");
    } else {
      setStatus(`Opened ${path}. Click text to edit it.`, "success");
    }
  } catch (error) {
    // Keep any previously opened document: a failed open does not replace
    // the session held by the backend either.
    showError(error, "Could not open PDF");
  } finally {
    endLoading();
    updateTopBar();
  }
}

function getTotalPages(info) {
  const count = Number(info?.page_count ?? info?.pageCount ?? 0);
  return Number.isFinite(count) && count > 0 ? Math.floor(count) : 1;
}

async function loadCurrentPage() {
  if (!state.info) return false;
  const page = state.page;
  // Invalidate any render still in flight for the previous page before the DOM
  // swap, so an older bitmap can never land on the new page.
  renderRequestSeq += 1;
  const endLoading = beginLoading();
  try {
    if (!(await reloadDom(page))) return false;
    clearSelection();
    updatePageSize();
    renderDomViews();
    el.pageWrap.hidden = false;
    el.emptyState.hidden = true;
    updateTopBar();
    // The previous bitmap stays visible (stretched) until this one arrives.
    await renderCurrentPage();
    scheduleNextPagePrefetch(page);
    return true;
  } catch (error) {
    if (page === state.page) showError(error, `Could not load page ${page}`);
    return false;
  } finally {
    endLoading();
  }
}

// Rasterize at exactly the device pixels the page is displayed with, then cap
// the bitmap size so a huge crop box or a very high zoom cannot exhaust memory.
function computeRenderDpi(dom = state.dom) {
  const geo = pageGeometry(dom);
  const cssPxPerPt = (BASE_PAGE_WIDTH * state.zoom) / geo.displayWidth;
  const devicePixelRatio = window.devicePixelRatio || 1;
  const pixelCapDpi = 72 * Math.sqrt(MAX_RENDER_PIXELS / (geo.displayWidth * geo.displayHeight));
  const wanted = 72 * cssPxPerPt * devicePixelRatio;
  // MIN_RENDER_DPI keeps small pages legible; the pixel budget is a hard cap, so
  // an oversized page renders below that minimum instead of allocating freely.
  const dpi = Math.min(Math.max(wanted, MIN_RENDER_DPI), MAX_RENDER_DPI, pixelCapDpi);
  // Floor, not round: rounding up would push the bitmap past MAX_RENDER_PIXELS.
  return Math.max(1, Math.floor(dpi));
}

async function renderCurrentPage() {
  if (!state.info || !state.dom) return "failed";
  const token = ++renderRequestSeq;
  const page = state.page;
  const entry = pages.get(page);
  const dpi = computeRenderDpi();
  try {
    const patch = entry?.patch?.dpi === dpi ? entry.patch : null;
    let frame = entry?.dpi === dpi ? entry.frame : await fetchFrame(page, dpi, false, patch?.region);
    if (token !== renderRequestSeq || page !== state.page) return "stale";
    if (frame instanceof ImageData) {
      patch.frame.getContext("2d").putImageData(frame, patch.region[0], patch.region[1]);
      frame = patch.frame;
    }
    if (entry) Object.assign(entry, { frame, dpi, patch: null });
    if (frame !== el.pageImage) {
      frame.id = "pageImage";
      frame.className = "page-image";
      frame.setAttribute("aria-label", "Rendered PDF page " + page);
      el.pageImage.replaceWith(frame);
      el.pageImage = frame;
    }
    state.renderedPage = page;
    return "rendered";
  } catch (error) {
    if (token !== renderRequestSeq) return "stale";
    showError(error, "Could not render page " + page);
    return "failed";
  }
}

function updatePageSize() {
  // The layout width is about to change, so fold any in-flight scale() preview
  // into the committed zoom instead of stacking transforms on a new base width.
  if (zoomGesture) {
    updateZoomLabel(zoomGesture.target);
    window.clearTimeout(zoomGesture.timer);
    state.zoom = zoomGesture.target;
    zoomGesture = null;
    el.pageWrap.style.transform = "";
    el.pageWrap.style.transformOrigin = "";
    el.pageWrap.classList.remove("is-zooming");
  }
  const geo = pageGeometry(state.dom);
  el.pageWrap.style.aspectRatio = `${geo.displayWidth} / ${geo.displayHeight}`;
  el.pageWrap.style.width = `${Math.round(BASE_PAGE_WIDTH * state.zoom)}px`;
}

async function goToPage(page) {
  if (!state.info || state.totalPages < 1) return;
  const target = Math.min(state.totalPages, Math.max(1, Math.floor(page)));
  if (target === state.page && state.dom) return;
  state.page = target;
  state.undoDepth = 0;
  updateTopBar();
  await loadCurrentPage();
}

let prefetchTimer;
let prefetchGeneration = 0;

function cancelPrefetch() {
  clearTimeout(prefetchTimer);
  prefetchGeneration++;
}

function scheduleNextPagePrefetch(currentPage) {
  if (demoMode || currentPage !== state.page || currentPage >= state.totalPages) return;
  cancelPrefetch();
  const page = currentPage + 1;
  const ticket = prefetchGeneration;
  prefetchTimer = setTimeout(async () => {
    try {
      const update = pages.get(page) ?? await invokeInspectPage(page, true);
      if (ticket !== prefetchGeneration) return;
      const dpi = computeRenderDpi(update.dom);
      if (update.dpi !== dpi) {
        const frame = await fetchFrame(page, dpi, true);
        if (ticket !== prefetchGeneration) return;
        Object.assign(update, { frame, dpi });
      }
      rememberPage(page, update);
    } catch (error) {
      if (ticket === prefetchGeneration && error !== "prefetch cancelled") {
        console.warn("Page prefetch failed", error);
      }
    }
  }, 350);
}

// Rebuild the overlays and the inspector for a new DOM, then re-apply the
// selection and search highlight classes on the fresh elements.
function renderDomViews() {
  if (state.selectedId && !state.nodeById.has(state.selectedId)) {
    clearSelection();
  }
  buildOverlays();
  buildInspector();
  resyncHighlights();
}

function resyncHighlights() {
  renderedSelectionId = null;
  setRenderedSearch(new Set(), null);
  syncSelection();
  syncSearchHighlights();
}

// ---------------------------------------------------------------------------
// X-Ray overlay and selection
// ---------------------------------------------------------------------------

const canvas = el.overlayCanvas;
const overlayContext = canvas.getContext("2d");
const colors = {
  heading: "#f5a524", paragraph: "#5b8cff", list_item: "#5cc78f",
  image: "#b18cff", table: "#8f9bb3", table_cell: "#8f9bb3", graphic: "#4fc4cf",
};
const GRID_SIZE = 16;
const hitGrid = Array.from({ length: GRID_SIZE ** 2 }, () => []);
let hitBoxes = [];

function gridCell(value) {
  return Math.max(0, Math.min(GRID_SIZE - 1, Math.floor(value * GRID_SIZE)));
}
let hovered = null;
let overlayWidth = 1;
let overlayHeight = 1;
// The static layer is only redrawn when its inputs change; hovering, selecting
// and dragging never invalidate it.
let overlayPaintSignature = "";
let searchPaintSeq = 0;

function setRenderedSearch(ids, activeId) {
  renderedSearch = { ids, activeId };
  searchPaintSeq += 1;
}

function buildOverlays() {
  cancelBoxDrag();
  setHover(null);
  overlayById.clear();
  const geo = pageGeometry(state.dom);
  for (const node of getNodes()) {
    const box = displayBox(node.bbox, geo);
    if (!box.width || !box.height) continue;
    overlayById.set(node.id, {
      ...box, node, kind: nodeKind(node), area: box.width * box.height,
    });
  }
  hitBoxes = Array.from(overlayById.values()).sort((a, b) => a.area - b.area);
  for (const bucket of hitGrid) bucket.length = 0;
  // Insert in hit priority order so nested cells win in every bucket.
  for (const box of hitBoxes) {
    const right = gridCell(box.left + box.width);
    const bottom = gridCell(box.top + box.height);
    for (let y = gridCell(box.top); y <= bottom; y++) {
      for (let x = gridCell(box.left); x <= right; x++) {
        hitGrid[y * GRID_SIZE + x].push(box);
      }
    }
  }
  paintOverlay();
  syncHoverRing();
  syncSelectRing();
}

// Static layer only: X-Ray boxes and search highlights, repainted on geometry,
// mode or search changes. Hover, selection and drag are DOM rings.
function paintOverlay() {
  const geo = pageGeometry(state.dom);
  overlayWidth = Math.max(1, Math.round(BASE_PAGE_WIDTH * state.zoom));
  overlayHeight = Math.max(1, Math.round(overlayWidth * geo.displayHeight / geo.displayWidth));
  // Cap the backing store: the boxes are static, so a soft 2048px edge is
  // invisible while hundreds of MB of VRAM stay unallocated at high zoom.
  const ratio = Math.min(
    window.devicePixelRatio || 1,
    MAX_OVERLAY_DIM / Math.max(overlayWidth, overlayHeight)
  );
  const width = Math.max(1, Math.round(overlayWidth * ratio));
  const height = Math.max(1, Math.round(overlayHeight * ratio));
  const signature = [
    state.domRevision, searchPaintSeq, width, height,
    state.xray ? 1 : 0, state.moveMode ? 1 : 0,
  ].join("|");
  if (signature === overlayPaintSignature && canvas.width === width && canvas.height === height) {
    return;
  }
  overlayPaintSignature = signature;
  if (canvas.width !== width || canvas.height !== height) {
    canvas.width = width;
    canvas.height = height;
  }
  const ctx = overlayContext;
  ctx.setTransform(1, 0, 0, 1, 0, 0);
  ctx.clearRect(0, 0, width, height);
  ctx.scale(width / overlayWidth, height / overlayHeight);
  if (state.xray || state.moveMode) {
    for (let i = hitBoxes.length - 1; i >= 0; i--) {
      const box = hitBoxes[i];
      if (box.kind === "graphic" && !state.moveMode) continue;
      const color = colors[box.kind] ?? colors.paragraph;
      ctx.globalAlpha = box.kind === "graphic" ? 0.35 : 1;
      drawBox(ctx, box, color, box.kind === "graphic" ? "09" : "18", 1);
    }
  }
  ctx.globalAlpha = 1;
  for (const id of renderedSearch.ids) {
    drawBox(ctx, overlayById.get(id), "#e5ac00", "52", 1);
  }
  drawBox(ctx, overlayById.get(renderedSearch.activeId), "#e36c00", "59", 2);
}

function drawBox(ctx, box, color, alpha, stroke) {
  if (!box) return;
  const x = box.left * overlayWidth;
  const y = box.top * overlayHeight;
  const w = box.width * overlayWidth;
  const h = box.height * overlayHeight;
  ctx.fillStyle = color + alpha;
  ctx.strokeStyle = color;
  ctx.lineWidth = stroke;
  if (isReadOnlyNode(box.node)) ctx.setLineDash([4, 3]);
  ctx.fillRect(x, y, w, h);
  ctx.strokeRect(x, y, w, h);
  ctx.setLineDash([]);
}

// Size `ring` to `box`, which is expressed as fractions of the page. Hidden
// when there is nothing to show. Returns whether the ring is visible.
function placeRing(ring, box) {
  if (!box) {
    ring.hidden = true;
    return false;
  }
  ring.hidden = false;
  ring.style.left = toPercent(box.left);
  ring.style.top = toPercent(box.top);
  ring.style.width = toPercent(box.width);
  ring.style.height = toPercent(box.height);
  return true;
}

// Hover outline plus the X-Ray / Move node label.
function syncHoverRing() {
  const box = dragState ? null : hovered;
  if (!placeRing(el.hoverRing, box)) {
    el.hoverRingLabel.hidden = true;
    return;
  }
  const showLabel = state.xray || state.moveMode;
  el.hoverRingLabel.hidden = !showLabel;
  if (!showLabel) return;
  el.hoverRingLabel.textContent = box.node.id;
  // Keep the label inside the page when the box sits at the very top.
  el.hoverRingLabel.style.top = box.top * overlayHeight < 18 ? "0px" : "";
}

// Selected box outline, or the Move-mode drag preview while dragging.
function syncSelectRing() {
  const dragging = Boolean(dragState && dragState.moved);
  const box = dragging ? overlayById.get(dragState.nodeId) : overlayById.get(state.selectedId);
  if (!placeRing(el.selectRing, box)) {
    el.selectRing.classList.remove("select-ring--dragging");
    el.selectRing.style.transform = "";
    return;
  }
  el.selectRing.classList.toggle("select-ring--dragging", dragging);
  el.selectRing.style.transform = dragging
    ? `translate3d(${dragState.dx}px, ${dragState.dy}px, 0)`
    : "";
}

function hitTest(event) {
  const x = event.offsetX / overlayWidth;
  const y = event.offsetY / overlayHeight;
  for (const box of hitGrid[gridCell(y) * GRID_SIZE + gridCell(x)]) {
    const u = x - box.left;
    const v = y - box.top;
    if (u < 0 || v < 0 || u > box.width || v > box.height) continue;
    if (!state.moveMode && box.kind === "graphic") continue;
    if (!state.moveMode && box.kind === "table" &&
        Math.min(u, box.width - u) * overlayWidth > 3 &&
        Math.min(v, box.height - v) * overlayHeight > 3) continue;
    return box;
  }
  return null;
}

function setHover(box) {
  if (hovered === box) return;
  hovered = box;
  const caps = nodeCapabilities(box?.node);
  canvas.style.cursor = !box ? "" : state.moveMode && caps.canMove ? "grab"
    : caps.canEditText ? "text" : "pointer";
  syncHoverRing();
}

function onOverlayClick(event) {
  const box = hitTest(event);
  const id = box ? box.node.id : null;
  // The press already selected this box (or started a Move drag), so its
  // trailing click is a no-op instead of re-running the selection. Nothing here
  // relies on the click arriving: cancelling pointerdown suppresses it.
  if (id === state.selectedId) return;
  if (box) selectNode(id);
  else clearSelection();
}

// Direct Edit selects on press, so Box A -> Box B switches in one frame instead
// of waiting for pointerup + click. Move mode starts its drag here instead.
function onOverlayPointerDown(event) {
  const box = hitTest(event);
  if (box && state.moveMode) {
    startBoxDrag(event, box.node);
    return;
  }
  if (event.button !== 0) return;
  // Keeps the focused textarea from blurring and refocusing on the next click.
  event.preventDefault();
  if (box) selectNode(box.node.id);
  else clearSelection();
}

function revealBox(id) {
  const box = overlayById.get(id);
  if (!box) return;
  const stage = el.stageScroll;
  const view = stage.getBoundingClientRect();
  const page = canvas.getBoundingClientRect();
  stage.scrollBy(page.left - view.left + (box.left + box.width / 2) * page.width - view.width / 2,
    page.top - view.top + (box.top + box.height / 2) * page.height - view.height / 2);
}

function setXray(enabled, options = {}) {
  state.xray = enabled;
  el.xrayBtn.setAttribute("aria-pressed", String(enabled));
  document.getElementById("editMode").textContent = enabled ? "X-Ray" : "Direct Edit";
  paintOverlay();
  syncHoverRing();
  if (options.announce !== false) {
    setStatus(enabled ? "X-Ray overlay on. Press X to toggle it." : "X-Ray overlay off. Press X to turn it back on.");
  }
}

function toggleXray() {
  setXray(!state.xray);
}

function syncSelection() {
  if (renderedSelectionId !== state.selectedId) {
    treeRowById.get(renderedSelectionId)?.classList.remove("tree-row--selected");
    treeRowById.get(state.selectedId)?.classList.add("tree-row--selected");
    renderedSelectionId = state.selectedId;
  }
  syncSelectRing();
}

function selectNode(id, options = {}) {
  const node = findNode(id);
  if (!node) return;
  // revealBox scrolls the stage, so it runs before the geometry reads below.
  if (options.scrollOverlay) revealBox(id);

  const box = overlayById.get(id);
  const caps = nodeCapabilities(node);
  const edit = Boolean(box && caps.canEditText && !state.moveMode);
  // Single read phase: the page and viewport rects are captured before any of
  // the writes below invalidate layout.
  const layout = edit ? measureEditor() : null;

  state.selectedId = id;
  syncSelection();
  el.editPanel.hidden = el.editTextarea.hidden = !edit;

  const tableId = tableIdForCell(id);
  if (tableId && !state.inspectorCollapsed && collapsedTables.has(tableId)) {
    setTableExpanded(tableId, true);
  }

  if (!edit) {
    setStatus(caps.note || id);
    return;
  }

  el.editNodeId.textContent = id + " · " + fontStyleLabel(node);
  el.editNodeId.title = el.editNodeId.textContent;
  el.editReport.hidden = true;
  el.editTextarea.value = node.text;
  writeEditorLayout(box, layout);
  autoSizeEditTextarea();
  updateEditActionButtons();
  el.editTextarea.focus({ preventScroll: true });
  const end = el.editTextarea.value.length;
  el.editTextarea.setSelectionRange(end, end);
}

// Reads scrollHeight only for text that can actually wrap; a short single line
// always fits the measured comfort height, so it costs zero reflow.
function autoSizeEditTextarea() {
  const textarea = el.editTextarea;
  if (textarea.hidden) return;
  const minH = Number(textarea.dataset.minHeight) || 34;
  const value = textarea.value;
  textarea.style.height = minH + "px";
  if (value.length <= SINGLE_LINE_TEXT_MAX && !value.includes("\n")) return;
  textarea.style.height = Math.max(minH, textarea.scrollHeight) + "px";
}

// Cache the unscrolled origin only on selection, resize and zoom commit.
let editorLayout;
let scrollFrame = 0;

function measureEditor() {
  const stage = el.stageScroll;
  const page = canvas.getBoundingClientRect();
  const view = stage.getBoundingClientRect();
  editorLayout = {
    view,
    left: page.left - view.left,
    top: page.top - view.top,
    x: page.left - view.left + stage.scrollLeft,
    y: page.top - view.top + stage.scrollTop,
  };
  return editorLayout;
}

function scheduleEditorScroll() {
  if (scrollFrame || el.editPanel.hidden) return;
  scrollFrame = requestAnimationFrame(() => {
    scrollFrame = 0;
    if (el.editPanel.hidden) return;
    editorLayout.left = editorLayout.x - el.stageScroll.scrollLeft;
    editorLayout.top = editorLayout.y - el.stageScroll.scrollTop;
    positionToolbar(overlayById.get(state.selectedId), editorLayout);
  });
}

function positionToolbar(box, layout) {
  if (!box || !layout) return;
  const { view } = layout;
  const left = layout.left + box.left * overlayWidth;
  const top = layout.top + box.top * overlayHeight;
  const bottom = top + box.height * overlayHeight;
  const above = top > 60 && top > view.height - bottom;
  const style = el.editPanel.style;
  style.visibility = bottom < 0 || top > view.height || zoomGesture ? "hidden" : "";
  style.maxHeight = Math.max(56, above ? top - 8 : view.height - bottom - 8) + "px";
  style.left = Math.max(0, Math.min(left, view.width - 385)) + "px";
  style.top = above ? "auto" : Math.max(0, Math.min(view.height - 56, bottom + 6)) + "px";
  style.bottom = above ? Math.max(0, view.height - top + 6) + "px" : "auto";
}

function writeEditorLayout(box, layout) {
  positionToolbar(box, layout);
  const size = box.node.style?.font_size ?? box.node.style?.fontSize;
  const geo = pageGeometry(state.dom);
  const scale = overlayWidth / geo.displayWidth;
  const sideways = geo.rotation === 90 || geo.rotation === 270;
  const rawWidth = sideways ? box.height * overlayHeight : box.width * overlayWidth;
  const rawHeight = sideways ? box.width * overlayWidth : box.height * overlayHeight;
  const naturalFont = size > 0 ? size * scale : rawHeight / Math.max(1, String(box.node.text ?? "").split("\n").length);
  const font = Math.max(12, Math.min(26, naturalFont));
  // The editor covers exactly the text box it edits (a wider box would swallow
  // presses on the neighbouring blocks), with a floor of one readable line.
  const width = Math.max(1, Math.min(overlayWidth - 8, rawWidth));
  const height = Math.max(Math.ceil(font * 1.3), Math.min(overlayHeight - 8, rawHeight));
  el.editTextarea.dataset.minHeight = String(height);
  const centerX = Math.max(width / 2 + 4, Math.min(overlayWidth - width / 2 - 4, (box.left + box.width / 2) * overlayWidth));
  const centerY = Math.max(height / 2 + 4, Math.min(overlayHeight - height / 2 - 4, (box.top + box.height / 2) * overlayHeight));
  Object.assign(el.editTextarea.style, {
    left: toPercent(centerX / overlayWidth), top: toPercent(centerY / overlayHeight),
    width: width + "px", height: height + "px",
    transform: "translate(-50%, -50%) rotate(" + geo.rotation + "deg)",
    fontSize: font + "px", lineHeight: Math.round(font * 1.3) + "px",
  });
}

function repositionEditor() {
  const box = overlayById.get(state.selectedId);
  if (box && !el.editPanel.hidden) {
    writeEditorLayout(box, measureEditor());
    autoSizeEditTextarea();
  }
}

function clearSelection() {
  state.selectedId = null;
  syncSelection();
  el.editPanel.hidden = el.editTextarea.hidden = true;
  el.editTextarea.value = "";
  el.editReport.hidden = true;
  el.editReport.replaceChildren();
}

function closeEditPanel() {
  clearSelection();
}

// ---------------------------------------------------------------------------
// Move mode: drag an X-Ray box to reposition its PDF content
// ---------------------------------------------------------------------------

function setMoveMode(active) {
  clearSelection();
  setHover(null);
  state.moveMode = active;
  paintOverlay();
  syncHoverRing();
  el.moveBtn.setAttribute("aria-pressed", String(active));
  el.pageWrap.classList.toggle("is-move-mode", active);

  if (active) {
    setStatus(
      state.dom
        ? "Move mode (M): drag any box to reposition it. Tables and graphics are draggable too."
        : "Move mode is on. Open a PDF to drag blocks.",
      "info"
    );
    return;
  }

  cancelBoxDrag();
  setStatus("Move mode off. Click a block to edit its text.", "info");
}

function toggleMoveMode() {
  if (!state.info && !state.moveMode) {
    setStatus("Open a PDF before using Move mode.", "error");
    return;
  }
  setMoveMode(!state.moveMode);
}

function startBoxDrag(event, node) {
  if (!state.moveMode || !state.dom || event.button !== 0) return;
  event.preventDefault();

  const capabilities = nodeCapabilities(node);
  if (!capabilities.canMove) {
    selectNode(node.id);
    setStatus(capabilities.note, "error");
    return;
  }

  canvas.setPointerCapture(event.pointerId);
  const pageRect = el.pageWrap.getBoundingClientRect();
  dragState = {
    nodeId: node.id,
    pointerId: event.pointerId,
    startX: event.clientX,
    startY: event.clientY,
    pageWidthPx: pageRect.width,
    pageHeightPx: pageRect.height,
    dx: 0,
    dy: 0,
    moved: false,
  };
  canvas.style.cursor = "grabbing";
}

function onBoxDragMove(event) {
  if (!dragState || event.pointerId !== dragState.pointerId) return;
  const dx = event.clientX - dragState.startX;
  const dy = event.clientY - dragState.startY;
  dragState.dx = dx;
  dragState.dy = dy;
  if (!dragState.moved && Math.hypot(dx, dy) > DRAG_THRESHOLD_PX) {
    dragState.moved = true;
  }
  if (dragState.moved) {
    // Screen-space preview only; the PDF coordinates are computed on release.
    syncSelectRing();
  }
}

async function endBoxDrag(event, commit) {
  if (!dragState || event.pointerId !== dragState.pointerId) return;
  const drag = dragState;
  dragState = null;
  canvas.style.cursor = "grab";
  syncSelectRing();
  syncHoverRing();
  if (canvas.hasPointerCapture(event.pointerId)) canvas.releasePointerCapture(event.pointerId);
  if (!drag.moved) return;

  if (!commit) return;
  await moveNode(drag);
}

function cancelBoxDrag() {
  if (!dragState) return;
  if (canvas.hasPointerCapture(dragState.pointerId)) canvas.releasePointerCapture(dragState.pointerId);
  dragState = null;
  canvas.style.cursor = "";
  syncSelectRing();
  syncHoverRing();
}

async function moveNode(drag) {
  if (!state.dom || drag.pageWidthPx <= 0 || drag.pageHeightPx <= 0) {
    return;
  }
  // Screen pixels -> PDF user-space points, undoing view box and rotation.
  const geo = pageGeometry(state.dom);
  const delta = displayDeltaToPdf(geo, drag.dx / drag.pageWidthPx, drag.dy / drag.pageHeightPx);
  const dxPdf = roundTo(delta.dx, 2);
  const dyPdf = roundTo(delta.dy, 2);
  const page = state.page;
  const nodeId = drag.nodeId;

  const endLoading = beginLoading();
  try {
    const report = await invokeApplyEdits(
      page,
      [{ op: "move_node", node_id: nodeId, dx: dxPdf, dy: dyPdf }],
      false
    );
    const warnings = Array.isArray(report?.warnings) ? report.warnings : [];

    clearSearch();
    if (page === state.page) {
      renderDomViews();
    }
    const renderResult = page === state.page ? await renderCurrentPage() : "stale";

    const moved = `Moved ${nodeId} by ${formatNumber(dxPdf)}, ${formatNumber(dyPdf)} pt`;
    const renderNote = renderResult === "failed" ? " Could not render the page." : "";
    const warningNote = warnings.length > 0 ? ` ${warnings.length} warning(s).` : "";
    setStatus(
      `${moved}. Save to write the PDF file.${renderNote}${warningNote}`,
      renderResult !== "failed" && warnings.length === 0 ? "success" : "error"
    );
    showToast(`${moved}. Save to write the PDF file.`, "success");
  } catch (error) {
    showError(error, "Move failed");
  } finally {
    endLoading();
  }
}

// ---------------------------------------------------------------------------
// Inline editor: selection panel, dry-run and apply
// ---------------------------------------------------------------------------

function updateEditActionButtons() {
  const { canEditText } = nodeCapabilities(findNode(state.selectedId));
  el.dryRunBtn.disabled = !canEditText || state.editInFlight;
  el.applyBtn.disabled = !canEditText || state.editInFlight;
}

async function runEdit(dryRun) {
  const node = findNode(state.selectedId);
  if (!node || !nodeCapabilities(node).canEditText || state.editInFlight) return;

  const page = state.page;
  const revision = state.domRevision;
  const nodeId = node.id;
  const ops = [
    {
      op: "replace_text",
      node_id: nodeId,
      text: el.editTextarea.value,
      // Auto expands the box, masking overflow against the original bounds.
      overflow: dryRun ? "warn" : "auto",
    },
  ];

  state.editInFlight = true;
  updateEditActionButtons();
  el.editReport.hidden = true;
  el.editReport.replaceChildren();

  try {
    const report = await invokeApplyEdits(page, ops, dryRun);
    const warnings = Array.isArray(report?.warnings) ? report.warnings : [];
    const applied = Number(report?.applied ?? ops.length);

    if (dryRun) {
      if (revision !== state.domRevision || page !== state.page || nodeId !== state.selectedId ||
          ops[0].text !== el.editTextarea.value) return;
      showDryRunReport(report);
      setStatus(
        warnings.length > 0
          ? `Dry-run finished with ${warnings.length} warning(s). Nothing was changed.`
          : "Dry-run finished with no warnings. Nothing was changed.",
        warnings.length > 0 ? "error" : "success"
      );
      return;
    }

    // Search hits may no longer match the edited text, so clear them.
    clearSearch();
    if (page === state.page) {
      if (state.selectedId === nodeId) clearSelection();
      renderDomViews();
    }
    const renderResult = page === state.page ? await renderCurrentPage() : "stale";
    setStatus(
      renderResult === "failed"
        ? `Applied ${applied} edit(s) to ${nodeId}. Could not render the page; Save to write the PDF file.`
        : `Applied ${applied} edit(s) to ${nodeId}. Save to write the PDF file.`,
      renderResult === "failed" ? "error" : "success"
    );
    if (warnings.length) {
      showToast(warnings.map((warning) => warning.message).join(" "), "error");
    } else {
      showToast(`Applied to ${nodeId}. Save to write the PDF file.`, "success");
    }
  } catch (error) {
    showError(error, dryRun ? "Dry-run failed" : "Apply failed");
  } finally {
    state.editInFlight = false;
    updateEditActionButtons();
  }
}

function showDryRunReport(report) {
  const warnings = Array.isArray(report?.warnings) ? report.warnings : [];
  const applied = Number(report?.applied ?? 0);
  el.editReport.replaceChildren();

  const title = document.createElement("strong");
  title.textContent = `Dry run checked ${applied} operation(s). Nothing changed.`;
  el.editReport.append(title);

  if (warnings.length > 0) {
    const list = document.createElement("ul");
    for (const warning of warnings) {
      const item = document.createElement("li");
      const warningId = warning.node_id ?? warning.nodeId ?? state.selectedId ?? "node";
      item.textContent = `${warningId}: ${warning.message ?? ""}`;
      list.append(item);
    }
    el.editReport.append(list);
    el.editReport.dataset.tone = "warning";
  } else {
    const note = document.createElement("div");
    note.textContent = "No warnings.";
    el.editReport.append(note);
    el.editReport.dataset.tone = "success";
  }
  el.editReport.hidden = false;
}

// ---------------------------------------------------------------------------
// Undo
// ---------------------------------------------------------------------------

async function undoCurrentPage() {
  if (!state.info) {
    setStatus("Open a PDF before undoing.", "error");
    return;
  }
  if (state.undoInFlight) return;
  if (state.undoDepth === 0) {
    setStatus("Nothing to undo on this page.", "info");
    return;
  }

  const page = state.page;
  const token = ++domRequestSeq;
  state.undoInFlight = true;
  updateTopBar();
  try {
    const originalInfo = state.info;
    const update = await invokeUndoPage(page);
    if (originalInfo !== state.info) return;
    const current = token === domRequestSeq && page === state.page;
    if (current) {
      installMutation(page, update);
      clearSearch();
      clearSelection();
      updatePageSize();
      renderDomViews();
    } else {
      pages.delete(page);
    }
    const renderResult = current ? await renderCurrentPage() : "stale";
    setStatus(
      renderResult === "failed"
        ? `Undid the last edit on page ${page}. Could not render the page.`
        : `Undid the last edit on page ${page}.`,
      renderResult === "failed" ? "error" : "success"
    );
    showToast(`Undid the last edit on page ${page}.`, "success");
  } catch (error) {
    const message = errorMessage(error);
    if (/undo|empty|nothing/i.test(message)) {
      setStatus("Nothing to undo on this page.", "info");
      showToast("Nothing to undo on this page.", "info");
      state.undoDepth = 0;
    } else {
      showError(error, "Undo failed");
    }
  } finally {
    state.undoInFlight = false;
    updateTopBar();
  }
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

function normalizeSearchHits(rawHits) {
  if (!Array.isArray(rawHits)) return [];
  return rawHits
    .map((hit) => ({
      page_number: Number(hit?.page_number ?? hit?.pageNumber ?? hit?.page ?? 0),
      node_id: String(hit?.node_id ?? hit?.nodeId ?? ""),
      bbox: hit?.bbox ?? null,
      snippet: String(hit?.snippet ?? hit?.text ?? ""),
    }))
    .filter((hit) => hit.page_number > 0 && hit.node_id);
}

function currentSearchHit() {
  return state.searchIndex >= 0 ? state.searchHits[state.searchIndex] ?? null : null;
}

// Node ids matching the search on the current page, cached per hit list + page.
function currentPageSearchIds() {
  if (searchIdsCache.hits !== state.searchHits || searchIdsCache.page !== state.page) {
    const ids = new Set();
    for (const hit of state.searchHits) {
      if (hit.page_number === state.page) ids.add(hit.node_id);
    }
    searchIdsCache = { hits: state.searchHits, page: state.page, ids };
  }
  return searchIdsCache.ids;
}

function syncSearchHighlights() {
  const ids = currentPageSearchIds();
  const hit = currentSearchHit();
  const activeId = hit && hit.page_number === state.page ? hit.node_id : null;

  setRenderedSearch(ids, activeId);
  for (const [id, row] of treeRowById) {
    row.classList.toggle("tree-row--search-match", ids.has(id));
  }
  paintOverlay();}

function updateSearchControls() {
  const hasDoc = Boolean(state.info);
  const count = state.searchHits.length;
  el.searchInput.disabled = !hasDoc;
  el.searchBtn.disabled = !hasDoc;
  el.searchPrevBtn.disabled = !hasDoc || count === 0;
  el.searchNextBtn.disabled = !hasDoc || count === 0;
  if (count > 0) {
    el.searchCount.hidden = false;
    el.searchCount.textContent = `${state.searchIndex + 1} of ${count} match${count === 1 ? "" : "es"}`;
  } else if (state.searchQuery) {
    el.searchCount.hidden = false;
    el.searchCount.textContent = "0 matches";
  } else {
    el.searchCount.hidden = true;
    el.searchCount.textContent = "";
  }
}

function clearSearch(options = {}) {
  searchSeq += 1;
  state.searchHits = [];
  state.searchIndex = -1;
  state.searchQuery = "";
  if (options.clearInput) {
    el.searchInput.value = "";
  }
  if (renderedSearch.ids.size) syncSearchHighlights();
  updateSearchControls();
}

async function jumpToSearchHit(index) {
  const hit = state.searchHits[index];
  if (!hit) return;
  state.searchIndex = index;
  updateSearchControls();

  if (hit.page_number !== state.page) {
    state.page = hit.page_number;
    state.undoDepth = 0;
    updateTopBar();
    // loadCurrentPage rebuilds the views and re-applies the highlights.
    await loadCurrentPage();
  } else {
    syncSearchHighlights();
  }

  if (currentSearchHit() === hit) {
    revealBox(hit.node_id);
    const parent = tableIdForCell(hit.node_id);
    if (parent && collapsedTables.has(parent)) setTableExpanded(parent, true);
    const index = treeIndex.get(hit.node_id);
    if (index !== undefined) el.treeView.scrollTop = index * ROW_HEIGHT;
  }
  updateSearchControls();
}

async function stepSearch(delta) {
  if (state.searchHits.length === 0) return;
  const next =
    (state.searchIndex + delta + state.searchHits.length) % state.searchHits.length;
  await jumpToSearchHit(next);
}

async function runSearch() {
  const query = el.searchInput.value.trim();
  if (!query) {
    clearSearch();
    setStatus("Type text to search for, then press Enter or Search (Ctrl+F).", "info");
    el.searchInput.focus();
    return;
  }
  if (!state.info) {
    setStatus("Open a PDF before searching.", "error");
    return;
  }

  const token = ++searchSeq;
  el.searchBtn.disabled = true;
  try {
    const rawHits = await invokeSearchPdf(query);
    if (token !== searchSeq) return;
    state.searchHits = normalizeSearchHits(rawHits);
    state.searchQuery = query;
    state.searchIndex = state.searchHits.length > 0 ? 0 : -1;
    updateSearchControls();

    if (state.searchHits.length === 0) {
      syncSearchHighlights();
      setStatus(`No matches for "${query}" in this document.`, "info");
      showToast(`No matches for "${query}".`, "info");
      return;
    }

    await jumpToSearchHit(0);
    const hit = currentSearchHit();
    if (!hit) return;
    setStatus(
      `Found ${state.searchHits.length} match(es) for "${query}": page ${hit.page_number}, node ${hit.node_id}.`,
      "success"
    );
  } catch (error) {
    if (token === searchSeq) showError(error, "Search failed");
  } finally {
    updateSearchControls();
  }
}

function focusSearch() {
  if (!state.info) {
    setStatus("Open a PDF before searching.", "error");
  }
  el.searchInput.focus();
  el.searchInput.select();
}

// ---------------------------------------------------------------------------
// Browse
// ---------------------------------------------------------------------------

async function browseForPdf() {
  if (demoMode) {
    setStatus(
      "Browse… is available in the desktop app. In this browser demo, type a PDF path and press Open.",
      "info"
    );
    el.pdfPathInput.focus();
    el.pdfPathInput.select();
    return;
  }
  try {
    setStatus("Opening file dialog…", "info");
    const picked = await invokePickPdfFile();
    if (!picked) {
      setStatus("No file selected.", "info");
      return;
    }
    el.pdfPathInput.value = picked;
    await loadDocument(picked);
  } catch (error) {
    showError(error, "Could not open file dialog");
  }
}

// ---------------------------------------------------------------------------
// Inspector: tree view, JSON view, collapse
// ---------------------------------------------------------------------------

function buildInspector() {
  if (!state.dom) {
    el.nodeCountLabel.textContent = "No document open";
    el.inspectorMeta.textContent = "";
  } else {
    const pageNumber = state.dom.page_number ?? state.page;
    const geo = pageGeometry(state.dom);
    el.nodeCountLabel.textContent = `${getNodes().length} node(s) on page ${pageNumber}`;
    el.inspectorMeta.textContent = `view_box ${formatRect(geo.box)}, rotation ${geo.rotation}°`;
  }

  if (state.inspectorView === "json") {
    updateJsonView();
  } else if (treeRenderedRevision !== state.domRevision) {
    buildTreeView();
    treeRenderedRevision = state.domRevision;
  }
}

// One pass over the nodes: bucket by kind, attach table cells to their table.
const ROW_HEIGHT = 60;
const treeIndex = new Map();
let treeRows = [];
let firstRow = -1;

function buildTreeView() {
  firstRow = -1;
  treeRows = [];
  treeIndex.clear();
  treeRowById.clear();

  if (!state.dom) {
    el.treeView.replaceChildren(treeEmptyMessage("Open a PDF to inspect its Semantic DOM."));
    return;
  }
  const nodes = getNodes();
  if (nodes.length === 0) {
    el.treeView.replaceChildren(treeEmptyMessage("This page has no Semantic DOM nodes."));
    return;
  }

  const buckets = new Map(TREE_GROUPS.map((group) => [group.kind, []]));
  const cellsByTable = new Map();
  const otherNodes = [];
  for (const node of nodes) {
    const kind = nodeKind(node);
    if (kind === "table_cell") {
      const tableId = tableIdForCell(node.id);
      if (tableId && nodeKind(findNode(tableId)) === "table") {
        if (!cellsByTable.has(tableId)) cellsByTable.set(tableId, []);
        cellsByTable.get(tableId).push(node);
        continue;
      }
    }
    const bucket = buckets.get(kind);
    if (bucket) {
      bucket.push(node);
    } else {
      otherNodes.push(node);
    }
  }

  buckets.set("other", otherNodes);
  for (const group of [...TREE_GROUPS, { kind: "other", title: "Other" }]) {
    const members = buckets.get(group.kind);
    if (!members.length) continue;
    treeRows.push({ title: group.title + " (" + members.length + ")" });
    for (const node of members) {
      const cells = cellsByTable.get(node.id);
      treeIndex.set(node.id, treeRows.length);
      treeRows.push({ node, cells });
      if (cells && !collapsedTables.has(node.id)) {
        for (const cell of cells) {
          treeIndex.set(cell.id, treeRows.length);
          treeRows.push({ node: cell });
        }
      }
    }
  }
  renderTreeWindow();
}

function renderTreeWindow() {
  if (!treeRows.length) return;
  const view = el.treeView;
  const count = Math.max(32, Math.ceil(view.clientHeight / ROW_HEIGHT) + 12);
  const start = Math.max(0, Math.min(Math.floor(view.scrollTop / ROW_HEIGHT) - 6, treeRows.length - count));
  if (firstRow === start) return;
  firstRow = start;
  view.style.setProperty("--row-height", ROW_HEIGHT + "px");
  treeRowById.clear();
  const fragment = document.createDocumentFragment();
  const before = document.createElement("div");
  before.style.height = start * ROW_HEIGHT + "px";
  fragment.append(before);
  const end = Math.min(treeRows.length, start + count);
  for (const { node, title, cells } of treeRows.slice(start, end)) {
    let item;
    if (title) {
      item = document.createElement("h3");
      item.className = "tree-group-title";
      item.textContent = title;
    } else {
      item = cells ? buildTableTree(node, cells) : buildTreeRow(node);
    }

    fragment.append(item);
  }
  const after = document.createElement("div");
  after.style.height = (treeRows.length - end) * ROW_HEIGHT + "px";
  fragment.append(after);
  view.replaceChildren(fragment);
}

function buildTableTree(table, cells) {
  const expanded = !collapsedTables.has(table.id);
  const head = document.createElement("div");
  head.className = "tree-table-head";

  const toggle = document.createElement("button");
  toggle.type = "button";
  toggle.className = "tree-toggle";
  toggle.dataset.tableId = table.id;
  toggle.setAttribute("aria-expanded", String(expanded));
  toggle.setAttribute("aria-label", `Show or hide the cells of ${table.id}`);
  toggle.textContent = "▸";

  const row = buildTreeRow(table, `${cells.length} cell(s)`);
  head.append(toggle, row);

  return head;
}

function buildTreeRow(node, previewOverride) {
  const kind = nodeKind(node);
  const row = document.createElement("button");
  row.type = "button";
  row.className = "tree-row";
  row.classList.toggle("tree-row--selected", node.id === state.selectedId);
  row.classList.toggle("tree-row--search-match", renderedSearch.ids.has(node.id));
  row.dataset.kind = kind;
  row.dataset.nodeId = node.id;
  row.setAttribute("role", "treeitem");
  row.setAttribute("aria-label", `Select node ${node.id}, ${kind}`);

  const head = document.createElement("span");
  head.className = "tree-row-head";

  const idLabel = document.createElement("span");
  idLabel.className = "tree-row-id";
  idLabel.textContent = node.id;

  const kindLabel = document.createElement("span");
  kindLabel.className = "tree-row-kind";
  kindLabel.textContent = isReadOnlyNode(node)
    ? `${kind.replace("_", " ")} · read-only`
    : kind.replace("_", " ");

  head.append(idLabel, kindLabel);

  const preview = document.createElement("span");
  preview.className = "tree-row-preview";
  preview.textContent = previewOverride ?? nodePreview(node);

  row.append(head, preview);
  treeRowById.set(node.id, row);
  return row;
}

function onTreeClick(event) {
  const target = event.target instanceof Element ? event.target : null;
  if (!target) return;
  const toggle = target.closest(".tree-toggle");
  if (toggle) {
    setTableExpanded(toggle.dataset.tableId, toggle.getAttribute("aria-expanded") !== "true");
    return;
  }
  const row = target.closest(".tree-row");
  if (row) {
    selectNode(row.dataset.nodeId, { scrollOverlay: true });
  }
}

function setTableExpanded(tableId, expanded) {
  if (expanded) {
    collapsedTables.delete(tableId);
  } else {
    collapsedTables.add(tableId);
  }
  buildTreeView();
}

function treeEmptyMessage(text) {
  const div = document.createElement("div");
  div.className = "tree-empty";
  div.textContent = text;
  return div;
}

// Stringified lazily, only while the JSON view is visible, once per DOM revision.
function updateJsonView() {
  if (jsonRenderedRevision === state.domRevision) return;
  el.jsonView.textContent = state.dom ? JSON.stringify(state.dom, null, 2) : "{}";
  jsonRenderedRevision = state.domRevision;
}

function setInspectorView(view) {
  state.inspectorView = view;
  const isTree = view === "tree";
  el.viewTreeBtn.setAttribute("aria-pressed", String(isTree));
  el.viewJsonBtn.setAttribute("aria-pressed", String(!isTree));
  el.treeView.hidden = !isTree;
  el.jsonView.hidden = isTree;
  const treeWasStale = isTree && treeRenderedRevision !== state.domRevision;
  buildInspector();
  if (treeWasStale) resyncHighlights();
}

function setInspectorCollapsed(collapsed) {
  state.inspectorCollapsed = collapsed;
  el.inspector.hidden = collapsed;
  el.inspectorExpandBtn.hidden = !collapsed;
  el.inspectorExpandBtn.setAttribute("aria-expanded", String(!collapsed));
  el.inspectorBtn.setAttribute("aria-pressed", String(!collapsed));
  el.inspectorCollapseBtn.setAttribute("aria-expanded", String(!collapsed));
}

function toggleInspector() {
  setInspectorCollapsed(!state.inspectorCollapsed);
}

// ---------------------------------------------------------------------------
// Zoom: instant CSS transform preview, committed after an idle delay
// ---------------------------------------------------------------------------

function clampZoom(zoom) {
  return Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, zoom));
}

function targetZoom() {
  return zoomGesture ? zoomGesture.target : state.zoom;
}

function updateZoomLabel(zoom) {
  el.zoomLabelBtn.textContent = `${Math.round(zoom * 100)}%`;
}

function stageCenter() {
  const rect = el.stageScroll.getBoundingClientRect();
  return { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 };
}

// Zoom to `nextZoom`, keeping the client point `anchor` fixed on screen.
function requestZoom(nextZoom, anchor) {
  cancelPrefetch();
  const target = clampZoom(nextZoom);

  if (!state.dom || el.pageWrap.hidden) {
    updateZoomLabel(target);
    state.zoom = target;
    updatePageSize();
    return;
  }

  if (!zoomGesture) {
    // No transform is active yet, so this is the committed layout rect.
    const rect = el.pageWrap.getBoundingClientRect();
    const point = anchor ?? stageCenter();
    zoomGesture = {
      target,
      anchorX: point.x,
      anchorY: point.y,
      originX: point.x - rect.left,
      originY: point.y - rect.top,
      timer: 0,
    };
    el.pageWrap.style.transformOrigin = `${zoomGesture.originX}px ${zoomGesture.originY}px`;
    el.pageWrap.classList.add("is-zooming");
    el.editPanel.style.visibility = "hidden";
  }

  zoomGesture.target = target;
  el.pageWrap.style.transform = `scale(${target / state.zoom})`;
  window.clearTimeout(zoomGesture.timer);
  zoomGesture.timer = window.setTimeout(commitZoom, ZOOM_COMMIT_DELAY_MS);
}

function commitZoom() {
  const gesture = zoomGesture;
  if (!gesture) return;
  zoomGesture = null;
  window.clearTimeout(gesture.timer);

  const scale = gesture.target / state.zoom;
  state.zoom = gesture.target;
  updateZoomLabel(state.zoom);
  el.pageWrap.style.transform = "";
  el.pageWrap.style.transformOrigin = "";
  el.pageWrap.classList.remove("is-zooming");
  updatePageSize();

  // Scroll so the anchored page point lands back under the anchor.
  const rect = el.pageWrap.getBoundingClientRect();
  el.stageScroll.scrollLeft += rect.left + gesture.originX * scale - gesture.anchorX;
  el.stageScroll.scrollTop += rect.top + gesture.originY * scale - gesture.anchorY;

  paintOverlay();
  repositionEditor();
  renderCurrentPage();
}

// Buttons step in 10% increments from the current target.
function stepZoom(direction) {
  const next = Math.round((targetZoom() + direction * ZOOM_STEP) * 10) / 10;
  requestZoom(next, null);
}

// Ctrl+wheel (and trackpad pinch) zooms the page smoothly instead of the web view.
function onStageWheel(event) {
  if (!event.ctrlKey || !state.info) return;
  event.preventDefault();
  if (dragState) return;
  let unit = 1;
  if (event.deltaMode === 1) unit = WHEEL_LINE_PX;
  else if (event.deltaMode === 2) unit = el.stageScroll.clientHeight || 800;
  const factor = Math.exp(-event.deltaY * unit * WHEEL_ZOOM_SPEED);
  requestZoom(targetZoom() * factor, { x: event.clientX, y: event.clientY });
}

// ---------------------------------------------------------------------------
// Top bar state
// ---------------------------------------------------------------------------

function updateTopBar() {
  const hasDoc = Boolean(state.info);
  el.pageLabel.textContent = hasDoc ? `Page ${state.page} of ${state.totalPages}` : "Page 0 of 0";
  el.prevPageBtn.disabled = !hasDoc || state.page <= 1;
  el.nextPageBtn.disabled = !hasDoc || state.page >= state.totalPages;
  el.zoomOutBtn.disabled = !hasDoc;
  el.zoomInBtn.disabled = !hasDoc;
  el.zoomLabelBtn.disabled = !hasDoc;
  el.moveBtn.disabled = !hasDoc;
  el.saveBtn.disabled = !hasDoc;
  el.undoBtn.disabled = !hasDoc || state.undoInFlight || state.undoDepth === 0;
  el.undoBtn.title =
    typeof state.undoDepth === "number" && state.undoDepth > 0
      ? `Undo the last edit on this page (Ctrl+Z), ${state.undoDepth} step(s) available`
      : "Undo the last edit on this page (Ctrl+Z)";
  el.openBtn.disabled = false;
  el.browseBtn.disabled = false;
  updateSearchControls();
}

function updateDocMeta() {
  if (!state.info) {
    el.docMeta.textContent = "";
    return;
  }
  const parts = [];
  if (state.info.title) parts.push(state.info.title);
  if (state.info.author) parts.push(state.info.author);
  if (state.info.version) parts.push(`PDF ${state.info.version}`);
  parts.push(`${state.totalPages} page(s)`);
  if (state.info.encrypted) parts.push("Encrypted");
  if (state.info.tagged) parts.push("Tagged");
  el.docMeta.textContent = parts.join(" | ");
}

// ---------------------------------------------------------------------------
// Save flow
// ---------------------------------------------------------------------------

function suggestedOutputPath() {
  const source = state.sourcePath || DEMO_SOURCE_PATH;
  if (/\.pdf$/i.test(source)) {
    return source.replace(/\.pdf$/i, "-edited.pdf");
  }
  return `${source}-edited.pdf`;
}

// Windows paths compare case-insensitively and accept either slash.
function normalizePathForCompare(path) {
  return String(path).trim().replace(/\//g, "\\").replace(/\\+$/, "").toLowerCase();
}

function isSourcePath(path) {
  return Boolean(state.sourcePath) &&
    normalizePathForCompare(path) === normalizePathForCompare(state.sourcePath);
}

function showSaveError(message) {
  el.saveError.textContent = message;
  el.saveError.hidden = false;
}

function hideSaveError() {
  el.saveError.hidden = true;
  el.saveError.textContent = "";
}

function openSaveMenu() {
  if (!state.info) {
    setStatus("Open a PDF before saving.", "error");
    return;
  }
  if (!el.savePathInput.value.trim()) {
    el.savePathInput.value = suggestedOutputPath();
  }
  el.saveMenu.hidden = false;
  el.saveBtn.setAttribute("aria-expanded", "true");
}

function closeSaveMenu() {
  el.saveMenu.hidden = true;
  el.saveBtn.setAttribute("aria-expanded", "false");
}

function toggleSaveMenu() {
  if (el.saveMenu.hidden) {
    openSaveMenu();
  } else {
    closeSaveMenu();
  }
}

// Output path prompt step: the save menu asks for the destination first,
// then the chosen Incremental or Compact button performs the save.
function promptForSave(compact) {
  if (!state.info) {
    setStatus("Open a PDF before saving.", "error");
    return;
  }
  openSaveMenu();
  el.savePathInput.focus();
  el.savePathInput.select();
  setStatus(
    compact
      ? "Compact save: confirm the output path, then choose Save compact."
      : "Incremental save: confirm the output path, then choose Save incremental.",
    "info"
  );
}

async function saveWithMode(compact) {
  const outputPath = el.savePathInput.value.trim();
  hideSaveError();
  if (!outputPath) {
    showSaveError("Enter an output path before saving.");
    setStatus("Enter an output path before saving.", "error");
    el.savePathInput.focus();
    return;
  }
  if (isSourcePath(outputPath)) {
    const message = `${OVERWRITE_REFUSAL_PREFIX}. Choose a different output path; the source file is never overwritten.`;
    showSaveError(message);
    setStatus(message, "error");
    el.savePathInput.focus();
    el.savePathInput.select();
    return;
  }

  el.saveIncrementalBtn.disabled = true;
  el.saveCompactBtn.disabled = true;
  try {
    await invokeSavePdf(outputPath, compact);
    closeSaveMenu();
    const modeLabel = compact ? "compact" : "incremental";
    setStatus(`Saved ${modeLabel} PDF to ${outputPath}.`, "success");
    showToast(`Saved ${modeLabel} PDF to ${outputPath}`, "success");
  } catch (error) {
    const message = errorMessage(error);
    showSaveError(
      message.startsWith(OVERWRITE_REFUSAL_PREFIX)
        ? `${message} Choose a different output path.`
        : `Save failed: ${message}`
    );
    showError(error, "Save failed");
    el.savePathInput.focus();
  } finally {
    el.saveIncrementalBtn.disabled = false;
    el.saveCompactBtn.disabled = false;
  }
}

// ---------------------------------------------------------------------------
// Command palette (Ctrl+K)
// ---------------------------------------------------------------------------

function getPaletteActions() {
  return [
    {
      id: "open",
      label: "Open PDF",
      hint: "Local path",
      run: () => {
        el.pdfPathInput.focus();
        el.pdfPathInput.select();
      },
    },
    {
      id: "browse",
      label: "Browse for PDF…",
      hint: "File dialog",
      run: browseForPdf,
    },
    {
      id: "search",
      label: "Search document",
      hint: "Ctrl+F",
      run: focusSearch,
    },
    {
      id: "undo",
      label: "Undo last edit on this page",
      hint: "Ctrl+Z",
      run: undoCurrentPage,
    },
    {
      id: "toggle-xray",
      label: "Toggle Direct Edit / X-Ray overlay",
      hint: "X",
      run: toggleXray,
    },
    {
      id: "toggle-move",
      label: "Toggle Move Mode",
      hint: "M",
      run: toggleMoveMode,
    },
    {
      id: "zoom-in",
      label: "Zoom in",
      hint: "+10%",
      run: () => stepZoom(1),
    },
    {
      id: "zoom-out",
      label: "Zoom out",
      hint: "-10%",
      run: () => stepZoom(-1),
    },
    {
      id: "zoom-reset",
      label: "Reset zoom to 100%",
      hint: "100%",
      run: () => requestZoom(1, null),
    },
    {
      id: "save-incremental",
      label: "Save incremental",
      hint: "Prompt for output path",
      run: () => promptForSave(false),
    },
    {
      id: "save-compact",
      label: "Save compact",
      hint: "Prompt for output path",
      run: () => promptForSave(true),
    },
    {
      id: "next-page",
      label: "Next page",
      hint: "Forward",
      run: () => goToPage(state.page + 1),
    },
    {
      id: "prev-page",
      label: "Previous page",
      hint: "Back",
      run: () => goToPage(state.page - 1),
    },
  ];
}

function openPalette() {
  state.paletteOpen = true;
  state.paletteIndex = 0;
  el.paletteBackdrop.hidden = false;
  el.paletteInput.value = "";
  renderPalette("");
  el.paletteInput.focus();
}

function closePalette() {
  state.paletteOpen = false;
  el.paletteBackdrop.hidden = true;
  el.paletteBtn.focus();
}

function togglePalette() {
  if (state.paletteOpen) {
    closePalette();
  } else {
    openPalette();
  }
}

function renderPalette(filterText) {
  const needle = filterText.trim().toLowerCase();
  const actions = getPaletteActions();
  paletteItems =
    needle.length === 0
      ? actions
      : actions.filter((action) =>
          `${action.label} ${action.hint}`.toLowerCase().includes(needle)
        );

  if (state.paletteIndex >= paletteItems.length) {
    state.paletteIndex = 0;
  }

  el.paletteList.replaceChildren();
  if (paletteItems.length === 0) {
    const empty = document.createElement("div");
    empty.className = "palette-empty";
    empty.textContent = "No matching commands.";
    el.paletteList.append(empty);
    return;
  }

  paletteItems.forEach((action, index) => {
    const item = document.createElement("button");
    item.type = "button";
    item.className = "palette-item";
    item.dataset.index = String(index);
    item.setAttribute("role", "option");
    item.setAttribute("aria-selected", String(index === state.paletteIndex));
    if (index === state.paletteIndex) {
      item.classList.add("palette-item--active");
    }

    const label = document.createElement("span");
    label.className = "palette-item-label";
    label.textContent = action.label;

    const hint = document.createElement("span");
    hint.className = "palette-item-hint";
    hint.textContent = action.hint;

    item.append(label, hint);
    item.addEventListener("click", (event) => {
      event.stopPropagation();
      runPaletteAction(action);
    });
    item.addEventListener("mouseenter", () => {
      state.paletteIndex = index;
      updatePaletteActive();
    });
    el.paletteList.append(item);
  });
}

function updatePaletteActive() {
  el.paletteList.querySelectorAll(".palette-item").forEach((item) => {
    const index = Number(item.dataset.index ?? -1);
    const isActive = index === state.paletteIndex;
    item.classList.toggle("palette-item--active", isActive);
    item.setAttribute("aria-selected", String(isActive));
    if (isActive) {
      item.scrollIntoView({ block: "nearest" });
    }
  });
}

function runPaletteAction(action) {
  closePalette();
  action.run();
}

function movePaletteSelection(delta) {
  if (paletteItems.length === 0) return;
  state.paletteIndex =
    (state.paletteIndex + delta + paletteItems.length) % paletteItems.length;
  updatePaletteActive();
}

// ---------------------------------------------------------------------------
// Keyboard shortcuts
// ---------------------------------------------------------------------------

function isEditableTarget(target) {
  if (!target || typeof target !== "object") return false;
  const tag = target.tagName ?? "";
  return (
    tag === "INPUT" ||
    tag === "TEXTAREA" ||
    tag === "SELECT" ||
    target.isContentEditable === true
  );
}

// Single-letter shortcuts: no modifiers, not while typing or in the palette.
function isPlainLetterShortcut(event, letter) {
  return (
    event.key.toLowerCase() === letter &&
    !event.ctrlKey &&
    !event.altKey &&
    !event.metaKey &&
    !event.repeat &&
    !state.paletteOpen &&
    !isEditableTarget(event.target)
  );
}

function onGlobalKeyDown(event) {
  if (event.target === el.editTextarea && (event.ctrlKey || event.metaKey) && event.key === "Enter") {
    event.preventDefault();
    runEdit(false);
    return;
  }
  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "k") {
    event.preventDefault();
    togglePalette();
    return;
  }

  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "f") {
    event.preventDefault();
    focusSearch();
    return;
  }

  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "z") {
    // Native text undo keeps working inside inputs/textareas; page undo
    // applies everywhere else (buttons, canvas, body).
    if (!isEditableTarget(event.target)) {
      event.preventDefault();
      undoCurrentPage();
    }
    return;
  }

  if (isPlainLetterShortcut(event, "m")) {
    event.preventDefault();
    toggleMoveMode();
    return;
  }

  if (isPlainLetterShortcut(event, "x")) {
    event.preventDefault();
    toggleXray();
    return;
  }

  if (event.key === "Escape") {
    if (dragState) {
      cancelBoxDrag();
    } else if (state.paletteOpen) {
      closePalette();
    } else if (!el.saveMenu.hidden) {
      closeSaveMenu();
      el.saveBtn.focus();
    } else if (event.target === el.searchInput) {
      clearSearch({ clearInput: true });
      el.searchInput.blur();
    } else if (state.selectedId) {
      closeEditPanel();
    }
  }
}

function onPaletteInputKeyDown(event) {
  if (event.key === "ArrowDown") {
    event.preventDefault();
    movePaletteSelection(1);
  } else if (event.key === "ArrowUp") {
    event.preventDefault();
    movePaletteSelection(-1);
  } else if (event.key === "Enter") {
    event.preventDefault();
    const action = paletteItems[state.paletteIndex];
    if (action) runPaletteAction(action);
  }
}

// ---------------------------------------------------------------------------
// Demo data (plain browser fallback only)
// ---------------------------------------------------------------------------

const demoDomByPage = new Map();
const demoUndoStacks = new Map();

function getDemoDom(page) {
  if (!demoDomByPage.has(page)) {
    demoDomByPage.set(page, createDemoDom(page));
  }
  return demoDomByPage.get(page);
}

function cloneDemoDom(page) {
  return JSON.parse(JSON.stringify(getDemoDom(page)));
}

function createDemoDom(pageNumber) {
  const style = (fontName, fontSize) => ({ font_name: fontName, font_size: fontSize });
  const prefix = `p${pageNumber}`;
  const pageBox = { x0: 0, y0: 0, x1: 612, y1: 792 };
  const nodes = [
    {
      id: `${prefix}/h0`,
      kind: "heading",
      bbox: { x0: 72, y0: 700, x1: 360, y1: 723 },
      text: `Quarterly report, page ${pageNumber}`,
      style: style("Helvetica-Bold", 20),
      source_op_indices: [0],
    },
    {
      id: `${prefix}/p1`,
      kind: "paragraph",
      bbox: { x0: 72, y0: 656, x1: 520, y1: 690 },
      text: "Revenue grew steadily this quarter, driven by repeat customers and a shorter checkout flow.",
      style: style("Helvetica", 12),
      source_op_indices: [1, 2],
    },
    {
      id: `${prefix}/p2`,
      kind: "paragraph",
      bbox: { x0: 72, y0: 606, x1: 486, y1: 640 },
      text: "Costs stayed flat while support response times improved across every region.",
      style: style("Helvetica", 12),
      source_op_indices: [3, 4],
    },
    {
      id: `${prefix}/li3`,
      kind: "list_item",
      bbox: { x0: 84, y0: 578, x1: 400, y1: 592 },
      text: "• Repeat purchases rose 12% year over year.",
      style: style("Helvetica", 12),
      source_op_indices: [5],
    },
    {
      id: `${prefix}/li4`,
      kind: "list_item",
      bbox: { x0: 84, y0: 560, x1: 400, y1: 574 },
      text: "• Average checkout time fell to 48 seconds.",
      style: style("Helvetica", 12),
      source_op_indices: [6],
    },
    {
      id: `${prefix}/img5`,
      kind: "image",
      bbox: { x0: 72, y0: 420, x1: 292, y1: 540 },
      text: null,
      style: null,
      source_op_indices: [7],
    },
    {
      id: `${prefix}/g6`,
      kind: "graphic",
      bbox: { x0: 320, y0: 420, x1: 540, y1: 540 },
      text: null,
      style: null,
      source_op_indices: [8, 9, 10],
    },
  ];

  // A 3 x 3 table; its cells follow the table node, ids `${tableId}/r{row}c{col}`.
  const tableId = `${prefix}/t7`;
  const tableBox = { x0: 72, y0: 300, x1: 540, y1: 390 };
  const rows = [
    ["Region", "Q1", "Q2"],
    ["North", "1.2M", "1.4M"],
    ["South", "0.9M", "1.1M"],
  ];
  const cellWidth = (tableBox.x1 - tableBox.x0) / 3;
  const cellHeight = (tableBox.y1 - tableBox.y0) / 3;
  const cells = [];
  rows.forEach((cols, row) => {
    cols.forEach((text, col) => {
      cells.push({
        id: `${tableId}/r${row}c${col}`,
        kind: "table_cell",
        bbox: {
          x0: tableBox.x0 + col * cellWidth,
          y0: tableBox.y1 - (row + 1) * cellHeight,
          x1: tableBox.x0 + (col + 1) * cellWidth,
          y1: tableBox.y1 - row * cellHeight,
        },
        text,
        style: style(row === 0 ? "Helvetica-Bold" : "Helvetica", 11),
        source_op_indices: [20 + row * 3 + col],
      });
    });
  });
  nodes.push(
    {
      id: tableId,
      kind: "table",
      bbox: tableBox,
      text: null,
      style: null,
      source_op_indices: cells.flatMap((cell) => cell.source_op_indices),
    },
    ...cells,
    {
      id: `${prefix}/p8`,
      kind: "paragraph",
      bbox: { x0: 72, y0: 240, x1: 512, y1: 274 },
      text: "The editable text in this block comes from the synthetic Semantic DOM, not from a real file.",
      style: style("Helvetica", 12),
      source_op_indices: [11, 12],
    },
    {
      id: `${prefix}/p9`,
      kind: "paragraph",
      bbox: { x0: 72, y0: 40, x1: 400, y1: 54 },
      text: "Confidential: prepared by Finance (footer from a Form XObject, read-only).",
      style: style("Helvetica-Oblique", 9),
      source_op_indices: [],
    }
  );

  return {
    page_number: pageNumber,
    media_box: pageBox,
    view_box: pageBox,
    rotation: 0,
    nodes,
  };
}

function getDemoUndoStack(page) {
  if (!demoUndoStacks.has(page)) {
    demoUndoStacks.set(page, []);
  }
  return demoUndoStacks.get(page);
}

function undoDemoPage(page) {
  const previous = getDemoUndoStack(page).pop();
  if (!previous) {
    throw new Error("Nothing to undo on this page (empty undo stack).");
  }
  demoDomByPage.set(page, previous);
  return cloneDemoDom(page);
}

function searchDemoPdf(query) {
  const needle = String(query).toLowerCase();
  const total = state.totalPages || getTotalPages(state.info) || 3;
  const hits = [];
  for (let page = 1; page <= total; page += 1) {
    for (const node of getDemoDom(page).nodes) {
      if (node.text && String(node.text).toLowerCase().includes(needle)) {
        hits.push({
          page_number: page,
          node_id: node.id,
          bbox: node.bbox,
          snippet: String(node.text),
        });
      }
    }
  }
  return hits;
}

function applyDemoEdits(page, ops, dryRun) {
  const dom = getDemoDom(page);
  const warnings = [];
  let snapshotPushed = false;

  const snapshotOnce = () => {
    if (snapshotPushed || dryRun) return;
    getDemoUndoStack(page).push(JSON.parse(JSON.stringify(dom)));
    snapshotPushed = true;
  };
  const findEditable = (nodeId) => {
    const node = dom.nodes.find((candidate) => candidate.id === nodeId);
    if (!node) throw new Error(`node not found: ${nodeId}`);
    if (isReadOnlyNode(node)) throw new Error(`node ${nodeId} is read-only (no content-stream operators)`);
    return node;
  };

  for (const op of ops) {
    if (op.op === "move_node") {
      const node = findEditable(op.node_id);
      const dx = Number(op.dx ?? 0);
      const dy = Number(op.dy ?? 0);
      if (dryRun) continue;
      snapshotOnce();
      // Moving a table moves its cells with it.
      const childPrefix = `${node.id}/`;
      for (const target of dom.nodes) {
        if (target === node || (nodeKind(node) === "table" && target.id.startsWith(childPrefix))) {
          const bb = normalizeRect(target.bbox);
          target.bbox = { x0: bb.x0 + dx, y0: bb.y0 + dy, x1: bb.x1 + dx, y1: bb.y1 + dy };
        }
      }
      continue;
    }

    if (op.op !== "replace_text") {
      throw new Error(`Demo mode supports replace_text and move_node only, got ${op.op}`);
    }
    const node = findEditable(op.node_id);
    if (typeof node.text !== "string") {
      throw new Error(`node ${op.node_id} (${nodeKind(node)}) has no text to replace`);
    }
    if (String(op.text).length > Math.max(node.text.length * 2, 32)) {
      warnings.push({
        node_id: op.node_id,
        message: "replacement text is significantly longer than original; verify layout overflow",
      });
    }
    if (!dryRun) {
      snapshotOnce();
      node.text = op.text;
    }
  }

  return { applied: ops.length, dry_run: dryRun, warnings };
}

function renderDemoPage(page, dpi) {
  const dom = getDemoDom(page);
  const geo = pageGeometry(dom);
  const scale = Math.max(0.5, Number(dpi) / 72 || 2);
  const width = Math.round(geo.width * scale);
  const height = Math.round(geo.height * scale);
  // Map PDF space (Y up) onto the canvas (Y down) once, then draw in points.
  const toX = (x) => (x - geo.box.x0) * scale;
  const toY = (y) => (geo.box.y1 - y) * scale;

  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext("2d");
  if (!ctx) {
    return Promise.reject(new Error("Canvas 2D is unavailable in this browser."));
  }

  ctx.fillStyle = "#f7f7f4";
  ctx.fillRect(0, 0, width, height);
  ctx.textBaseline = "top";

  for (const node of dom.nodes) {
    const bb = normalizeRect(node.bbox);
    const x = toX(bb.x0);
    const y = toY(bb.y1);
    const boxWidth = (bb.x1 - bb.x0) * scale;
    const boxHeight = (bb.y1 - bb.y0) * scale;
    const fontSize = Number(node.style?.font_size ?? 12) * scale;
    const kind = nodeKind(node);

    if (kind === "image") {
      ctx.fillStyle = "#d9dee8";
      ctx.fillRect(x, y, boxWidth, boxHeight);
      ctx.strokeStyle = "#9aa3b2";
      ctx.lineWidth = 2;
      ctx.strokeRect(x, y, boxWidth, boxHeight);
      ctx.fillStyle = "#5b6472";
      ctx.font = `600 ${13 * scale}px Arial, sans-serif`;
      ctx.fillText("Image", x + 12 * scale, y + boxHeight / 2 - 6 * scale);
    } else if (kind === "graphic") {
      drawDemoBarChart(ctx, x, y, boxWidth, boxHeight, scale);
    } else if (kind === "table") {
      ctx.strokeStyle = "#5b6472";
      ctx.lineWidth = Math.max(1, scale);
      ctx.strokeRect(x, y, boxWidth, boxHeight);
    } else if (kind === "table_cell") {
      ctx.strokeStyle = "#9aa3b2";
      ctx.lineWidth = Math.max(1, scale * 0.5);
      ctx.strokeRect(x, y, boxWidth, boxHeight);
      ctx.fillStyle = "#23262e";
      ctx.font = `${node.style?.font_name?.includes("Bold") ? "700 " : ""}${fontSize}px Arial, sans-serif`;
      ctx.fillText(String(node.text ?? ""), x + 6 * scale, y + (boxHeight - fontSize) / 2);
    } else if (kind === "heading") {
      ctx.fillStyle = "#16181d";
      ctx.font = `700 ${fontSize}px Arial, sans-serif`;
      ctx.fillText(String(node.text ?? ""), x, y + 2);
    } else {
      ctx.fillStyle = isReadOnlyNode(node) ? "#6b7280" : "#23262e";
      ctx.font = `${fontSize}px Arial, sans-serif`;
      drawWrappedText(ctx, String(node.text ?? ""), x, y + 2, boxWidth, fontSize * 1.4);
    }
  }

  ctx.fillStyle = "#7c8598";
  ctx.font = `${11 * scale}px Arial, sans-serif`;
  ctx.textBaseline = "bottom";
  ctx.fillText(`Page ${page} (demo render, ${Math.round(Number(dpi) || 144)} dpi)`, (geo.width - 230) * scale, height - 12 * scale);

  return canvas;
}

function drawDemoBarChart(ctx, x, y, width, height, scale) {
  const values = [0.45, 0.7, 0.55, 0.9];
  const gap = 10 * scale;
  const barWidth = (width - gap * (values.length + 1)) / values.length;
  ctx.strokeStyle = "#9aa3b2";
  ctx.lineWidth = Math.max(1, scale);
  ctx.beginPath();
  ctx.moveTo(x, y + height);
  ctx.lineTo(x + width, y + height);
  ctx.stroke();
  ctx.fillStyle = "#7aa5ff";
  values.forEach((value, index) => {
    const barHeight = value * (height - gap);
    ctx.fillRect(x + gap + index * (barWidth + gap), y + height - barHeight, barWidth, barHeight);
  });
}

function drawWrappedText(ctx, text, x, y, maxWidth, lineHeight) {
  const words = text.split(/\s+/).filter(Boolean);
  let line = "";
  let cursorY = y;

  for (const word of words) {
    const candidate = line ? `${line} ${word}` : word;
    if (ctx.measureText(candidate).width > maxWidth && line) {
      ctx.fillText(line, x, cursorY);
      cursorY += lineHeight;
      line = word;
    } else {
      line = candidate;
    }
  }
  if (line) {
    ctx.fillText(line, x, cursorY);
  }
}

// ---------------------------------------------------------------------------
// Open action and event wiring
// ---------------------------------------------------------------------------

async function openFromInput() {
  const path = el.pdfPathInput.value.trim();
  if (!path && !demoMode) {
    setStatus("Enter a local PDF path, then press Open.", "error");
    el.pdfPathInput.focus();
    return;
  }
  await loadDocument(path || DEMO_SOURCE_PATH);
}

function wireEvents() {
  el.openBtn.addEventListener("click", openFromInput);
  el.browseBtn.addEventListener("click", browseForPdf);
  el.pdfPathInput.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      openFromInput();
    }
  });

  el.undoBtn.addEventListener("click", undoCurrentPage);

  el.searchBtn.addEventListener("click", runSearch);
  el.searchPrevBtn.addEventListener("click", () => stepSearch(-1));
  el.searchNextBtn.addEventListener("click", () => stepSearch(1));
  el.searchInput.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      runSearch();
    }
  });
  el.searchInput.addEventListener("input", () => {
    if (!el.searchInput.value.trim()) {
      clearSearch();
    }
  });

  el.prevPageBtn.addEventListener("click", () => goToPage(state.page - 1));
  el.nextPageBtn.addEventListener("click", () => goToPage(state.page + 1));

  el.zoomOutBtn.addEventListener("click", () => stepZoom(-1));
  el.zoomInBtn.addEventListener("click", () => stepZoom(1));
  el.zoomLabelBtn.addEventListener("click", () => requestZoom(1, null));
  el.stageScroll.addEventListener("wheel", onStageWheel, { passive: false });

  el.treeView.addEventListener("scroll", renderTreeWindow);
  el.stageScroll.addEventListener("scroll", scheduleEditorScroll, { passive: true });
  new ResizeObserver(repositionEditor).observe(el.stageScroll);
  window.addEventListener("resize", () => {
    if (state.dom) paintOverlay();
    firstRow = -1;
    renderTreeWindow();
  });
  el.editTextarea.addEventListener("input", () => { el.editReport.hidden = true; });
  canvas.addEventListener("pointerleave", () => setHover(null));
  canvas.addEventListener("click", onOverlayClick);
  canvas.addEventListener("pointerdown", onOverlayPointerDown);
  let hoverFrame = 0;
  let lastHoverEvent = null;
  canvas.addEventListener("pointermove", (event) => {
    if (dragState) {
      onBoxDragMove(event);
      return;
    }
    lastHoverEvent = event;
    if (!hoverFrame) {
      hoverFrame = window.requestAnimationFrame(() => {
        hoverFrame = 0;
        if (lastHoverEvent && !dragState) setHover(hitTest(lastHoverEvent));
      });
    }
  });
  el.editTextarea.addEventListener("input", autoSizeEditTextarea);
  canvas.addEventListener("pointerup", (event) => endBoxDrag(event, true));
  canvas.addEventListener("pointercancel", (event) => endBoxDrag(event, false));

  el.xrayBtn.addEventListener("click", toggleXray);
  el.moveBtn.addEventListener("click", toggleMoveMode);

  el.inspectorBtn.addEventListener("click", toggleInspector);
  el.inspectorCollapseBtn.addEventListener("click", () => setInspectorCollapsed(true));
  el.inspectorExpandBtn.addEventListener("click", () => setInspectorCollapsed(false));
  el.viewTreeBtn.addEventListener("click", () => setInspectorView("tree"));
  el.viewJsonBtn.addEventListener("click", () => setInspectorView("json"));
  el.treeView.addEventListener("click", onTreeClick);

  el.saveBtn.addEventListener("click", toggleSaveMenu);
  el.saveIncrementalBtn.addEventListener("click", () => saveWithMode(false));
  el.saveCompactBtn.addEventListener("click", () => saveWithMode(true));
  el.savePathInput.addEventListener("input", hideSaveError);
  el.savePathInput.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      saveWithMode(false);
    }
  });
  document.addEventListener("click", (event) => {
    if (el.saveMenu.hidden) return;
    const target = event.target;
    if (target instanceof Element && !target.closest(".save-wrap")) {
      closeSaveMenu();
    }
  });

  el.paletteBtn.addEventListener("click", openPalette);
  el.paletteInput.addEventListener("input", () => renderPalette(el.paletteInput.value));
  el.paletteInput.addEventListener("keydown", onPaletteInputKeyDown);
  el.paletteBackdrop.addEventListener("click", (event) => {
    if (event.target === el.paletteBackdrop) {
      closePalette();
    }
  });

  el.editCloseBtn.addEventListener("click", closeEditPanel);
  el.dryRunBtn.addEventListener("click", () => runEdit(true));
  el.applyBtn.addEventListener("click", () => runEdit(false));

  document.addEventListener("keydown", onGlobalKeyDown);
}

function init() {
  wireEvents();
  updateTopBar();
  buildInspector();
  updateZoomLabel(state.zoom);

  if (demoMode) {
    el.demoBanner.hidden = false;
    el.pdfPathInput.value = DEMO_SOURCE_PATH;
    loadDocument(DEMO_SOURCE_PATH);
  }
}

init();
