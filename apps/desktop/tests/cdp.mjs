import { setTimeout as delay } from "node:timers/promises";

export async function connect(url) {
  const errors = [];
  const socket = new WebSocket(url);
  await new Promise((resolve) => (socket.onopen = resolve));
  socket.onerror = () => console.error("CDP socket error");
  socket.onclose = () => {
    for (const callback of pending.values()) callback({error:new Error("CDP socket closed")});
  };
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
    if (exceptionDetails) throw Error(exceptionDetails.exception?.description ?? exceptionDetails.exception?.value ?? exceptionDetails.text);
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
  return { socket, send, evaluate, waitFor, errors };
}
