"use strict";

/*
 * Aclonebat desktop frontend.
 * All document work goes through Tauri v2 commands in src-tauri/src/main.rs.
 * Without Tauri (a plain browser) the same UI runs against synthetic demo data.
 */

// ---------------------------------------------------------------------------
// Elements and state
// ---------------------------------------------------------------------------

const el = {
  pdfPathInput: document.getElementById("pdfPathInput"),
  openBtn: document.getElementById("openBtn"),
  prevPageBtn: document.getElementById("prevPageBtn"),
  nextPageBtn: document.getElementById("nextPageBtn"),
  pageLabel: document.getElementById("pageLabel"),
  zoomOutBtn: document.getElementById("zoomOutBtn"),
  zoomInBtn: document.getElementById("zoomInBtn"),
  zoomLabelBtn: document.getElementById("zoomLabelBtn"),
  xrayBtn: document.getElementById("xrayBtn"),
  inspectorBtn: document.getElementById("inspectorBtn"),
  saveBtn: document.getElementById("saveBtn"),
  saveMenu: document.getElementById("saveMenu"),
  savePathInput: document.getElementById("savePathInput"),
  saveIncrementalBtn: document.getElementById("saveIncrementalBtn"),
  saveCompactBtn: document.getElementById("saveCompactBtn"),
  paletteBtn: document.getElementById("paletteBtn"),
  demoBanner: document.getElementById("demoBanner"),
  pageLoading: document.getElementById("pageLoading"),
  stageScroll: document.getElementById("stageScroll"),
  emptyState: document.getElementById("emptyState"),
  pageWrap: document.getElementById("pageWrap"),
  pageImage: document.getElementById("pageImage"),
  overlayLayer: document.getElementById("overlayLayer"),
  editPanel: document.getElementById("editPanel"),
  editCloseBtn: document.getElementById("editCloseBtn"),
  editNodeKind: document.getElementById("editNodeKind"),
  editNodeId: document.getElementById("editNodeId"),
  editFontStyle: document.getElementById("editFontStyle"),
  editBbox: document.getElementById("editBbox"),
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
const MAX_ZOOM = 3;
const DEMO_SOURCE_PATH = "C:\\Demo\\quarterly-report.pdf";
const KIND_ORDER = [
  { kind: "heading", label: "Heading", plural: "Headings" },
  { kind: "paragraph", label: "Paragraph", plural: "Paragraphs" },
  { kind: "image", label: "Image", plural: "Images" },
];

const state = {
  info: null,
  sourcePath: "",
  page: 1,
  totalPages: 0,
  dom: null,
  selectedId: null,
  xray: true,
  zoom: 1,
  inspectorView: "tree",
  inspectorCollapsed: false,
  paletteOpen: false,
  paletteIndex: 0,
  pageImageUrl: null,
};

// Tauri v2 IPC. Outside the desktop app this is undefined and demo mode runs.
const tauriInvoke = window.__TAURI__?.core?.invoke;
const demoMode = typeof tauriInvoke !== "function";

let zoomRenderTimer = null;
let toastTimer = null;
let paletteItems = [];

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

async function invokeInspectPage(page) {
  if (demoMode) {
    return cloneDemoDom(page);
  }
  return tauriInvoke("inspect_page", { page });
}

async function invokeApplyEdits(page, ops, dryRun) {
  if (demoMode) {
    return applyDemoEdits(page, ops, dryRun);
  }
  return tauriInvoke("apply_edits", { page, ops, dryRun });
}

async function invokeRenderPagePng(page, dpi) {
  if (demoMode) {
    return renderDemoPagePng(page);
  }
  return tauriInvoke("render_page_png", { page, dpi });
}

async function invokeSavePdf(outputPath, compact) {
  if (demoMode) {
    throw new Error("Demo mode: saving is disabled. Open the Tauri desktop app to save a real PDF.");
  }
  return tauriInvoke("save_pdf", { outputPath, compact });
}

// ---------------------------------------------------------------------------
// Rectangles and node helpers
// ---------------------------------------------------------------------------

// Rust serializes Rect as { x0, y0, x1, y1 }. Accept the [x0, y0, x1, y1]
// array shape too, so the overlay math works with either representation.
function normalizeRect(rect) {
  if (Array.isArray(rect)) {
    return {
      x0: Number(rect[0] ?? 0),
      y0: Number(rect[1] ?? 0),
      x1: Number(rect[2] ?? 612),
      y1: Number(rect[3] ?? 792),
    };
  }
  if (rect && typeof rect === "object") {
    return {
      x0: Number(rect.x0 ?? 0),
      y0: Number(rect.y0 ?? 0),
      x1: Number(rect.x1 ?? 612),
      y1: Number(rect.y1 ?? 792),
    };
  }
  return { x0: 0, y0: 0, x1: 612, y1: 792 };
}

function nodeKind(node) {
  return String(node?.kind ?? "paragraph").toLowerCase();
}

function getNodes() {
  return Array.isArray(state.dom?.nodes) ? state.dom.nodes : [];
}

function findNode(id) {
  return getNodes().find((node) => node.id === id) ?? null;
}

function getTotalPages(info) {
  const count = Number(info?.page_count ?? info?.pageCount ?? 0);
  return Number.isFinite(count) && count > 0 ? Math.floor(count) : 1;
}

// Convert a node bbox from PDF space (origin bottom-left, Y up) into CSS
// percentages over the rendered page (origin top-left, Y down), using the
// page media_box as the reference rectangle.
function bboxToCssPercent(node, mediaBox) {
  const mb = normalizeRect(mediaBox);
  const bb = normalizeRect(node?.bbox);
  const pageWidth = mb.x1 - mb.x0 > 0 ? mb.x1 - mb.x0 : 612;
  const pageHeight = mb.y1 - mb.y0 > 0 ? mb.y1 - mb.y0 : 792;

  const left = clampPercent(((bb.x0 - mb.x0) / pageWidth) * 100);
  const top = clampPercent(((mb.y1 - bb.y1) / pageHeight) * 100);
  const width = Math.max(0, Math.min(((bb.x1 - bb.x0) / pageWidth) * 100, 100 - left));
  const height = Math.max(0, Math.min(((bb.y1 - bb.y0) / pageHeight) * 100, 100 - top));

  return {
    left: `${left.toFixed(3)}%`,
    top: `${top.toFixed(3)}%`,
    width: `${width.toFixed(3)}%`,
    height: `${height.toFixed(3)}%`,
  };
}

function clampPercent(value) {
  if (!Number.isFinite(value)) return 0;
  return Math.min(100, Math.max(0, value));
}

function formatNumber(value) {
  const n = Number(value ?? 0);
  return Number.isFinite(n) ? String(Math.round(n * 10) / 10) : "0";
}

function formatRect(rect) {
  const r = normalizeRect(rect);
  return `${formatNumber(r.x0)}, ${formatNumber(r.y0)} to ${formatNumber(r.x1)}, ${formatNumber(r.y1)}`;
}

function fontStyleLabel(node) {
  const style = node?.style;
  if (!style) return "No text style (image)";
  const name = style.font_name ?? style.fontName ?? "";
  const size = style.font_size ?? style.fontSize;
  const sizeLabel = size === undefined || size === null ? "" : `${formatNumber(size)} pt`;
  return [name, sizeLabel].filter(Boolean).join(" ") || "Text";
}

function nodePreview(node) {
  const text = String(node?.text ?? "").replace(/\s+/g, " ").trim();
  if (text) return text;
  return nodeKind(node) === "image" ? "Image region, no text" : "No text";
}

// ---------------------------------------------------------------------------
// Status, toast, and loading helpers
// ---------------------------------------------------------------------------

function setStatus(message, tone = "info") {
  el.statusMessage.textContent = message;
  el.statusMessage.dataset.tone = tone;
}

function showError(error, context) {
  const message = error instanceof Error ? error.message : String(error);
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

function setLoading(visible) {
  el.pageLoading.hidden = !visible;
}

// ---------------------------------------------------------------------------
// Document loading and page rendering
// ---------------------------------------------------------------------------

async function loadDocument(path) {
  setLoading(true);
  try {
    const info = await invokeOpenPdf(path);
    state.info = info;
    state.sourcePath = path;
    state.totalPages = getTotalPages(info);
    state.page = 1;
    el.savePathInput.value = suggestedOutputPath();
    updateDocMeta();
    await loadCurrentPage();
    if (demoMode) {
      setStatus("Demo document loaded. Outside Tauri, PDF commands use synthetic data.", "info");
    } else {
      setStatus(`Opened ${path}. Click a highlighted block to edit it.`, "success");
    }
  } catch (error) {
    // Keep any previously opened document: a failed open does not replace
    // the session held by the backend either.
    showError(error, "Could not open PDF");
  } finally {
    setLoading(false);
    updateTopBar();
    buildInspector();
  }
}

async function loadCurrentPage() {
  if (!state.info) return;
  setLoading(true);
  try {
    state.dom = await invokeInspectPage(state.page);
    clearSelection();
    updatePageSize();
    await renderCurrentPage();
    buildOverlays();
    buildInspector();
    updateTopBar();
  } catch (error) {
    showError(error, `Could not load page ${state.page}`);
  } finally {
    setLoading(false);
  }
}

async function renderCurrentPage() {
  const dpi = Math.round(Math.min(300, Math.max(72, 150 * state.zoom)));
  try {
    let imageBlob;
    if (demoMode) {
      imageBlob = await invokeRenderPagePng(state.page, dpi);
    } else {
      const bytes = await invokeRenderPagePng(state.page, dpi);
      imageBlob = new Blob([new Uint8Array(bytes)], { type: "image/png" });
    }
    if (state.pageImageUrl) {
      URL.revokeObjectURL(state.pageImageUrl);
    }
    state.pageImageUrl = URL.createObjectURL(imageBlob);
    el.pageImage.src = state.pageImageUrl;
    el.pageImage.alt = `Rendered PDF page ${state.page}`;
    el.pageWrap.hidden = false;
    el.emptyState.hidden = true;
  } catch (error) {
    showError(error, `Could not render page ${state.page}`);
  }
}

function updatePageSize() {
  const mb = normalizeRect(state.dom?.media_box);
  const pageWidth = mb.x1 - mb.x0 > 0 ? mb.x1 - mb.x0 : 612;
  const pageHeight = mb.y1 - mb.y0 > 0 ? mb.y1 - mb.y0 : 792;
  el.pageWrap.style.aspectRatio = `${pageWidth} / ${pageHeight}`;
  el.pageWrap.style.width = `${Math.round(BASE_PAGE_WIDTH * state.zoom)}px`;
}

async function goToPage(page) {
  if (!state.info || state.totalPages < 1) return;
  const target = Math.min(state.totalPages, Math.max(1, Math.floor(page)));
  if (target === state.page && state.dom) return;
  state.page = target;
  updateTopBar();
  await loadCurrentPage();
}

// ---------------------------------------------------------------------------
// X-Ray overlay and selection
// ---------------------------------------------------------------------------

function buildOverlays() {
  el.overlayLayer.replaceChildren();
  el.overlayLayer.hidden = !state.xray || !state.dom;
  const mediaBox = state.dom?.media_box;

  for (const node of getNodes()) {
    const kind = nodeKind(node);
    const box = bboxToCssPercent(node, mediaBox);

    const overlay = document.createElement("button");
    overlay.type = "button";
    overlay.className = "overlay-node";
    overlay.dataset.kind = kind;
    overlay.dataset.nodeId = node.id;
    overlay.setAttribute("aria-label", `Select node ${node.id}, ${kind}`);
    overlay.title = `${node.id} (${kind})`;
    overlay.style.left = box.left;
    overlay.style.top = box.top;
    overlay.style.width = box.width;
    overlay.style.height = box.height;
    if (node.id === state.selectedId) {
      overlay.classList.add("overlay-node--selected");
    }

    const label = document.createElement("span");
    label.className = "overlay-node-label";
    label.textContent = node.id;
    overlay.append(label);
    overlay.addEventListener("click", () => selectNode(node.id));
    el.overlayLayer.append(overlay);
  }
}

function toggleXray() {
  state.xray = !state.xray;
  el.xrayBtn.setAttribute("aria-pressed", String(state.xray));
  el.overlayLayer.hidden = !state.xray || !state.dom;
  setStatus(state.xray ? "X-Ray overlay on. Press Tab to toggle it." : "X-Ray overlay off.");
}

function selectNode(id, options = {}) {
  const node = findNode(id);
  if (!node) return;
  state.selectedId = id;

  el.overlayLayer.querySelectorAll(".overlay-node").forEach((overlay) => {
    overlay.classList.toggle("overlay-node--selected", overlay.dataset.nodeId === id);
  });
  el.treeView.querySelectorAll(".tree-row").forEach((row) => {
    row.classList.toggle("tree-row--selected", row.dataset.nodeId === id);
  });

  populateEditPanel(node, options.keepReport === true);

  if (options.scrollOverlay === true) {
    const overlay = el.overlayLayer.querySelector(`[data-node-id="${CSS.escape(id)}"]`);
    if (overlay) overlay.scrollIntoView({ block: "nearest", inline: "nearest" });
  }
  if (options.focusEditor === true) {
    el.editTextarea.focus();
    el.editTextarea.select();
  }
}

function clearSelection() {
  state.selectedId = null;
  el.editPanel.hidden = true;
  el.editTextarea.value = "";
  el.editReport.hidden = true;
  el.editReport.replaceChildren();
}

function closeEditPanel() {
  clearSelection();
  el.overlayLayer.querySelectorAll(".overlay-node--selected").forEach((overlay) => {
    overlay.classList.remove("overlay-node--selected");
  });
  el.treeView.querySelectorAll(".tree-row--selected").forEach((row) => {
    row.classList.remove("tree-row--selected");
  });
}

function isTextEditableNode(node) {
  return Boolean(node) && nodeKind(node) !== "image" && node.text !== null && node.text !== undefined;
}

function updateEditActionButtons() {
  const editable = isTextEditableNode(findNode(state.selectedId));
  el.dryRunBtn.disabled = !editable;
  el.applyBtn.disabled = !editable;
}

function populateEditPanel(node, keepReport) {
  const kind = nodeKind(node);
  const isImage = !isTextEditableNode(node);

  el.editNodeKind.textContent = kind;
  el.editNodeKind.dataset.kind = kind;
  el.editNodeId.textContent = node.id;
  el.editFontStyle.textContent = fontStyleLabel(node);
  el.editBbox.textContent = formatRect(node.bbox);

  el.editTextarea.value = String(node.text ?? "");
  el.editTextarea.disabled = isImage;
  el.editTextarea.placeholder = isImage
    ? "Images have no editable text in the Semantic DOM."
    : "Replacement text for this node";
  updateEditActionButtons();

  if (!keepReport) {
    el.editReport.hidden = true;
    el.editReport.replaceChildren();
  }
  el.editPanel.hidden = false;
}

// ---------------------------------------------------------------------------
// Semantic edits: dry-run and apply
// ---------------------------------------------------------------------------

async function runEdit(dryRun) {
  const node = findNode(state.selectedId);
  if (!node) return;

  const ops = [
    {
      op: "replace_text",
      node_id: node.id,
      text: el.editTextarea.value,
      overflow: "auto",
    },
  ];

  el.dryRunBtn.disabled = true;
  el.applyBtn.disabled = true;
  el.editReport.hidden = true;
  el.editReport.replaceChildren();

  try {
    const report = await invokeApplyEdits(state.page, ops, dryRun);
    const warnings = Array.isArray(report?.warnings) ? report.warnings : [];
    const applied = Number(report?.applied ?? ops.length);

    if (!dryRun) {
      // Reload the session DOM so the inspector and editor show stored text.
      // The rendered image still comes from the source file until saving.
      const selectedId = state.selectedId;
      state.dom = await invokeInspectPage(state.page);
      await renderCurrentPage();
      buildOverlays();
      buildInspector();
      selectNode(selectedId, { keepReport: true });
      showEditReport(report, false);
      setStatus(`Applied ${applied} edit(s) to ${selectedId}. Save to write the PDF file.`, "success");
      showToast(`Applied to ${selectedId}. Save to write the PDF file.`, "success");
    } else {
      showEditReport(report, true);
      setStatus(
        warnings.length > 0
          ? `Dry-run finished with ${warnings.length} warning(s). Nothing was changed.`
          : "Dry-run finished with no warnings. Nothing was changed.",
        warnings.length > 0 ? "error" : "success"
      );
    }
  } catch (error) {
    showError(error, dryRun ? "Dry-run failed" : "Apply failed");
  } finally {
    updateEditActionButtons();
  }
}

function showEditReport(report, dryRun) {
  const warnings = Array.isArray(report?.warnings) ? report.warnings : [];
  const applied = Number(report?.applied ?? 0);
  el.editReport.replaceChildren();

  const title = document.createElement("strong");
  title.textContent = dryRun
    ? `Dry-run report: ${applied} op(s) checked, nothing was changed.`
    : `Applied report: ${applied} op(s) updated in this session.`;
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
// Inspector: tree view, JSON view, collapse
// ---------------------------------------------------------------------------

function buildInspector() {
  const nodes = getNodes();
  if (!state.dom) {
    el.nodeCountLabel.textContent = "No document open";
    el.inspectorMeta.textContent = "";
  } else {
    const pageNumber = state.dom.page_number ?? state.page;
    el.nodeCountLabel.textContent = `${nodes.length} node(s) on page ${pageNumber}`;
    el.inspectorMeta.textContent = `media_box ${formatRect(state.dom.media_box)}`;
  }

  if (state.inspectorView === "json") {
    updateJsonView();
  } else {
    buildTreeView();
  }
}

function buildTreeView() {
  el.treeView.replaceChildren();

  if (!state.dom) {
    el.treeView.append(treeEmptyMessage("Open a PDF to inspect its Semantic DOM."));
    return;
  }

  const nodes = getNodes();
  if (nodes.length === 0) {
    el.treeView.append(treeEmptyMessage("This page has no Semantic DOM nodes."));
    return;
  }

  const knownKinds = new Set(KIND_ORDER.map((group) => group.kind));
  for (const group of KIND_ORDER) {
    const groupNodes = nodes.filter((node) => nodeKind(node) === group.kind);
    if (groupNodes.length > 0) {
      el.treeView.append(buildTreeGroup(group.plural, groupNodes));
    }
  }

  const otherNodes = nodes.filter((node) => !knownKinds.has(nodeKind(node)));
  if (otherNodes.length > 0) {
    el.treeView.append(buildTreeGroup("Other", otherNodes));
  }
}

function buildTreeGroup(title, nodes) {
  const group = document.createElement("section");
  group.className = "tree-group";

  const heading = document.createElement("h3");
  heading.className = "tree-group-title";
  heading.textContent = `${title} (${nodes.length})`;
  group.append(heading);

  for (const node of nodes) {
    group.append(buildTreeRow(node));
  }
  return group;
}

function buildTreeRow(node) {
  const kind = nodeKind(node);
  const row = document.createElement("button");
  row.type = "button";
  row.className = "tree-row";
  row.dataset.kind = kind;
  row.dataset.nodeId = node.id;
  row.setAttribute("role", "treeitem");
  row.setAttribute("aria-label", `Select node ${node.id}, ${kind}`);
  if (node.id === state.selectedId) {
    row.classList.add("tree-row--selected");
  }

  const head = document.createElement("span");
  head.className = "tree-row-head";

  const idLabel = document.createElement("span");
  idLabel.className = "tree-row-id";
  idLabel.textContent = node.id;

  const kindLabel = document.createElement("span");
  kindLabel.className = "tree-row-kind";
  kindLabel.textContent = kind;

  head.append(idLabel, kindLabel);

  const preview = document.createElement("span");
  preview.className = "tree-row-preview";
  preview.textContent = nodePreview(node);

  row.append(head, preview);
  row.addEventListener("click", () => {
    selectNode(node.id, { scrollOverlay: true, focusEditor: true });
  });
  return row;
}

function treeEmptyMessage(text) {
  const div = document.createElement("div");
  div.className = "tree-empty";
  div.textContent = text;
  return div;
}

function updateJsonView() {
  el.jsonView.textContent = state.dom ? JSON.stringify(state.dom, null, 2) : "{}";
}

function setInspectorView(view) {
  state.inspectorView = view;
  const isTree = view === "tree";
  el.viewTreeBtn.setAttribute("aria-pressed", String(isTree));
  el.viewJsonBtn.setAttribute("aria-pressed", String(!isTree));
  el.treeView.hidden = !isTree;
  el.jsonView.hidden = isTree;
  buildInspector();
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
// Zoom and top bar state
// ---------------------------------------------------------------------------

function setZoom(nextZoom) {
  const clamped = Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, nextZoom));
  state.zoom = Math.round(clamped * 100) / 100;
  el.zoomLabelBtn.textContent = `${Math.round(state.zoom * 100)}%`;
  updatePageSize();
  if (!state.info) return;

  window.clearTimeout(zoomRenderTimer);
  zoomRenderTimer = window.setTimeout(() => {
    renderCurrentPage();
  }, 250);
}

function updateTopBar() {
  const hasDoc = Boolean(state.info);
  el.pageLabel.textContent = hasDoc ? `Page ${state.page} of ${state.totalPages}` : "Page 0 of 0";
  el.prevPageBtn.disabled = !hasDoc || state.page <= 1;
  el.nextPageBtn.disabled = !hasDoc || state.page >= state.totalPages;
  el.zoomOutBtn.disabled = !hasDoc;
  el.zoomInBtn.disabled = !hasDoc;
  el.zoomLabelBtn.disabled = !hasDoc;
  el.saveBtn.disabled = !hasDoc;
  el.openBtn.disabled = false;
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
  if (!outputPath) {
    setStatus("Enter an output path before saving.", "error");
    el.savePathInput.focus();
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
    showError(error, "Save failed");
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
      id: "toggle-xray",
      label: "Toggle X-Ray overlay",
      hint: "Tab",
      run: toggleXray,
    },
    {
      id: "zoom-in",
      label: "Zoom in",
      hint: "+10%",
      run: () => setZoom(state.zoom + 0.1),
    },
    {
      id: "zoom-out",
      label: "Zoom out",
      hint: "-10%",
      run: () => setZoom(state.zoom - 0.1),
    },
    {
      id: "zoom-reset",
      label: "Reset zoom to 100%",
      hint: "100%",
      run: () => setZoom(1),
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

function onGlobalKeyDown(event) {
  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "k") {
    event.preventDefault();
    togglePalette();
    return;
  }

  if (event.key === "Tab" && !state.paletteOpen && !isEditableTarget(event.target)) {
    event.preventDefault();
    toggleXray();
    return;
  }

  if (event.key === "Escape") {
    if (state.paletteOpen) {
      closePalette();
    } else if (!el.saveMenu.hidden) {
      closeSaveMenu();
      el.saveBtn.focus();
    } else if (!el.editPanel.hidden && event.target !== el.editTextarea) {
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
  return {
    page_number: pageNumber,
    media_box: { x0: 0, y0: 0, x1: 612, y1: 792 },
    nodes: [
      {
        id: `p${pageNumber}/h0`,
        kind: "heading",
        bbox: { x0: 72, y0: 700, x1: 360, y1: 723 },
        text: `Quarterly report, page ${pageNumber}`,
        style: style("Helvetica-Bold", 20),
        source_op_indices: [0],
      },
      {
        id: `p${pageNumber}/p1`,
        kind: "paragraph",
        bbox: { x0: 72, y0: 656, x1: 520, y1: 690 },
        text: "Revenue grew steadily this quarter, driven by repeat customers and a shorter checkout flow.",
        style: style("Helvetica", 12),
        source_op_indices: [1, 2],
      },
      {
        id: `p${pageNumber}/p2`,
        kind: "paragraph",
        bbox: { x0: 72, y0: 606, x1: 486, y1: 640 },
        text: "Costs stayed flat while support response times improved across every region.",
        style: style("Helvetica", 12),
        source_op_indices: [3, 4],
      },
      {
        id: `p${pageNumber}/img3`,
        kind: "image",
        bbox: { x0: 72, y0: 470, x1: 322, y1: 585 },
        text: null,
        style: null,
        source_op_indices: [5],
      },
      {
        id: `p${pageNumber}/p4`,
        kind: "paragraph",
        bbox: { x0: 72, y0: 420, x1: 512, y1: 454 },
        text: "The editable text in this block comes from the synthetic Semantic DOM, not from a real file.",
        style: style("Helvetica", 12),
        source_op_indices: [6, 7],
      },
    ],
  };
}

function applyDemoEdits(page, ops, dryRun) {
  const dom = getDemoDom(page);
  const warnings = [];

  for (const op of ops) {
    if (op.op !== "replace_text") {
      throw new Error(`Demo mode supports replace_text only, got ${op.op}`);
    }
    const node = dom.nodes.find((candidate) => candidate.id === op.node_id);
    if (!node) {
      throw new Error(`node not found: ${op.node_id}`);
    }
    const oldLength = String(node.text ?? "").length;
    if (String(op.text).length > Math.max(oldLength * 2, 32)) {
      warnings.push({
        node_id: op.node_id,
        message: "replacement text is significantly longer than original; verify layout overflow",
      });
    }
    if (!dryRun) {
      node.text = op.text;
    }
  }

  return { applied: ops.length, dry_run: dryRun, warnings };
}

function renderDemoPagePng(page) {
  const dom = getDemoDom(page);
  const mb = normalizeRect(dom.media_box);
  const scale = 2;
  const width = Math.round((mb.x1 - mb.x0) * scale);
  const height = Math.round((mb.y1 - mb.y0) * scale);

  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext("2d");
  if (!ctx) {
    return Promise.reject(new Error("Canvas 2D is unavailable in this browser."));
  }

  ctx.fillStyle = "#f7f7f4";
  ctx.fillRect(0, 0, width, height);

  for (const node of dom.nodes) {
    const bb = normalizeRect(node.bbox);
    const x = (bb.x0 - mb.x0) * scale;
    const y = (mb.y1 - bb.y1) * scale;
    const boxWidth = (bb.x1 - bb.x0) * scale;

    if (nodeKind(node) === "image") {
      ctx.fillStyle = "#d9dee8";
      ctx.fillRect(x, y, boxWidth, (bb.y1 - bb.y0) * scale);
      ctx.strokeStyle = "#9aa3b2";
      ctx.lineWidth = 2;
      ctx.strokeRect(x, y, boxWidth, (bb.y1 - bb.y0) * scale);
      ctx.fillStyle = "#5b6472";
      ctx.font = `600 ${13 * scale}px Arial, sans-serif`;
      ctx.textBaseline = "middle";
      ctx.fillText("Image", x + 12 * scale, y + ((bb.y1 - bb.y0) * scale) / 2);
    } else if (nodeKind(node) === "heading") {
      ctx.fillStyle = "#16181d";
      ctx.font = `700 ${20 * scale}px Arial, sans-serif`;
      ctx.textBaseline = "top";
      ctx.fillText(String(node.text ?? ""), x, y + 2);
    } else {
      ctx.fillStyle = "#23262e";
      ctx.font = `${12 * scale}px Arial, sans-serif`;
      ctx.textBaseline = "top";
      drawWrappedText(ctx, String(node.text ?? ""), x, y + 2, boxWidth, 17 * scale);
    }
  }

  ctx.fillStyle = "#7c8598";
  ctx.font = `${11 * scale}px Arial, sans-serif`;
  ctx.textBaseline = "bottom";
  ctx.fillText(`Page ${page} (demo render)`, (mb.x1 - mb.x0 - 180) * scale, height - 24);

  return new Promise((resolve, reject) => {
    canvas.toBlob((blob) => {
      if (blob) {
        resolve(blob);
      } else {
        reject(new Error("Could not encode the demo page as PNG."));
      }
    }, "image/png");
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
  el.pdfPathInput.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      openFromInput();
    }
  });

  el.prevPageBtn.addEventListener("click", () => goToPage(state.page - 1));
  el.nextPageBtn.addEventListener("click", () => goToPage(state.page + 1));

  el.zoomOutBtn.addEventListener("click", () => setZoom(state.zoom - 0.1));
  el.zoomInBtn.addEventListener("click", () => setZoom(state.zoom + 0.1));
  el.zoomLabelBtn.addEventListener("click", () => setZoom(1));

  el.xrayBtn.addEventListener("click", toggleXray);

  el.inspectorBtn.addEventListener("click", toggleInspector);
  el.inspectorCollapseBtn.addEventListener("click", () => setInspectorCollapsed(true));
  el.inspectorExpandBtn.addEventListener("click", () => setInspectorCollapsed(false));
  el.viewTreeBtn.addEventListener("click", () => setInspectorView("tree"));
  el.viewJsonBtn.addEventListener("click", () => setInspectorView("json"));

  el.saveBtn.addEventListener("click", toggleSaveMenu);
  el.saveIncrementalBtn.addEventListener("click", () => saveWithMode(false));
  el.saveCompactBtn.addEventListener("click", () => saveWithMode(true));
  el.savePathInput.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      saveWithMode(false);
    }
  });
  document.addEventListener("click", (event) => {
    if (el.saveMenu.hidden) return;
    const target = event.target;
    if (target instanceof Node && !target.closest(".save-wrap")) {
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
  el.zoomLabelBtn.textContent = "100%";

  if (demoMode) {
    el.demoBanner.hidden = false;
    el.pdfPathInput.value = DEMO_SOURCE_PATH;
    loadDocument(DEMO_SOURCE_PATH);
  }
}

init();
