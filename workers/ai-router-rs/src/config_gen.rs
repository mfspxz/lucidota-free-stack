//! config_gen — the JS `laneDefs(env)` transcribed as data, and
//! the per-request generation of org-035 `RouterConfig`s.
//!
//! APPLICATION.md step 6 names this: the KV lane registry and the
//! dynamic lane ordering become CONFIG GENERATION. The JS resolves
//! lanes, checks eligibility, and orders them per request; the
//! port does the same work here, once per request, and hands
//! org-035 a config whose lane order IS the walk order and whose
//! pools are already cooldown-filtered and efficiency-ordered —
//! the exact inputs the JS walk consumes.
//!
//! Transcription notes (the JS is the authority; line-level
//! choices are flagged inline):
//! - Priorities and rpm limits are generation/health data; org-035
//!   has no priority field (list order is walk order) and no rpm
//!   field (eligibility is decided here).
//! - The failover policy states 402 alongside the documented
//!   401/403/404/429: the JS header comment lists four, but
//!   `attemptModel` handles 402 exactly like 401/403 (dead key,
//!   fail over). The code wins over the comment.
//! - `max_response_bytes` has no JS counterpart (the JS parses
//!   whatever arrives); it is stated at 16 MiB as a port-side
//!   safety cap, named here rather than hidden.

use std::collections::HashMap;

use ref_credential_broker::CredentialRef;
use ref_model_call_live::{FailoverPolicy, Lane, ModelStrategy, RouterConfig, SizeRule};
use serde_json::Value;

use crate::state::StateInner;

pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_MS: u64 = 20_000; // the JS TIMEOUT_MS
pub const REQUEST_DEADLINE_DEFAULT_MS: i64 = 90_000; // REQUEST_DEADLINE_MS
pub const NVIDIA_DENSE_DEADLINE_MS: i64 = 150_000;

/// A snapshot of the env values the router reads (secrets and
/// vars in one flat map, as the JS `env` object presents them).
pub type EnvMap = HashMap<String, String>;

pub fn env_get<'a>(env: &'a EnvMap, name: &str) -> Option<&'a str> {
    env.get(name).map(|s| s.as_str()).filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Keyed,
    Keyless,
}

impl Tier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Tier::Keyed => "keyed",
            Tier::Keyless => "keyless",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKind {
    Bearer,
    /// Gemini: the key rides in `x-goog-api-key`, never the URL.
    GoogleHeader,
    None,
}

/// One lane, transcribed. Fields org-035 doesn't model (priority,
/// rpm, tier, stream support, display model) live here and are
/// consumed by generation and the health/admin renderers.
#[derive(Debug, Clone)]
pub struct LaneSpec {
    pub name: String,
    /// JS lane priority is a float end-to-end (D12): a KV lane
    /// with priority 50.5 renders 50.5 and tiebreaks at 50.5.
    /// Builtin lanes carry integral values (1.0..=13.0).
    pub priority: f64,
    pub tier: Tier,
    pub fragments_only: bool,
    /// Env var holding the key (keyed lanes); None for keyless.
    pub key_env: Option<&'static str>,
    pub auth: AuthKind,
    /// The lane's display/default model (env override applied).
    pub display_model: String,
    /// The model pool (env override applied); None = single-model
    /// lane (stats keyed by lane name, the JS rule).
    pub pool: Option<Vec<String>>,
    pub base_url: String,
    pub strategy: ModelStrategy,
    pub timeout_ms: u64,
    pub model_timeouts_ms: Vec<(String, u64)>,
    pub abort_lane_on_429: bool,
    pub rpm_limit: u64,
    pub supports_stream: bool,
    pub weight: Option<f64>,
    pub source: &'static str, // "builtin" | "kv"
    /// The JS lane's `discoverModels` flag (openrouter only): the
    /// pool is discovered from the provider catalog when the lane
    /// is attempted, unless an env override already fixed it.
    pub discover_models: bool,
}

impl LaneSpec {
    pub fn is_pool(&self) -> bool {
        self.pool.is_some()
    }
    /// The stats key for one model attempt (the JS `mkey`).
    pub fn mkey(&self, model: &str) -> String {
        if self.is_pool() {
            format!("{}::{}", self.name, model)
        } else {
            self.name.clone()
        }
    }
    pub fn configured(&self, env: &EnvMap) -> bool {
        match self.key_env {
            None => true, // keyless lanes need no key
            Some(var) => env_get(env, var).is_some(),
        }
    }
    /// JS `laneWeight`: stated weight, else max(1, round(rpm/10)).
    pub fn weight(&self) -> f64 {
        if let Some(w) = self.weight {
            if w > 0.0 {
                return w;
            }
        }
        ((self.rpm_limit as f64 / 10.0).round() as i64).max(1) as f64
    }
    fn models_for_config(&self) -> Vec<String> {
        match &self.pool {
            Some(p) => p.clone(),
            None => vec![self.display_model.clone()],
        }
    }
}

fn split_models(v: Option<&str>) -> Option<Vec<String>> {
    let v = v?;
    let list: Vec<String> = v
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if list.is_empty() {
        None
    } else {
        Some(list)
    }
}

pub const NVIDIA_DENSE_DEFAULT: &str = "nvidia/nemotron-3-ultra-550b-a55b";
pub const NVIDIA_POOL: &[&str] = &[
    "nvidia/nemotron-3-ultra-550b-a55b",
    "nvidia/nemotron-3.5-bolt-e4b",
    "poolside/laguna-xs-2.1",
    "nvidia/nemotron-3.5-lightning-30b-a3b",
    "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning",
    "nvidia/nemotron-3.5-super-vl-120b-a12b",
    "google/gemma-4-31b-it",
    "meta/muse-glimmer-30b",
];

fn nvidia_model_timeouts() -> Vec<(String, u64)> {
    [
        ("nvidia/nemotron-3-ultra-550b-a55b", 120_000),
        ("google/gemma-4-31b-it", 60_000),
        ("nvidia/nemotron-3.5-super-vl-120b-a12b", 60_000),
        ("nvidia/nemotron-3.5-bolt-e4b", 30_000),
        ("poolside/laguna-xs-2.1", 30_000),
        ("nvidia/nemotron-3.5-lightning-30b-a3b", 30_000),
        ("nvidia/nemotron-3-nano-omni-30b-a3b-reasoning", 30_000),
        ("meta/muse-glimmer-30b", 30_000),
    ]
    .iter()
    .map(|(m, t)| (m.to_string(), *t))
    .collect()
}

/// The NVIDIA SizeRules: `selectNvidiaModel` as data (org-035's
/// documented transcription; its own test proves the thresholds).
/// `dense` is the env-resolved dense pick (NVIDIA_MODEL override
/// or the default). Rule order matters — first match wins, and
/// the JS checks vision first, then dense, then small.
pub fn nvidia_strategy(dense: &str) -> ModelStrategy {
    ModelStrategy::SizeRules {
        rules: vec![
            SizeRule {
                model: "nvidia/nemotron-3.5-super-vl-120b-a12b".to_string(),
                vision: Some(true),
                min_prompt_tokens: None,
                prompt_tokens_below: None,
                min_output_tokens: None,
                max_output_tokens: None,
            },
            SizeRule {
                model: dense.to_string(),
                vision: None,
                min_prompt_tokens: Some(4000),
                prompt_tokens_below: None,
                min_output_tokens: None,
                max_output_tokens: None,
            },
            SizeRule {
                model: dense.to_string(),
                vision: None,
                min_prompt_tokens: None,
                prompt_tokens_below: None,
                min_output_tokens: Some(4096),
                max_output_tokens: None,
            },
            SizeRule {
                model: "nvidia/nemotron-3.5-bolt-e4b".to_string(),
                vision: None,
                min_prompt_tokens: None,
                prompt_tokens_below: Some(1000),
                min_output_tokens: None,
                max_output_tokens: Some(512),
            },
        ],
        fallback: "poolside/laguna-xs-2.1".to_string(),
    }
}

/// The dense NVIDIA pick for a given env (deadline extension and
/// pin handling need it outside the strategy too).
pub fn nvidia_dense(env: &EnvMap) -> String {
    env_get(env, "NVIDIA_MODEL")
        .unwrap_or(NVIDIA_DENSE_DEFAULT)
        .to_string()
}

/* ------------------------------------------------------------------ */
/* OpenRouter free-pool discovery (JS parity, 2026-11-27). The JS     */
/* pool is NO LONGER a static list: it is discovered from the         */
/* provider catalog (GET https://openrouter.ai/api/v1/models —        */
/* public, no key needed) by filtering to zero-priced `:free` chat    */
/* models, so new free models are picked up without code changes.     */
/* The pure filter, the pool-resolution precedence and the cache      */
/* discipline are transcribed here; the catalog fetch itself is a     */
/* host transport call whose result (the filtered list) reaches       */
/* generation through `GenOptions::discovered_openrouter`.            */
/* `openrouter/free` (the auto-router) is not a catalog `:free`       */
/* model; it is appended last as the catch-all.                       */
/* ------------------------------------------------------------------ */
pub const OPENROUTER_CATALOG_URL: &str = "https://openrouter.ai/api/v1/models";
pub const OPENROUTER_CATCH_ALL: &str = "openrouter/free";
pub const OR_CATALOG_TTL_MS: i64 = 6 * 3600_000; // successful discovery: 6h
pub const OR_CATALOG_NEG_TTL_MS: i64 = 5 * 60_000; // failed discovery: retry in 5m
pub const OR_CATALOG_TIMEOUT_MS: u64 = 5_000;
pub const OR_POOL_MAX: usize = 10; // bound per-request attempts (deadline budget)

/// The last hand-verified pool (the JS `OPENROUTER_SEED_MODELS`),
/// now strictly a fallback: it is used only when discovery is
/// unavailable, so a catalog outage never empties the lane.
pub const OPENROUTER_SEED_MODELS: &[&str] = &[
    "nvidia/nemotron-3.5-lightning:free",
    "google/gemma-4-31b-it:free",
    "thinkingmachines/inkling:free",
    "poolside/laguna-s-2.1:free",
];

/// One pricing field, JS `Number(v) === 0` for the shapes the
/// catalog actually carries (decimal strings; JSON numbers are
/// accepted too). Missing, null, empty or non-numeric values are
/// NOT proof of free and are rejected — stricter than the JS
/// `Number("")`/`Number(null)` coercions, in the safe direction
/// (a priced model is never admitted on a coercion quirk).
fn price_is_zero(v: &Value) -> bool {
    match v {
        Value::String(s) => {
            let t = s.trim();
            !t.is_empty() && t.parse::<f64>().map(|n| n == 0.0).unwrap_or(false)
        }
        Value::Number(n) => n.as_f64().map(|f| f == 0.0).unwrap_or(false),
        _ => false,
    }
}

/// The JS `freeModelsFromCatalog`, transcribed pure: catalog
/// payload → ordered free chat-model id list, or None when the
/// payload carries no usable pool. A model qualifies only when
/// its id ends in `:free`, its pricing is exactly $0 prompt AND
/// $0 completion, and — when the architecture states modalities
/// as arrays — it accepts text input and emits text output.
/// Sorted deterministically; capped at OR_POOL_MAX.
pub fn free_models_from_catalog(payload: &Value) -> Option<Vec<String>> {
    let data = payload.get("data")?.as_array()?;
    let mut ids: Vec<String> = Vec::new();
    for m in data {
        let id = match m.get("id").and_then(|v| v.as_str()) {
            Some(s) => s,
            None => continue,
        };
        if !id.ends_with(":free") || id == OPENROUTER_CATCH_ALL {
            continue;
        }
        // Pricing fields are decimal strings; a `:free` model
        // must cost $0. Missing pricing is NOT proof of free.
        let pricing = m.get("pricing");
        let zero = |k: &str| {
            pricing
                .and_then(|p| p.get(k))
                .map(price_is_zero)
                .unwrap_or(false)
        };
        if !zero("prompt") || !zero("completion") {
            continue;
        }
        // Chat models only: must accept text input and emit text.
        // The JS excludes only when the modality list IS an array
        // without "text"; a missing architecture passes.
        let arch = m.get("architecture");
        let has_text = |k: &str| -> bool {
            match arch.and_then(|a| a.get(k)) {
                Some(Value::Array(mods)) => mods.iter().any(|x| x.as_str() == Some("text")),
                _ => true,
            }
        };
        if !has_text("input_modalities") || !has_text("output_modalities") {
            continue;
        }
        ids.push(id.to_string());
    }
    ids.sort(); // deterministic; per-request efficiency ordering re-ranks live
    if ids.is_empty() {
        None
    } else {
        Some(ids.into_iter().take(OR_POOL_MAX).collect())
    }
}

/// A discovered pool as the lane walks it: the filtered models
/// with the catch-all appended last (the JS discovery return).
pub fn discovered_pool(discovered: &[String]) -> Vec<String> {
    let mut pool: Vec<String> = discovered.to_vec();
    pool.push(OPENROUTER_CATCH_ALL.to_string());
    pool
}

/// The seed pool as the lane walks it: seed models with the
/// catch-all last — the JS lane's static `models` shape.
pub fn openrouter_seed_pool() -> Vec<String> {
    let mut pool: Vec<String> = OPENROUTER_SEED_MODELS
        .iter()
        .map(|s| s.to_string())
        .collect();
    pool.push(OPENROUTER_CATCH_ALL.to_string());
    pool
}

/// The `OPENROUTER_MODELS` env override, parsed the JS way.
pub fn openrouter_models_override(env: &EnvMap) -> Option<Vec<String>> {
    split_models(env_get(env, "OPENROUTER_MODELS"))
}

/// The JS lane's `discoverModels` flag: discovery runs unless
/// the env override already fixed the pool outright.
pub fn openrouter_discovery_enabled(env: &EnvMap) -> bool {
    openrouter_models_override(env).is_none()
}

/// Pool resolution with the JS precedence, stated once:
/// env override wins outright (used verbatim, no catch-all
/// appended, discovery skipped) → a discovered pool (catch-all
/// appended last) → the seed pool (catch-all last). A failed or
/// empty discovery therefore never empties the lane.
pub fn resolve_openrouter_pool(env: &EnvMap, discovered: Option<Vec<String>>) -> Vec<String> {
    if let Some(over) = openrouter_models_override(env) {
        return over;
    }
    match discovered {
        Some(d) if !d.is_empty() => discovered_pool(&d),
        _ => openrouter_seed_pool(),
    }
}

/// The JS per-isolate catalog cache (`orCatalogCache`), with its
/// TTL discipline stated as data: a successful discovery is
/// fresh for OR_CATALOG_TTL_MS; a failed or empty one is
/// negative-cached for OR_CATALOG_NEG_TTL_MS. `fresh_pool`
/// returns Some(pool) when the cached entry may be served
/// without a fetch (None inside = cached failure, caller keeps
/// the seed), and None when a fetch is due.
#[derive(Debug, Clone, Default)]
pub struct OrCatalogCache {
    pub at_ms: i64,
    pub models: Option<Vec<String>>,
}

impl OrCatalogCache {
    pub fn fresh_pool(&self, now_ms: i64) -> Option<Option<Vec<String>>> {
        if self.at_ms == 0 {
            return None;
        }
        let ttl = if self.models.is_some() {
            OR_CATALOG_TTL_MS
        } else {
            OR_CATALOG_NEG_TTL_MS
        };
        if now_ms - self.at_ms < ttl {
            Some(self.models.as_ref().map(|m| discovered_pool(m)))
        } else {
            None
        }
    }
    /// A completed fetch: `models` is the filter result (None
    /// when the catalog yielded no usable pool — negative cache).
    pub fn store(&mut self, now_ms: i64, models: Option<Vec<String>>) {
        self.at_ms = now_ms;
        self.models = models;
    }
    /// A failed fetch: negative cache, exactly as the JS catch.
    pub fn store_failure(&mut self, now_ms: i64) {
        self.store(now_ms, None);
    }
}

/// `laneDefs(env)`, transcribed in priority order.
pub fn builtin_specs(env: &EnvMap) -> Vec<LaneSpec> {
    let model = |var: &str, default: &str| -> String {
        env_get(env, var).unwrap_or(default).to_string()
    };
    vec![
        LaneSpec {
            name: "gemini".into(),
            priority: 1.0,
            tier: Tier::Keyed,
            fragments_only: false,
            key_env: Some("GEMINI_KEY"),
            auth: AuthKind::GoogleHeader,
            display_model: model("GEMINI_MODEL", "gemini-2.5-flash"),
            pool: None,
            // org-035 appends /chat/completions to the base; the
            // gemini translating transport intercepts that URL
            // and rewrites it to the generateContent shape.
            base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 15,
            supports_stream: false,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
        LaneSpec {
            name: "groq".into(),
            priority: 2.0,
            tier: Tier::Keyed,
            fragments_only: false,
            key_env: Some("GROQ_KEY"),
            auth: AuthKind::Bearer,
            display_model: model("GROQ_MODEL", "llama-3.3-70b-versatile"),
            pool: None,
            base_url: "https://api.groq.com/openai/v1".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 30,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
        LaneSpec {
            name: "mistral".into(),
            priority: 3.0,
            tier: Tier::Keyed,
            fragments_only: false,
            key_env: Some("MISTRAL_KEY"),
            auth: AuthKind::Bearer,
            display_model: model("MISTRAL_MODEL", "mistral-small-latest"),
            pool: None,
            base_url: "https://api.mistral.ai/v1".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 60,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
        LaneSpec {
            name: "zai".into(),
            priority: 4.0,
            tier: Tier::Keyed,
            fragments_only: false,
            key_env: Some("ZAI_KEY"),
            auth: AuthKind::Bearer,
            display_model: model("ZAI_MODEL", "glm-4.7-flash"),
            pool: None,
            base_url: "https://api.z.ai/api/paas/v4".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 10,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
        LaneSpec {
            name: "nvidia".into(),
            priority: 5.0,
            tier: Tier::Keyed,
            fragments_only: false,
            key_env: Some("NVIDIA_KEY"),
            auth: AuthKind::Bearer,
            // The JS lane.model for nvidia is the generic default,
            // NOT the dense pick (health displays this).
            display_model: model("NVIDIA_MODEL", "meta/llama-3.3-70b-instruct"),
            pool: Some(
                split_models(env_get(env, "NVIDIA_MODELS"))
                    .unwrap_or_else(|| NVIDIA_POOL.iter().map(|s| s.to_string()).collect()),
            ),
            base_url: "https://integrate.api.nvidia.com/v1".into(),
            strategy: nvidia_strategy(&nvidia_dense(env)),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: nvidia_model_timeouts(),
            abort_lane_on_429: true,
            rpm_limit: 40,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
        LaneSpec {
            name: "openrouter".into(),
            priority: 6.0,
            tier: Tier::Keyed,
            fragments_only: false,
            key_env: Some("OPENROUTER_KEY"),
            auth: AuthKind::Bearer,
            display_model: model("OPENROUTER_MODEL", "openrouter/free"),
            // Without an env override the pool is DISCOVERED from
            // the provider catalog (see the discovery block above
            // and GenOptions::discovered_openrouter); at spec time
            // no discovery has run, so the spec carries the seed
            // pool — strictly the fallback — and generation swaps
            // in a discovered pool when one is supplied.
            pool: Some(resolve_openrouter_pool(env, None)),
            base_url: "https://openrouter.ai/api/v1".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 20,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: openrouter_discovery_enabled(env),
        },
        LaneSpec {
            name: "sambanova".into(),
            priority: 7.0,
            tier: Tier::Keyed,
            fragments_only: false,
            key_env: Some("SAMBANOVA_KEY"),
            auth: AuthKind::Bearer,
            display_model: model("SAMBANOVA_MODEL", "Meta-Llama-3.3-70B-Instruct"),
            pool: None,
            base_url: "https://api.sambanova.ai/v1".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 15,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
        LaneSpec {
            name: "deepseek".into(),
            priority: 8.0,
            tier: Tier::Keyed,
            fragments_only: false,
            key_env: Some("DEEPSEEK_KEY"),
            auth: AuthKind::Bearer,
            display_model: model("DEEPSEEK_MODEL", "deepseek-flash"),
            pool: None,
            base_url: "https://api.deepseek.com/v1".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 30,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
        LaneSpec {
            name: "github-models".into(),
            priority: 9.0,
            tier: Tier::Keyed,
            fragments_only: false,
            key_env: Some("GITHUB_MODELS_KEY"),
            auth: AuthKind::Bearer,
            display_model: model("GITHUB_MODELS_MODEL", "openai/gpt-4o-mini"),
            pool: None,
            base_url: "https://models.github.ai/inference".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 10,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
        LaneSpec {
            name: "pollinations".into(),
            priority: 10.0,
            tier: Tier::Keyless,
            fragments_only: true,
            key_env: None,
            auth: AuthKind::None,
            display_model: model("POLLINATIONS_MODEL", "openai"),
            pool: None,
            base_url: "https://text.pollinations.ai/openai".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 30,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
        LaneSpec {
            name: "kilo".into(),
            priority: 11.0,
            tier: Tier::Keyless,
            fragments_only: true,
            key_env: None,
            auth: AuthKind::None,
            display_model: "kilo-auto/free".into(),
            pool: None,
            base_url: "https://api.kilo.ai/api/gateway".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 10,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
        LaneSpec {
            name: "ovh".into(),
            priority: 12.0,
            tier: Tier::Keyless,
            fragments_only: true,
            key_env: None,
            auth: AuthKind::None,
            display_model: model("OVH_MODEL", "Qwen3.5-9B"),
            pool: None,
            base_url: "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 2,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
        LaneSpec {
            name: "llm7".into(),
            priority: 13.0,
            tier: Tier::Keyless,
            fragments_only: true,
            key_env: None,
            auth: AuthKind::None,
            display_model: "default".into(),
            pool: None,
            base_url: "https://api.llm7.io/v1".into(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: 60_000,
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: 2,
            supports_stream: true,
            weight: None,
            source: "builtin",
            discover_models: false,
        },
    ]
}

/// A KV registry lane (the JS `kvLaneToLane` input record, as
/// stored). Extra stored fields (`headers`) ride along for the
/// admin round-trip; org-035 lanes cannot carry per-lane headers,
/// so stored headers are preserved in the registry but not sent
/// (the JS sends them via keylessCompatRequest — a divergence
/// named in the report).
/// Serialize an f64 the way JS `JSON.stringify` prints the
/// number: integral values without a decimal point.
fn ser_f64_js<S: serde::Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
    if v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
        s.serialize_i64(*v as i64)
    } else {
        s.serialize_f64(*v)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct KvLane {
    pub name: String,
    #[serde(rename = "baseUrl")]
    pub base_url: String,
    #[serde(default = "default_kv_model")]
    pub model: String,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub keyless: Option<bool>,
    #[serde(default, rename = "fragmentsOnly")]
    pub fragments_only: Option<bool>,
    #[serde(default = "default_kv_priority", serialize_with = "ser_f64_js")]
    pub priority: f64,
    #[serde(default = "default_kv_weight", serialize_with = "ser_f64_js")]
    pub weight: f64,
    #[serde(default = "default_kv_rpm")]
    pub rpm_limit: u64,
    #[serde(default = "default_kv_stream")]
    pub supports_stream: bool,
    #[serde(default, rename = "timeoutMs", skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub headers: Option<serde_json::Map<String, Value>>,
}

fn default_kv_model() -> String {
    "default".to_string()
}
fn default_kv_priority() -> f64 {
    50.0
}
fn default_kv_weight() -> f64 {
    1.0
}
fn default_kv_rpm() -> u64 {
    10
}
fn default_kv_stream() -> bool {
    true
}

impl KvLane {
    pub fn to_spec(&self) -> LaneSpec {
        LaneSpec {
            name: self.name.clone(),
            priority: self.priority,
            tier: Tier::Keyless,
            fragments_only: true,
            key_env: None,
            auth: AuthKind::None,
            display_model: self.model.clone(),
            pool: None,
            base_url: self.base_url.clone(),
            strategy: ModelStrategy::PoolOrder,
            timeout_ms: self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
            model_timeouts_ms: vec![],
            abort_lane_on_429: false,
            rpm_limit: self.rpm_limit,
            supports_stream: self.supports_stream,
            weight: Some(self.weight),
            source: "kv",
            discover_models: false,
        }
    }
}

/// The JS `kvLaneToLane` validity gate: a record that fails it is
/// dropped from the registry view (name/baseUrl must be strings).
pub fn kv_lane_valid(rec: &Value) -> bool {
    rec.get("name").map(|v| v.is_string()).unwrap_or(false)
        && rec.get("baseUrl").map(|v| v.is_string()).unwrap_or(false)
}

pub fn kv_lane_from_value(rec: &Value) -> Option<KvLane> {
    if !kv_lane_valid(rec) {
        return None;
    }
    serde_json::from_value(rec.clone()).ok()
}

/// `resolveLanes`: builtins (minus KV name collisions) followed
/// by the KV lanes. KV wins collisions, as in the JS.
pub fn resolve_specs(env: &EnvMap, kv_lanes: &[KvLane]) -> Vec<LaneSpec> {
    let builtins = builtin_specs(env);
    let kv_names: std::collections::HashSet<&str> =
        kv_lanes.iter().map(|k| k.name.as_str()).collect();
    let mut out: Vec<LaneSpec> = builtins
        .into_iter()
        .filter(|l| !kv_names.contains(l.name.as_str()))
        .collect();
    out.extend(kv_lanes.iter().map(|k| k.to_spec()));
    out
}

/// The JS `validateKvLane`, error string or None. Manual checks
/// standing in for its two regexes, matched literally:
/// name `^[a-z0-9][a-z0-9_-]{1,40}$`; baseUrl `^https://[^/\s]+`
/// (deliberately not end-anchored, as in the JS).
pub fn validate_kv_lane(kv: &Value) -> Option<String> {
    let obj = match kv.as_object() {
        Some(o) => o,
        None => return Some("body must be a lane object".to_string()),
    };
    let name = obj.get("name").and_then(|v| v.as_str());
    // The JS regex ^[a-z0-9][a-z0-9_-]{1,40}$ : first char
    // [a-z0-9], remaining chars [a-z0-9_-], total length 2..=41.
    let name_ok = match name {
        Some(n) => {
            let chars: Vec<char> = n.chars().collect();
            (2..=41).contains(&chars.len())
                && (chars[0].is_ascii_lowercase() || chars[0].is_ascii_digit())
                && chars[1..]
                    .iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
        }
        None => false,
    };
    if !name_ok {
        return Some("name must match [a-z0-9_-]{2,41}".to_string());
    }
    let base = obj.get("baseUrl").and_then(|v| v.as_str());
    let base_ok = match base {
        Some(b) => match b.strip_prefix("https://") {
            Some(rest) => rest
                .chars()
                .next()
                .map(|c| c != '/' && !c.is_whitespace())
                .unwrap_or(false),
            None => false,
        },
        None => false,
    };
    if !base_ok {
        return Some("baseUrl must be an https URL".to_string());
    }
    if let Some(w) = obj.get("weight") {
        // JS: kv.weight !== undefined && !(kv.weight > 0 &&
        // kv.weight <= 100) — null fails too (null > 0 is false).
        let ok = w.as_f64().map(|n| n > 0.0 && n <= 100.0).unwrap_or(false);
        if !ok {
            return Some("weight must be 1..100".to_string());
        }
    }
    None
}

/// Request-scoped generation inputs (the JS `ctx` + headers).
#[derive(Debug, Clone)]
pub struct GenOptions {
    pub fail_closed: bool,
    pub keyless_only: bool,
    /// The request streams (`stream: true`): lanes that cannot
    /// stream are ineligible, exactly as the JS `laneEligible`
    /// excludes them (skip reason "no-stream").
    pub stream: bool,
    pub lb_mode: String, // "efficiency" | "weighted" | "priority"
    /// Pin resolved against the FULL registry (name + model), if
    /// the request's model string is a pin.
    pub pin: Option<(String, String)>,
    /// The OpenRouter catalog discovery result for this request,
    /// when the host ran discovery (the filtered list from
    /// `free_models_from_catalog`, WITHOUT the catch-all).
    /// Generation swaps it into the openrouter lane's pool —
    /// catch-all appended last — when the lane carries
    /// `discover_models`. None (no discovery ran, or it failed)
    /// leaves the seed pool in place: the lane never empties.
    pub discovered_openrouter: Option<Vec<String>>,
}

/// One walk-plan entry: a lane in the generated config, or a
/// synthetic failure the JS would have recorded for a lane whose
/// models are all cooling down (org-035 cannot state an empty
/// pool, so the lane is dropped and its failure entry carried
/// alongside — used only when composing an all-failed response
/// or the fallback-attempts count).
#[derive(Debug, Clone)]
pub enum PlanEntry {
    Lane(String),
    SyntheticFailure { lane: String, entry: String },
}

#[derive(Debug)]
pub struct Generated {
    pub config: RouterConfig,
    /// Walk order, lanes and synthetic failures interleaved as
    /// the JS walk would meet them.
    pub plan: Vec<PlanEntry>,
    /// Specs of the lanes in the config, in walk order.
    pub included: Vec<LaneSpec>,
    /// The pin lane was named but ineligible (the caller renders
    /// the JS loud 502). Carries the lane name.
    pub pin_ineligible: Option<String>,
}

/// JS `laneEligible`, evaluated at generation time — the same
/// moment the JS evaluates it (once, up front, for every lane;
/// skip reasons are recorded for all of them). Pacing is NOT an
/// eligibility check in the JS (it is a walk-time skip); it is
/// handled by the guard. Breaker/throttle cooldowns ARE checked
/// here (the JS `inCooldown(lane.name)`).
fn lane_eligible(
    spec: &LaneSpec,
    env: &EnvMap,
    opts: &GenOptions,
    st: &mut StateInner,
    now: i64,
) -> bool {
    if spec.key_env.is_some() && !spec.configured(env) {
        st.record_skip(&spec.name, "no-key");
        return false;
    }
    if spec.tier == Tier::Keyless && opts.fail_closed {
        st.record_skip(&spec.name, "fail-closed");
        return false;
    }
    if opts.keyless_only && spec.tier != Tier::Keyless {
        st.record_skip(&spec.name, "keyless-only");
        return false;
    }
    // The JS's stream check, in its order (after keyless-only,
    // before the rpm window): a streaming request never walks a
    // lane that cannot stream — in practice the Gemini lane,
    // whose wire shape is a translated whole body.
    if opts.stream && !spec.supports_stream {
        st.record_skip(&spec.name, "no-stream");
        return false;
    }
    // The JS rpm check reads the LANE key's window. Pool lanes
    // record attempts under lane::model, so their lane window is
    // empty and this never fires for them — reproduced, not fixed.
    let used = st.stats_mut(&spec.name).rpm_used(now);
    if used >= spec.rpm_limit as usize {
        st.record_skip(&spec.name, "rpm-limit");
        return false;
    }
    if st.in_cooldown(&spec.name, now) {
        st.record_skip(&spec.name, "cooldown");
        return false;
    }
    true
}

/// Efficiency ordering within a tier (the JS `orderEfficiency`):
/// best score first, unexplored lanes get the mean explored
/// score, ties break by priority; with no observations at all
/// the configured order stands.
fn order_efficiency(st: &StateInner, mut lanes: Vec<LaneSpec>) -> Vec<LaneSpec> {
    let known: Vec<f64> = lanes.iter().filter_map(|l| st.eff_score(&l.name)).collect();
    if known.is_empty() {
        return lanes;
    }
    let mean = known.iter().sum::<f64>() / known.len() as f64;
    lanes.sort_by(|a, b| {
        let sa = st.eff_score(&a.name).unwrap_or(mean);
        let sb = st.eff_score(&b.name).unwrap_or(mean);
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                a.priority
                    .partial_cmp(&b.priority)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });
    lanes
}

/// Weighted ordering within a tier (the JS `shuffleWeighted`,
/// Efraimidis–Spirakis). Random in both implementations; the
/// distribution is the parity, never the bytes.
fn order_weighted(st: &mut StateInner, lanes: Vec<LaneSpec>) -> Vec<LaneSpec> {
    let mut keyed: Vec<(f64, LaneSpec)> = lanes
        .into_iter()
        .map(|l| {
            let u = 1.0 - st.next_f64();
            let k = -u.ln() / l.weight();
            (k, l)
        })
        .collect();
    keyed.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    keyed.into_iter().map(|(_, l)| l).collect()
}

/// JS `orderLanes`: tier rank preserved; within a tier, the mode
/// applies. "priority" (and any unknown value — the JS falls
/// through to weighted for anything not priority/efficiency; the
/// header is caller input, and the JS treats unrecognized modes
/// as weighted) — see the report.
fn order_lanes(st: &mut StateInner, lanes: Vec<LaneSpec>, mode: &str) -> Vec<LaneSpec> {
    if mode == "priority" {
        return lanes;
    }
    let mut keyed: Vec<LaneSpec> = vec![];
    let mut keyless: Vec<LaneSpec> = vec![];
    for l in lanes {
        match l.tier {
            Tier::Keyed => keyed.push(l),
            Tier::Keyless => keyless.push(l),
        }
    }
    let order_group = |st: &mut StateInner, g: Vec<LaneSpec>| -> Vec<LaneSpec> {
        if mode == "efficiency" {
            order_efficiency(st, g)
        } else {
            order_weighted(st, g)
        }
    };
    let mut out = order_group(st, keyed);
    out.extend(order_group(st, keyless));
    out
}

/// JS `orderModels`: drop cooling-down models, efficiency-order
/// the rest (unexplored = mean; ties keep list order — the sort
/// here is stable, as in the JS).
fn order_models(st: &StateInner, spec: &LaneSpec, now: i64) -> Vec<String> {
    let pool = spec.pool.as_ref().expect("pool lane");
    let alive: Vec<String> = pool
        .iter()
        .filter(|m| !st.in_cooldown(&spec.mkey(m), now))
        .cloned()
        .collect();
    let known: Vec<f64> = alive
        .iter()
        .filter_map(|m| st.eff_score(&spec.mkey(m)))
        .collect();
    if known.is_empty() {
        return alive;
    }
    let mean = known.iter().sum::<f64>() / known.len() as f64;
    let mut keyed: Vec<(usize, String)> = alive.into_iter().enumerate().collect();
    keyed.sort_by(|(ia, a), (ib, b)| {
        let sa = st.eff_score(&spec.mkey(a)).unwrap_or(mean);
        let sb = st.eff_score(&spec.mkey(b)).unwrap_or(mean);
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(ia.cmp(ib))
    });
    keyed.into_iter().map(|(_, m)| m).collect()
}

/// Prune a strategy to the models a lane actually carries:
/// org-035's config validation rejects a SizeRules rule or
/// fallback naming a model outside the lane's pool, and rejects
/// a model_timeouts entry outside the pool. Cooldown filtering
/// and pin restriction shrink pools after the spec is written,
/// so every generated lane is sanitized here. A fallback that
/// fell out of the pool is replaced by the pool's first model
/// (the pool is already in walk order).
fn sanitize_strategy(strategy: &ModelStrategy, models: &[String]) -> ModelStrategy {
    match strategy {
        ModelStrategy::SizeRules { rules, fallback } => {
            let rules: Vec<SizeRule> = rules
                .iter()
                .filter(|r| models.contains(&r.model))
                .cloned()
                .collect();
            let fallback = if models.contains(fallback) {
                fallback.clone()
            } else {
                models.first().cloned().unwrap_or_default()
            };
            ModelStrategy::SizeRules { rules, fallback }
        }
        other => other.clone(),
    }
}

/// The `nim` alias, stated only when the generated config
/// actually contains the nvidia lane — org-035 rejects an alias
/// whose target is not a lane in the config.
fn aliases_for(lanes: &[Lane]) -> Vec<(String, String)> {
    if lanes.iter().any(|l| l.name == "nvidia") {
        vec![("nim".to_string(), "nvidia".to_string())]
    } else {
        vec![]
    }
}

fn spec_to_lane(spec: &LaneSpec, models: Vec<String>) -> Lane {
    let model_timeouts_ms: Vec<(String, u64)> = spec
        .model_timeouts_ms
        .iter()
        .filter(|(m, _)| models.contains(m))
        .cloned()
        .collect();
    let strategy = sanitize_strategy(&spec.strategy, &models);
    Lane {
        name: spec.name.clone(),
        base_url: spec.base_url.clone(),
        credential: if spec.key_env.is_some() {
            CredentialRef::new(spec.name.clone(), "router").ok()
        } else {
            None
        },
        models,
        strategy,
        timeout_ms: spec.timeout_ms,
        model_timeouts_ms,
        max_response_bytes: MAX_RESPONSE_BYTES,
        allow_http: false,
        abort_lane_on_429: spec.abort_lane_on_429,
        // org-035 Lane gained `headers` (D6); LaneSpec carries no
        // per-lane headers (KV headers ride the registry record
        // only — the divergence named at KvLane), so empty here.
        headers: vec![],
    }
}

/// Generate the org-035 config for one chat request. Mirrors the
/// JS flow: resolve lanes → pin restriction or eligibility +
/// ordering → per-lane model ordering with cooldown filtering.
pub fn generate(
    specs: &[LaneSpec],
    env: &EnvMap,
    opts: &GenOptions,
    st: &mut StateInner,
    now: i64,
) -> Generated {
    // --- pin mode: the walk is exactly one lane, one model ---
    if let Some((lane_name, model)) = &opts.pin {
        let target = specs.iter().find(|l| &l.name == lane_name);
        let eligible = match target {
            Some(t) => {
                // The JS checks eligibility of the pin lane only.
                lane_eligible(t, env, opts, st, now)
            }
            None => false,
        };
        if !eligible {
            return Generated {
                config: RouterConfig {
                    lanes: vec![],
                    aliases: vec![("nim".to_string(), "nvidia".to_string())],
                    failover: failover_policy(),
                },
                plan: vec![],
                included: vec![],
                pin_ineligible: Some(lane_name.clone()),
            };
        }
        let t = target.unwrap();
        let mut spec = t.clone();
        spec.pool = None;
        spec.display_model = model.clone();
        spec.strategy = ModelStrategy::PoolOrder;
        let lane = spec_to_lane(&spec, vec![model.clone()]);
        let aliases = aliases_for(std::slice::from_ref(&lane));
        return Generated {
            config: RouterConfig {
                lanes: vec![lane],
                aliases,
                failover: failover_policy(),
            },
            plan: vec![PlanEntry::Lane(t.name.clone())],
            included: vec![spec],
            pin_ineligible: None,
        };
    }

    // --- the ordinary walk ---
    let eligible: Vec<LaneSpec> = specs
        .iter()
        .filter(|s| lane_eligible(s, env, opts, st, now))
        .cloned()
        .collect();
    let ordered = order_lanes(st, eligible, &opts.lb_mode);
    let mut lanes = vec![];
    let mut plan = vec![];
    let mut included = vec![];
    for mut spec in ordered {
        // OpenRouter discovery (the JS attemptLane swap, at
        // generation time): a supplied discovered pool replaces
        // the seed pool, catch-all last. No discovery result —
        // or an env override, which clears discover_models —
        // leaves the spec's pool exactly as resolved.
        if spec.discover_models {
            if let Some(disc) = &opts.discovered_openrouter {
                if !disc.is_empty() {
                    spec.pool = Some(discovered_pool(disc));
                }
            }
        }
        if spec.is_pool() {
            let models = order_models(st, &spec, now);
            if models.is_empty() {
                plan.push(PlanEntry::SyntheticFailure {
                    lane: spec.name.clone(),
                    entry: format!("{}: all models cooling down", spec.name),
                });
                continue;
            }
            lanes.push(spec_to_lane(&spec, models));
        } else {
            lanes.push(spec_to_lane(&spec, spec.models_for_config()));
        }
        plan.push(PlanEntry::Lane(spec.name.clone()));
        included.push(spec);
    }
    let aliases = aliases_for(&lanes);
    Generated {
        config: RouterConfig {
            lanes,
            aliases,
            failover: failover_policy(),
        },
        plan,
        included,
        pin_ineligible: None,
    }
}

pub fn failover_policy() -> FailoverPolicy {
    FailoverPolicy {
        // 402 included: attemptModel treats it as a dead key and
        // fails over, whatever the header comment says.
        failover_statuses: vec![401, 402, 403, 404, 429],
        failover_on_5xx: true,
        failover_on_transport_error: true,
        max_attempts: None,
    }
}

/// Remove one (lane, model) from a generated config — the
/// degraded-completion retry's tool. Returns false when nothing
/// was removed. A lane whose pool empties is dropped entirely
/// (single-model lanes drop with their only model).
pub fn remove_model(config: &mut RouterConfig, lane: &str, model: &str) -> bool {
    let before = config.lanes.len();
    config.lanes.retain_mut(|l| {
        if l.name != lane {
            return true;
        }
        l.models.retain(|m| m != model);
        if l.models.is_empty() {
            return false;
        }
        // Keep the lane valid for org-035: prune the per-model
        // timeouts and the strategy to the surviving pool.
        l.model_timeouts_ms.retain(|(m, _)| l.models.contains(m));
        l.strategy = sanitize_strategy(&l.strategy, &l.models);
        true
    });
    // Removing the nvidia lane must not strand the nim alias.
    if !config.lanes.iter().any(|l| l.name == "nvidia") {
        config.aliases.retain(|(_, target)| target != "nvidia");
    }
    config.lanes.len() != before
        || config
            .lanes
            .iter()
            .find(|l| l.name == lane)
            .map(|l| !l.models.contains(&model.to_string()))
            .unwrap_or(true)
}

/// The JS `parseModelPin` against the full registry (builtins +
/// KV lanes, aliases first). Returns (lane name, model).
pub fn parse_pin(model: &str, specs: &[LaneSpec]) -> Option<(String, String)> {
    let slash = model.find('/')?;
    if slash == 0 {
        return None;
    }
    let prefix = &model[..slash];
    let pinned = &model[slash + 1..];
    if pinned.is_empty() {
        return None;
    }
    let lane_name = if prefix == "nim" { "nvidia" } else { prefix };
    if specs.iter().any(|l| l.name == lane_name) {
        Some((lane_name.to_string(), pinned.to_string()))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env_with(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// The JS focused-test fixture (test-discovery.mjs §1): one
    /// valid model plus one exclusion of every kind.
    fn js_filter_fixture() -> Value {
        json!({"data": [
            {"id": "acme/big:free", "pricing": {"prompt": "0", "completion": "0"},
             "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]}},
            {"id": "acme/paid:free", "pricing": {"prompt": "0.0001", "completion": "0"}},
            {"id": "acme/nopricing:free"},
            {"id": "acme/image:free", "pricing": {"prompt": "0", "completion": "0"},
             "architecture": {"input_modalities": ["image"], "output_modalities": ["text"]}},
            {"id": "acme/plain", "pricing": {"prompt": "0", "completion": "0"}},
            {"id": "openrouter/free", "pricing": {"prompt": "0", "completion": "0"}},
            {"id": "zeta/small:free", "pricing": {"prompt": "0", "completion": "0"}},
        ]})
    }

    #[test]
    fn filter_keeps_only_zero_priced_free_text_chat_models_sorted() {
        assert_eq!(
            free_models_from_catalog(&js_filter_fixture()),
            Some(vec![
                "acme/big:free".to_string(),
                "zeta/small:free".to_string()
            ])
        );
    }

    #[test]
    fn filter_rejects_priced_free_suffix() {
        // Priced on prompt, on completion, and non-numeric: all out.
        for pricing in [
            json!({"prompt": "0.0001", "completion": "0"}),
            json!({"prompt": "0", "completion": "0.5"}),
            json!({"prompt": "free", "completion": "0"}),
        ] {
            let payload = json!({"data": [
                {"id": "acme/paid:free", "pricing": pricing},
            ]});
            assert_eq!(free_models_from_catalog(&payload), None);
        }
    }

    #[test]
    fn filter_rejects_missing_pricing() {
        // No pricing object, empty pricing, and half-stated
        // pricing are all NOT proof of free.
        for entry in [
            json!({"id": "acme/none:free"}),
            json!({"id": "acme/empty:free", "pricing": {}}),
            json!({"id": "acme/half:free", "pricing": {"prompt": "0"}}),
            json!({"id": "acme/null:free", "pricing": {"prompt": null, "completion": "0"}}),
        ] {
            let payload = json!({"data": [entry]});
            assert_eq!(free_models_from_catalog(&payload), None);
        }
    }

    #[test]
    fn filter_rejects_non_text_and_catch_all_and_unusable_payloads() {
        let payload = json!({"data": [
            {"id": "acme/imgout:free", "pricing": {"prompt": "0", "completion": "0"},
             "architecture": {"input_modalities": ["text"], "output_modalities": ["image"]}},
            {"id": "openrouter/free", "pricing": {"prompt": "0", "completion": "0"}},
        ]});
        assert_eq!(free_models_from_catalog(&payload), None);
        assert_eq!(free_models_from_catalog(&json!(null)), None);
        assert_eq!(free_models_from_catalog(&json!({})), None);
        assert_eq!(free_models_from_catalog(&json!({"data": []})), None);
    }

    #[test]
    fn filter_caps_pool_at_or_pool_max_sorted() {
        let data: Vec<Value> = (0..12)
            .map(|i| {
                json!({"id": format!("m{:02}/x:free", i),
                       "pricing": {"prompt": "0", "completion": "0"}})
            })
            .collect();
        let got = free_models_from_catalog(&json!({"data": data})).unwrap();
        assert_eq!(got.len(), OR_POOL_MAX);
        assert_eq!(got.first().unwrap(), "m00/x:free");
        assert_eq!(got.last().unwrap(), "m09/x:free");
    }

    /// Mirror of the JS `orDiscoveryDynamic` scenario at the
    /// config-generation level: the fixture catalog invents
    /// `acme/new-hotness:free` (in no static list); generation
    /// with that discovery result puts it first in the
    /// openrouter pool (sorted order), the priced `:free` model
    /// is never in the pool, and the catch-all rides last.
    #[test]
    fn discovery_dynamic_fixture_drives_generated_pool() {
        let catalog = json!({"data": [
            {"id": "acme/new-hotness:free", "pricing": {"prompt": "0", "completion": "0"},
             "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]}},
            {"id": "acme/paid:free", "pricing": {"prompt": "0.001", "completion": "0"}},
            {"id": "zeta/second:free", "pricing": {"prompt": "0", "completion": "0"}},
        ]});
        let discovered = free_models_from_catalog(&catalog).unwrap();
        assert_eq!(
            discovered,
            vec![
                "acme/new-hotness:free".to_string(),
                "zeta/second:free".to_string()
            ]
        );

        let env = env_with(&[("OPENROUTER_KEY", "k-test")]);
        let specs = resolve_specs(&env, &[]);
        let rs = crate::state::RouterState::new();
        let mut st = rs.inner.lock().unwrap();
        let gen = generate(
            &specs,
            &env,
            &GenOptions {
                fail_closed: false,
                keyless_only: false,
                stream: false,
                lb_mode: "priority".to_string(),
                pin: None,
                discovered_openrouter: Some(discovered),
            },
            &mut st,
            0,
        );
        let lane = gen
            .config
            .lanes
            .iter()
            .find(|l| l.name == "openrouter")
            .expect("openrouter lane generated");
        assert_eq!(
            lane.models,
            vec![
                "acme/new-hotness:free".to_string(),
                "zeta/second:free".to_string(),
                "openrouter/free".to_string(),
            ]
        );
        assert!(!lane.models.iter().any(|m| m == "acme/paid:free"));
    }

    #[test]
    fn pool_precedence_override_then_discovered_then_seed() {
        // Override wins outright: verbatim, no catch-all appended.
        let env = env_with(&[("OPENROUTER_MODELS", "x/one, y/two")]);
        assert_eq!(
            resolve_openrouter_pool(&env, Some(vec!["d/one:free".to_string()])),
            vec!["x/one".to_string(), "y/two".to_string()]
        );
        assert!(!openrouter_discovery_enabled(&env));

        // Discovered next: catch-all appended last.
        let env = env_with(&[]);
        assert!(openrouter_discovery_enabled(&env));
        assert_eq!(
            resolve_openrouter_pool(&env, Some(vec!["d/one:free".to_string()])),
            vec!["d/one:free".to_string(), "openrouter/free".to_string()]
        );

        // Seed last: failed (None) and empty (Some([])) discovery
        // both fall back — the lane never empties.
        let seed = openrouter_seed_pool();
        assert_eq!(resolve_openrouter_pool(&env, None), seed);
        assert_eq!(resolve_openrouter_pool(&env, Some(vec![])), seed);
        assert_eq!(seed.len(), OPENROUTER_SEED_MODELS.len() + 1);
        assert_eq!(seed.last().unwrap(), OPENROUTER_CATCH_ALL);
    }

    #[test]
    fn spec_carries_seed_and_discovery_flag_unless_overridden() {
        let env = env_with(&[]);
        let specs = builtin_specs(&env);
        let or = specs.iter().find(|l| l.name == "openrouter").unwrap();
        assert_eq!(or.pool.as_ref().unwrap(), &openrouter_seed_pool());
        assert!(or.discover_models);

        let env = env_with(&[("OPENROUTER_MODELS", "x/one")]);
        let specs = builtin_specs(&env);
        let or = specs.iter().find(|l| l.name == "openrouter").unwrap();
        assert_eq!(or.pool.as_ref().unwrap(), &vec!["x/one".to_string()]);
        assert!(!or.discover_models);
    }

    #[test]
    fn generation_without_discovery_keeps_seed_pool() {
        let env = env_with(&[("OPENROUTER_KEY", "k-test")]);
        let specs = resolve_specs(&env, &[]);
        let rs = crate::state::RouterState::new();
        let mut st = rs.inner.lock().unwrap();
        let gen = generate(
            &specs,
            &env,
            &GenOptions {
                fail_closed: false,
                keyless_only: false,
                stream: false,
                lb_mode: "priority".to_string(),
                pin: None,
                discovered_openrouter: None,
            },
            &mut st,
            0,
        );
        let lane = gen
            .config
            .lanes
            .iter()
            .find(|l| l.name == "openrouter")
            .unwrap();
        assert_eq!(lane.models, openrouter_seed_pool());
    }

    #[test]
    fn catalog_cache_ttl_discipline() {
        let mut cache = OrCatalogCache::default();
        assert_eq!(cache.fresh_pool(1_000), None); // never fetched: fetch due
        cache.store(1_000, Some(vec!["a/b:free".to_string()]));
        assert_eq!(
            cache.fresh_pool(1_000 + OR_CATALOG_TTL_MS - 1),
            Some(Some(vec![
                "a/b:free".to_string(),
                "openrouter/free".to_string()
            ]))
        );
        assert_eq!(cache.fresh_pool(1_000 + OR_CATALOG_TTL_MS), None); // stale

        // Failure: negative-cached for the short TTL only.
        cache.store_failure(2_000);
        assert_eq!(cache.fresh_pool(2_000 + OR_CATALOG_NEG_TTL_MS - 1), Some(None));
        assert_eq!(cache.fresh_pool(2_000 + OR_CATALOG_NEG_TTL_MS), None);
    }
}
