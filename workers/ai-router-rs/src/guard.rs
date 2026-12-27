//! guard — the org-035 seams, filled the router's way.
//!
//! `RouterGuard` (CallGuard): admission only. Two JS behaviors
//! live here because they are walk-time decisions:
//! - **Pacing** (kilo/ovh token buckets): the JS `paceTake` sits
//!   in the walk loop, once per lane attempt — exactly where
//!   org-035 calls `admit`.
//! - **Dead-key lane abort**: the JS returns `abortLane` on
//!   401/402/403 so the lane's remaining models are not burned
//!   on a doomed key. org-035 has no abort flag, but a guard
//!   denial makes it skip the lane's remaining models — the
//!   sink sets the flag when it classifies a key-dead receipt,
//!   and the guard denies the lane for the rest of the call.
//!
//! `RouterSink` (ReceiptSink): every attempt's receipt is
//! classified into the JS accounting — stats, throttle
//! cooldowns, org-032 breaker feeds, incident records. The JS
//! classifies inside `attemptModel` from the raw outcome; the
//! port classifies here from the receipt's (status, http, error)
//! triple, which carries the same information for every class
//! except 429 cooldown lengths (org-035 does not surface
//! response headers, so `retry-after` cannot be honored — the
//! JS default of 60 s is used; named in the report).

use std::collections::HashSet;
use std::sync::Arc;

use ref_model_call_live::{CallGuard, CallReceipt, GuardDenial, ReceiptSink};

use crate::jsapi::{iso_js, now_ms, Incident, SigClass};
use crate::state::{pace_ceiling, RouterState, StateInner};

const BREAKER_SCHEDULE_MS: [i64; 4] = [30_000, 60_000, 120_000, 300_000];
const THROTTLE_DEFAULT_MS: i64 = 60_000; // parseRetryAfter / cooldownFor429 fallback

/// The JS `setCooldown` jitter: base × (1 ± 25%), drawn per
/// call. Applied to 429 throttles (the 5xx breaker path draws
/// its jitter inside org-032's record_failure the same way).
fn jittered_ms(st: &mut StateInner, base_ms: i64) -> i64 {
    let j = 1.0 + (st.next_f64() * 2.0 - 1.0) * 0.25;
    ((base_ms as f64 * j).max(1000.0)) as i64
}

#[derive(Clone)]
pub struct RouterGuard {
    pub state: Arc<RouterState>,
}

impl CallGuard for RouterGuard {
    fn admit(&self, lane: &str, _now_ms: i64) -> Result<(), GuardDenial> {
        let now = now_ms();
        let mut st = self.state.inner.lock().unwrap();
        if st.aborted_lanes.contains(lane) {
            return Err(GuardDenial {
                reason: format!("aborted: key dead on lane {lane} earlier in this call"),
                retry_at_ms: None,
            });
        }
        if pace_ceiling(lane).is_some() && !st.pace_take(lane, now) {
            return Err(GuardDenial {
                reason: format!("pacing: bucket empty for lane {lane}"),
                retry_at_ms: None,
            });
        }
        Ok(())
    }

    fn record_outcome(&self, _lane: &str, _now_ms: i64, _success: bool) {
        // No-op by design: outcomes are classified from receipts
        // by RouterSink, which sees the HTTP status the plain
        // bool cannot express (429 vs 5xx vs caller-4xx drive
        // different JS accounting).
    }
}

pub struct RouterSink {
    pub state: Arc<RouterState>,
    /// Lanes whose attempts key stats by `lane::model`.
    pub pool_lanes: HashSet<String>,
    /// Lanes whose 429s cool the whole lane (NVIDIA's rule).
    pub abort_on_429_lanes: HashSet<String>,
}

impl RouterSink {
    fn key_for(&self, receipt: &CallReceipt) -> String {
        if self.pool_lanes.contains(&receipt.lane) {
            format!("{}::{}", receipt.lane, receipt.model)
        } else {
            receipt.lane.clone()
        }
    }
}

impl ReceiptSink<CallReceipt> for RouterSink {
    fn record(&self, receipt: &CallReceipt) {
        let now = now_ms();
        let mut st = self.state.inner.lock().unwrap();
        // Retain the receipt (bounded ring).
        st.receipts.push_back(receipt.clone());
        while st.receipts.len() > 512 {
            st.receipts.pop_front();
        }
        // Guard denials are walk bookkeeping, not attempts: the
        // JS records attempts only inside attemptModel.
        if receipt
            .error
            .as_deref()
            .map(|e| e.starts_with("guard denied:"))
            .unwrap_or(false)
        {
            return;
        }
        let key = self.key_for(receipt);
        st.record_attempt(&key, now);
        if receipt.status == "ok" {
            let tokens = receipt
                .total_tokens
                .or_else(|| match (receipt.prompt_tokens, receipt.completion_tokens) {
                    (Some(p), Some(c)) => Some(p + c),
                    (Some(p), None) => Some(p),
                    (None, Some(c)) => Some(c),
                    (None, None) => None,
                })
                .unwrap_or(0);
            {
                let s = st.stats_mut(&key);
                s.ok += 1;
                s.consec_fail = 0;
                s.open_count = 0;
                s.last_ok = Some(iso_js(now));
                s.tok_total += tokens;
                s.w_tokens += tokens;
                s.lat_total_ms += receipt.latency_ms;
                s.lat_n += 1;
            }
            st.breaker_mut(&key, now).record_success(now);
            return;
        }
        match receipt.http {
            Some(429) => {
                // JS recordThrottle: alive, not broken. Consec
                // resets; the breaker is NOT fed a failure.
                // Each setCooldown call draws its own jitter.
                let throttle = jittered_ms(&mut st, THROTTLE_DEFAULT_MS);
                {
                    let s = st.stats_mut(&key);
                    s.fail += 1;
                    s.consec_fail = 0;
                    s.last_fail = Some(iso_js(now));
                    s.last_error = Some("429 rate limited".to_string());
                    s.throttle_until = now + throttle;
                }
                if self.abort_on_429_lanes.contains(&receipt.lane) {
                    let lane_throttle = jittered_ms(&mut st, THROTTLE_DEFAULT_MS);
                    let s = st.stats_mut(&receipt.lane);
                    s.fail += 1;
                    s.consec_fail = 0;
                    s.last_fail = Some(iso_js(now));
                    s.last_error = Some("429 rate limited (account)".to_string());
                    s.throttle_until = now + lane_throttle;
                }
                // Mirror the consec reset in the timing machine
                // (a no-op while it is open, by org-032's rules).
                st.breaker_mut(&key, now).record_success(now);
            }
            Some(s) if (401..=403).contains(&s) => {
                record_error(&mut st, &key, now, &format!("key dead {s}"), SigClass::Auth);
                if key != receipt.lane {
                    record_error(
                        &mut st,
                        &receipt.lane.clone(),
                        now,
                        &format!("key dead {s}"),
                        SigClass::Auth,
                    );
                }
                st.aborted_lanes.insert(receipt.lane.clone());
            }
            Some(404) => {
                record_error(&mut st, &key, now, "model 404", SigClass::NotFound);
            }
            Some(s) if (500..600).contains(&s) => {
                record_error(
                    &mut st,
                    &key,
                    now,
                    &format!("model 5xx: {s}"),
                    SigClass::Http(s),
                );
            }
            Some(s) if (200..300).contains(&s) => {
                // A 2xx the walk could not use (parse class).
                let msg = if receipt.lane == "gemini" {
                    "model error payload"
                } else {
                    "degraded: empty completion"
                };
                let sig = if receipt.lane == "gemini" {
                    SigClass::Unknown
                } else {
                    SigClass::Unknown
                };
                record_error(&mut st, &key, now, msg, sig);
            }
            Some(s) => {
                // Caller-caused 4xx: a fail on the books, never a
                // breaker event, consec untouched (the JS rule).
                let st_stats = st.stats_mut(&key);
                st_stats.fail += 1;
                st_stats.last_fail = Some(iso_js(now));
                st_stats.last_error = Some(format!("model 4xx: {s}"));
            }
            None => {
                // Transport / credential class.
                let msg = receipt.error.clone().unwrap_or_default();
                let sig = if msg.contains("timeout") {
                    SigClass::Timeout
                } else {
                    SigClass::Network
                };
                record_error(&mut st, &key, now, &msg, sig);
            }
        }
    }
}

/// The JS `recordError`: fail + consec bookkeeping, then the
/// org-032 timing machine is fed (jitter sampled ±25% of the
/// schedule step, as org-032's caller-input contract requires).
/// A trip is detected and recorded as an incident.
fn record_error(
    st: &mut crate::state::StateInner,
    key: &str,
    now: i64,
    msg: &str,
    sig: SigClass,
) {
    {
        let s = st.stats_mut(key);
        s.fail += 1;
        s.consec_fail += 1;
        s.last_fail = Some(iso_js(now));
        s.last_error = Some(msg.chars().take(300).collect());
    }
    let consec = st.stats.get(key).map(|s| s.consec_fail).unwrap_or(0);
    let open_count = st.stats.get(key).map(|s| s.open_count).unwrap_or(0);
    let was_open = st.in_cooldown(key, now);
    let base = BREAKER_SCHEDULE_MS[(open_count as usize).min(3)];
    let jitter = ((st.next_f64() * 2.0 - 1.0) * 0.25 * base as f64) as i64;
    st.breaker_mut(key, now).record_failure(now, jitter);
    let until = st.cooldown_until(key, now);
    if !was_open && until > now && consec >= 3 {
        // A trip: mirror openCount and file the incident.
        {
            let s = st.stats_mut(key);
            s.open_count += 1;
        }
        let backoff_sec = ((until - now) as f64 / 1000.0).round() as i64;
        st.incidents.push(Incident {
            ts: iso_js(now),
            lane: key.to_string(),
            sig: sig.as_str(),
            consec_fail: consec,
            backoff_sec,
        });
        if st.incidents.len() > crate::state::INCIDENTS_MAX {
            let excess = st.incidents.len() - crate::state::INCIDENTS_MAX;
            st.incidents.drain(0..excess);
        }
        st.dirty_incidents = true;
    }
}

/// The error half of the JS degraded-completion accounting: the
/// JS records a success for the attempt (org-035's receipt does
/// that here) and THEN a recordError for the empty completion.
/// The chat handler calls this when it rejects a degraded 2xx.
pub fn record_degraded(state: &Arc<RouterState>, lane: &str, model: &str, is_pool: bool) {
    let now = now_ms();
    let key = if is_pool {
        format!("{lane}::{model}")
    } else {
        lane.to_string()
    };
    let mut st = state.inner.lock().unwrap();
    record_error(
        &mut st,
        &key,
        now,
        "degraded: empty completion",
        SigClass::Unknown,
    );
}
