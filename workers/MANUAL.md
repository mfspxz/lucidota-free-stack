**ai-router — Manual**

Version: 1.0.0
Updated: 2026-11-24
Changelog: → 8
Content: CC0 1.0. Code samples: MIT.

This manual covers the ai-router Cloudflare Worker whose canonical source tree is `~/workspace/free-stack/workers` (main file `ai-router.js`, 2,065 lines at authoring). The deployed Worker serves `https://ai-router.cutecity.workers.dev`. When this manual and the code disagree, the code wins; see → 1.6.

# 1 Overview

The ai-router is an OpenAI-compatible failover router across free and paid inference lanes. One client request tries lanes in priority order and fails over on quota, server, timeout, network, and lane-scoped auth failures. See → 2.1.

## 1.1 What the ai-router is

A single Cloudflare Worker (`wrangler.toml`: name `ai-router`, main `ai-router.js`, compatibility date 2026-10-01) exposing an OpenAI-shaped chat completions API, a health surface, and an admin lane registry. Durable state lives in the KV namespace bound as `LANES_KV`. Caller contract: → 3.1. Lane model: → 2.

## 1.2 What it is not

It is not a provider, a model host, or a credential vault. It holds lane keys only as Worker secrets, never in source. It does not guarantee a specific model: pin semantics are lane semantics, described in → 2.4. It does not make keyless lanes trustworthy; see → 6.2.

## 1.3 Routes

`POST /v1/chat/completions` is the inference route. `GET /health` returns lane status (rpm used, breaker state, cooldowns, last success and failure). `GET /` returns a short info blurb. `GET /admin/lanes`, `POST /admin/lanes`, and `DELETE /admin/lanes/:name` manage the merged lane registry (built-in plus KV). `GET /admin/incidents` returns breaker-trip forensics. All `/admin/*` routes require the router key; see → 5.1.

## 1.4 Layout

| Path | What it is |
|---|---|
| `~/workspace/free-stack/workers/ai-router.js` | The Worker source (2,065 lines) |
| `~/workspace/free-stack/workers/wrangler.toml` | Worker config and the `LANES_KV` binding |
| `~/workspace/free-stack/workers/ai-router-rs/` | Rust port tree, separate from the deployed JS Worker |
| `~/workspace/free-stack/workers/test-router.mjs` | Router test script |
| `~/workspace/skills/ai-router/` | Caller skill: `router-call.py` tooling for authenticated calls |
| `~/workspace/custom-skills/local-ai-router/` | Local skill copy of the caller contract |

## 1.5 Status at authoring

The header of `ai-router.js` records 14 lanes: 10 keyed and 4 keyless. Secrets actually set were verified via API on 2026-11-24 per `wrangler.toml`: `GEMINI_KEY`, `MISTRAL_KEY`, `NVIDIA_KEY`, `OPENROUTER_KEY`, plus model overrides and `ROUTER_KEY`. Not set: `GROQ_KEY`, `ZAI_KEY`, `SAMBANOVA_KEY`, `DEEPSEEK_KEY`, `GITHUB_MODELS_KEY`, `CEREBRAS_KEY`. A missing optional key skips its lane cleanly; see → 2.2.

## 1.6 Where the truth lives

Precedence: `ai-router.js` over this manual, `wrangler.toml` over → 1.4 for bindings, and live `/health` over → 1.5 for lane state. Setting a lane key is the owner's call under the secret freeze; this manual never authorizes it.

# 2 Lanes

Lanes are tried in tier order: the keyed tier first, the keyless tier only after every keyed lane fails. Ordering inside a tier is governed by → 4.4.

## 2.1 Keyed tier in priority order

1. `gemini` (Google AI Studio, key via `x-goog-api-key` header, never in the URL). 2. `groq`. 3. `mistral`. 4. `zai` (optional). 5. `nvidia` (adaptive pool, → 2.3). 6. `openrouter`. 7. `sambanova` (optional). 8. `deepseek` (paid, optional). 9. `cerebras` (verified 1,000 RPM / 500K TPM ceiling 2026-11-24). 10. `github-models` (optional). All except Gemini are OpenAI-compatible.

## 2.2 Optional lanes

A lane marked optional is skipped cleanly when its key secret is absent. The router works without any single optional lane. The current absent-key list is in → 1.5.

## 2.3 The NVIDIA adaptive pool

NVIDIA is a suite, not one model. The lane carries a pool (`NVIDIA_POOL` in source) and picks per request by size: dense prompts or large `max_tokens` go to the 550B dense pick with a 120 s timeout and a 150 s request deadline; small tasks go to the small pick (30 s); medium tasks to the medium pick (30 s); image content to the vision pick (60 s). Threshold constants in source: dense prompt 4,000 tokens, dense output 4,096 tokens, small prompt 1,000 tokens, small output 512 tokens. `NVIDIA_MODELS` replaces the whole pool; `NVIDIA_MODEL` overrides the dense pick only. A failed pick fails over to the rest of the pool, then to the next lane. NVIDIA 429s are account-level, so the lane aborts on 429; see → 4.2.

## 2.4 Pin semantics

A caller names a model the way it would name an OpenAI model, but each lane translates that name under its own rules. The Kilo keyless lane always uses its auto-router and a pinned `:free` model is never honoured there (→ 2.5). The OpenRouter lane's auto-router model stays last as catch-all. A pinned name therefore means: try this model on lanes that support pinning, in tier order, and fail over when a lane cannot serve it.

## 2.5 Keyless tier

After all keyed lanes fail: 11. `pollinations` (keyless). 12. `kilo` (auto-router only, never pin `:free`). 13. `ovh` (anonymous, 2 req/min, parses rate-limit headers). 14. `llm7` (keyless, no auth header, slowest, deep fallback only). The compartmentation rule for this tier is → 6.2.

# 3 Caller contract

Callers send `Authorization: Bearer <ROUTER_KEY>` on every route. A missing `ROUTER_KEY` secret makes the Worker fail closed with 503; see → 5.1.

## 3.1 Chat completions

`POST /v1/chat/completions` accepts an OpenAI-shaped body with `messages`, `model`, and `stream`. The per-lane attempt budget defaults to 20,000 ms (`TIMEOUT_MS` in source), bounded by the request deadline in → 3.2.

## 3.2 Lane headers

Optional caller headers change routing for one request. `x-fail-closed: true` skips keyless lanes. `x-deadline-ms: N` sets the overall deadline, clamped 5 s to 300 s, default 90 s. `x-hedge-after-ms: N` (1 s to 30 s) fires the next keyed lane in parallel after N ms with no response; first success wins, the loser is aborted; it never hedges into the keyless tier and never streams. `x-cache-ttl: N` (1 to 300) enables the exact-match response cache for non-streaming requests; `x-cache` reports HIT or MISS. `x-keyless-only: true` skips all keyed lanes. `x-lb: weighted|priority|efficiency` selects lane ordering (→ 4.4).

## 3.3 Streaming

Streaming follows the OpenAI SSE shape. A stream that dies mid-flight receives a router upstream-aborted comment rather than a silent truncation, per the source header notes.

## 3.4 Body limit

The request body is hard-capped at 1,048,576 bytes (1 MB), enforced on the byte stream (`MAX_BODY_BYTES`).

# 4 Resilience

One logical deadline governs each request; attempts never outlive it. Failover is the retry: there are no same-lane retries inside one request, so one client request cannot amplify into N calls against one lane.

## 4.1 Circuit breaker

The breaker is per lane: 3 consecutive 5xx, timeout, or network failures (`BREAKER_FAILS`) open it with escalating backoff of 30 s, 60 s, 120 s, then 300 s (`BREAKER_BACKOFF_S`, indexed by open count). Cooldowns carry plus-or-minus 25 percent jitter so isolates do not thundering-herd on recovery.

## 4.2 Quota signals

A 429 is a quota signal, not breakage: the router honours `retry-after` and resets the consecutive-failure counter, because a 429 proves the lane is alive. The NVIDIA exception is in → 2.3.

## 4.3 Failover triggers

Failover fires on 429, 5xx, timeout, network error, and lane-scoped 4xx (401, 403, 404 mean a dead key or dead model on that lane, not a client error). A client error that is not lane-scoped is returned to the caller.

## 4.4 Lane ordering modes

`x-lb` selects ordering within a tier: `efficiency` is the default (environment `LB_MODE` can override), `priority` is the legacy fixed order of → 2.1, and `weighted` orders by static rpm-limit weights.

## 4.5 Admission backstops

Source defaults: a global 600 RPM admission backstop (`GLOBAL_RPM_DEFAULT`, environment `GLOBAL_RPM_LIMIT`) and 50 maximum in-flight requests (`MAX_INFLIGHT_DEFAULT`). The response cache holds at most 200 entries (`CACHE_MAX_ENTRIES`). Keyless pacing ceilings in source: `kilo` 200 per hour, `ovh` 120 per hour.

## 4.6 Incidents

Breaker trips are recorded in an incident log capped at 100 entries, newest first at `GET /admin/incidents`, with deterministic failure signatures and repeat-offender backoff escalation (repeat window 3,600,000 ms, threshold 3).

# 5 Administration

Admin routes manage the KV-backed lane registry and expose forensics. They are not inference routes.

## 5.1 Authentication

Every route requires the `ROUTER_KEY` bearer token. If the `ROUTER_KEY` secret is missing, the Worker returns 503 and serves nothing: fail-closed by design.

## 5.2 Lane registry

`GET /admin/lanes` returns the merged registry (built-in lanes plus KV lanes). `POST /admin/lanes` upserts a keyless lane by name with its base URL. `DELETE /admin/lanes/:name` removes a KV registry lane. Built-in lanes are not deletable through this route.

## 5.3 Health

`GET /health` returns per-lane rpm used, breaker state, cooldowns, and last success and failure. It is the live source of truth named in → 1.6.

# 6 Security

Two rules dominate: keys never appear in source, and untrusted lanes never receive trusted content.

## 6.1 Secrets

Lane keys and `ROUTER_KEY` are Worker secrets set outside source (`wrangler secret put`). The Gemini key travels in the `x-goog-api-key` header, never in a URL, because URLs land in logs. This manual contains no key values.

## 6.2 Keyless compartmentation

The keyless tier is fragments-only. Those lanes are untrusted anonymous or shared pools with the weakest contracts. Never send them secrets, personal data, credentials, API keys, or full business context — only task fragments. Sensitive work stays on keyed lanes or fails closed via `x-fail-closed` (→ 3.2).

# 7 Operations

Deploy and verification notes for the operator. A deploy without the KV binding breaks durable state (accounting, breakers, pacing); see `wrangler.toml`.

## 7.1 Deploy

Deploy the Worker from `~/workspace/free-stack/workers` with its `wrangler.toml`. Do not deploy without the `LANES_KV` binding. Model-override secrets such as `NVIDIA_MODEL` are secrets, not `[vars]` entries.

## 7.2 Verify a deploy

After a deploy: call `GET /health` with the router key and confirm lane states, then send one small chat completion and confirm a keyed lane serves it. The tree carries `verify-router-deploy.py` and `backup-deployed-router.py` for deploy verification and source backup.

## 7.3 Troubleshooting

All lanes failing usually means a missing or wrong `ROUTER_KEY` (503 or auth refusal, → 5.1), an open breaker after an upstream outage (→ 4.1, check `/admin/incidents`), or absent optional keys shrinking the keyed tier (→ 1.5). Slow tails are the hedge header's case (→ 3.2).

# 8 Changelog

## 8.1 1.0.0 — 2026-11-24

First manual. Authored from `ai-router.js`, `wrangler.toml`, and the caller skills in → 1.4. Covers the 14-lane model, the NVIDIA adaptive pool, the caller headers, and the resilience design as built in source.
