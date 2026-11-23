#!/usr/bin/env node
/**
 * battery.mjs — the ai-router parity battery driver.
 *
 * Runs the shared scenarios through BOTH implementations:
 *   - the live JS source (battery/js-side.mjs, mocked fetch)
 *   - the Rust port (target/debug/harness, stub transport)
 * and diffs status, headers, bodies, stub-call records, and
 * final KV state per step. The Rust side runs in two modes —
 * the sync caller and the async caller (HARNESS_ASYNC=1) —
 * and each mode is diffed against the same JS results.
 *
 * Comparison rules:
 *   - Bodies that are provider passthroughs (scenarios in
 *     BYTE_BODY) must be BYTE-identical.
 *   - Other JSON bodies are deep-compared with volatile fields
 *     normalized (ISO timestamps, epoch-ms numbers, generated
 *     completion id/created).
 *   - Scenarios in EXPECTED_DIVERGENCE are asserted to diverge
 *     in the documented way and reported as DIVERGENCE, not
 *     failures.
 *
 * Usage: node battery.mjs [scenario-name]
 * Exit code: number of unexpected failures (0 = parity).
 */
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import path from "node:path";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SCENARIOS = path.join(HERE, "scenarios.json");
const HARNESS = path.join(HERE, "..", "target", "debug", "harness");
const ONLY = process.argv[2] || null;

const BYTE_BODY = new Set([
  "pin-nvidia-success",
  "unpinned-substitution",
  "unpinned-failover",
  "caller-400-passthrough",
  "kv-lane-chat",
  "degraded-failover",
  "pin-failure-loud",
  "pin-ineligible",
  "all-5xx-502",
  "all-429",
  // Streaming bodies are provider passthroughs too: the SSE
  // bytes (sentinel included) must match exactly.
  "stream-basic",
  "stream-chunk-boundaries",
  "stream-upstream-abort",
  "stream-failover",
  "stream-terminal-400",
  "stream-pin-success",
]);

// scenario -> (jsStep, rsStep) => true when the divergence is
// the documented one. Empty since the streaming work closed
// D1 (the last entry): every scenario now asserts parity.
const EXPECTED_DIVERGENCE = {};

function parseResults(out) {
  const results = new Map();
  const re = /RESULT_BEGIN (.+)\n([\s\S]*?)\nRESULT_END \1/g;
  let m;
  while ((m = re.exec(out)) !== null) {
    results.set(m[1], JSON.parse(m[2]));
  }
  return results;
}

const ISO_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z$/;

function normalize(v) {
  if (typeof v === "string" && ISO_RE.test(v)) return "TS";
  if (typeof v === "number" && v > 1e12) return "TS";
  if (Array.isArray(v)) return v.map(normalize);
  if (v && typeof v === "object") {
    const out = {};
    for (const [k, x] of Object.entries(v)) {
      // Measured latency accumulators are wall-clock readings,
      // not semantics: they can never agree across two runs.
      if (k === "latTotalMs") {
        out[k] = "LAT";
        continue;
      }
      if (k === "id" && typeof x === "string" && x.startsWith("chatcmpl-") && !x.includes("stub")) {
        out[k] = "GEN_ID";
        continue;
      }
      if (k === "created" && typeof x === "number" && x > 1e9) {
        out[k] = "GEN_CREATED";
        continue;
      }
      out[k] = normalize(x);
    }
    return out;
  }
  return v;
}

function deepEqual(a, b) {
  if (a === b) return true;
  if (typeof a !== typeof b) return false;
  if (a && b && typeof a === "object") {
    if (Array.isArray(a) !== Array.isArray(b)) return false;
    if (Array.isArray(a)) {
      return a.length === b.length && a.every((x, i) => deepEqual(x, b[i]));
    }
    const ka = Object.keys(a);
    const kb = Object.keys(b);
    if (ka.length !== kb.length) return false;
    return ka.every((k) => k in b && deepEqual(a[k], b[k]));
  }
  return false;
}

function sortHeaders(h) {
  // The 429 retry-after is jittered ±25% around 60s in BOTH
  // implementations (the JS setCooldown draws per call), so its
  // exact value is non-deterministic by design: assert the
  // range, not the draw.
  const mapped = h.map(([k, v]) => {
    if (k === "retry-after") {
      const n = Number(v);
      if (Number.isFinite(n) && n >= 45 && n <= 75) return [k, "JITTERED-60"];
    }
    return [k, v];
  });
  return [...mapped].sort((x, y) => (x[0] < y[0] ? -1 : x[0] > y[0] ? 1 : x[1] < y[1] ? -1 : 1));
}

function bodyCompare(name, jsBody, rsBody) {
  if (BYTE_BODY.has(name)) {
    return jsBody === rsBody
      ? null
      : `body bytes differ:\n  js: ${jsBody}\n  rs: ${rsBody}`;
  }
  let jsJson, rsJson;
  try {
    jsJson = JSON.parse(jsBody);
  } catch (_) {}
  try {
    rsJson = JSON.parse(rsBody);
  } catch (_) {}
  if (jsJson !== undefined && rsJson !== undefined) {
    const a = normalize(jsJson);
    const b = normalize(rsJson);
    return deepEqual(a, b)
      ? null
      : `body JSON differs:\n  js: ${JSON.stringify(a)}\n  rs: ${JSON.stringify(b)}`;
  }
  return jsBody === rsBody
    ? null
    : `body text differs:\n  js: ${jsBody}\n  rs: ${rsBody}`;
}

function kvCompare(jsKv, rsKv) {
  if (jsKv === null && rsKv === null) return null;
  if (jsKv === null || rsKv === null) return `kv presence differs: js=${jsKv !== null} rs=${rsKv !== null}`;
  const problems = [];
  const keys = new Set([...Object.keys(jsKv), ...Object.keys(rsKv)]);
  for (const k of keys) {
    if (!(k in jsKv)) {
      problems.push(`kv key ${k} only in rs`);
      continue;
    }
    if (!(k in rsKv)) {
      problems.push(`kv key ${k} only in js`);
      continue;
    }
    let a, b;
    try {
      a = JSON.parse(jsKv[k]);
    } catch (_) {
      a = jsKv[k];
    }
    try {
      b = JSON.parse(rsKv[k]);
    } catch (_) {
      b = rsKv[k];
    }
    const na = normalize(a);
    const nb = normalize(b);
    if (!deepEqual(na, nb)) {
      problems.push(
        `kv[${k}] differs:\n  js: ${JSON.stringify(na)}\n  rs: ${JSON.stringify(nb)}`,
      );
    }
  }
  return problems.length ? problems.join("\n") : null;
}

const scenarios = JSON.parse(await readFile(SCENARIOS, "utf8"));
const names = scenarios.map((s) => s.name).filter((n) => !ONLY || n === ONLY);

const jsOut = execFileSync(process.execPath, [path.join(HERE, "js-side.mjs"), SCENARIOS], {
  encoding: "utf8",
  maxBuffer: 64 * 1024 * 1024,
});
const jsResults = parseResults(jsOut);

// The Rust side runs TWICE against the same JS results: once
// with the sync caller (the harness default) and once with
// the async caller (HARNESS_ASYNC=1 — the stub attached
// through the async seam, so chat walks run `chat_async`).
// Both modes must reach the same parity verdict per scenario.
const MODES = [
  ["sync", {}],
  ["async", { HARNESS_ASYNC: "1" }],
];

let failures = 0;
let divergences = 0;
for (const [mode, extraEnv] of MODES) {
  const rsOut = execFileSync(HARNESS, [SCENARIOS], {
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
    env: { ...process.env, ...extraEnv },
  });
  const rsResults = parseResults(rsOut);
  for (const name of names) {
    const js = jsResults.get(name);
    const rs = rsResults.get(name);
    if (!js || !rs) {
      console.log(`FAIL [${mode}] ${name}: missing result (js=${!!js} rs=${!!rs})`);
      failures++;
      continue;
    }
    const problems = [];
    if (js.steps.length !== rs.steps.length) {
      problems.push(`step count differs: js=${js.steps.length} rs=${rs.steps.length}`);
    }
    const n = Math.min(js.steps.length, rs.steps.length);
    for (let i = 0; i < n; i++) {
      const a = js.steps[i];
      const b = rs.steps[i];
      const expectDiv = EXPECTED_DIVERGENCE[name];
      if (expectDiv && expectDiv(a, b)) {
        console.log(
          `DIVERGENCE [${mode}] ${name} step ${i}: js status ${a.status}, rs status ${b.status} (documented)`,
        );
        divergences++;
        continue;
      }
      if (a.status !== b.status) problems.push(`step ${i}: status js=${a.status} rs=${b.status}`);
      const ah = JSON.stringify(sortHeaders(a.headers));
      const bh = JSON.stringify(sortHeaders(b.headers));
      if (ah !== bh) problems.push(`step ${i}: headers differ:\n  js: ${ah}\n  rs: ${bh}`);
      const bc = bodyCompare(name, a.body, b.body);
      if (bc) problems.push(`step ${i}: ${bc}`);
      if (!deepEqual(a.calls, b.calls)) {
        problems.push(
          `step ${i}: stub calls differ:\n  js: ${JSON.stringify(a.calls)}\n  rs: ${JSON.stringify(b.calls)}`,
        );
      }
    }
    const kc = kvCompare(js.kv, rs.kv);
    if (kc) problems.push(kc);
    if (problems.length) {
      failures++;
      console.log(`FAIL [${mode}] ${name}:`);
      for (const p of problems) console.log("  " + p.replace(/\n/g, "\n  "));
    } else if (!EXPECTED_DIVERGENCE[name]) {
      console.log(`PASS [${mode}] ${name}`);
    }
  }
}
const runs = names.length * MODES.length;
console.log(
  `\n${runs} scenario-runs (${names.length} scenarios x ${MODES.length} modes): ${runs - failures - divergences} pass, ${failures} fail, ${divergences} documented divergences`,
);
process.exit(failures);
