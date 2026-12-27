//! jsapi — the JS worker's wire idioms, ported exactly.
//!
//! Everything the deployed `ai-router.js` puts on the wire that is
//! NOT org-035's job lives here: the `router_error` envelope, the
//! failure-string formats inside `failures[]`, the cyrb53 cache-key
//! hash, the incident signature classifier, and the calendar maths
//! (ISO timestamps, Monday-00:00-UTC week starts) the health and
//! allocator code render. Where the JS is deterministic, these are
//! byte-identical ports; where it is not (Math.random ids, jitter),
//! the port says so at the site.

use ref_edge_worker_shell::ShellResponse;
use serde_json::{json, Map, Value};

/// The JS `json()` helper: a bare JSON body, `application/json`.
pub fn js_json(status: u16, value: &Value) -> ShellResponse {
    ShellResponse::raw_json(status, value)
}

/// A JSON number the way JS renders it (D12): integral floats
/// print without a decimal point (1, 50), fractional values keep
/// their fraction (50.5). Used for lane priority, which is a
/// float end-to-end in the JS worker.
pub fn js_num(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
        Value::from(v as i64)
    } else {
        Value::from(v)
    }
}

/// The JS transport-failure tail shapes (D10), composed exactly
/// as ai-router.js composes them in attemptModel's catch:
/// `timeout after {ms}ms` for a lane timeout / abort, and
/// `network: {msg}` for every other transport failure. The port
/// classifies org-026's TransportError onto these two shapes:
/// Timeout maps to the first (with the lane's timeout), every
/// other variant to the second with the message JS would have
/// surfaced (the error's own message text, prefix-stripped).
pub fn js_transport_tail(err: &ref_https_transport::TransportError, timeout_ms: u64) -> String {
    use ref_https_transport::TransportError as TE;
    match err {
        TE::Timeout => format!("timeout after {timeout_ms}ms"),
        TE::Network(m) => format!("network: {m}"),
        TE::Tls(m) => format!("network: {m}"),
        TE::InvalidRequest(m) => format!("network: {m}"),
        TE::InsecureScheme(m) => format!("network: {m}"),
        TE::Unsupported(m) => format!("network: {m}"),
    }
}

/// Normalize an org-035 transport message (the Display of
/// org-026's TransportError, as recorded in AttemptOutcome) onto
/// the JS tail shapes. The timeout shape needs the lane's
/// configured timeout; AttemptOutcome does not carry it, so the
/// caller passes the attempt's measured latency — for a real
/// timeout the two coincide (the transport aborts at the
/// deadline), and the stub transport never produces Timeout.
/// Every other org-026 wording maps to `network: {msg}` with the
/// `https-transport: ` prefix stripped, matching what the JS
/// surfaces from fetch's error message.
pub fn normalize_transport_tail(message: &str, latency_ms: u64) -> String {
    if message == "https-transport: timeout" {
        return format!("timeout after {latency_ms}ms");
    }
    for prefix in [
        "https-transport: network failure: ",
        "https-transport: TLS failure: ",
        "https-transport: invalid request: ",
        "https-transport: unsupported: ",
        "https-transport: refusing plain http (allow_http not set): ",
    ] {
        if let Some(rest) = message.strip_prefix(prefix) {
            return format!("network: {rest}");
        }
    }
    format!("network: {message}")
}

/// The JS `err()` helper: `{error: {message, type: "router_error"}}`.
pub fn js_err(status: u16, message: &str) -> ShellResponse {
    js_json(
        status,
        &json!({"error": {"message": message, "type": "router_error"}}),
    )
}

/// Current unix time in milliseconds (the JS `Date.now()`).
pub fn now_ms() -> i64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        // wasm32-unknown-unknown has no std clock: SystemTime
        // traps with `unreachable` (proven 2026-11-23 — in the
        // deployed staging worker that trap was error 1101 on
        // every route, /health included, because every handler
        // reaches this function). The host Date is the clock.
        js_sys::Date::now() as i64
    }
}

/// (year, month, day, hour, minute, second) UTC for a unix-second
/// timestamp — Howard Hinnant's civil-from-days, the same maths
/// org-035's receipt timestamps use.
fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (
        year,
        m,
        d,
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    )
}

/// ISO-8601 UTC ("2026-11-23T03:46:05Z") — the JS
/// `new Date().toISOString()` shape, minus the milliseconds the
/// router's own timestamps never carry in the fields this port
/// renders from whole seconds. (Health `ts` in the JS carries
/// milliseconds; see the report's divergence list.)
pub fn iso_ts(unix_ms: i64) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(unix_ms.div_euclid(1000));
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// ISO-8601 UTC with milliseconds — the exact shape of the JS
/// `new Date().toISOString()` ("2026-11-23T03:46:05.123Z"),
/// used for the timestamps the JS renders from Date objects
/// (health `ts`, lastSuccess/lastFail, incidents, doc fields).
pub fn iso_js(unix_ms: i64) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(unix_ms.div_euclid(1000));
    let ms = unix_ms.rem_euclid(1000);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{ms:03}Z")
}

/// Monday 00:00 UTC of the week containing `ts_ms` — the JS
/// `weekStartOf`, ported line for line (UTC day-of-week via the
/// civil calendar: 1970-01-01 was a Thursday).
pub fn week_start_of(ts_ms: i64) -> i64 {
    let days = ts_ms.div_euclid(86_400_000);
    // JS getUTCDay(): 0 = Sunday. Day 0 (1970-01-01) was Thursday (4).
    let dow = (days + 4).rem_euclid(7);
    let monday_days = days - (dow + 6) % 7;
    monday_days * 86_400_000
}

/// cyrb53 — the JS cache-key hash, ported over UTF-16 code units
/// exactly as `charCodeAt` sees them. NOT a security boundary in
/// either implementation; keys are implementation-local (the JS
/// cache is per-isolate, the port's per-process), so cross-worker
/// key equality is neither needed nor claimed.
pub fn cyrb53(s: &str, seed: u32) -> String {
    let mut h1: u32 = 0xdeadbeef_u32 ^ seed;
    let mut h2: u32 = 0x41c6ce57_u32 ^ seed;
    for ch in s.encode_utf16() {
        let ch = ch as u32;
        h1 = (h1 ^ ch).wrapping_mul(2654435761);
        h2 = (h2 ^ ch).wrapping_mul(1597334677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2246822507) ^ (h2 ^ (h2 >> 13)).wrapping_mul(3266489909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2246822507) ^ (h1 ^ (h1 >> 13)).wrapping_mul(3266489909);
    format!("{h2:x}{h1:x}")
}

/// The JS `classifySig` incident classifier. The JS runs regexes
/// over its own error strings; the port classifies from the
/// attempt's structured outcome instead (its strings differ), so
/// this takes the already-classified inputs. Kept beside the other
/// wire idioms because the incident RECORD shape is wire-visible
/// via /admin/incidents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigClass {
    Timeout,
    Network,
    RateLimit,
    Http(u16),
    Auth,
    NotFound,
    Unknown,
}

impl SigClass {
    pub fn as_str(&self) -> String {
        match self {
            SigClass::Timeout => "timeout".to_string(),
            SigClass::Network => "network".to_string(),
            SigClass::RateLimit => "rate-limit".to_string(),
            SigClass::Http(s) => format!("http-{s}"),
            SigClass::Auth => "auth".to_string(),
            SigClass::NotFound => "not-found".to_string(),
            SigClass::Unknown => "unknown".to_string(),
        }
    }
}

/// One recorded breaker trip — the JS incident record shape
/// `{ts, lane, sig, consecFail, backoffSec}`, newest-last in
/// storage (the JS keeps oldest-first and reverses on read).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Incident {
    pub ts: String,
    pub lane: String,
    pub sig: String,
    #[serde(rename = "consecFail")]
    pub consec_fail: u32,
    #[serde(rename = "backoffSec")]
    pub backoff_sec: i64,
}

/// Compose one JS failure-string tail for a single model attempt,
/// from the attempt's structured outcome. Byte-identical to the JS
/// for every HTTP-status class; transport tails carry the
/// transport's own message (the JS composes `timeout after {ms}ms`
/// / `network: {msg}` from fetch internals org-035 does not
/// surface — see the report's divergence list).
pub fn failure_tail(
    http: Option<u16>,
    error: Option<&str>,
    is_gemini: bool,
) -> String {
    match http {
        Some(429) => "429".to_string(),
        Some(s) if (500..600).contains(&s) => format!("5xx {s}"),
        Some(401) | Some(402) | Some(403) => {
            format!("key {}", http.unwrap())
        }
        Some(404) => "model 404".to_string(),
        Some(s) if (200..300).contains(&s) => {
            // A 2xx that failed: gemini error payload, or a
            // completion the walk could not use.
            if is_gemini {
                "error payload".to_string()
            } else {
                "empty completion".to_string()
            }
        }
        Some(s) => format!("model 4xx: {s}"),
        None => {
            // Transport / credential / guard outcomes: the error
            // string is all org-035 surfaces.
            error.unwrap_or("unknown").to_string()
        }
    }
}

/// The JS per-lane failure entry: `lane: [mkey: tail; mkey: tail]`.
/// `attempts` are (stats_key, tail) pairs in walk order, where the
/// stats key is the lane name for single-model lanes and
/// `lane::model` for pool lanes — exactly the JS `mkey` rule.
pub fn lane_failure_entry(lane: &str, attempts: &[(String, String)]) -> String {
    let inner: Vec<String> = attempts
        .iter()
        .map(|(k, t)| format!("{k}: {t}"))
        .collect();
    format!("{lane}: [{}]", inner.join("; "))
}

/// Render a JSON body the way the JS `JSON.stringify` would for
/// the value shapes the router emits: serde_json with
/// preserve_order keeps insertion order; JS escapes nothing the
/// serde encoder doesn't, for the ASCII-dominated bodies here.
pub fn js_stringify(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

/// Extract a `Map` view of a request body object (empty map for
/// non-objects — callers validate shape before relying on it).
pub fn body_map(body: &Value) -> Map<String, Value> {
    match body {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    }
}

/// JS `String(value)` for the scalar shapes a `model` field can
/// take (used for `x-model-requested` when the caller sent a
/// non-string model — the JS sets the header from `String(...)`
/// regardless of type).
pub fn js_string_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => js_stringify(other),
    }
}
