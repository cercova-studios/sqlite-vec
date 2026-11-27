#!/usr/bin/env node
/**
 * Real Worker parity & latency verifier for `vecsearch-wasm`.
 *
 * Usage:
 *   node verify-worker-parity.mjs <wasm-path> <fixture-dir>
 */
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";
import { Worker } from "node:worker_threads";

const [wasmPath, fixtureDir] = process.argv.slice(2);
if (!wasmPath || !fixtureDir) {
  console.error("usage: node verify-worker-parity.mjs <wasm-path> <fixture-dir>");
  process.exit(2);
}

const workerScript = path.join(path.dirname(new URL(import.meta.url).pathname), "vecsearch-worker.mjs");
const wasmBytes = fs.readFileSync(wasmPath);
const wasmGzipBytes = zlib.gzipSync(wasmBytes, { level: 9 }).length;

function startWorker() {
  const worker = new Worker(workerScript);
  let nextId = 1;
  const pending = new Map();
  worker.on("message", (msg) => {
    const p = pending.get(msg.id);
    if (p) {
      pending.delete(msg.id);
      p.resolve(msg);
    }
  });
  worker.on("error", (err) => {
    for (const p of pending.values()) p.reject(err);
    pending.clear();
  });
  return {
    call(payload) {
      const id = nextId++;
      return new Promise((resolve, reject) => {
        pending.set(id, { resolve, reject });
        worker.postMessage({ id, ...payload });
      });
    },
    close: () => worker.terminate(),
  };
}

function percentile(sorted, p) {
  if (!sorted.length) return 0;
  const idx = Math.min(sorted.length - 1, Math.ceil(p * sorted.length) - 1);
  return sorted[idx];
}

// 1. Replay parity suite against native oracle (`fixture.vsnap` + `cases.json`).
const snapPath = path.join(fixtureDir, "fixture.vsnap");
const snapBytes = fs.readFileSync(snapPath);
const cases = JSON.parse(fs.readFileSync(path.join(fixtureDir, "cases.json"), "utf8"));

// Privacy check: forbidden private strings & Session history tokens must not appear in snapshot bytes.
const snapLatin1 = snapBytes.toString("latin1");
for (const secret of cases.forbidden_strings) {
  assert.equal(
    snapLatin1.includes(secret),
    false,
    `privacy leak: forbidden string "${secret}" found in public snapshot bytes`,
  );
}

const worker = startWorker();
try {
  const init = await worker.call({
    type: "init",
    wasmBytes,
    snapshotBytes: snapBytes,
  });
  assert.equal(init.ok, true, `worker init failed: ${JSON.stringify(init.error)}`);

  let firstFuzzyBuildMs = null;
  for (const tc of cases.cases) {
    const reply = await worker.call({
      type: tc.kind === "dsl" ? "search_dsl" : "search_palette",
      query: tc.query,
    });
    assert.equal(reply.ok, true, `case ${tc.name} failed: ${JSON.stringify(reply.error)}`);

    const actualIds = tc.kind === "dsl"
      ? reply.response.hits.hits.map((h) => h._id)
      : reply.response.hits.map((h) => h.id);
    assert.deepEqual(
      actualIds,
      tc.expected_ids,
      `parity mismatch on case "${tc.name}": worker=${JSON.stringify(actualIds)} native=${JSON.stringify(tc.expected_ids)}`,
    );

    if (tc.expected_scores) {
      const actualScores = tc.kind === "dsl"
        ? reply.response.hits.hits.map((h) => h._score)
        : reply.response.hits.map((h) => h.score);
      assert.equal(actualScores.length, tc.expected_scores.length, `score count mismatch on ${tc.name}`);
      for (let i = 0; i < actualScores.length; i++) {
        assert.ok(
          Math.abs(actualScores[i] - tc.expected_scores[i]) <= 1e-5,
          `score mismatch on ${tc.name}[${i}]: worker=${actualScores[i]} native=${tc.expected_scores[i]}`,
        );
      }
    }

    if (tc.kind === "palette" && reply.response.lexicon_built_on_call && firstFuzzyBuildMs === null) {
      firstFuzzyBuildMs = reply.elapsedMs;
    }
  }

  // Verify subsequent fuzzy call does NOT rebuild lexicon and runs warm.
  const warmCheck = await worker.call({
    type: "search_palette",
    query: { query_text: "runing", fuzziness: "AUTO", size: 5 },
  });
  assert.equal(warmCheck.ok, true);
  assert.equal(warmCheck.response.lexicon_built_on_call, false, "lexicon should stay cached on warm lookup");

  console.log(
    `PARITY PASS: ${cases.cases.length}/${cases.cases.length} cases matched native ` +
      `(wasm=${(wasmBytes.length / 1024).toFixed(1)} KiB raw / ${(wasmGzipBytes / 1024).toFixed(1)} KiB gzip, ` +
      `fixture=${(snapBytes.length / 1024).toFixed(1)} KiB, ` +
      `init=${init.totalInitMs.toFixed(2)}ms, firstFuzzyBuild=${(firstFuzzyBuildMs ?? 0).toFixed(2)}ms, ` +
      `warmRuning=${warmCheck.elapsedMs.toFixed(3)}ms)`,
  );
} finally {
  await worker.close();
}

// 2. Measure cold FuzzyLexicon::build vs warm lookups on scaled 2,500-passage snapshot (if present).
const benchSnapPath = path.join(fixtureDir, "site2500.vsnap");
if (fs.existsSync(benchSnapPath)) {
  const benchBytes = fs.readFileSync(benchSnapPath);
  const benchGzip = zlib.gzipSync(benchBytes, { level: 9 }).length;
  const bw = startWorker();
  try {
    const bInit = await bw.call({
      type: "init",
      wasmBytes,
      snapshotBytes: benchBytes,
    });
    assert.equal(bInit.ok, true);

    // Measure first fuzzy query (includes cold FuzzyLexicon::build inside the worker).
    const firstFuzzy = await bw.call({
      type: "search_palette",
      query: { query_text: "runing distribtued", fuzziness: "AUTO", size: 10 },
    });
    assert.equal(firstFuzzy.ok, true);
    assert.equal(firstFuzzy.response.lexicon_built_on_call, true);

    // Measure 50 warm fuzzy-only and 50 warm hybrid queries.
    const qVec = Array.from({ length: 64 }, (_, i) => (i === 0 ? 1.0 : 0.0));
    const fuzzyTimes = [];
    const hybridTimes = [];
    for (let i = 0; i < 50; i++) {
      const f = await bw.call({
        type: "search_palette",
        query: { query_text: i % 2 === 0 ? "runing" : "distribtued", fuzziness: "AUTO", size: 10 },
      });
      assert.equal(f.ok, true);
      assert.equal(f.response.lexicon_built_on_call, false);
      fuzzyTimes.push(f.elapsedMs);

      const h = await bw.call({
        type: "search_palette",
        query: {
          query_text: i % 2 === 0 ? "runing" : "sqlte",
          query_vector: qVec,
          fuzziness: "AUTO",
          min_similarity: 0.2,
          size: 10,
        },
      });
      assert.equal(h.ok, true);
      hybridTimes.push(h.elapsedMs);
    }
    fuzzyTimes.sort((a, b) => a - b);
    hybridTimes.sort((a, b) => a - b);

    console.log(
      `SITE-2500 WORKER BENCH (2,500 docs × 64-dim cosine, vocab=${firstFuzzy.response.vocab_terms}): ` +
        `snapshot=${(benchBytes.length / 1024).toFixed(1)} KiB (${(benchGzip / 1024).toFixed(1)} KiB gzip) | ` +
        `init=${bInit.totalInitMs.toFixed(2)}ms | ` +
        `coldFirstFuzzyBuild=${firstFuzzy.elapsedMs.toFixed(2)}ms | ` +
        `warmFuzzy p50=${percentile(fuzzyTimes, 0.5).toFixed(3)}ms p95=${percentile(fuzzyTimes, 0.95).toFixed(3)}ms | ` +
        `warmHybrid p50=${percentile(hybridTimes, 0.5).toFixed(3)}ms p95=${percentile(hybridTimes, 0.95).toFixed(3)}ms`,
    );
  } finally {
    await bw.close();
  }
}

// 3. Verify two-stage split snapshot + int8 vector sidecar hydration in a real Worker.
const splitTextPath = path.join(fixtureDir, "site2500-text.vsnap");
const splitVecPath = path.join(fixtureDir, "site2500-vec-int8.vvec");
if (fs.existsSync(splitTextPath) && fs.existsSync(splitVecPath)) {
  const textBytes = fs.readFileSync(splitTextPath);
  const vecBytes = fs.readFileSync(splitVecPath);
  const textGzip = zlib.gzipSync(textBytes, { level: 9 }).length;
  const vecGzip = zlib.gzipSync(vecBytes, { level: 9 }).length;
  const sw = startWorker();
  try {
    const sInit = await sw.call({
      type: "init",
      wasmBytes,
      snapshotBytes: textBytes,
    });
    assert.equal(sInit.ok, true);

    const qVec = Array.from({ length: 64 }, (_, i) => (i === 0 ? 1.0 : 0.0));
    // Stage 1 (vectors pending): hybrid query degrades seamlessly to fuzzy BM25!
    const pre = await sw.call({
      type: "search_palette",
      query: { query_text: "runing", query_vector: qVec, fuzziness: "AUTO", size: 5 },
    });
    assert.equal(pre.ok, true);
    assert.equal(pre.response.vectors_loaded, false);
    assert.equal(pre.response.mode, "snapshot_symspell_bm25_vectors_pending");
    assert.ok(pre.response.hits.length > 0);

    // Stage 2: attach int8 vector sidecar in place without rebuilding lexicon.
    const att = await sw.call({ type: "attach_vectors", vectorBytes: vecBytes });
    assert.equal(att.ok, true);

    const post = await sw.call({
      type: "search_palette",
      query: {
        query_text: "runing",
        query_vector: qVec,
        fuzziness: "AUTO",
        min_similarity: 0.2,
        snippet_chars: 80,
        size: 5,
      },
    });
    assert.equal(post.ok, true);
    assert.equal(post.response.vectors_loaded, true);
    assert.equal(post.response.lexicon_built_on_call, false);
    assert.equal(post.response.mode, "snapshot_hybrid_rrf");
    assert.ok(post.response.hits.length > 0);
    // Verify JS `String.prototype.slice(start, end)` decodes matched word directly via UTF-16 spans!
    const topHl = post.response.hits[0].highlights?.title || post.response.hits[0].highlights?.passage;
    assert.ok(topHl && topHl.spans.length > 0, "expected highlight spans on top hit");
    const sliced = topHl.text.slice(topHl.spans[0].start, topHl.spans[0].end).toLowerCase();
    assert.equal(sliced, "running", `expected JS UTF-16 slice to yield "running", got "${sliced}"`);

    const times = [];
    for (let i = 0; i < 50; i++) {
      const r = await sw.call({
        type: "search_palette",
        query: { query_text: "runing", query_vector: qVec, fuzziness: "AUTO", min_similarity: 0.2, size: 10 },
      });
      assert.equal(r.ok, true);
      times.push(r.elapsedMs);
    }
    times.sort((a, b) => a - b);

    console.log(
      `SPLIT+INT8 WORKER PASS (2,500 docs × 64-dim int8): ` +
        `text=${(textBytes.length / 1024).toFixed(1)} KiB (${(textGzip / 1024).toFixed(1)} KiB gzip) + ` +
        `vecInt8=${(vecBytes.length / 1024).toFixed(1)} KiB (${(vecGzip / 1024).toFixed(1)} KiB gzip) | ` +
        `stage1Init=${sInit.totalInitMs.toFixed(2)}ms | stage2Attach=${att.attachMs.toFixed(2)}ms | ` +
        `warmInt8Hybrid p50=${percentile(times, 0.5).toFixed(3)}ms p95=${percentile(times, 0.95).toFixed(3)}ms`,
    );
  } finally {
    await sw.close();
  }
}
