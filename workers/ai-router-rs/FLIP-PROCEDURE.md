# ai-router flip procedure — JS → Rust port (owner-executed)

Modeled on the Exchange flip (2026-11-23 05:56:31Z). The flip is
**not cleared to run**: one runtime gate is still open (step 0).
Everything else is staged.

## 0. THE OPEN GATE — async transport bridge (blocks the flip)

org-035's `HttpsTransport::send` is synchronous. On Workers,
fetch is async; org-026's wasm face returns `Unsupported` for
`send` (the wasm build compiles and type-checks — proven — but
cannot yet perform a request at runtime). The Exchange worker
did not hit this because its handlers are async all the way
down and it performs no synchronous outbound calls.

Until a bridge exists (an async walk in org-035, or a
block-on-fetch adapter proven on Workers), deploying the port
would produce a worker that answers auth/health/admin from
memory but fails every provider call. **Do not flip.** The
parity battery in `battery/` is native + source-level JS; it
does not clear this gate.

## 1. Preconditions

- [ ] Gate 0 closed and re-proven on a staging deploy of
      `wrangler.staging.toml` (real provider call from the
      staging worker, any keyless lane).
- [ ] Parity battery green: `cd battery && node battery.mjs`
      (25 scenarios × 2 modes = 50 pass / 0 fail / 0 documented
      divergences, since the streaming work below).
- [x] Streaming decision on record: Zack decided 2026-11-23 —
      "IT WILL SUPPORT STREAMING IN RUST." Streaming is
      implemented (org-035 streaming drivers over org-026's
      streaming transport; divergence D1 closed, battery-proven
      in both modes and live-proven on staging — see
      `ai-router-streaming.md` in the estate proof folder).
- [ ] Production baseline captured (step 2) within the same
      hour as the flip.

## 2. Parity baseline from production (read-only)

With the production ROUTER_KEY (owner's hands only):

- `GET /health` → save the JSON (lane table, weights, durable).
- `GET /admin/lanes` → save the JSON (registry view).
- `GET /admin/debug` → save `docLanes` (the shared doc's lane
  counters as persisted).
- One pinned chat: `model: "nim/nvidia/nemotron-3-ultra-550b-a55b"`,
  expect 200 with `x-model-pinned` and
  `x-model-served: nvidia/nemotron-3-ultra-550b-a55b`,
  no `x-model-substituted`.
- One unpinned chat with `model: "gpt-4"`, expect 200 with
  `x-model-substituted: true`.

## 3. Backup

- WARNING: the existing `ai-router.backup-2026-11-23.js` in
  `~/workspace/free-stack/workers/` is NOT a copy of the
  current source — it is a multipart form-data capture of the
  PRE-pin-fix worker (sha256 42c2bf5f…). Do not roll back to
  it expecting the pin behavior.
- At flip time, copy the live source fresh:
  `cp ai-router.js ai-router.backup-<date>.js` in
  `~/workspace/free-stack/workers/` (current source sha256
  771c3c21… at parity-battery time; re-hash at flip time).
- Snapshot the production worker's settings + bindings via the
  Cloudflare API (the cf.py surrogate) so the KV binding and
  secret NAMES (never values) are on record.

## 4. The flip (one deploy)

Deploy the Rust artifact under the PRODUCTION name with the
PRODUCTION binding — deploying without the LANES_KV binding
breaks durable state (accounting, breakers, pacing), the same
warning the production `wrangler.toml` carries:

1. Copy `wrangler.staging.toml` to a flip config; set
   `name = "ai-router"`; uncomment the `[[kv_namespaces]]`
   block (id `12bdef850f5642f793fafebd1afe06bb`).
2. `worker-build --release` (artifact: `build/worker/`).
3. Deploy that config with wrangler (owner's command; this
   task does not run it).
4. Secrets are untouched by the deploy: the worker reads the
   same secret names (ROUTER_KEY, NVIDIA_KEY, NVIDIA_MODEL,
   and any lane keys the owner has set) from the existing
   production bindings.

## 5. Post-flip verification (first 10 minutes)

- Re-run step 2's five probes against production; diff against
  the baseline (lane table identical modulo counters; pin
  headers identical).
- `GET /health` shows `durable: true` (the port hydrated the
  shared doc from LANES_KV).
- Watch for the port's known divergences (report §Divergences):
  provider `retry-after` not honored on 429
  cooldowns (fixed 60 s base, jittered), no hedging.

## 6. Rollback (one command)

Redeploy the backed-up JS under the production config:

```
cd ~/workspace/free-stack/workers
cp ai-router.backup-<date>.js ai-router.js
wrangler deploy -c wrangler.toml
```

(wrangler.toml is the production JS config; it already carries
the LANES_KV binding.) The shared KV doc format is compatible
in both directions (the port reads and writes `shared:v1`
version 3, the same doc the JS owns), so a rollback does not
strand durable state. The lane registry (`lanes` key) is
likewise written by both in the same record shape.

## Decision — 2026-11-23 (Zack, ledger pending in coordinator entry)
The port's streaming-shaped refusal is ACCEPTED as-is: where the host
wires no streaming, `stream: true` callers get a clean 400 with the
exact original refusal message. This is a host-wiring property, not a
divergence to fix pre-flip (ai-router-streaming.md §host-wiring).
Flip prep proceeds on this basis; D2–D13 remain as recorded.
