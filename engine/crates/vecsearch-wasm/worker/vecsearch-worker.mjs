/**
 * Dedicated Worker hosting `vecsearch-wasm` (`vecsearch-query` compiled to
 * `wasm32-unknown-unknown`). Works identically in Browser Web Workers
 * (`self.onmessage`) and Node `worker_threads` (`parentPort`).
 */

const encoder = new TextEncoder();
const decoder = new TextDecoder();

let wasm = null;

function readPackedString(packedBigInt) {
  const ptr = Number((packedBigInt >> 32n) & 0xffffffffn);
  const len = Number(packedBigInt & 0xffffffffn);
  if (len === 0) return "";
  const view = new Uint8Array(wasm.memory.buffer, ptr, len);
  return decoder.decode(view);
}

function callWithBytes(fn, bytes) {
  const ptr = wasm.vs_alloc(bytes.length);
  try {
    new Uint8Array(wasm.memory.buffer, ptr, bytes.length).set(bytes);
    return fn(ptr, bytes.length);
  } finally {
    wasm.vs_dealloc(ptr, bytes.length);
  }
}

function lastError() {
  const raw = readPackedString(wasm.vs_last_error());
  try {
    return JSON.parse(raw);
  } catch {
    return { error: { reason: raw || "unknown wasm error" } };
  }
}

async function handleMessage(msg) {
  const { id, type } = msg;
  try {
    if (type === "init") {
      const t0 = performance.now();
      const wasmBytes = msg.wasmBytes instanceof Uint8Array
        ? msg.wasmBytes
        : new Uint8Array(msg.wasmBytes);
      const snapshotBytes = msg.snapshotBytes instanceof Uint8Array
        ? msg.snapshotBytes
        : new Uint8Array(msg.snapshotBytes);
      const { instance } = await WebAssembly.instantiate(wasmBytes, {});
      wasm = instance.exports;
      const tInst = performance.now();
      const ok = callWithBytes(wasm.vs_load_snapshot, snapshotBytes);
      const tLoad = performance.now();
      if (ok !== 1) {
        return { id, ok: false, error: lastError() };
      }
      return {
        id,
        ok: true,
        instantiateMs: tInst - t0,
        snapshotLoadMs: tLoad - tInst,
        totalInitMs: tLoad - t0,
      };
    }

    if (!wasm) {
      return { id, ok: false, error: { reason: "worker not initialized" } };
    }

    if (type === "warm_lexicon") {
      const t0 = performance.now();
      const vocabTerms = wasm.vs_warm_lexicon();
      const t1 = performance.now();
      return { id, ok: true, vocabTerms, buildMs: t1 - t0 };
    }

    if (type === "attach_vectors") {
      const t0 = performance.now();
      const vectorBytes = msg.vectorBytes instanceof Uint8Array
        ? msg.vectorBytes
        : new Uint8Array(msg.vectorBytes);
      const ok = callWithBytes(wasm.vs_attach_vectors, vectorBytes);
      const t1 = performance.now();
      if (ok !== 1) {
        return { id, ok: false, error: lastError(), attachMs: t1 - t0 };
      }
      return { id, ok: true, attachMs: t1 - t0 };
    }

    if (type === "search_palette" || type === "search_dsl") {
      const t0 = performance.now();
      const payload = encoder.encode(JSON.stringify(msg.query));
      const packed = callWithBytes(
        type === "search_palette" ? wasm.vs_search_palette : wasm.vs_search_dsl,
        payload,
      );
      const t1 = performance.now();
      if (packed === 0n) {
        return { id, ok: false, error: lastError(), elapsedMs: t1 - t0 };
      }
      const response = JSON.parse(readPackedString(packed));
      return { id, ok: true, response, elapsedMs: t1 - t0 };
    }

    return { id, ok: false, error: { reason: `unknown message type: ${type}` } };
  } catch (err) {
    return { id, ok: false, error: { reason: String(err) } };
  }
}

// Dual transport binding: Browser DedicatedWorkerGlobalScope vs Node worker_threads.
if (typeof self !== "undefined" && typeof self.postMessage === "function") {
  self.onmessage = async (event) => {
    const reply = await handleMessage(event.data);
    self.postMessage(reply);
  };
} else {
  const { parentPort } = await import("node:worker_threads");
  if (parentPort) {
    parentPort.on("message", async (msg) => {
      const reply = await handleMessage(msg);
      parentPort.postMessage(reply);
    });
  }
}
