//! state — the router's per-isolate working state, mirroring the
//! JS worker's module-level state, plus the durable shared-KV-doc
//! protocol (hydrate at request start, persist deltas after chat).
//!
//! Two kinds of state live here, kept apart on purpose:
//! - **Display/accounting stats** (`KeyStats`) — the numbers
//!   /health renders. These mirror the JS fields one for one,
//!   including its quirks (pool lanes record attempts under
//!   `lane::model`, so the lane key's own rpm window stays empty
//!   and pool lanes never trip the lane rpm check — a faithful
//!   reproduction, documented in the report).
//! - **Timing machines** — org-032 `SyncBreaker`s per stats key
//!   (threshold 3, schedule 30/60/120/300 s, jitter supplied by
//!   the caller at record time, per org-032's contract), throttle
//!   cooldowns from 429s, and the kilo/ovh pacing buckets.
//!
//! The breaker timing the JS computes inline (consecFail →
//! cooldown) is org-032's job here; `KeyStats.consec_fail` is
//! maintained alongside purely because /health displays it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use ref_breaker_quota::{Breaker, BreakerConfig, CooldownPolicy, SyncBreaker};
use serde::{Deserialize, Serialize};

use crate::jsapi::{iso_js, week_start_of, Incident};

/// The JS BREAKER_FAILS / BREAKER_BACKOFF_S, as org-032 data.
pub fn js_breaker(name: &str, now_ms: i64) -> SyncBreaker {
    let cfg = BreakerConfig {
        failure_threshold: 3,
        // The JS counts consecutive failures with no time window
        // (a success clears the count; time alone never does).
        // org-032 windows its failures, so the window is stated
        // at a year — the closest finite expression of "no
        // window" org-032's config admits.
        window_ms: 31_536_000_000,
        cooldown: CooldownPolicy::Schedule {
            cooldowns_ms: vec![30_000, 60_000, 120_000, 300_000],
        },
        half_open_max_probes: 1,
        half_open_successes_to_close: 1,
    };
    SyncBreaker::new(Breaker::new(name, cfg, now_ms).expect("stated breaker config validates"))
}

/// The JS PACE_CEIL_PER_HR.
pub fn pace_ceiling(name: &str) -> Option<f64> {
    match name {
        "kilo" => Some(200.0),
        "ovh" => Some(120.0),
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
pub struct KeyStats {
    /// Attempt timestamps inside the trailing 60 s (the rpm window).
    pub ts: Vec<i64>,
    pub ok: u64,
    pub fail: u64,
    pub hedged: u64,
    pub consec_fail: u32,
    pub open_count: u32,
    pub last_ok: Option<String>,
    pub last_fail: Option<String>,
    pub last_error: Option<String>,
    /// 429 throttle cooldown deadline (ms). Breaker cooldowns live
    /// in the org-032 machines; the effective cooldown is the max.
    pub throttle_until: i64,
    /// Cooldown adopted from the shared KV doc at hydrate time
    /// (the doc's single `cooldownUntil` field merges both kinds).
    pub doc_cooldown_until: i64,
    pub tok_total: u64,
    pub lat_total_ms: u64,
    pub lat_n: u64,
    pub w_req: u64,
    pub w_tokens: u64,
    pub skips: BTreeMap<String, u64>,
}

impl KeyStats {
    fn prune(&mut self, now: i64) {
        self.ts.retain(|t| now - t < 60_000);
    }
    pub fn rpm_used(&mut self, now: i64) -> usize {
        self.prune(now);
        self.ts.len()
    }
}

#[derive(Debug, Clone)]
pub struct PaceBucket {
    pub tokens: f64,
    pub updated: i64,
}

#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub exp: i64,
    pub status: u16,
    pub body: Vec<u8>,
    /// Stored headers, WITHOUT any x-cache header (the JS deletes
    /// it before storing and re-adds HIT/MISS per response).
    pub headers: Vec<(String, String)>,
}

pub const CACHE_MAX_ENTRIES: usize = 200;
pub const INCIDENTS_MAX: usize = 100;

/// The whole per-isolate state. Every field is behind the one
/// mutex: the JS is single-threaded per isolate, and the port's
/// handlers are sequential per request in practice; one lock
/// keeps the interleavings honest and the code auditable.
pub struct RouterState {
    pub inner: Mutex<StateInner>,
}

pub struct StateInner {
    pub stats: HashMap<String, KeyStats>,
    pub breakers: HashMap<String, SyncBreaker>,
    pub pace: HashMap<String, PaceBucket>,
    pub incidents: Vec<Incident>,
    pub dirty_incidents: bool,
    pub cache: std::collections::VecDeque<(String, CacheEntry)>,
    /// Global admission state (the JS `rt`).
    pub rt_ts: Vec<i64>,
    pub rt_inflight: u64,
    /// Lanes whose key died (401/402/403) earlier in the CURRENT
    /// chat call; the guard denies their remaining models so the
    /// walk aborts the lane the way the JS `abortLane` does.
    /// Cleared by the chat handler before every call.
    pub aborted_lanes: HashSet<String>,
    /// Adopted week start (the JS adopts on first request rather
    /// than trusting a module-eval clock).
    pub week_start: i64,
    /// True once a shared doc has hydrated successfully.
    pub shared_ok: bool,
    /// The most recently hydrated shared doc (for /admin/debug's
    /// `docLanes` and as the delta baseline's companion).
    pub last_doc: Option<SharedDoc>,
    /// Baseline counters from the last hydrate, for delta maths.
    pub baseline: HashMap<String, LaneCounters>,
    pub baseline_breakers: HashSet<String>,
    /// Receipts retained for inspection (bounded; the estate
    /// usage logs are the durable record in native deployments —
    /// on Workers this in-memory ring is what exists, matching
    /// the JS worker, which keeps no per-call log either).
    pub receipts: std::collections::VecDeque<ref_model_call_live::CallReceipt>,
    /// Deterministic-ish RNG state for jitter / weighted order
    /// (xorshift64*; the JS uses Math.random — neither is
    /// reproducible across runs, by design in both).
    pub rng: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneCounters {
    #[serde(rename = "wReq")]
    pub w_req: u64,
    #[serde(rename = "wTokens")]
    pub w_tokens: u64,
    pub ok: u64,
    pub fail: u64,
    #[serde(rename = "tokTotal")]
    pub tok_total: u64,
    #[serde(rename = "latTotalMs")]
    pub lat_total_ms: u64,
    #[serde(rename = "latN")]
    pub lat_n: u64,
    pub hedged: u64,
}

/// The shared KV document (`shared:v1`, SHARED_VERSION 3) — the
/// JS shape, field for field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedDoc {
    pub v: u32,
    #[serde(rename = "weekStart")]
    pub week_start: i64,
    pub updated: Option<String>,
    pub pace: BTreeMap<String, PaceDoc>,
    pub lanes: BTreeMap<String, LaneCounters>,
    pub breakers: BTreeMap<String, BreakerDoc>,
    pub incidents: Vec<Incident>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaceDoc {
    pub tokens: f64,
    pub updated: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BreakerDoc {
    #[serde(rename = "consecFail")]
    pub consec_fail: u32,
    #[serde(rename = "openCount")]
    pub open_count: u32,
    #[serde(rename = "cooldownUntil")]
    pub cooldown_until: i64,
    #[serde(rename = "lastError")]
    pub last_error: Option<String>,
}

pub const SHARED_KEY: &str = "shared:v1";
pub const SHARED_VERSION: u32 = 3;

impl SharedDoc {
    pub fn fresh(week_start: i64) -> Self {
        SharedDoc {
            v: SHARED_VERSION,
            week_start,
            updated: None,
            pace: BTreeMap::new(),
            lanes: BTreeMap::new(),
            breakers: BTreeMap::new(),
            incidents: vec![],
        }
    }
}

impl RouterState {
    pub fn new() -> Self {
        RouterState {
            inner: Mutex::new(StateInner {
                stats: HashMap::new(),
                breakers: HashMap::new(),
                pace: HashMap::new(),
                incidents: vec![],
                dirty_incidents: false,
                cache: std::collections::VecDeque::new(),
                rt_ts: vec![],
                rt_inflight: 0,
                aborted_lanes: HashSet::new(),
                week_start: 0,
                shared_ok: false,
                last_doc: None,
                baseline: HashMap::new(),
                baseline_breakers: HashSet::new(),
                receipts: std::collections::VecDeque::new(),
                rng: 0x9e3779b97f4a7c15 ^ (crate::jsapi::now_ms() as u64).wrapping_mul(0x2545F4914F6CDD1D),
            }),
        }
    }
}

impl StateInner {
    /// Next RNG value in [0, 1) (xorshift64*).
    pub fn next_f64(&mut self) -> f64 {
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        let v = x.wrapping_mul(0x2545F4914F6CDD1D);
        (v >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn stats_mut(&mut self, key: &str) -> &mut KeyStats {
        self.stats.entry(key.to_string()).or_default()
    }
    pub fn stats(&self, key: &str) -> Option<&KeyStats> {
        self.stats.get(key)
    }

    pub fn breaker_mut(&mut self, key: &str, now: i64) -> &mut SyncBreaker {
        self.breakers
            .entry(key.to_string())
            .or_insert_with(|| js_breaker(key, now))
    }

    /// Effective cooldown deadline for a stats key: the max of
    /// the 429 throttle, the org-032 breaker's open-until, and
    /// any cooldown adopted from the shared doc.
    pub fn cooldown_until(&self, key: &str, now: i64) -> i64 {
        let mut until = self.stats.get(key).map(|s| s.throttle_until).unwrap_or(0);
        let doc = self.stats.get(key).map(|s| s.doc_cooldown_until).unwrap_or(0);
        until = until.max(doc);
        if let Some(b) = self.breakers.get(key) {
            let snap = b.snapshot(now);
            if let Some(u) = snap.cooldown_until_ms {
                until = until.max(u);
            }
        }
        until
    }

    pub fn in_cooldown(&self, key: &str, now: i64) -> bool {
        now < self.cooldown_until(key, now)
    }

    pub fn cooldown_remaining_s(&self, key: &str, now: i64) -> i64 {
        let until = self.cooldown_until(key, now);
        ((until - now).max(0) as f64 / 1000.0).round() as i64
    }

    /// JS `effScore`: success-rate × observed tokens/sec; None
    /// when the key has no latency observations (unexplored).
    pub fn eff_score(&self, key: &str) -> Option<f64> {
        let s = self.stats.get(key)?;
        if s.lat_n == 0 {
            return None;
        }
        let sr = s.ok as f64 / (s.ok + s.fail).max(1) as f64;
        Some(sr * (s.tok_total as f64 / (s.lat_total_ms as f64 / 1000.0).max(1.0)))
    }

    /// JS week rollover + attempt accounting preamble, run by
    /// the sink for every real attempt (never for guard denials —
    /// the JS records attempts only inside attemptModel).
    pub fn record_attempt(&mut self, key: &str, now: i64) {
        let ws = week_start_of(now);
        if self.week_start == 0 {
            self.week_start = ws;
        } else if ws != self.week_start {
            self.week_start = ws;
            for s in self.stats.values_mut() {
                s.w_req = 0;
                s.w_tokens = 0;
            }
        }
        let s = self.stats_mut(key);
        s.prune(now);
        s.ts.push(now);
        s.w_req += 1;
    }

    pub fn record_skip(&mut self, lane: &str, reason: &str) {
        let s = self.stats_mut(lane);
        *s.skips.entry(reason.to_string()).or_insert(0) += 1;
    }

    /// Pacing bucket check WITHOUT consumption (generation-time
    /// eligibility): true when the lane may be attempted.
    pub fn pace_available(&mut self, name: &str, now: i64) -> bool {
        let ceil = match pace_ceiling(name) {
            Some(c) => c,
            None => return true,
        };
        let p = self
            .pace
            .entry(name.to_string())
            .or_insert(PaceBucket { tokens: ceil, updated: now });
        let avail = (p.tokens + ((now - p.updated) as f64 / 1000.0) * (ceil / 3600.0)).min(ceil);
        avail >= 1.0
    }

    /// Pacing consumption (guard admission, once per lane
    /// attempt — the JS `paceTake` position in the walk).
    pub fn pace_take(&mut self, name: &str, now: i64) -> bool {
        let ceil = match pace_ceiling(name) {
            Some(c) => c,
            None => return true,
        };
        let p = self
            .pace
            .entry(name.to_string())
            .or_insert(PaceBucket { tokens: ceil, updated: now });
        p.tokens = (p.tokens + ((now - p.updated) as f64 / 1000.0) * (ceil / 3600.0)).min(ceil);
        p.updated = now;
        if p.tokens < 1.0 {
            return false;
        }
        p.tokens -= 1.0;
        true
    }

    pub fn pace_left(&mut self, name: &str, now: i64) -> Option<i64> {
        let ceil = pace_ceiling(name)?;
        // JS paceLeft: no bucket yet → the full ceiling.
        let Some(p) = self.pace.get(name) else {
            return Some(ceil as i64);
        };
        let avail = (p.tokens + ((now - p.updated) as f64 / 1000.0) * (ceil / 3600.0)).min(ceil);
        Some(avail.floor() as i64)
    }

    // -----------------------------------------------------------------
    // Shared-doc protocol (the JS hydrateShared / persistShared).
    // -----------------------------------------------------------------

    /// Adopt a hydrated doc into the working state; returns the
    /// baseline for delta computation. Mirrors the JS merge
    /// rules field for field.
    pub fn hydrate(&mut self, doc: &SharedDoc, now: i64) {
        self.baseline.clear();
        self.baseline_breakers.clear();
        for (name, c) in &doc.lanes {
            let s = self.stats_mut(name);
            s.w_req = c.w_req;
            s.w_tokens = c.w_tokens;
            s.ok = c.ok;
            s.fail = c.fail;
            s.tok_total = c.tok_total;
            s.lat_total_ms = c.lat_total_ms;
            s.lat_n = c.lat_n;
            s.hedged = c.hedged;
            self.baseline.insert(name.clone(), *c);
        }
        for (name, p) in &doc.pace {
            if pace_ceiling(name).is_some() {
                let ceil = pace_ceiling(name).unwrap();
                let updated = parse_iso_ms(&p.updated).unwrap_or(now);
                self.pace.insert(
                    name.clone(),
                    PaceBucket { tokens: p.tokens.min(ceil), updated },
                );
            }
        }
        for (name, b) in &doc.breakers {
            self.baseline_breakers.insert(name.clone());
            if b.cooldown_until > now {
                let s = self.stats_mut(name);
                s.consec_fail = b.consec_fail;
                s.open_count = b.open_count;
                s.doc_cooldown_until = b.cooldown_until;
                s.last_error = b.last_error.clone();
            }
        }
        if !doc.incidents.is_empty() {
            let mut seen: HashSet<String> = self
                .incidents
                .iter()
                .map(|i| format!("{}|{}|{}", i.ts, i.lane, i.sig))
                .collect();
            for i in &doc.incidents {
                let k = format!("{}|{}|{}", i.ts, i.lane, i.sig);
                if seen.insert(k) && !i.ts.is_empty() && !i.lane.is_empty() {
                    self.incidents.push(i.clone());
                }
            }
            self.incidents
                .sort_by(|a, b| a.ts.cmp(&b.ts));
            if self.incidents.len() > INCIDENTS_MAX {
                let excess = self.incidents.len() - INCIDENTS_MAX;
                self.incidents.drain(0..excess);
            }
        }
        self.shared_ok = true;
        self.last_doc = Some(doc.clone());
    }

    /// This state's deltas vs the hydrate baseline, in the JS
    /// `deltasSince` shape. Pace and breakers are absolute;
    /// counters are deltas; a breaker present in the baseline but
    /// now clear is a tombstone (None).
    pub fn deltas(&mut self, now: i64) -> SharedDeltas {
        let mut d = SharedDeltas::default();
        d.incidents_dirty = self.dirty_incidents;
        let keys: Vec<String> = self.stats.keys().cloned().collect();
        for name in keys {
            let (counters, pace_snap, breaker_snap) = {
                let s = self.stats.get(&name).unwrap();
                let counters = LaneCounters {
                    w_req: s.w_req,
                    w_tokens: s.w_tokens,
                    ok: s.ok,
                    fail: s.fail,
                    tok_total: s.tok_total,
                    lat_total_ms: s.lat_total_ms,
                    lat_n: s.lat_n,
                    hedged: s.hedged,
                };
                let pace_snap = if pace_ceiling(&name).is_some() {
                    self.pace.get(&name).map(|p| PaceDoc {
                        tokens: p.tokens.max(0.0).floor(),
                        updated: iso_js(p.updated),
                    })
                } else {
                    None
                };
                let until = self.cooldown_until(&name, now);
                let breaker_snap = if until > now || s.consec_fail > 0 {
                    Some(Some(BreakerDoc {
                        consec_fail: s.consec_fail,
                        open_count: s.open_count,
                        cooldown_until: until.max(0),
                        last_error: s.last_error.clone(),
                    }))
                } else if self.baseline_breakers.contains(&name) {
                    Some(None) // tombstone
                } else {
                    None
                };
                (counters, pace_snap, breaker_snap)
            };
            let base = self.baseline.get(&name).copied().unwrap_or_default();
            let mut lane_delta = LaneCounters::default();
            let mut any = false;
            let fields: [(&mut u64, u64, u64); 8] = [
                (&mut lane_delta.w_req, counters.w_req, base.w_req),
                (&mut lane_delta.w_tokens, counters.w_tokens, base.w_tokens),
                (&mut lane_delta.ok, counters.ok, base.ok),
                (&mut lane_delta.fail, counters.fail, base.fail),
                (&mut lane_delta.tok_total, counters.tok_total, base.tok_total),
                (&mut lane_delta.lat_total_ms, counters.lat_total_ms, base.lat_total_ms),
                (&mut lane_delta.lat_n, counters.lat_n, base.lat_n),
                (&mut lane_delta.hedged, counters.hedged, base.hedged),
            ];
            for (slot, cur, base_v) in fields {
                let v = cur.wrapping_sub(base_v);
                // JS uses plain subtraction on its counters; a
                // negative delta (a newer doc adopted mid-flight)
                // is written as-is there. Counters here are u64;
                // saturate at 0 rather than wrap — the merge adds
                // deltas, so a wrapped value would corrupt the
                // doc. Noted in the report.
                *slot = if cur >= base_v { v } else { 0 };
                if *slot != 0 {
                    any = true;
                }
            }
            if any {
                d.lanes.insert(name.clone(), lane_delta);
            }
            if let Some(p) = pace_snap {
                d.pace.insert(name.clone(), p);
            }
            if let Some(b) = breaker_snap {
                d.breakers.insert(name.clone(), b);
            }
        }
        d
    }

    /// Apply deltas to a freshly read doc (the JS persistShared
    /// merge: counters add, pace MIN wins, breakers MAX wins,
    /// incidents dedupe-append).
    pub fn apply_deltas(doc: &mut SharedDoc, d: &SharedDeltas, incidents: &[Incident]) {
        for (name, lane) in &d.lanes {
            let t = doc.lanes.entry(name.clone()).or_default();
            t.w_req += lane.w_req;
            t.w_tokens += lane.w_tokens;
            t.ok += lane.ok;
            t.fail += lane.fail;
            t.tok_total += lane.tok_total;
            t.lat_total_ms += lane.lat_total_ms;
            t.lat_n += lane.lat_n;
            t.hedged += lane.hedged;
        }
        for (name, p) in &d.pace {
            match doc.pace.get(name) {
                None => {
                    doc.pace.insert(name.clone(), p.clone());
                }
                Some(cur) => {
                    doc.pace.insert(
                        name.clone(),
                        PaceDoc {
                            tokens: cur.tokens.min(p.tokens),
                            updated: p.updated.clone(),
                        },
                    );
                }
            }
        }
        for (name, b) in &d.breakers {
            match b {
                None => {
                    doc.breakers.remove(name);
                }
                Some(bd) => {
                    let cur = doc.breakers.get(name).cloned();
                    let merged = BreakerDoc {
                        consec_fail: cur
                            .as_ref()
                            .map(|c| c.consec_fail.max(bd.consec_fail))
                            .unwrap_or(bd.consec_fail),
                        open_count: cur
                            .as_ref()
                            .map(|c| c.open_count.max(bd.open_count))
                            .unwrap_or(bd.open_count),
                        cooldown_until: cur
                            .as_ref()
                            .map(|c| c.cooldown_until.max(bd.cooldown_until))
                            .unwrap_or(bd.cooldown_until),
                        last_error: bd
                            .last_error
                            .clone()
                            .or_else(|| cur.and_then(|c| c.last_error)),
                    };
                    doc.breakers.insert(name.clone(), merged);
                }
            }
        }
        if d.incidents_dirty {
            let mut seen: HashSet<String> = doc
                .incidents
                .iter()
                .map(|i| format!("{}|{}|{}", i.ts, i.lane, i.sig))
                .collect();
            for i in incidents.iter().rev().take(INCIDENTS_MAX).rev() {
                let k = format!("{}|{}|{}", i.ts, i.lane, i.sig);
                if seen.insert(k) {
                    doc.incidents.push(i.clone());
                }
            }
            if doc.incidents.len() > INCIDENTS_MAX {
                let excess = doc.incidents.len() - INCIDENTS_MAX;
                doc.incidents.drain(0..excess);
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct SharedDeltas {
    pub lanes: BTreeMap<String, LaneCounters>,
    pub pace: BTreeMap<String, PaceDoc>,
    /// Some(None) = tombstone (delete), None = untouched.
    pub breakers: BTreeMap<String, Option<BreakerDoc>>,
    pub incidents_dirty: bool,
}

/// Parse the ISO timestamps the doc carries (`updated` fields)
/// back to unix ms. Only the doc's own format is supported;
/// anything else yields None and the caller falls back to now.
pub fn parse_iso_ms(s: &str) -> Option<i64> {
    // "2026-11-23T03:46:05Z" or with fractional seconds.
    let bytes = s.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let num = |a: usize, b: usize| -> Option<i64> {
        std::str::from_utf8(&bytes[a..b]).ok()?.parse().ok()
    };
    let y = num(0, 4)?;
    let mo = num(5, 7)?;
    let d = num(8, 10)?;
    let h = num(11, 13)?;
    let mi = num(14, 16)?;
    let sec = num(17, 19)?;
    let days = days_from_civil(y, mo as u32, d as u32);
    Some(((days * 86_400) + h * 3600 + mi * 60 + sec) * 1000)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + (d as i64 - 1);
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
