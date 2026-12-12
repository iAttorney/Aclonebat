import { spawn } from "node:child_process";
import { mkdtempDisposableSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { pathToFileURL } from "node:url";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";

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
const errors = [];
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
  const socket = new WebSocket(pages.find((p) => p.type === "page").webSocketDebuggerUrl);
  await new Promise((resolve) => (socket.onopen = resolve));
  let id = 0;
  const pending = new Map();
  socket.onmessage = (e) => {
    const msg = JSON.parse(e.data);
    if (msg.id) pending.get(msg.id)(msg);
    if (
      msg.method === "Runtime.exceptionThrown" ||
      msg.params?.entry?.level === "error" ||
      msg.params?.type === "error"
    ) {
      errors.push(msg.params);
      console.error(msg.params);
    }
  };
  function send(method, params = {}) {
    return new Promise((resolve, reject) => {
      pending.set(++id, (msg) => {
        pending.delete(msg.id);
        if (msg.error) reject(msg.error);
        else resolve(msg.result);
      });
      socket.send(JSON.stringify({ method, params, id }));
    });
  }
  async function evaluate(expression) {
    const { result, exceptionDetails } = await send("Runtime.evaluate", {
      expression,
      returnByValue: true,
      awaitPromise: true,
    });
    if (exceptionDetails) throw Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
    return result.value;
  }
  async function waitFor(expr) {
    for (let i = 0; i < 100; i++) {
      if (await evaluate(expr)) return;
      await delay(30);
    }
    throw Error(expr);
  }
  for (const domain of ["Page", "Runtime", "Log", "Performance"]) await send(domain + ".enable");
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
  await waitFor('typeof state!=="undefined" && !!state.pageImageUrl');
  assert.equal(await evaluate('document.querySelector("meta[http-equiv]").content'), csp);
  await evaluate(`(async()=>{
   const page=getDemoDom(1);
   page.nodes=Array.from({length:1500},(_,i)=>{
     const x=6+i%25*24,y=780-Math.floor(i/25)*13;
     return {id:'N'+i,kind:'paragraph',bbox:{x0:x,x1:x+22,y0:y-9,y1:y},text:String(i),
       style:{font_name:'Helvetica',font_size:7},source_op_indices:i===0?[]:[i]};
   });
   await loadCurrentPage();
 })()`);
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
    const cell={...findNode('N12'),id:"T/r0c0",kind:"table_cell",bbox:[80,630,180,660]};
    setDom({...state.dom,view_box:[20,20,600,770],rotation:90,nodes:[
      {id:"T",kind:"table",bbox:[40,480,200,720],source_op_indices:[1]},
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
