#!/usr/bin/env node
/**
 * js-side.mjs — the JS half of the ai-router parity battery.
 *
 * Runs the LIVE ai-router.js source (copied to a .mjs sibling so
 * ESM parses) against the shared scenarios in scenarios.json,
 * with fetch mocked by the same URL-substring stub rules the
 * Rust harness consumes, and prints one JSON result per
 * scenario between RESULT_BEGIN/END markers — the exact shape
 * the Rust harness prints, for battery.mjs to diff.
 *
 *   node js-side.mjs <scenarios.json>            → all scenarios
 *     (re-execs itself per scenario: fresh module state)
 *   node js-side.mjs <scenarios.json> --run=NAME → one scenario,
 *     in-process
 */
import { execFileSync } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
import { fileURLToPath, pathToFileURL } from "node:url";
import path from "node:path";

const SELF = fileURLToPath(import.meta.url);
const HERE = path.dirname(SELF);
const ROUTER_SRC = path.join(HERE, "..", "..", "ai-router.js");
const ROUTER_COPY = path.join(HERE, ".router-under-test.mjs");

const args = process.argv.slice(2);
const scenariosPath = args.find((a) => !a.startsWith("--"));
const runArg = args.find((a) => a.startsWith("--run="));
const RUN = runArg ? runArg.split("=")[1] : null;

function mockKV(seed) {
  const store = new Map(Object.entries(seed || {}));
  return {
    store,
    async get(k, type) {
      const v = store.get(k);
      if (v == null) return null;
      return type === "json" ? JSON.parse(v) : v;
    },
    async put(k, v) {
      store.set(k, String(v));
    },
    async delete(k) {
      store.delete(k);
    },
    async list({ prefix = "" } = {}) {
      return {
        keys: [...store.keys()]
          .filter((k) => k.startsWith(prefix))
          .map((name) => ({ name })),
      };
    },
  };
}

function expandPlaceholders(v) {
  if (typeof v === "string") {
    if (v === "@BIG@") return "x".repeat(1048577);
    const m = v.match(/^@LONG(\d+)@$/);
    if (m) return "x".repeat(Number(m[1]));
    return v;
  }
  if (Array.isArray(v)) return v.map(expandPlaceholders);
  if (v && typeof v === "object") {
    return Object.fromEntries(
      Object.entries(v).map(([k, x]) => [k, expandPlaceholders(x)]),
    );
  }
  return v;
}

async function runScenario(sc) {
  const src = await readFile(ROUTER_SRC, "utf8");
  await writeFile(ROUTER_COPY, src);
  const mod = await import(pathToFileURL(ROUTER_COPY).href + "?t=" + Date.now());
  const worker = mod.default;

  const env = { ...(sc.env || {}) };
  let kv = null;
  if (sc.kv) {
    kv = mockKV(typeof sc.kv === "object" ? sc.kv : {});
    env.LANES_KV = kv;
  }

  const calls = [];
  const rules = (sc.stubs || []).map((r) => [r.match, r]);
  globalThis.fetch = async (url, init = {}) => {
    const u = String(url);
    let body = null;
    try {
      body = init.body ? JSON.parse(init.body) : null;
    } catch (_) {}
    const hdrs = init.headers || {};
    const names = Object.keys(hdrs).map((k) => k.toLowerCase());
    calls.push({
      url: u,
      model: body && typeof body.model === "string" ? body.model : null,
      auth_header: names.includes("authorization")
        ? "authorization"
        : names.includes("x-goog-api-key")
          ? "x-goog-api-key"
          : null,
      stream: body && typeof body.stream === "boolean" ? body.stream : null,
    });
    const rule = rules.find(([m]) => u.includes(m));
    const b = rule
      ? rule[1]
      : { status: 599, body: { error: { message: "no stub rule for " + u } } };
    if (b.error) throw new Error(b.error);
    const headers = { "content-type": "application/json", ...(b.headers || {}) };
    // Streaming shape: the body delivered as discrete chunks,
    // optionally dying mid-stream (the upstream-abort case) —
    // the twin of the Rust stub's chunks/abortAfter rules.
    if (Array.isArray(b.chunks)) {
      const enc = new TextEncoder();
      const pieces = b.chunks.map((c) => enc.encode(c));
      let i = 0;
      const stream = new ReadableStream({
        pull(controller) {
          if (typeof b.abortAfter === "number" && i >= b.abortAfter) {
            controller.error(new Error("stub stream aborted"));
            return;
          }
          if (i >= pieces.length) {
            controller.close();
            return;
          }
          controller.enqueue(pieces[i++]);
        },
      });
      return new Response(stream, { status: b.status || 200, headers });
    }
    const text =
      typeof b.body === "string" ? b.body : JSON.stringify(b.body ?? {});
    return new Response(text, {
      status: b.status || 200,
      headers,
    });
  };

  const steps = [];
  for (const step of sc.steps || []) {
    const before = calls.length;
    const init = { method: step.method || "GET", headers: step.headers || {} };
    if (step.body !== undefined) {
      const b = expandPlaceholders(step.body);
      init.body = typeof b === "string" ? b : JSON.stringify(b);
    }
    const resp = await worker.fetch(
      new Request("https://router.test" + (step.path || "/"), init),
      env,
      undefined,
    );
    const headers = [];
    for (const [k, v] of resp.headers.entries()) {
      if (k === "content-type" || k === "retry-after" || k.startsWith("x-")) {
        headers.push([k, v]);
      }
    }
    steps.push({
      status: resp.status,
      headers,
      body: await resp.text(),
      calls: calls.slice(before),
    });
  }

  const kvDump = kv ? Object.fromEntries(kv.store) : null;
  return { steps, kv: kvDump };
}

const scenarios = JSON.parse(await readFile(scenariosPath, "utf8"));
if (RUN) {
  const sc = scenarios.find((s) => s.name === RUN);
  if (!sc) {
    console.error("no scenario " + RUN);
    process.exit(2);
  }
  const result = await runScenario(sc);
  console.log("RESULT_BEGIN " + RUN);
  console.log(JSON.stringify(result));
  console.log("RESULT_END " + RUN);
} else {
  for (const sc of scenarios) {
    const out = execFileSync(
      process.execPath,
      [SELF, scenariosPath, "--run=" + sc.name],
      { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 },
    );
    process.stdout.write(out);
  }
}
