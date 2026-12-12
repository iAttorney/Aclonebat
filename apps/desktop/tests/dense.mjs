import { connect } from "./cdp.mjs";
import { spawn } from "node:child_process";
import { mkdtempDisposableSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { pathToFileURL } from "node:url";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";

// A stand-in for the Tauri backend: one 1500-node page whose first node is
// read-only, with edits, undo, search and blank frames.
function mockTauri() {
  const rect = (x0, y0, x1, y1) => ({ x0, y0, x1, y1 });
  let dom = {
    page_number: 1,
    view_box: rect(0, 0, 612, 792),
    rotation: 0,
    nodes: Array.from({ length: 1500 }, (_, i) => {
      const x = 6 + (i % 25) * 24, y = 780 - Math.floor(i / 25) * 13;
      return { id: "N" + i, kind: "paragraph", bbox: rect(x, y - 9, x + 22, y), text: String(i),
        font: "Helvetica", size: 7, editable: i !== 0 };
    }),
  };
  const undo = [];
  const gzip = (value) => new Response(new Blob([JSON.stringify(value)]).stream()
    .pipeThrough(new CompressionStream("gzip"))).arrayBuffer();
  const apply = (ops, dryRun) => {
    const next = structuredClone(dom);
    const warnings = [];
    for (const op of ops) {
      const node = next.nodes.find((n) => n.id === op.node_id);
      if (op.op === "replace_text") {
        if (op.text.length > 2 * node.text.length) warnings.push({ node_id: node.id, message: "text may overflow" });
        node.text = op.text;
      } else {
        const b = node.bbox;
        node.bbox = rect(b.x0 + op.dx, b.y0 + op.dy, b.x1 + op.dx, b.y1 + op.dy);
      }
    }
    if (!dryRun) { undo.push(dom); dom = next; }
    return { applied: ops.length, dry_run: dryRun, warnings };
  };
  const commands = {
    open_pdf: () => ({ version: "1.7", page_count: 1, encrypted: false, tagged: false, title: null, author: null }),
    page: ({ action }) => {
      const report = action.type === "apply" ? apply(action.ops, action.dry_run) : null;
      if (action.type === "undo") dom = undo.pop();
      return gzip({ dom: report?.dry_run ? null : dom, undo_depth: undo.length, report });
    },
    render_page: ({ dpi, region }) => {
      const scale = dpi / 72;
      const [w, h] = region ? [region[2], region[3]] : [Math.floor(612 * scale), Math.floor(792 * scale)];
      const bytes = new Uint8Array(w * h * 4 + 4).fill(255);
      new DataView(bytes.buffer).setUint32(w * h * 4, w, true);
      return bytes.buffer;
    },
    search_pdf: ({ query }) => dom.nodes.filter((n) => n.text.includes(query))
      .map((n) => ({ page_number: 1, node_id: n.id, bbox: n.bbox, snippet: n.text })),
  };
  window.__TAURI__ = { core: { invoke: async (command, args) => commands[command](args) } };
}

// From the repository root, run with Node 24.4+ and a local Edge installation.
const profile = mkdtempDisposableSync(tmpdir() + "/aclonebat-edge-");
const csp = JSON.parse(readFileSync("apps/desktop/src-tauri/tauri.conf.json", "utf8")).app.security.csp;
const edge = spawn(
  "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
  [
    "--headless=new",
    "--no-first-run",
    "--disable-background-networking",
    "--disable-sync",
    "--remote-debugging-port=0",
    "--window-size=1440,940",
    "--user-data-dir=" + profile.path,
    "about:blank",
  ],
  { windowsHide: true },
);
const timeout = setTimeout(() => {
  edge.kill();
  throw Error("Edge timed out");
}, 30000);
try {
  const port = await new Promise((resolve, reject) => {
    edge.stderr.on("data", (data) => {
      const m = String(data).match(/127.0.0.1:(\d+)/);
      if (m) resolve(m[1]);
    });
    edge.on("exit", reject);
  });
  const pages = await (await fetch("http://127.0.0.1:" + port + "/json/list")).json();
  const { socket, send, evaluate, waitFor, errors } = await connect(
    pages.find((p) => p.type === "page").webSocketDebuggerUrl,
  );
  await send("Page.addScriptToEvaluateOnNewDocument", { source: `(${mockTauri})()` });
  await send("Page.addScriptToEvaluateOnNewDocument", {
    source: `
    const watchHead = new MutationObserver(()=>{
      if(!document.head)return;
      const meta=document.createElement('meta');
      meta.httpEquiv='Content-Security-Policy';
      meta.content=${JSON.stringify(csp)};
      document.head.prepend(meta);
      watchHead.disconnect();
    });
    watchHead.observe(document,{childList:true,subtree:true});
  `,
  });
  await send("Page.navigate", { url: pathToFileURL("apps/desktop/dist/index.html").href });
  await delay(200);
  await waitFor('typeof loadDocument==="function"');
  assert.equal(await evaluate('document.querySelector("meta[http-equiv]").content'), csp);
  await evaluate('loadDocument("C:/dense.pdf")');
  await waitFor("state.renderedPage === 1");
  await delay(120);
  const key = async (key, ctrl = false) => {
    for (const type of ["rawKeyDown", "keyUp"])
      await send("Input.dispatchKeyEvent", { type, key, modifiers: ctrl ? 2 : 0 });
  };
  const mouse = (type, x, y, opts = {}) => send("Input.dispatchMouseEvent", { type, x, y, ...opts });
  const [x, y] = await evaluate(
    `[canvas.getBoundingClientRect().left+overlayWidth*258/612,canvas.getBoundingClientRect().top+overlayHeight*146/792]`,
  );
  const click = async (x, y) => {
    await mouse("mouseMoved", x, y);
    for (const type of ["mousePressed", "mouseReleased"])
      await mouse(type, x, y, { button: "left", clickCount: 1 });
  };
  // Rapid Box A -> Box B -> Box C switching on the dense page at 300% zoom:
  // every press must select the new node, load its text into the editor and
  // finish inside one frame, while the overlay bitmap stays VRAM-bounded.
  const stageScroll = await evaluate("[el.stageScroll.scrollLeft, el.stageScroll.scrollTop]");
  await evaluate(`(() => {
    state.zoom = 3.0;
    updatePageSize();
    updateZoomLabel(state.zoom);
    el.stageScroll.scrollTo(0, 0);
    paintOverlay();
    window.switchDurations = [];
    window.switchCandidates = Array.from(overlayById.keys());
    window.nextSwitchTarget = () => {
      const view = el.stageScroll.getBoundingClientRect();
      const page = canvas.getBoundingClientRect();
      while (switchCandidates.length) {
        const id = switchCandidates.shift();
        const box = id === state.selectedId ? null : overlayById.get(id);
        if (!box || !nodeCapabilities(box.node).canEditText) continue;
        const x = page.left + (box.left + box.width / 2) * page.width;
        const y = page.top + (box.top + box.height / 2) * page.height;
        if (x < view.left + 4 || x > view.right - 4 || y < view.top + 4 || y > view.bottom - 4) continue;
        if (document.elementFromPoint(x, y) !== canvas) continue;
        return [id, x, y, box.node.text];
      }
      return [];
    };
    window.selectNodeImpl = selectNode;
    selectNode = (id, options) => {
      const started = performance.now();
      const result = selectNodeImpl(id, options);
      switchDurations.push(performance.now() - started);
      return result;
    };
  })()`);
  const opened = await evaluate("nextSwitchTarget()");
  assert.ok(opened.length, "no dense box is clickable at 300% zoom");
  await click(opened[1], opened[2]);
  assert.equal(
    await evaluate(`state.selectedId===${JSON.stringify(opened[0])} && !el.editTextarea.hidden`),
    true,
  );
  const switches = [];
  for (let i = 0; i < 5; i++) {
    const target = await evaluate("nextSwitchTarget()");
    assert.ok(target.length, "ran out of clickable dense boxes");
    const [id, x, y, text] = target;
    const before = await evaluate("switchDurations.length");
    await mouse("mouseMoved", x, y);
    await mouse("mousePressed", x, y, { button: "left", clickCount: 1 });
    const [selectedId, value, count, ms] = await evaluate(
      "[state.selectedId, el.editTextarea.value, switchDurations.length, switchDurations.at(-1) ?? null]",
    );
    await mouse("mouseReleased", x, y, { button: "left", clickCount: 1 });
    switches.push({ id, selected: selectedId === id, value: value === text, ms: count > before ? ms : null });
  }
  for (const { id, selected, value, ms } of switches) {
    assert.equal(selected, true, `${id} was not selected on pointerdown at 300% zoom`);
    assert.equal(value, true, `${id} text never reached #editTextarea`);
    assert.ok(ms !== null && ms < 16, `${id} switch took ${ms}ms of JS time`);
  }
  const [canvasWidth, canvasHeight] = await evaluate("[canvas.width, canvas.height]");
  assert.ok(
    canvasWidth <= 2048 && canvasHeight <= 2048,
    `#overlayCanvas is ${canvasWidth}x${canvasHeight} at 300% zoom`,
  );
  assert.deepEqual(errors, []);
  await evaluate(`selectNode = selectNodeImpl;
   clearSelection();
   state.zoom = 1;
   updatePageSize();
   updateZoomLabel(state.zoom);
   paintOverlay();
   el.stageScroll.scrollTo(${stageScroll[0]}, ${stageScroll[1]});`);
  const viewport = await evaluate("el.stageScroll.clientHeight");
  await click(x - (240 * 760) / 612, y - (130 * 760) / 612);
  assert.equal(await evaluate('state.selectedId==="N0" && el.editTextarea.hidden'), true);
  await click(x, y);
  assert.equal(
    await evaluate(
      '!state.xray && document.activeElement===el.editTextarea && state.selectedId==="N260" && Math.abs(el.editTextarea.getBoundingClientRect().width-overlayWidth*22/612)<1',
    ),
    true,
  );
  // Scrolling moves only the toolbar. Check that the scroll handler neither
  // remeasures the stage nor changes the editor's size.
  const scroll = await evaluate(`(async () => {
    const stage = el.stageScroll;
    const original = stage.scrollTop;
    const height = el.editTextarea.style.height;
    const start = parseFloat(el.editPanel.style.top);
    let reads = 0;
    for (const element of [canvas, stage]) {
      element.getBoundingClientRect = function () {
        reads++;
        return Element.prototype.getBoundingClientRect.call(this);
      };
    }
    const afterScroll = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    stage.scrollTop += 24;
    await afterScroll();
    const shift = start - parseFloat(el.editPanel.style.top);
    stage.scrollTop = original;
    await afterScroll();
    for (const element of [canvas, stage]) delete element.getBoundingClientRect;
    return { reads, shift, resized: height !== el.editTextarea.style.height };
  })()`);
  assert.deepEqual(scroll, { reads: 0, shift: 24, resized: false });
  await send("Input.insertText", { text: "long ".repeat(20) });
  await evaluate("el.dryRunBtn.click()");
  await waitFor('el.editReport.dataset.tone==="warning"');
  await evaluate("el.editTextarea.focus(); el.editTextarea.select()");
  await send("Input.insertText", { text: "ABC" });
  await key("Enter", true);
  await waitFor('findNode("N260").text==="ABC" && !state.editInFlight');
  await key("z", true);
  await waitFor('findNode("N260").text==="260" && !state.undoInFlight');
  await key("x");
  assert.equal(await evaluate("state.xray"), true);
  const metrics = async () =>
    Object.fromEntries((await send("Performance.getMetrics")).metrics.map((m) => [m.name, m.value]));
  await delay(50);
  const baseline = await metrics();
  const stats = await evaluate(`(async()=>{
   const clicks=[], paints=[];
   for(let i=0;i<60;i++){
     await new Promise(requestAnimationFrame);
     const r=canvas.getBoundingClientRect();
     const event=new MouseEvent("click",{clientX:r.left+(18+i%24*24)*overlayWidth/612,clientY:r.top+146*overlayHeight/792});
     let t=performance.now();
     canvas.dispatchEvent(event);
     if(state.selectedId!=="N"+(250+i%24))throw Error(state.selectedId);
     void el.editTextarea.offsetWidth;
     clicks.push(performance.now()-t);
     t=performance.now();
     paintOverlay();
     paints.push(performance.now()-t);
   }
   return {max:Math.max(...clicks),p95:clicks.sort((a,b)=>a-b)[56],paint95:paints.sort((a,b)=>a-b)[56],
    rows:treeRowById.size,viewport:el.stageScroll.clientHeight};
 })()`);
  stats.layouts = (await metrics()).LayoutCount - baseline.LayoutCount;
  console.log(stats);
  assert.equal(stats.viewport, viewport);
  assert.ok(stats.rows <= 50);
  await key("Escape");
  await key("m");
  assert.equal(await evaluate("state.moveMode && el.editTextarea.hidden"), true);
  await mouse("mousePressed", x, y, { button: "left", buttons: 1, clickCount: 1 });
  await mouse("mouseMoved", x + 15, y + 12, { button: "left", buttons: 1 });
  await mouse("mouseReleased", x + 15, y + 12, { button: "left", clickCount: 1 });
  await waitFor('findNode("N260").bbox.x0>250');
  await key("m");
  const renders = await evaluate("renderRequestSeq");
  await evaluate(`window.framesDuringZoom=[];
   requestAnimationFrame(function frame(t){
     if (zoomGesture) framesDuringZoom.push(t);
     if (!framesDuringZoom.length || zoomGesture) requestAnimationFrame(frame);
   });`);
  for (let i = 0; i < 15; i++) await mouse("mouseWheel", x, y, { deltaX: 0, deltaY: -15, modifiers: 2 });
  await waitFor("state.zoom>1 && !zoomGesture");
  assert.equal(await evaluate("renderRequestSeq"), renders + 1);
  console.log(
    "Zoom preview FPS",
    await evaluate(
      "Math.round((framesDuringZoom.length-1)*1000/(framesDuringZoom.at(-1)-framesDuringZoom[0]))",
    ),
  );
  assert.ok(await evaluate("treeRowById.size <= 50"));
  await key("f", true);
  await send("Input.insertText", { text: "1499" });
  await key("Enter");
  await waitFor('renderedSearch.activeId==="N1499" && treeRowById.has("N1499")');
  await key("Escape");
  await key("x");
  await evaluate(`(() => {
    const rect=(x0,y0,x1,y1)=>({x0,y0,x1,y1});
    const cell={...findNode('N12'),id:"T/r0c0",kind:"table_cell",row:0,col:0,bbox:rect(80,630,180,660)};
    setDom({...state.dom,view_box:rect(20,20,600,770),rotation:90,nodes:[
      {id:"T",kind:"table",rows:1,cols:1,bbox:rect(40,480,200,720),editable:true},
      cell
    ]});
    updatePageSize();
    renderDomViews();
    el.stageScroll.scrollTo(0,0);
 })()`);
  const [cx, cy] = await evaluate(
    `[canvas.getBoundingClientRect().left+625*overlayWidth/750,canvas.getBoundingClientRect().top+110*overlayWidth/750]`,
  );
  await click(cx, cy);
  assert.equal(
    await evaluate(
      'state.selectedId==="T/r0c0" && !el.editTextarea.hidden && Math.abs(el.editTextarea.getBoundingClientRect().width-30*overlayWidth/750)<1',
    ),
    true,
  );
  await key("Escape");
  await click(cx - 100, cy);
  assert.equal(await evaluate("state.selectedId===null"), true);
  assert.deepEqual(errors, []);
  assert.ok(stats.max < 16);
  assert.ok(stats.layouts <= 62, "Repeated layout during selection");
  assert.ok(stats.paint95 < 1);
  console.log("PASS");
  await send("Browser.close");
  socket.close();
} finally {
  if (edge.exitCode === null) {
    const closed = new Promise((resolve) => edge.once("exit", resolve));
    await Promise.race([closed, delay(1000)]);
    if (edge.exitCode === null) {
      edge.kill();
      await closed;
    }
  }
  clearTimeout(timeout);
  profile.remove();
}
