//! ai-router-worker — the Rust port of `free-stack/workers/ai-router.js`.
//!
//! Composition (worklist A4, second half; the adoption recipe in
//! org-035's APPLICATION.md, step "RTR"):
//! - **org-031 `ref-edge-worker-shell`** — routing, request /
//!   response values, env access, storage bindings: the shell.
//! - **org-035 `ref-model-call-live`** — the model-call core:
//!   pins, failover walk, substitution accounting, receipts. The
//!   router's policy reaches it as generated `RouterConfig` data
//!   (crate::config_gen), per request, the way the JS resolves
//!   lanes per request.
//! - **org-032 `ref-breaker-quota`** — breaker timing machines,
//!   fed from org-035 receipts by the port's sink (crate::guard),
//!   which is where the JS outcome classification lives.
//! - **org-026 `ref-https-transport`** under a decorating wrapper
//!   (crate::transport) carrying the Gemini translation and the
//!   OpenRouter attribution headers.
//! - **org-028 credential references** — lanes name refs; values
//!   are provisioned per request from the worker env into a
//!   memory resolver. No key is read from a file or a vault by
//!   this crate, and none can appear in its errors or receipts.
//!
//! Two deliberate deviations from a naive shell composition,
//! both in service of the deployed wire contract (the JS is the
//! authority the parity battery grades against):
//! - **Auth is dispatched the JS way** (route first, then the
//!   per-route bearer check, with its 503-vs-401 distinction and
//!   the unauthenticated 404 fallthrough), implemented in
//!   [`RouterApp::handle`] ahead of the shell rather than via
//!   org-031's gate — the gate's envelope and gate-before-route
//!   order cannot reproduce the JS responses byte-for-byte. The
//!   shell still owns everything behind the check.
//! - **Streaming is served** (Zack's decision, 2026-11-23:
//!   "IT WILL SUPPORT STREAMING IN RUST"): org-035's streaming
//!   drivers walk the same plan over org-026's streaming
//!   transport, the shell carries the live body, and the glue
//!   answers with a streamed response — SSE proxied like the
//!   JS, sentinel and all. On a host with NO streaming
//!   transport wired, the port still refuses `stream: true`
//!   in the JS's own error idiom rather than silently
//!   buffering; that refusal is the only streaming boundary
//!   left, and it is a property of the host wiring, not of
//!   the port.
//!
//! The JS worker remains LIVE and authoritative. This crate is
//! built to staging parity only; FLIP-PROCEDURE.md governs any
//! production move and its gates are not all green.

pub mod config_gen;
pub mod gemini;
pub mod guard;
pub mod jsapi;
pub mod state;
pub mod transport;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use ref_edge_worker_shell::{
    Shell, ShellEnv, ShellRequest, ShellResponse, ShellStream,
};
use ref_https_transport::TransportError;
use ref_model_call_live::{
    Attempt, AttemptOutcome, ChatRequest, ModelCallError,
};
use serde_json::{json, Map, Value};

use config_gen::{
    env_get, generate, parse_pin, resolve_specs, validate_kv_lane, EnvMap,
    GenOptions, KvLane, LaneSpec, PlanEntry, Tier,
};
use jsapi::{iso_js, js_err, js_json, js_num, js_string_of, now_ms, week_start_of};
use state::{RouterState, SharedDoc, SHARED_KEY, SHARED_VERSION};

// ---------------------------------------------------------------------
// KV seam. The JS reads/writes one namespace (LANES_KV) with two
// keys ("lanes", "shared:v1"). org-027's bindings provide it on
// wasm; the native harness provides an in-memory map. Async, as
// the platform is.
// ---------------------------------------------------------------------

// NOTE: the futures are not `Send` — the wasm KV handle
// (org-027's WasmKv over a JsValue) is not Send, and both
// runtimes that drive this trait (Workers, the native harness)
// are single-threaded executors.
pub trait KvLike: Send + Sync {
    fn get<'a>(
        &'a self,
        key: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + 'a>>;
    fn put<'a>(
        &'a self,
        key: &'a str,
        value: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + 'a>>;
}

/// In-memory KV for native runs (the JS harness's mockKV twin).
#[derive(Default)]
pub struct MemoryKv {
    pub map: std::sync::Mutex<HashMap<String, String>>,
}

impl KvLike for MemoryKv {
    fn get<'a>(
        &'a self,
        key: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + 'a>> {
        let v = self.map.lock().unwrap().get(key).cloned();
        Box::pin(async move { Ok(v) })
    }
    fn put<'a>(
        &'a self,
        key: &'a str,
        value: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + 'a>> {
        self.map.lock().unwrap().insert(key.to_string(), value);
        Box::pin(async move { Ok(()) })
    }
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub struct WasmKv {
    kv: ref_cf_storage::wasm_bindings::WasmKv,
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
impl KvLike for WasmKv {
    fn get<'a>(
        &'a self,
        key: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + 'a>> {
        Box::pin(async move {
            self.kv
                .get_text(key)
                .await
                .map_err(|e| format!("kv get: {e}"))
        })
    }
    fn put<'a>(
        &'a self,
        key: &'a str,
        value: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + 'a>> {
        Box::pin(async move {
            self.kv
                .put_text(
                    key,
                    &value,
                    &ref_cf_storage::KvPutOptions {
                        expiration_ttl: None,
                        expiration: None,
                    },
                )
                .await
                .map_err(|e| format!("kv put: {e}"))
        })
    }
}

/// Every env name the router reads (lane keys, model overrides,
/// router tuning) — snapshotted per request into one flat map,
/// as the JS `env` object presents them.
const ENV_VARS: &[&str] = &[
    "ROUTER_KEY",
    "GEMINI_KEY",
    "GROQ_KEY",
    "MISTRAL_KEY",
    "ZAI_KEY",
    "NVIDIA_KEY",
    "OPENROUTER_KEY",
    "SAMBANOVA_KEY",
    "DEEPSEEK_KEY",
    "GITHUB_MODELS_KEY",
    "GEMINI_MODEL",
    "GROQ_MODEL",
    "MISTRAL_MODEL",
    "ZAI_MODEL",
    "NVIDIA_MODEL",
    "NVIDIA_MODELS",
    "OPENROUTER_MODEL",
    "OPENROUTER_MODELS",
    "SAMBANOVA_MODEL",
    "DEEPSEEK_MODEL",
    "GITHUB_MODELS_MODEL",
    "POLLINATIONS_MODEL",
    "OVH_MODEL",
    "LB_MODE",
    "MAX_INFLIGHT",
    "GLOBAL_RPM_LIMIT",
];

fn snapshot_env(env: &dyn ShellEnv) -> EnvMap {
    let mut out = EnvMap::new();
    for name in ENV_VARS {
        if let Some(v) = env.secret(name).or_else(|| env.var(name)) {
            out.insert(name.to_string(), v);
        }
    }
    out
}

// ---------------------------------------------------------------------
// The app.
// ---------------------------------------------------------------------

pub struct RouterApp {
    pub state: Arc<RouterState>,
    pub transport: transport::SharedTransport,
    /// The async transport seam, when the host provides one
    /// (the wasm glue does: org-026's host fetch).  Chat walks
    /// prefer it — `chat_async` over this seam is the only
    /// provider path that can run on a Worker.  Native hosts
    /// (the parity harness) leave it unset and walk the sync
    /// transport instead.
    pub async_transport: Option<transport::AsyncSharedTransport>,
    /// The streaming seams, when the host provides them.  A
    /// `stream: true` request is served when either is wired
    /// (the async one preferred, like the whole-body walks);
    /// with neither wired the port refuses streaming rather
    /// than silently buffering.
    pub stream_transport: Option<transport::SharedStreamTransport>,
    pub async_stream_transport: Option<transport::AsyncSharedStreamTransport>,
}

#[derive(Clone)]
struct ReqCtx {
    state: Arc<RouterState>,
    transport: transport::SharedTransport,
    async_transport: Option<transport::AsyncSharedTransport>,
    stream_transport: Option<transport::SharedStreamTransport>,
    async_stream_transport: Option<transport::AsyncSharedStreamTransport>,
    env: EnvMap,
    kv: Option<Arc<dyn KvLike>>,
    kv_lanes: Vec<KvLane>,
}

/// Which JS route a (method, path) pair is — matched exactly the
/// way the JS dispatcher matches (method + path together; an
/// unknown pair is the 404 fallthrough, auth never consulted).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Route {
    Chat,
    Health,
    Root,
    AdminLanesGet,
    AdminLanesPost,
    AdminLanesDelete,
    AdminIncidents,
    AdminFlush,
    AdminDebug,
}

fn match_route(method: &str, path: &str) -> Option<Route> {
    match (method, path) {
        ("POST", "/v1/chat/completions") => Some(Route::Chat),
        ("GET", "/health") => Some(Route::Health),
        ("GET", "/") | ("GET", "/v1") => Some(Route::Root),
        ("GET", "/admin/lanes") => Some(Route::AdminLanesGet),
        ("POST", "/admin/lanes") => Some(Route::AdminLanesPost),
        ("GET", "/admin/incidents") => Some(Route::AdminIncidents),
        ("POST", "/admin/flush") => Some(Route::AdminFlush),
        ("GET", "/admin/debug") => Some(Route::AdminDebug),
        ("DELETE", p) if p.starts_with("/admin/lanes/") => Some(Route::AdminLanesDelete),
        _ => None,
    }
}

impl RouterApp {
    pub fn new(transport: transport::SharedTransport) -> Self {
        RouterApp {
            state: Arc::new(RouterState::new()),
            transport,
            async_transport: None,
            stream_transport: None,
            async_stream_transport: None,
        }
    }

    /// Attach the async transport seam (the wasm host's fetch
    /// path).  Chat walks use `chat_async` whenever this is
    /// set; everything else about the app is unchanged.
    pub fn with_async_transport(
        mut self,
        async_transport: transport::AsyncSharedTransport,
    ) -> Self {
        self.async_transport = Some(async_transport);
        self
    }

    /// Attach the sync streaming seam.  Streaming walks use
    /// `chat_stream` over it when no async streaming seam is
    /// attached.
    pub fn with_stream_transport(
        mut self,
        stream_transport: transport::SharedStreamTransport,
    ) -> Self {
        self.stream_transport = Some(stream_transport);
        self
    }

    /// Attach the async streaming seam (the wasm host's fetch
    /// path).  Streaming walks prefer it — `chat_stream_async`
    /// over this seam is the only streaming path that can run
    /// on a Worker.
    pub fn with_async_stream_transport(
        mut self,
        async_stream_transport: transport::AsyncSharedStreamTransport,
    ) -> Self {
        self.async_stream_transport = Some(async_stream_transport);
        self
    }

    /// The fetch dispatch, in the JS's order: hydrate shared
    /// state → route → per-route auth → handle → (chat only)
    /// persist shared state. The JS persists in `ctx.waitUntil`
    /// when a ctx exists and inline in its test harness; this
    /// entry point is the harness shape (inline). Hosts with a
    /// waitUntil equivalent call `handle_deferred` (D9).
    pub async fn handle(
        &self,
        req: ShellRequest,
        env: Arc<dyn ShellEnv>,
        kv: Option<Arc<dyn KvLike>>,
    ) -> ShellResponse {
        self.handle_deferred(req, env, kv, None).await
    }

    /// `handle` with the org-031 waitUntil equivalent: when
    /// `defer` is supplied, the chat persist future is handed to
    /// it (the wasm glue forwards to `Context::wait_until`) and
    /// the response returns without waiting for the KV persist
    /// round trip — chat response latency excludes the persist,
    /// exactly as the JS worker behaves under `ctx.waitUntil`.
    /// The persisted doc is identical: the same persist_state
    /// future runs, only its scheduling moves off the response
    /// path.
    pub async fn handle_deferred(
        &self,
        req: ShellRequest,
        env: Arc<dyn ShellEnv>,
        kv: Option<Arc<dyn KvLike>>,
        defer: Option<&mut (dyn FnMut(
            std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'static>>,
        ) + '_)>,
    ) -> ShellResponse {
        let env_map = snapshot_env(env.as_ref());
        self.hydrate(&kv).await;
        let route = match match_route(&req.method, &req.path) {
            Some(r) => r,
            None => return js_err(404, "not found"),
        };
        // Per-route auth, the JS checkAuth: missing secret is a
        // 503 (fail-closed and loud), a bad bearer a 401. The
        // comparison is over the full "Bearer <key>" string,
        // constant-time after the length check, as in the JS.
        let router_key = match env_get(&env_map, "ROUTER_KEY") {
            Some(k) => k.to_string(),
            None => {
                return js_err(503, "router key not configured — set ROUTER_KEY secret")
            }
        };
        let want = format!("Bearer {router_key}");
        let got = req.header("authorization").unwrap_or("").to_string();
        if got.len() != want.len()
            || !ref_edge_worker_shell::timing_safe_eq(got.as_bytes(), want.as_bytes())
        {
            return js_err(401, "unauthorized");
        }
        let kv_lanes = read_kv_lanes(&kv).await;
        let ctx = ReqCtx {
            state: self.state.clone(),
            transport: self.transport.clone(),
            async_transport: self.async_transport.clone(),
            stream_transport: self.stream_transport.clone(),
            async_stream_transport: self.async_stream_transport.clone(),
            env: env_map,
            kv: kv.clone(),
            kv_lanes,
        };
        let shell = build_shell(ctx);
        let resp = shell.handle(req, env).await;
        if route == Route::Chat {
            match defer {
                Some(defer) => {
                    let state = self.state.clone();
                    let kv = kv.clone();
                    defer(Box::pin(async move {
                        persist_state(state, kv).await;
                    }));
                }
                None => self.persist(&kv).await,
            }
        }
        resp
    }

    async fn hydrate(&self, kv: &Option<Arc<dyn KvLike>>) {
        let Some(kv) = kv else { return };
        let now = now_ms();
        match kv.get(SHARED_KEY).await {
            Ok(Some(text)) => {
                if let Ok(mut doc) = serde_json::from_str::<SharedDoc>(&text) {
                    let ws = week_start_of(now);
                    if doc.v != SHARED_VERSION || doc.week_start != ws {
                        doc = SharedDoc::fresh(ws);
                    }
                    let mut st = self.state.inner.lock().unwrap();
                    st.hydrate(&doc, now);
                }
            }
            Ok(None) => {
                // KV bound, key absent: the JS adopts a fresh doc
                // and marks the durable layer live.
                let mut st = self.state.inner.lock().unwrap();
                st.shared_ok = true;
            }
            Err(_) => {}
        }
        // KV errors degrade to in-memory only, never fatal (the
        // JS catch returns null the same way).
    }

    async fn persist(&self, kv: &Option<Arc<dyn KvLike>>) {
        persist_state(self.state.clone(), kv.clone()).await;
    }
}

/// The shared-state persist, as a free function over owned
/// handles so it can be handed to a host deferral seam
/// (D9: the org-031 waitUntil equivalent) as a 'static future.
async fn persist_state(state: Arc<RouterState>, kv: Option<Arc<dyn KvLike>>) {
    {
        let kv = &kv;
        let Some(kv) = kv else { return };
        let now = now_ms();
        let (deltas, incidents) = {
            let mut st = state.inner.lock().unwrap();
            let d = st.deltas(now);
            let inc = st.incidents.clone();
            (d, inc)
        };
        let changed = !deltas.lanes.is_empty()
            || !deltas.pace.is_empty()
            || !deltas.breakers.is_empty()
            || deltas.incidents_dirty;
        if !changed {
            return;
        }
        let ws = week_start_of(now);
        let mut doc = match kv.get(SHARED_KEY).await {
            Ok(Some(text)) => match serde_json::from_str::<SharedDoc>(&text) {
                Ok(d) if d.v == SHARED_VERSION && d.week_start == ws => d,
                _ => SharedDoc::fresh(ws),
            },
            _ => SharedDoc::fresh(ws),
        };
        crate::state::StateInner::apply_deltas(&mut doc, &deltas, &incidents);
        doc.updated = Some(iso_js(now));
        if kv
            .put(SHARED_KEY, serde_json::to_string(&doc).unwrap_or_default())
            .await
            .is_ok()
        {
            let mut st = state.inner.lock().unwrap();
            if deltas.incidents_dirty {
                st.dirty_incidents = false;
            }
            st.last_doc = Some(doc);
        }
    }
}

/// The registry read (`readKvLanes`): any failure → empty.
async fn read_kv_lanes(kv: &Option<Arc<dyn KvLike>>) -> Vec<KvLane> {
    let Some(kv) = kv else { return vec![] };
    match kv.get("lanes").await {
        Ok(Some(text)) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Array(items)) => items
                .iter()
                .filter_map(config_gen::kv_lane_from_value)
                .collect(),
            _ => vec![],
        },
        _ => vec![],
    }
}

async fn write_kv_lanes(
    kv: &Option<Arc<dyn KvLike>>,
    lanes: &[KvLane],
) -> Result<(), ShellResponse> {
    let Some(kv) = kv else {
        return Err(js_err(503, "lane registry KV not bound"));
    };
    let text = serde_json::to_string(&lanes).unwrap_or_else(|_| "[]".to_string());
    kv.put("lanes", text)
        .await
        .map_err(|_| js_err(500, "lane registry KV write failed"))
}

// ---------------------------------------------------------------------
// Failure bookkeeping. org-035 reports attempts; the JS reports
// per-lane failure entries. This section translates, preserving
// the JS's grouping (one entry per lane, in walk order) and its
// all-429 detection.
// ---------------------------------------------------------------------

#[derive(Debug, Clone)]
struct FlatFailure {
    lane: String,
    mkey: String,
    tail: String,
    was429: bool,
}

#[derive(Debug, Clone)]
struct FailureEntry {
    text: String,
    was429: bool,
}

fn tail_for_status(status: u16, lane: &str) -> String {
    match status {
        429 => "429".to_string(),
        s if (500..600).contains(&s) => format!("5xx {s}"),
        401 | 402 | 403 => format!("key {status}"),
        404 => "model 404".to_string(),
        _ => {
            if lane == "gemini" {
                "error payload".to_string()
            } else {
                format!("model 4xx: {status}")
            }
        }
    }
}

/// One attempt's contribution to the failures list, or None for
/// successes and guard denials (the JS records neither as lane
/// failures: denials are its pacing/abort bookkeeping).
fn flat_failure(a: &Attempt, pool_lanes: &HashSet<String>) -> Option<FlatFailure> {
    let mkey = if pool_lanes.contains(&a.lane) {
        format!("{}::{}", a.lane, a.model)
    } else {
        a.lane.clone()
    };
    match &a.outcome {
        AttemptOutcome::Success | AttemptOutcome::GuardDenied { .. } => None,
        AttemptOutcome::HttpStatus { status } => Some(FlatFailure {
            lane: a.lane.clone(),
            mkey,
            tail: tail_for_status(*status, &a.lane),
            was429: *status == 429,
        }),
        AttemptOutcome::CallerError { status } => Some(FlatFailure {
            lane: a.lane.clone(),
            mkey,
            tail: format!("model 4xx: {status}"),
            was429: false,
        }),
        AttemptOutcome::TransportError { message } => Some(FlatFailure {
            lane: a.lane.clone(),
            mkey,
            // D10: normalize org-035's transport wording onto the
            // JS tail shapes (`timeout after {ms}ms` /
            // `network: {msg}`), byte-identical to ai-router.js.
            tail: jsapi::normalize_transport_tail(message, a.latency_ms),
            was429: false,
        }),
        AttemptOutcome::ParseError { .. } => Some(FlatFailure {
            lane: a.lane.clone(),
            mkey,
            tail: if a.lane == "gemini" {
                "error payload".to_string()
            } else {
                "empty completion".to_string()
            },
            was429: false,
        }),
        AttemptOutcome::CredentialError { message } => Some(FlatFailure {
            lane: a.lane.clone(),
            mkey,
            tail: message.clone(),
            was429: false,
        }),
    }
}

fn collect_flat(
    attempts: &[Attempt],
    pool_lanes: &HashSet<String>,
    out: &mut Vec<FlatFailure>,
) {
    for a in attempts {
        if let Some(f) = flat_failure(a, pool_lanes) {
            out.push(f);
        }
    }
}

/// Group flat failures into JS lane entries, ordered by the
/// walk plan, with synthetic (all-models-cooling) entries at
/// their plan positions.
fn lane_entries(flat: &[FlatFailure], plan: &[PlanEntry]) -> Vec<FailureEntry> {
    let mut groups: Vec<(String, Vec<&FlatFailure>)> = vec![];
    for f in flat {
        match groups.iter_mut().find(|(name, _)| *name == f.lane) {
            Some((_, g)) => g.push(f),
            None => groups.push((f.lane.clone(), vec![f])),
        }
    }
    let mut out = vec![];
    for entry in plan {
        match entry {
            PlanEntry::Lane(name) => {
                if let Some((_, g)) = groups.iter().find(|(n, _)| n == name) {
                    let pairs: Vec<(String, String)> =
                        g.iter().map(|f| (f.mkey.clone(), f.tail.clone())).collect();
                    out.push(FailureEntry {
                        text: jsapi::lane_failure_entry(name, &pairs),
                        was429: g.iter().all(|f| f.was429),
                    });
                }
            }
            PlanEntry::SyntheticFailure { entry, .. } => out.push(FailureEntry {
                text: entry.clone(),
                was429: false,
            }),
        }
    }
    out
}

/// The all-429 retry-after: the JS starts from 60 and takes the
/// smallest positive lane cooldown remaining, clamped [1, 300].
fn all_429_retry_after(state: &Arc<RouterState>, lanes: &[LaneSpec], now: i64) -> i64 {
    let mut min_wait: i64 = 60;
    {
        let st = state.inner.lock().unwrap();
        for lane in lanes {
            let rem = st.cooldown_remaining_s(&lane.name, now);
            if rem > 0 {
                min_wait = min_wait.min(rem);
            }
        }
    }
    min_wait.clamp(1, 300)
}

fn pin_headers(pin: &(String, String), raw_model: &str) -> Vec<(String, String)> {
    vec![
        ("x-model-pinned".to_string(), pin.1.clone()),
        ("x-model-requested".to_string(), raw_model.to_string()),
    ]
}

fn with_headers(mut resp: ShellResponse, headers: Vec<(String, String)>) -> ShellResponse {
    for (k, v) in headers {
        resp = resp.with_header(&k, v);
    }
    resp
}

// ---------------------------------------------------------------------
// The shell: routes registered exactly as the JS dispatches them
// (the app layer has already matched + authorized the pair, so
// the shell's own 404/405 envelopes are unreachable by
// construction — dispatch fidelity lives in RouterApp::handle).
// ---------------------------------------------------------------------

fn build_shell(ctx: ReqCtx) -> Shell {
    let c = ctx.clone();
    let shell = Shell::new()
        .route("POST", "/v1/chat/completions", move |req, _cx| {
            let c = c.clone();
            async move { Ok(handle_chat(req, c).await) }
        })
        .route("GET", "/health", {
            let c = ctx.clone();
            move |_req, _cx| {
                let c = c.clone();
                async move { Ok(handle_health(c)) }
            }
        })
        .route("GET", "/", {
            let c = ctx.clone();
            move |_req, _cx| {
                let c = c.clone();
                async move { Ok(handle_root(c)) }
            }
        })
        .route("GET", "/v1", {
            let c = ctx.clone();
            move |_req, _cx| {
                let c = c.clone();
                async move { Ok(handle_root(c)) }
            }
        })
        .route("GET", "/admin/lanes", {
            let c = ctx.clone();
            move |_req, _cx| {
                let c = c.clone();
                async move { Ok(handle_admin_lanes_get(c)) }
            }
        })
        .route("POST", "/admin/lanes", {
            let c = ctx.clone();
            move |req, _cx| {
                let c = c.clone();
                async move { Ok(handle_admin_lanes_post(req, c).await) }
            }
        })
        .route("DELETE", "/admin/lanes/*rest", {
            let c = ctx.clone();
            move |req, _cx| {
                let c = c.clone();
                async move { Ok(handle_admin_lanes_delete(req, c).await) }
            }
        })
        .route("GET", "/admin/incidents", {
            let c = ctx.clone();
            move |_req, _cx| {
                let c = c.clone();
                async move { Ok(handle_admin_incidents(c)) }
            }
        })
        .route("POST", "/admin/flush", {
            let c = ctx.clone();
            move |_req, _cx| {
                let c = c.clone();
                async move { Ok(handle_admin_flush(c).await) }
            }
        })
        .route("GET", "/admin/debug", {
            let c = ctx;
            move |_req, _cx| {
                let c = c.clone();
                async move { Ok(handle_admin_debug(c).await) }
            }
        });
    shell
}

// ---------------------------------------------------------------------
// Chat.
// ---------------------------------------------------------------------

const MAX_BODY_BYTES: usize = 1_048_576;
const GLOBAL_RPM_DEFAULT: i64 = 600;
const MAX_INFLIGHT_DEFAULT: i64 = 50;

/// JS parseInt-or-default for the admission knobs (`|| default`:
/// unparseable AND 0 both fall back).
fn env_knob(env: &EnvMap, name: &str, default: i64) -> i64 {
    match env_get(env, name).and_then(|v| v.parse::<i64>().ok()) {
        Some(n) if n != 0 => n,
        _ => default,
    }
}

async fn handle_chat(req: ShellRequest, ctx: ReqCtx) -> ShellResponse {
    // --- admission control (the JS handleChat preamble) ---
    let max_inflight = env_knob(&ctx.env, "MAX_INFLIGHT", MAX_INFLIGHT_DEFAULT);
    let global_rpm = env_knob(&ctx.env, "GLOBAL_RPM_LIMIT", GLOBAL_RPM_DEFAULT);
    let now = now_ms();
    {
        let mut st = ctx.state.inner.lock().unwrap();
        if st.rt_inflight as i64 >= max_inflight {
            return with_headers(
                js_err(429, "router at capacity (in-flight limit)"),
                vec![("retry-after".to_string(), "5".to_string())],
            );
        }
        st.rt_ts.retain(|t| now - t < 60_000);
        if st.rt_ts.len() as i64 >= global_rpm {
            let oldest = st.rt_ts.first().copied().unwrap_or(now);
            let wait_s = (((oldest + 60_000 - now) as f64 / 1000.0).ceil() as i64).max(1);
            return with_headers(
                js_err(429, "router global rate limit exceeded"),
                vec![("retry-after".to_string(), wait_s.to_string())],
            );
        }
        st.rt_inflight += 1;
        st.rt_ts.push(now);
    }
    let resp = handle_chat_inner(req, ctx.clone()).await;
    let mut st = ctx.state.inner.lock().unwrap();
    st.rt_inflight = st.rt_inflight.saturating_sub(1);
    resp
}

/// The JS `isDegradedCompletion`: usable iff some choice carries
/// non-empty content, reasoning_content, or tool_calls.
fn is_degraded_completion(out: &Value) -> bool {
    let choices = match out.get("choices").and_then(|c| c.as_array()) {
        Some(c) if !c.is_empty() => c,
        _ => return true,
    };
    choices.iter().all(|c| {
        let m = c
            .get("message")
            .or_else(|| c.get("delta"))
            .cloned()
            .unwrap_or(Value::Null);
        let content = m
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let reasoning = m
            .get("reasoning_content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let tools = m
            .get("tool_calls")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        content.is_empty() && reasoning.is_empty() && !tools
    })
}

/// JS `estimatePromptTokens` + `hasVisionContent` +
/// `selectNvidiaModel`, over the raw body (the deadline
/// extension needs the pick before generation).
fn nvidia_pick(body: &Value, dense: &str) -> String {
    let mut chars = 0usize;
    let mut vision = false;
    if let Some(messages) = body.get("messages").and_then(|m| m.as_array()) {
        for m in messages {
            let content = m.get("content").unwrap_or(&Value::Null);
            chars += gemini::msg_text(content).encode_utf16().count();
            if let Some(parts) = content.as_array() {
                if parts
                    .iter()
                    .any(|p| p.get("type").and_then(|t| t.as_str()) == Some("image_url"))
                {
                    vision = true;
                }
            }
        }
    }
    if vision {
        return "nvidia/nemotron-3.5-super-vl-120b-a12b".to_string();
    }
    let prompt_tokens = (chars as f64 / 4.0).ceil() as i64;
    let max_out = body
        .get("max_tokens")
        .and_then(|v| v.as_f64())
        .map(|n| n as i64)
        .unwrap_or(1024);
    if prompt_tokens >= 4000 || max_out >= 4096 {
        return dense.to_string();
    }
    if prompt_tokens < 1000 && max_out <= 512 {
        return "nvidia/nemotron-3.5-bolt-e4b".to_string();
    }
    "poolside/laguna-xs-2.1".to_string()
}

async fn handle_chat_inner(req: ShellRequest, ctx: ReqCtx) -> ShellResponse {
    let now = now_ms();
    // --- body handling, the JS order: cap, parse, shape ---
    if req.body.len() > MAX_BODY_BYTES {
        return js_err(413, "request body too large (1MB max)");
    }
    let body: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(_) => return js_err(400, "invalid JSON body"),
    };
    if !body
        .get("messages")
        .map(|m| m.is_array())
        .unwrap_or(false)
    {
        return js_err(400, "body.messages must be an array");
    }
    let stream = body.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    if stream && ctx.async_stream_transport.is_none() && ctx.stream_transport.is_none() {
        // THE STATED BOUNDARY, narrowed to where it is true:
        // this host wired no streaming transport, so the port
        // refuses streaming rather than silently buffering, in
        // the JS's own error idiom, and says why. Hosts that
        // wire a streaming seam (the wasm glue, the harness)
        // serve the stream below.
        return js_err(
            400,
            "stream: true is not served by the Rust port (whole-body transport); streaming remains on the JS worker until a streaming transport exists",
        );
    }
    let fail_closed = req.header("x-fail-closed") == Some("true");
    let keyless_only = req.header("x-keyless-only") == Some("true");
    let lb_mode = req
        .header("x-lb")
        .map(|s| s.to_string())
        .or_else(|| env_get(&ctx.env, "LB_MODE").map(|s| s.to_string()))
        .unwrap_or_else(|| "efficiency".to_string());

    // --- logical deadline (JS: x-deadline-ms clamped 5s..300s,
    // default 90s; dense NVIDIA work extends it to 150s when the
    // caller did not set one explicitly). The port has no
    // walk-level deadline in org-035 v1, so the budget caps the
    // per-attempt timeouts at generation time — see the report.
    let mut deadline_ms: i64 = config_gen::REQUEST_DEADLINE_DEFAULT_MS;
    let mut explicit_deadline = false;
    if let Some(h) = req.header("x-deadline-ms") {
        if let Ok(n) = h.parse::<i64>() {
            deadline_ms = n.clamp(5_000, 300_000);
            explicit_deadline = true;
        }
    }

    // --- exact-match cache (non-streaming; checked before lane
    // resolution, as in the JS) ---
    let mut cache_ttl: i64 = 0;
    if let Some(h) = req.header("x-cache-ttl") {
        if let Ok(n) = h.parse::<i64>() {
            cache_ttl = n.clamp(1, 300);
        }
    }
    // The JS computes its cache key only for non-streaming
    // requests (`hct && !stream`): a stream is never cached and
    // never served from the cache.
    let ckey = if cache_ttl > 0 && !stream {
        let key_src = json!([
            body.get("model").cloned().unwrap_or(Value::Null),
            body.get("messages").cloned().unwrap_or(Value::Null),
            body.get("temperature").cloned().unwrap_or(Value::Null),
            body.get("max_tokens").cloned().unwrap_or(Value::Null),
            body.get("top_p").cloned().unwrap_or(Value::Null),
            body.get("stop").cloned().unwrap_or(Value::Null),
            fail_closed,
            keyless_only,
        ]);
        Some(format!("v1:{}", jsapi::cyrb53(&jsapi::js_stringify(&key_src), 0)))
    } else {
        None
    };
    if let Some(ck) = &ckey {
        let mut st = ctx.state.inner.lock().unwrap();
        if let Some(pos) = st.cache.iter().position(|(k, _)| k == ck) {
            let entry = st.cache[pos].1.clone();
            if entry.exp > now {
                return with_headers(
                    ShellResponse::bytes(entry.status, "application/json", entry.body),
                    entry
                        .headers
                        .into_iter()
                        .chain(std::iter::once(("x-cache".to_string(), "HIT".to_string())))
                        .collect(),
                );
            } else {
                st.cache.remove(pos);
            }
        }
    }

    // --- lanes, pin, generation ---
    let specs = resolve_specs(&ctx.env, &ctx.kv_lanes);
    let pool_lanes: HashSet<String> = specs
        .iter()
        .filter(|s| s.is_pool())
        .map(|s| s.name.clone())
        .collect();
    let raw_model = body.get("model").and_then(|m| m.as_str()).map(|s| s.to_string());
    let pin = raw_model
        .as_deref()
        .and_then(|m| parse_pin(m, &specs))
        .map(|(lane, model)| (lane, model));
    if !explicit_deadline {
        let dense = config_gen::nvidia_dense(&ctx.env);
        let nv_configured = specs
            .iter()
            .find(|l| l.name == "nvidia")
            .map(|l| l.configured(&ctx.env))
            .unwrap_or(false);
        if nv_configured && nvidia_pick(&body, &dense) == dense {
            deadline_ms = deadline_ms.max(config_gen::NVIDIA_DENSE_DEADLINE_MS);
        }
        if let Some((lane, model)) = &pin {
            if lane == "nvidia" && model == &dense {
                deadline_ms = deadline_ms.max(config_gen::NVIDIA_DENSE_DEADLINE_MS);
            }
        }
    }
    let gen = {
        let mut st = ctx.state.inner.lock().unwrap();
        generate(
            &specs,
            &ctx.env,
            &GenOptions {
                fail_closed,
                keyless_only,
                stream,
                lb_mode: lb_mode.clone(),
                pin: pin.clone(),
                // No host discovery wired yet: generation keeps
                // the seed pool (see config_gen's discovery block).
                discovered_openrouter: None,
            },
            &mut st,
            now,
        )
    };
    if let Some(lane_name) = &gen.pin_ineligible {
        let (pin_lane, pin_model) = pin.clone().unwrap();
        let _ = lane_name;
        return with_headers(
            js_json(
                502,
                &json!({"error": {
                    "message": format!("pinned lane unavailable: {pin_lane} (no key or excluded by request constraints); refusing to substitute another model"),
                    "type": "router_error",
                    "pinned": pin_model,
                    "failures": [],
                }}),
            ),
            pin_headers(&pin.clone().unwrap(), raw_model.as_deref().unwrap_or("")),
        );
    }

    // The org-035 request: reserved keys are the core's; every
    // other caller field rides in `extra` (the JS spreads the
    // whole body through).
    let mut extra: Map<String, Value> = Map::new();
    if let Some(obj) = body.as_object() {
        for (k, v) in obj {
            if !matches!(
                k.as_str(),
                "model" | "messages" | "stream" | "max_tokens" | "temperature"
            ) {
                extra.insert(k.clone(), v.clone());
            }
        }
    }
    let messages: Vec<ref_model_call_live::ChatMessage> = body
        .get("messages")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .map(|m| ref_model_call_live::ChatMessage {
                    role: m
                        .get("role")
                        .and_then(|r| r.as_str())
                        .unwrap_or("")
                        .to_string(),
                    content: m.get("content").cloned().unwrap_or(Value::Null),
                })
                .collect()
        })
        .unwrap_or_default();
    let chat_req = ChatRequest {
        model: raw_model.clone(),
        messages,
        max_tokens: body
            .get("max_tokens")
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok()),
        temperature: body.get("temperature").and_then(|v| v.as_f64()),
        stream,
        purpose: None,
        extra,
    };

    // The caller's seams, built identically for the sync and
    // async callers: credentials for the included lanes
    // (provisioned from env), the guard, and the receipt sink.
    let build_seams = || {
        let mut creds = ref_model_call_live::MemoryCredentials::new();
        for spec in &gen.included {
            if let Some(var) = spec.key_env {
                if let Some(value) = env_get(&ctx.env, var) {
                    if let Ok(r) =
                        ref_credential_broker::CredentialRef::new(spec.name.clone(), "router")
                    {
                        let style = match spec.auth {
                            config_gen::AuthKind::GoogleHeader => {
                                ref_model_call_live::AuthStyle::Header(
                                    "x-goog-api-key".to_string(),
                                )
                            }
                            _ => ref_model_call_live::AuthStyle::Bearer,
                        };
                        creds.insert(r, style, value.to_string());
                    }
                }
            }
        }
        let sink = guard::RouterSink {
            state: ctx.state.clone(),
            pool_lanes: pool_lanes.clone(),
            abort_on_429_lanes: gen
                .included
                .iter()
                .filter(|s| s.abort_lane_on_429)
                .map(|s| s.name.clone())
                .collect(),
        };
        (
            creds,
            guard::RouterGuard {
                state: ctx.state.clone(),
            },
            sink,
        )
    };
    let build_caller = |config: ref_model_call_live::RouterConfig| {
        let (creds, guard, sink) = build_seams();
        ref_model_call_live::ModelCaller::new(
            config,
            transport::RouterTransport::new(ctx.transport.clone()),
            creds,
            guard,
            sink,
        )
    };
    // The async twin: same seams, the decorating transport
    // over the async seam.  Driven with `chat_async` whenever
    // the app carries an async transport (the wasm host).
    let build_caller_async = |config: ref_model_call_live::RouterConfig,
                              at: transport::AsyncSharedTransport| {
        let (creds, guard, sink) = build_seams();
        ref_model_call_live::ModelCaller::new(
            config,
            transport::AsyncRouterTransport::new(at),
            creds,
            guard,
            sink,
        )
    };
    // The streaming twins: identical seams, the decorating
    // transport over the streaming seams.  Driven with
    // `chat_stream` / `chat_stream_async` for `stream: true`
    // requests — same plan, same receipts, live body.
    let build_caller_stream = |config: ref_model_call_live::RouterConfig,
                               st: transport::SharedStreamTransport| {
        let (creds, guard, sink) = build_seams();
        ref_model_call_live::ModelCaller::new(
            config,
            transport::RouterTransport::new(st),
            creds,
            guard,
            sink,
        )
    };
    let build_caller_stream_async = |config: ref_model_call_live::RouterConfig,
                                     ast: transport::AsyncSharedStreamTransport| {
        let (creds, guard, sink) = build_seams();
        ref_model_call_live::ModelCaller::new(
            config,
            transport::AsyncRouterTransport::new(ast),
            creds,
            guard,
            sink,
        )
    };

    // A generated config with no lanes never reaches org-035
    // (it validates configs as non-empty by design): the JS
    // outcome is the empty-failures 502 (or the synthetic
    // cooling entries, when the plan carries them).
    let mut config = gen.config.clone();
    // The deadline caps per-attempt timeouts (generation-time
    // approximation of the JS's shrinking remainder).
    for lane in config.lanes.iter_mut() {
        lane.timeout_ms = lane.timeout_ms.min(deadline_ms.max(1) as u64);
        for (_, t) in lane.model_timeouts_ms.iter_mut() {
            *t = (*t).min(deadline_ms.max(1) as u64);
        }
    }

    let mut flat: Vec<FlatFailure> = vec![];
    let result: ChatOutcome;
    {
        let mut st = ctx.state.inner.lock().unwrap();
        st.aborted_lanes.clear();
    }
    // The streaming walk, when the request streams and lanes
    // exist: org-035's streaming drivers run the same plan and
    // record the same outcomes as the whole-body drivers; the
    // serving outcome is a live stream, converted at once into
    // the shell stream under the JS sentinel. There is no
    // degraded-completion re-walk — a stream has no parsed body
    // to judge, and the JS does not re-walk streams either.
    let mut stream_result: Option<ChatOutcome> = None;
    if stream && !config.lanes.is_empty() {
        if let Some(ast) = &ctx.async_stream_transport {
            match build_caller_stream_async(config.clone(), ast.clone()) {
                Ok(c) => match c.chat_stream_async(&chat_req).await {
                    Ok(r) => {
                        collect_flat(&r.meta.attempts, &pool_lanes, &mut flat);
                        stream_result = Some(ChatOutcome::Streamed {
                            lane: r.meta.lane.clone(),
                            model_sent: r.meta.model_sent.clone(),
                            stream: sentinel_stream(r.chunks),
                        });
                    }
                    Err(e) => {
                        stream_result =
                            Some(map_stream_error(e, &pool_lanes, &mut flat));
                    }
                },
                Err(_) => stream_result = Some(ChatOutcome::AllFailed),
            }
        } else if let Some(st) = &ctx.stream_transport {
            match build_caller_stream(config.clone(), st.clone()) {
                Ok(c) => match c.chat_stream(&chat_req) {
                    Ok(r) => {
                        collect_flat(&r.meta.attempts, &pool_lanes, &mut flat);
                        stream_result = Some(ChatOutcome::Streamed {
                            lane: r.meta.lane.clone(),
                            model_sent: r.meta.model_sent.clone(),
                            stream: sentinel_stream_sync(r.chunks),
                        });
                    }
                    Err(e) => {
                        stream_result =
                            Some(map_stream_error(e, &pool_lanes, &mut flat));
                    }
                },
                Err(_) => stream_result = Some(ChatOutcome::AllFailed),
            }
        } else {
            // Unreachable (the no-seam case returned the 400
            // refusal above); stated as the generic shape
            // rather than unwrapped.
            stream_result = Some(ChatOutcome::AllFailed);
        }
    }
    if let Some(r) = stream_result {
        result = r;
    } else if config.lanes.is_empty() {
        result = ChatOutcome::AllFailed;
    } else {
        loop {
            // The walk itself: with an async transport (the
            // wasm host) the caller runs `chat_async` and its
            // sends are the host fetch; without one (the native
            // harness) the sync caller runs.  org-035 shares
            // the walk policy between the two drivers — this
            // branch only chooses which send the walk rides.
            let call_result = if let Some(at) = &ctx.async_transport {
                match build_caller_async(config.clone(), at.clone()) {
                    Ok(c) => c.chat_async(&chat_req).await,
                    Err(e) => {
                        // As below: a config that fails
                        // validation is a port bug, surfaced as
                        // the generic all-failed shape.
                        let _ = e;
                        result = ChatOutcome::AllFailed;
                        break;
                    }
                }
            } else {
                match build_caller(config.clone()) {
                    Ok(c) => c.chat(&chat_req),
                    Err(e) => {
                        // A generated config that fails validation is
                        // a port bug, not a provider outcome; surface
                        // it as the generic all-failed shape and let
                        // the report's battery catch it.
                        let _ = e;
                        result = ChatOutcome::AllFailed;
                        break;
                    }
                }
            };
            match call_result {
                Ok(resp) => {
                    collect_flat(&resp.attempts, &pool_lanes, &mut flat);
                    if is_degraded_completion(&resp.raw) {
                        // The JS records the success (org-035's
                        // receipt already did) and then a
                        // recordError; the walk moves to the next
                        // model. The port adds the error half and
                        // re-walks what is left.
                        let is_pool = pool_lanes.contains(&resp.lane);
                        guard::record_degraded(
                            &ctx.state,
                            &resp.lane,
                            &resp.model_sent,
                            is_pool,
                        );
                        flat.push(FlatFailure {
                            lane: resp.lane.clone(),
                            mkey: if is_pool {
                                format!("{}::{}", resp.lane, resp.model_sent)
                            } else {
                                resp.lane.clone()
                            },
                            tail: "empty completion".to_string(),
                            was429: false,
                        });
                        // Remove everything this call attempted
                        // (plus the degraded pair) so the re-walk
                        // continues where the JS walk would.
                        for a in &resp.attempts {
                            config_gen::remove_model(&mut config, &a.lane, &a.model);
                        }
                        if config.lanes.is_empty() {
                            result = ChatOutcome::AllFailed;
                            break;
                        }
                        continue;
                    }
                    result = ChatOutcome::Success(resp);
                    break;
                }
                Err(ModelCallError::ProviderError {
                    lane,
                    model,
                    status,
                    body: pbody,
                    attempts,
                }) => {
                    collect_flat(&attempts, &pool_lanes, &mut flat);
                    result = ChatOutcome::Provider {
                        lane,
                        model,
                        status,
                        body: pbody,
                    };
                    break;
                }
                Err(ModelCallError::PinFailed { attempts, .. }) => {
                    collect_flat(&attempts, &pool_lanes, &mut flat);
                    result = ChatOutcome::PinFailed;
                    break;
                }
                Err(ModelCallError::AllLanesFailed { attempts, .. }) => {
                    collect_flat(&attempts, &pool_lanes, &mut flat);
                    result = ChatOutcome::AllFailed;
                    break;
                }
                Err(_) => {
                    result = ChatOutcome::AllFailed;
                    break;
                }
            }
        }
    }

    // --- composition ---
    let entries = lane_entries(&flat, &gen.plan);
    // Fallback attempts = failure ENTRIES for lanes that fully
    // failed before the winner (the JS counts its failures
    // array, which holds whole lanes only — the winner's own
    // intra-lane model failures never land there). Shared by
    // the whole-body and streaming success compositions.
    let fallback_count = |winner_lane: &str| -> usize {
        let winner_pos = gen
            .plan
            .iter()
            .position(|p| matches!(p, PlanEntry::Lane(n) if n == winner_lane))
            .unwrap_or(usize::MAX);
        let mut count = 0usize;
        for (i, e) in gen.plan.iter().enumerate() {
            if i >= winner_pos {
                break;
            }
            match e {
                PlanEntry::SyntheticFailure { .. } => count += 1,
                PlanEntry::Lane(name) => {
                    if flat.iter().any(|f| &f.lane == name) {
                        count += 1;
                    }
                }
            }
        }
        count
    };
    let meta_headers = |served_lane: &str, served_model: &str, fallback_attempts: usize| {
        let mut h: Vec<(String, String)> = vec![
            ("x-fallback-attempts".to_string(), fallback_attempts.to_string()),
            ("x-lane".to_string(), served_lane.to_string()),
            ("x-lb-mode".to_string(), lb_mode.clone()),
        ];
        if let Some(mv) = body.get("model") {
            h.push(("x-model-requested".to_string(), js_string_of(mv)));
        }
        h.push(("x-model-served".to_string(), served_model.to_string()));
        if let Some(p) = &pin {
            h.push(("x-model-pinned".to_string(), p.1.clone()));
        }
        // The JS substitution rule: served (the model SENT, from
        // the attempt's x-model) vs the requested id (the pin's
        // model when pinned, else the raw body.model value).
        let substituted = match (&pin, body.get("model")) {
            (Some(p), _) => served_model != p.1,
            (None, Some(Value::String(s))) => served_model != *s,
            (None, Some(_)) => true,
            (None, None) => false,
        };
        if substituted {
            h.push(("x-model-substituted".to_string(), "true".to_string()));
        }
        h
    };

    match result {
        ChatOutcome::Success(resp) => {
            let count = fallback_count(&resp.lane);
            let body_bytes = jsapi::js_stringify(&resp.raw).into_bytes();
            let mut headers = vec![("x-model".to_string(), resp.model_sent.clone())];
            headers.extend(meta_headers(&resp.lane, &resp.model_sent, count));
            let mut resp_out = with_headers(
                ShellResponse::bytes(200, "application/json", body_bytes),
                headers,
            );
            if let Some(ck) = &ckey {
                let stored_headers: Vec<(String, String)> = resp_out
                    .headers
                    .iter()
                    .filter(|(k, _)| k != "x-cache")
                    .cloned()
                    .collect();
                let stored_body = resp_out.body.clone();
                {
                    let mut st = ctx.state.inner.lock().unwrap();
                    if st.cache.len() >= state::CACHE_MAX_ENTRIES {
                        st.cache.pop_front();
                    }
                    st.cache.push_back((
                        ck.clone(),
                        state::CacheEntry {
                            exp: now_ms() + cache_ttl * 1000,
                            status: 200,
                            body: stored_body,
                            headers: stored_headers,
                        },
                    ));
                }
                resp_out = resp_out.with_header("x-cache", "MISS");
            }
            resp_out
        }
        ChatOutcome::Streamed {
            lane,
            model_sent,
            stream,
        } => {
            // The JS's streaming head: status 200, the SSE
            // content type, no-cache + keep-alive, and the same
            // meta headers as a whole-body success (x-model and
            // x-model-served carry the model SENT — the JS reads
            // them from the attempt, never from the stream).
            let count = fallback_count(&lane);
            let mut headers = vec![
                ("cache-control".to_string(), "no-cache".to_string()),
                ("connection".to_string(), "keep-alive".to_string()),
                ("x-model".to_string(), model_sent.clone()),
            ];
            headers.extend(meta_headers(&lane, &model_sent, count));
            with_headers(
                ShellResponse::stream(200, "text/event-stream", stream),
                headers,
            )
        }
        ChatOutcome::Provider {
            lane,
            model,
            status,
            body: pbody,
        } => {
            let payload: Value = match serde_json::from_str::<Value>(&pbody) {
                Ok(v) => v,
                Err(_) => json!({"error": {"message": pbody.chars().take(500).collect::<String>()}}),
            };
            let fallback = entries
                .iter()
                .filter(|e| !e.text.starts_with(&format!("{lane}:")))
                .count();
            // The JS returns the attempt's own headers on the
            // caller-error path too: x-model rides along.
            let mut headers = vec![("x-model".to_string(), model.clone())];
            headers.extend(meta_headers(&lane, &model, fallback));
            with_headers(js_json(status, &payload), headers)
        }
        ChatOutcome::PinFailed | ChatOutcome::AllFailed => {
            let is_pin = pin.is_some();
            if entries.is_empty() {
                let mut resp = js_json(
                    502,
                    &json!({"error": {"message": "all lanes failed or unavailable", "type": "router_error", "failures": []}}),
                );
                if let Some(p) = &pin {
                    resp = with_headers(
                        resp,
                        pin_headers(p, raw_model.as_deref().unwrap_or("")),
                    );
                }
                return resp;
            }
            if entries.iter().all(|e| e.was429) {
                let retry = all_429_retry_after(&ctx.state, &gen.included, now_ms());
                let mut h = vec![
                    ("retry-after".to_string(), retry.to_string()),
                    (
                        "x-fallback-attempts".to_string(),
                        entries.len().to_string(),
                    ),
                ];
                if let Some(p) = &pin {
                    h.extend(pin_headers(p, raw_model.as_deref().unwrap_or("")));
                }
                return with_headers(
                    js_json(
                        429,
                        &json!({"error": {
                            "message": "all lanes rate-limited",
                            "type": "router_error",
                            "failures": entries.iter().map(|e| e.text.clone()).collect::<Vec<_>>(),
                        }}),
                    ),
                    h,
                );
            }
            let failure_strings: Vec<String> =
                entries.iter().map(|e| e.text.clone()).collect();
            let message = if is_pin {
                format!(
                    "pinned model failed on its lane; no substitution attempted: {}",
                    failure_strings.join("; ")
                )
            } else {
                "all lanes failed or unavailable".to_string()
            };
            let mut h = vec![(
                "x-fallback-attempts".to_string(),
                entries.len().to_string(),
            )];
            if let Some(p) = &pin {
                h.extend(pin_headers(p, raw_model.as_deref().unwrap_or("")));
            }
            with_headers(
                js_json(
                    502,
                    &json!({"error": {
                        "message": message,
                        "type": "router_error",
                        "failures": failure_strings,
                    }}),
                ),
                h,
            )
        }
    }
}

enum ChatOutcome {
    Success(ref_model_call_live::ChatResponse),
    Streamed {
        lane: String,
        model_sent: String,
        stream: ShellStream,
    },
    Provider {
        lane: String,
        model: String,
        status: u16,
        body: String,
    },
    PinFailed,
    AllFailed,
}

/// Map a streaming driver's error onto the same outcomes the
/// whole-body walk composes (provider passthrough, pin failure,
/// all-failed), collecting the attempts' flat failures first —
/// the streaming drivers share org-035's outcome vocabulary by
/// construction, so this is the whole-body match's twin.
fn map_stream_error(
    e: ModelCallError,
    pool_lanes: &HashSet<String>,
    flat: &mut Vec<FlatFailure>,
) -> ChatOutcome {
    match e {
        ModelCallError::ProviderError {
            lane,
            model,
            status,
            body,
            attempts,
        } => {
            collect_flat(&attempts, pool_lanes, flat);
            ChatOutcome::Provider {
                lane,
                model,
                status,
                body,
            }
        }
        ModelCallError::PinFailed { attempts, .. } => {
            collect_flat(&attempts, pool_lanes, flat);
            ChatOutcome::PinFailed
        }
        ModelCallError::AllLanesFailed { attempts, .. } => {
            collect_flat(&attempts, pool_lanes, flat);
            ChatOutcome::AllFailed
        }
        _ => ChatOutcome::AllFailed,
    }
}

/// Wrap an async chunk stream in the JS's SSE sentinel
/// discipline (`sseWithSentinel`): chunks pass through; the
/// first chunk error becomes the comment line
/// `: router upstream aborted` and the stream ends; a clean
/// end closes with no sentinel. The output stream never
/// errors — after the head, the sentinel IS the error channel.
fn sentinel_stream(inner: ref_https_transport::ChunkStream) -> ShellStream {
    Box::pin(SseSentinel {
        inner,
        done: false,
    })
}

/// The sync streaming walk's twin: its body is an iterator;
/// adapt it to a stream, then the same sentinel.
fn sentinel_stream_sync(
    it: Box<dyn Iterator<Item = Result<Vec<u8>, TransportError>> + Send>,
) -> ShellStream {
    Box::pin(SseSentinel {
        inner: IterStream { it },
        done: false,
    })
}

struct SseSentinel<S> {
    inner: S,
    done: bool,
}

impl<S> futures_core::Stream for SseSentinel<S>
where
    S: futures_core::Stream<Item = Result<Vec<u8>, TransportError>> + Unpin,
{
    type Item = Result<Vec<u8>, String>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done {
            return std::task::Poll::Ready(None);
        }
        match Pin::new(&mut this.inner).poll_next(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(Some(Ok(bytes))) => {
                std::task::Poll::Ready(Some(Ok(bytes)))
            }
            std::task::Poll::Ready(Some(Err(_))) => {
                this.done = true;
                std::task::Poll::Ready(Some(Ok(
                    b": router upstream aborted\n\n".to_vec(),
                )))
            }
            std::task::Poll::Ready(None) => {
                this.done = true;
                std::task::Poll::Ready(None)
            }
        }
    }
}

/// A sync chunk iterator as a stream: each poll pulls one
/// item (the native streaming bargain — the pull is a
/// blocking read on the caller's thread, as in org-026).
struct IterStream {
    it: Box<dyn Iterator<Item = Result<Vec<u8>, TransportError>> + Send>,
}

impl futures_core::Stream for IterStream {
    type Item = Result<Vec<u8>, TransportError>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.it.next())
    }
}

// ---------------------------------------------------------------------
// Health / root / admin.
// ---------------------------------------------------------------------

fn lane_health(spec: &LaneSpec, ctx: &ReqCtx, now: i64) -> Value {
    let mut st = ctx.state.inner.lock().unwrap();
    let configured = spec.configured(&ctx.env);
    let in_cool = st.in_cooldown(&spec.name, now);
    let (ok, fail, hedged, consec, last_ok, last_fail, last_error, w_req, w_tokens, skips, eff) = {
        let s = st.stats_mut(&spec.name);
        s.rpm_used(now);
        (
            s.ok,
            s.fail,
            s.hedged,
            s.consec_fail,
            s.last_ok.clone(),
            s.last_fail.clone(),
            s.last_error.clone(),
            s.w_req,
            s.w_tokens,
            s.skips.clone(),
            st.eff_score(&spec.name),
        )
    };
    let rpm_used = st.stats_mut(&spec.name).rpm_used(now);
    let mut obj = json!({
        "priority": js_num(spec.priority),
        "tier": spec.tier.as_str(),
        "fragmentsOnly": spec.fragments_only,
        "model": spec.display_model,
        "weight": spec.weight(),
        "source": spec.source,
        "configured": configured,
        "healthy": configured && !in_cool,
        "rpmUsed": rpm_used,
        "rpmLimit": spec.rpm_limit,
        "success": ok,
        "fail": fail,
        "hedged": hedged,
        "consecFail": consec,
        "breakerOpen": in_cool && consec >= 3,
        "cooldownSecsRemaining": st.cooldown_remaining_s(&spec.name, now),
        "lastSuccess": last_ok,
        "lastFail": last_fail,
        "lastError": last_error,
        "inCooldown": in_cool,
        "skips": skips,
        "weekly": { "req": w_req, "tokens": w_tokens },
        "pacing": {
            "ceilPerHr": state::pace_ceiling(&spec.name),
            "bucketLeft": st.pace_left(&spec.name, now),
        },
        "effScore": eff,
    });
    if let Some(pool) = &spec.pool {
        let models: Vec<Value> = pool
            .iter()
            .map(|m| {
                let k = spec.mkey(m);
                let ms = st.stats(&k).cloned().unwrap_or_default();
                let mc = st.in_cooldown(&k, now);
                json!({
                    "model": m,
                    "ok": ms.ok,
                    "fail": ms.fail,
                    "consecFail": ms.consec_fail,
                    "inCooldown": mc,
                    "breakerOpen": mc && ms.consec_fail >= 3,
                    "effScore": st.eff_score(&k),
                    "weekly": { "req": ms.w_req, "tokens": ms.w_tokens },
                    "lastError": ms.last_error,
                })
            })
            .collect();
        obj.as_object_mut()
            .unwrap()
            .insert("models".to_string(), Value::Array(models));
    }
    obj
}

fn handle_health(ctx: ReqCtx) -> ShellResponse {
    let now = now_ms();
    let specs = resolve_specs(&ctx.env, &ctx.kv_lanes);
    let mut lanes = Map::new();
    for spec in &specs {
        lanes.insert(spec.name.clone(), lane_health(spec, &ctx, now));
    }
    let (inflight, rpm_used, durable) = {
        let mut st = ctx.state.inner.lock().unwrap();
        st.rt_ts.retain(|t| now - t < 60_000);
        (st.rt_inflight, st.rt_ts.len(), st.shared_ok)
    };
    js_json(
        200,
        &json!({
            "ok": true,
            "ts": iso_js(now),
            "durable": durable,
            "router": { "inflight": inflight, "rpmUsed": rpm_used },
            "lanes": lanes,
        }),
    )
}

fn handle_root(ctx: ReqCtx) -> ShellResponse {
    let specs = resolve_specs(&ctx.env, &ctx.kv_lanes);
    let lanes: Vec<Value> = specs
        .iter()
        .map(|l| {
            json!({
                "name": l.name,
                "priority": js_num(l.priority),
                "tier": l.tier.as_str(),
                "weight": l.weight(),
                "source": l.source,
                "configured": l.configured(&ctx.env),
            })
        })
        .collect();
    js_json(
        200,
        &json!({
            "name": "ai-router",
            "routes": [
                "POST /v1/chat/completions",
                "GET /health",
                "GET /admin/lanes",
                "POST /admin/lanes",
                "DELETE /admin/lanes/:name",
                "GET /admin/incidents",
                "POST /admin/flush",
            ],
            "lanes": lanes,
        }),
    )
}

fn handle_admin_lanes_get(ctx: ReqCtx) -> ShellResponse {
    let specs = resolve_specs(&ctx.env, &ctx.kv_lanes);
    let lanes: Vec<Value> = specs
        .iter()
        .map(|l| {
            json!({
                "name": l.name,
                "priority": js_num(l.priority),
                "tier": l.tier.as_str(),
                "keyless": l.tier == Tier::Keyless,
                "fragmentsOnly": l.fragments_only,
                "model": l.display_model,
                "weight": l.weight(),
                "rpmLimit": l.rpm_limit,
                "source": l.source,
                "configured": l.configured(&ctx.env),
            })
        })
        .collect();
    js_json(
        200,
        &json!({ "ok": true, "count": lanes.len(), "lanes": lanes }),
    )
}

/// JS-truthiness for the registry record build (`|| default`).
fn js_or_str(v: Option<&Value>, default: &str) -> String {
    match v {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => default.to_string(),
    }
}

async fn handle_admin_lanes_post(req: ShellRequest, ctx: ReqCtx) -> ShellResponse {
    let kv_body: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(_) => return js_err(400, "invalid JSON body"),
    };
    if let Some(problem) = validate_kv_lane(&kv_body) {
        return js_err(400, &problem);
    }
    let obj = kv_body.as_object().unwrap();
    let name = obj.get("name").and_then(|v| v.as_str()).unwrap().to_string();
    let base_url = obj
        .get("baseUrl")
        .and_then(|v| v.as_str())
        .unwrap()
        .trim_end_matches('/')
        .to_string();
    let priority = obj
        .get("priority")
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite())
        .unwrap_or(50.0);
    let weight = obj
        .get("weight")
        .and_then(|v| v.as_f64())
        .filter(|n| *n != 0.0)
        .unwrap_or(1.0);
    let rpm_limit = obj
        .get("rpmLimit")
        .and_then(|v| v.as_u64())
        .filter(|n| *n != 0)
        .unwrap_or(10);
    let supports_stream = obj
        .get("supportsStream")
        .and_then(|v| v.as_bool())
        .map(|b| b)
        .unwrap_or(true);
    let rec = KvLane {
        name: name.clone(),
        base_url,
        model: js_or_str(obj.get("model"), "default"),
        tier: Some("keyless".to_string()),
        keyless: Some(true),
        fragments_only: Some(true),
        priority,
        weight,
        rpm_limit,
        supports_stream,
        timeout_ms: obj.get("timeoutMs").and_then(|v| v.as_u64()),
        headers: Some(
            obj.get("headers")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default(),
        ),
    };
    let mut lanes = ctx.kv_lanes.clone();
    match lanes.iter_mut().find(|l| l.name == name) {
        Some(existing) => *existing = rec,
        None => lanes.push(rec),
    }
    if let Err(resp) = write_kv_lanes(&ctx.kv, &lanes).await {
        return resp;
    }
    js_json(
        200,
        &json!({ "ok": true, "upserted": name, "total": lanes.len() }),
    )
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn handle_admin_lanes_delete(req: ShellRequest, ctx: ReqCtx) -> ShellResponse {
    let name = percent_decode(req.param("rest").unwrap_or(""));
    let lanes = ctx.kv_lanes.clone();
    let kept: Vec<KvLane> = lanes.iter().filter(|l| l.name != name).cloned().collect();
    if kept.len() == lanes.len() {
        return js_err(404, "lane not in registry");
    }
    if let Err(resp) = write_kv_lanes(&ctx.kv, &kept).await {
        return resp;
    }
    js_json(
        200,
        &json!({ "ok": true, "removed": name, "total": kept.len() }),
    )
}

fn handle_admin_incidents(ctx: ReqCtx) -> ShellResponse {
    let st = ctx.state.inner.lock().unwrap();
    let incidents: Vec<Value> = st
        .incidents
        .iter()
        .rev()
        .take(50)
        .map(|i| serde_json::to_value(i).unwrap_or(Value::Null))
        .collect();
    js_json(200, &json!({ "incidents": incidents }))
}

async fn handle_admin_flush(ctx: ReqCtx) -> ShellResponse {
    // Reuse the app-level persist through a one-shot app handle:
    // the flush contract is "write the shared doc now", which is
    // exactly RouterApp::persist.
    let app = RouterApp {
        state: ctx.state.clone(),
        transport: ctx.transport.clone(),
        async_transport: ctx.async_transport.clone(),
        stream_transport: ctx.stream_transport.clone(),
        async_stream_transport: ctx.async_stream_transport.clone(),
    };
    app.persist(&ctx.kv).await;
    let durable = ctx.state.inner.lock().unwrap().shared_ok;
    js_json(
        200,
        &json!({ "ok": true, "durable": durable, "flushedAt": iso_js(now_ms()) }),
    )
}

async fn handle_admin_debug(ctx: ReqCtx) -> ShellResponse {
    let now = now_ms();
    // D11: the JS re-reads the shared doc from KV at debug time
    // (`kv.get(SHARED_KEY, "json")` inside the handler); a doc
    // mutated mid-request renders mutated, and a corrupt doc
    // renders null. The port previously rendered the doc hydrated
    // at this request's start (st.last_doc).
    let doc_lanes = match &ctx.kv {
        Some(kv) => match kv.get(SHARED_KEY).await {
            Ok(Some(text)) => match serde_json::from_str::<SharedDoc>(&text) {
                Ok(doc) => serde_json::to_value(&doc.lanes).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            _ => Value::Null,
        },
        None => Value::Null,
    };
    let st = ctx.state.inner.lock().unwrap();
    let mut mem = Map::new();
    for (k, s) in st.stats.iter() {
        mem.insert(
            k.clone(),
            json!({
                "wReq": s.w_req,
                "wTokens": s.w_tokens,
                "ok": s.ok,
                "fail": s.fail,
                "tokTotal": s.tok_total,
            }),
        );
    }
    js_json(
        200,
        &json!({
            "moduleWeekStart": st.week_start,
            "nowWeekStart": week_start_of(now),
            "mem": mem,
            "docLanes": doc_lanes,
        }),
    )
}

// ---------------------------------------------------------------------
// Native executor (the org-031 test pattern): a park/unpark
// block_on sufficient for the harness and tests, whose futures
// resolve without real I/O waits.
// ---------------------------------------------------------------------

pub fn block_on<F: Future>(fut: F) -> F::Output {
    use std::task::{Context, Poll, Wake};
    struct ThreadWaker(std::thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            Poll::Pending => std::thread::park(),
        }
    }
}

// ---------------------------------------------------------------------
// Workers glue (wasm32): the #[event(fetch)] entry. Modeled on
// org-031's fetch_dispatch, with the app dispatch (hydrate →
// route → auth → shell) in place of the bare shell dispatch.
// ---------------------------------------------------------------------

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod glue {
    use super::*;
    use ref_edge_worker_shell::workers_glue::WorkersEnv;
    use std::sync::OnceLock;
    use worker::{event, Context, Env, Request, Response, Result};

    static APP: OnceLock<RouterApp> = OnceLock::new();

    #[event(fetch)]
    pub async fn fetch(req: Request, env: Env, ctx: Context) -> Result<Response> {
        let app = APP.get_or_init(|| {
            RouterApp::new(transport::SharedTransport(Arc::new(
                ref_https_transport::HostTransport,
            )))
            // The async seam is the provider path on this host:
            // HostTransport's async send is org-026's host
            // fetch, the only send a Worker can perform.  The
            // sync transport above remains for the app's
            // non-chat seams; chat walks prefer the async one.
            .with_async_transport(transport::AsyncSharedTransport(Arc::new(
                ref_https_transport::HostTransport,
            )))
            // The streaming seams: the same host transport
            // through org-035's streaming bridges — the async
            // one is org-026's host fetch ReadableStream, the
            // streaming path a Worker actually runs.
            .with_stream_transport(transport::SharedStreamTransport(Arc::new(
                ref_https_transport::HostTransport,
            )))
            .with_async_stream_transport(transport::AsyncSharedStreamTransport(
                Arc::new(ref_https_transport::HostTransport),
            ))
        });
        let mut req = req;
        let url = req.url()?;
        let mut shell_req = ShellRequest::new(req.method().to_string(), url.path());
        for (k, v) in url.query_pairs() {
            shell_req.query.push((k.into_owned(), v.into_owned()));
        }
        for (k, v) in req.headers().entries() {
            shell_req.headers.push((k.to_ascii_lowercase(), v));
        }
        if !matches!(req.method(), worker::Method::Get | worker::Method::Head) {
            let text = req.text().await?;
            shell_req.body = text.into_bytes();
        }
        let shell_env = WorkersEnv::new(env);
        let kv: Option<Arc<dyn KvLike>> = shell_env
            .raw_env()
            .and_then(|raw| {
                ref_cf_storage::wasm_bindings::CfBindings::new(raw)
                    .kv("LANES_KV")
                    .ok()
            })
            .map(|kv| Arc::new(WasmKv { kv }) as Arc<dyn KvLike>);
        // D9: persist rides ctx.waitUntil, off the response path
        // (the JS worker's exact shape).
        let mut defer = |fut: std::pin::Pin<
            Box<dyn std::future::Future<Output = ()> + 'static>,
        >| {
            ctx.wait_until(async move { fut.await });
        };
        let resp = app
            .handle_deferred(shell_req, Arc::new(shell_env), kv, Some(&mut defer))
            .await;
        let headers = worker::Headers::new();
        for (k, v) in &resp.headers {
            let _ = headers.set(k, v);
        }
        if let Some(stream) = resp.stream {
            // A streaming response leaves as a streamed body:
            // the SSE chunks reach the client as the provider
            // produces them.
            return Response::from_stream(stream.into_inner())
                .map(|r| r.with_status(resp.status).with_headers(headers));
        }
        Response::from_bytes(resp.body)
            .map(|r| r.with_status(resp.status).with_headers(headers))
    }
}
