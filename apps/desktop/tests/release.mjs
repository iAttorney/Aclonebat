// Run after the release build with Node 24.4+ on Windows.
// node apps/desktop/tests/release.mjs <path-to-ME3252_cheat_sheet_5pt_v2.pdf>
// All transactions are in memory. No save command is issued.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdtempDisposableSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { connect } from "./cdp.mjs";

assert.ok(process.argv[2], "Pass the path to ME3252_cheat_sheet_5pt_v2.pdf");
const pdf = resolve(process.argv[2]);
const release = resolve("apps/desktop/src-tauri/target/release");
const executable = join(release, "aclonebat-desktop.exe");
for (const file of [pdf, executable, join(release, "pdfium.dll")]) assert.ok(existsSync(file), file);

const profile = mkdtempDisposableSync(join(tmpdir(), "aclonebat-release-"));
const app = spawn(executable, [], {
  windowsHide: true,
  env: {
    ...process.env,
    WEBVIEW2_USER_DATA_FOLDER: profile.path,
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: "--remote-debugging-port=0 --disable-background-networking",
  },
});
const closed = new Promise((resolve) => app.once("exit", resolve));

async function connectDesktop() {
  const portFile = join(profile.path, "EBWebView", "DevToolsActivePort");
  for (let i = 0; i < 120; i++) {
    await delay(100);
    if (!existsSync(portFile)) continue;
    const port = Number(readFileSync(portFile, "utf8").split("\n")[0]);
    if (!port) continue;
    const pages = await (await fetch("http://127.0.0.1:" + port + "/json/list")).json();
    const target = pages.find((page) => page.url === "http://tauri.localhost/");
    if (target) return connect(target.webSocketDebuggerUrl);
  }
  throw Error("Release WebView2 did not start");
}

try {
  const { evaluate, waitFor, errors, socket } = await connectDesktop();
  await waitFor("typeof loadDocument === 'function'");
  await evaluate(`loadDocument(${JSON.stringify(pdf)})`);
  assert.equal(await evaluate("state.renderedPage"), 1, await evaluate("el.statusMessage.textContent"));
  const size = await evaluate(`(async () => {
    const data = await tauriInvoke("inspect_page", {page: 1});
    cancelPrefetch();
    state.zoom = 2;
    updatePageSize();
    paintOverlay();
    await renderCurrentPage();
    scheduleNextPagePrefetch(1);
    return data.byteLength;
  })()`);
  assert.ok(size < 100000, "Oversized inspect_page payload " + size);
  await waitFor("!!pages.get(2)?.frame");
  const switchMs = await evaluate(`(async () => {
    const t = performance.now();
    await goToPage(2);
    const elapsed = performance.now() - t;
    await goToPage(1);
    cancelPrefetch();
    return elapsed;
  })()`);
  assert.ok(switchMs < 50, "Warm switch took " + switchMs + " ms");
  const results = await evaluate(`(async () => {
    const node = state.dom.nodes.find(n => n.editable && n.kind === "paragraph" && /^[a-zA-Z]{2,8}$/.test(n.text));
    if (!node) throw Error("Expected a short editable paragraph");
    const timings = [];
    for (let i = 0; i < 6; i++) {
      // Overlap one move with an actual high-DPI render of the next page.
      const background = i === 1 ? tauriInvoke("render_page", {page:2, dpi:287, prefetch:true})
        .then(() => "completed", error => String(error)) : null;
      if (background) await new Promise(resolve => setTimeout(resolve, 12));
      const op = i < 3 ? {op:"move_node", node_id:node.id, dx:1, dy:0}
        : {op:"replace_text", node_id:node.id, text:i % 2 ? node.text[0] : node.text, overflow:"auto"};
      const start = performance.now();
      await invokeApplyEdits(1, [op], false);
      const applied = performance.now();
      renderDomViews();
      if (await renderCurrentPage() !== "rendered") throw Error(el.statusMessage.textContent);
      timings.push({operation:op.op, apply:applied-start, total:performance.now()-start, background:await background});
    }
    await undoCurrentPage();
    if (state.undoDepth !== 5 || findNode(node.id).text !== node.text) throw Error("Undo failed");
    // A missing glyph must leave the existing transaction and frame intact.
    try {
      await invokeApplyEdits(1, [{op:"replace_text", node_id:node.id, text:"🪐", overflow:"auto"}], false);
      throw Error("Unsupported glyph was committed");
    } catch (error) {
      if (!String(error).includes("cannot encode")) throw error;
    }
    const current = await invokeInspectPage(1);
    if (current.undo_depth !== 5) throw Error("Invalid edit changed undo depth");
    const full = await fetchFrame(1, computeRenderDpi());
    const pixels = frame => frame.getContext("2d").getImageData(0, 0, frame.width, frame.height).data;
    const expected = pixels(full);
    const actual = pixels(el.pageImage);
    let different = 0;
    for (let i = 0; i < expected.length; i++) {
      if (Math.abs(expected[i] - actual[i]) > 10) different++;
    }
    return {timings, different, dpi: computeRenderDpi()};
  })()`);
  console.log({ size, switchMs, dpi: results.dpi, different: results.different });
  console.table(results.timings);
  assert.ok(results.different < 100, "Region preview diverged from a full render");
  assert.ok(results.timings.every(t => t.total < 150), "Edit + render exceeded 150 ms");
  assert.ok(["completed", "prefetch cancelled"].includes(results.timings[1].background));
  assert.deepEqual(errors, []);
  socket.close();
  console.log("PASS");
} finally {
  app.kill();
  await closed;
  // Allow WebView2 child processes to release the disposable profile.
  await delay(1000);
  profile.remove();
}