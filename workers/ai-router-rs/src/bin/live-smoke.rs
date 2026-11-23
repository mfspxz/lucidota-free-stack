//! Live smoke test for the ai-router Rust port: one real chat
//! request through the real org-026 transport to a KEYLESS lane
//! (Pollinations — no secret involved, nothing to leak). Proves
//! the native stack end to end: shell dispatch → config
//! generation → org-035 walk → HTTPS via the estate proxy.
//!
//! Usage: live-smoke
//! Prints status, the x-lane / x-model-served headers, and the
//! first bytes of the body. Exit 0 on any HTTP response (the
//! point is the pipeline, not the provider's mood); exit 1 on a
//! transport-level failure to produce a response at all.

use std::sync::Arc;

use ai_router_worker::transport::SharedTransport;
use ai_router_worker::{block_on, RouterApp};
use ref_edge_worker_shell::{MockEnv, ShellRequest};
use serde_json::json;

fn main() {
    let env = MockEnv::new().with_secret("ROUTER_KEY", "live-smoke-key");
    let env: Arc<dyn ref_edge_worker_shell::ShellEnv> = Arc::new(env);
    let app = RouterApp::new(SharedTransport(Arc::new(
        ref_https_transport::HostTransport,
    )));
    let req = ShellRequest::new("POST", "/v1/chat/completions")
        .with_header("authorization", "Bearer live-smoke-key")
        .with_header("x-keyless-only", "true")
        .with_header("x-lb", "priority")
        .with_json_body(&json!({
            "messages": [{"role": "user", "content": "Reply with exactly: smoke ok"}],
            "max_tokens": 32,
        }));
    let resp = block_on(app.handle(req, env, None));
    let lane = resp
        .headers
        .iter()
        .find(|(k, _)| k == "x-lane")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let served = resp
        .headers
        .iter()
        .find(|(k, _)| k == "x-model-served")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let body = String::from_utf8_lossy(&resp.body);
    println!("status: {}", resp.status);
    println!("x-lane: {lane}");
    println!("x-model-served: {served}");
    println!("body[:400]: {}", &body.chars().take(400).collect::<String>());
    if resp.status == 0 {
        std::process::exit(1);
    }
}
