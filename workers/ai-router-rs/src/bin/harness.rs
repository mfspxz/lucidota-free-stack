//! Parity harness for the ai-router Rust port.
//!
//! Drives `RouterApp` through the same scenario files the JS
//! side consumes (`battery/scenarios.json`), with the stub
//! transport standing in for provider HTTP, and prints one JSON
//! result per scenario between RESULT_BEGIN / RESULT_END
//! markers for the battery driver to diff against the JS run.
//!
//! Usage: harness <scenarios.json> [scenario-name]
//! With no name, every scenario runs (fresh app per scenario).

use std::sync::Arc;

use ai_router_worker::transport::{
    AsyncSharedStreamTransport, AsyncSharedTransport, SharedStreamTransport, SharedTransport,
    StubRule, StubTransport,
};
use ai_router_worker::{block_on, MemoryKv, RouterApp};
use ref_edge_worker_shell::{MockEnv, ShellRequest};
use serde_json::{json, Value};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).expect("usage: harness <scenarios.json> [name]");
    let only = args.get(2);
    let text = std::fs::read_to_string(path).expect("read scenarios file");
    let scenarios: Vec<Value> = serde_json::from_str(&text).expect("parse scenarios");
    for sc in &scenarios {
        let name = sc.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        if let Some(o) = only {
            if o != name {
                continue;
            }
        }
        let result = run_scenario(sc);
        println!("RESULT_BEGIN {name}");
        println!(
            "{}",
            serde_json::to_string(&result).expect("serialize result")
        );
        println!("RESULT_END {name}");
    }
}

fn expand_placeholders(v: &Value) -> Value {
    match v {
        Value::String(s) => {
            if s == "@BIG@" {
                return Value::String("x".repeat(1_048_577));
            }
            if let Some(n) = s
                .strip_prefix("@LONG")
                .and_then(|t| t.strip_suffix('@'))
                .and_then(|n| n.parse::<usize>().ok())
            {
                return Value::String("x".repeat(n));
            }
            v.clone()
        }
        Value::Array(a) => Value::Array(a.iter().map(expand_placeholders).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), expand_placeholders(x)))
                .collect(),
        ),
        _ => v.clone(),
    }
}

fn run_scenario(sc: &Value) -> Value {
    // Env: everything goes in as secrets (snapshot_env reads
    // secret-then-var; the JS harness passes one flat env object).
    let mut env = MockEnv::new();
    if let Some(obj) = sc.get("env").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                env = env.with_secret(k.clone(), s.to_string());
            }
        }
    }
    let env: Arc<dyn ref_edge_worker_shell::ShellEnv> = Arc::new(env);

    // Stub transport from the scenario's rules.
    let mut rules = vec![];
    if let Some(arr) = sc.get("stubs").and_then(|v| v.as_array()) {
        for r in arr {
            let body = match r.get("body") {
                Some(Value::String(s)) => s.clone().into_bytes(),
                Some(v) => serde_json::to_vec(v).unwrap_or_default(),
                None => vec![],
            };
            let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
            if let Some(h) = r.get("headers").and_then(|v| v.as_object()) {
                for (k, v) in h {
                    if let Some(s) = v.as_str() {
                        headers.push((k.to_ascii_lowercase(), s.to_string()));
                    }
                }
            }
            rules.push(StubRule {
                url_substring: r
                    .get("match")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                status: r.get("status").and_then(|v| v.as_u64()).unwrap_or(200) as u16,
                body,
                headers,
                transport_error: r
                    .get("error")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                chunks: match r.get("chunks") {
                    Some(Value::Array(arr)) => arr
                        .iter()
                        .filter_map(|c| c.as_str().map(|s| s.as_bytes().to_vec()))
                        .collect(),
                    _ => vec![],
                },
                abort_after: r
                    .get("abortAfter")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
            });
        }
    }
    let stub = Arc::new(StubTransport::new(rules));
    // The stub is attached through the sync streaming seam in
    // both modes, so `stream: true` scenarios run everywhere.
    let app = RouterApp::new(SharedTransport(stub.clone()))
        .with_stream_transport(SharedStreamTransport(stub.clone()));
    // HARNESS_ASYNC=1: attach the stub through the async seams
    // too, so the battery can drive the async walks
    // (`chat_async` / `chat_stream_async`) against the same
    // scenarios and diff them against the same JS results.
    let app = if std::env::var("HARNESS_ASYNC").is_ok_and(|v| v == "1") {
        app.with_async_transport(AsyncSharedTransport(stub.clone()))
            .with_async_stream_transport(AsyncSharedStreamTransport(stub.clone()))
    } else {
        app
    };

    // KV: bound only when the scenario asks for it (`kv: true`
    // starts empty; `kv: { "lanes": "...", "shared:v1": "..." }`
    // seeds raw values).
    let mut mem_handle: Option<Arc<MemoryKv>> = None;
    let kv: Option<Arc<dyn ai_router_worker::KvLike>> = match sc.get("kv") {
        Some(Value::Bool(false)) | None => None,
        Some(kv_spec) => {
            let mem = Arc::new(MemoryKv::default());
            if let Some(obj) = kv_spec.as_object() {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        mem.map.lock().unwrap().insert(k.clone(), s.to_string());
                    }
                }
            }
            mem_handle = Some(mem.clone());
            Some(mem)
        }
    };

    let mut steps_out = vec![];
    if let Some(steps) = sc.get("steps").and_then(|v| v.as_array()) {
        for step in steps {
            let method = step.get("method").and_then(|v| v.as_str()).unwrap_or("GET");
            let path = step.get("path").and_then(|v| v.as_str()).unwrap_or("/");
            let mut req = ShellRequest::new(method, path);
            if let Some(h) = step.get("headers").and_then(|v| v.as_object()) {
                for (k, v) in h {
                    if let Some(s) = v.as_str() {
                        req = req.with_header(k, s.to_string());
                    }
                }
            }
            match step.get("body") {
                Some(v) => {
                    let v = expand_placeholders(v);
                    match &v {
                        Value::String(s) => {
                            req = req.with_body(s.clone().into_bytes());
                        }
                        other => {
                            req = req
                                .with_body(serde_json::to_vec(other).unwrap_or_default());
                        }
                    }
                }
                None => {}
            }
            let calls_before = stub.calls.lock().unwrap().len();
            let mut resp = block_on(app.handle(req, env.clone(), kv.clone()));
            // A streaming response's body is its stream: drain
            // it into the reported bytes so the battery diffs
            // the full SSE body (sentinel included) exactly as
            // a client would read it. A stream item error at
            // this layer would mean the sentinel discipline
            // leaked — it is rendered visibly, never hidden.
            let body_bytes: Vec<u8> = if let Some(stream) = resp.stream.take() {
                let mut stream = stream.into_inner();
                let mut out = resp.body.clone();
                block_on(async move {
                    while let Some(item) =
                        std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
                    {
                        match item {
                            Ok(bytes) => out.extend_from_slice(&bytes),
                            Err(e) => out
                                .extend_from_slice(format!("<<stream-error:{e}>>").as_bytes()),
                        }
                    }
                    out
                })
            } else {
                resp.body.clone()
            };
            let calls: Vec<Value> = {
                let all = stub.calls.lock().unwrap();
                all[calls_before..]
                    .iter()
                    .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
                    .collect()
            };
            let headers: Vec<Value> = resp
                .headers
                .iter()
                .filter(|(k, _)| {
                    k == "content-type" || k == "retry-after" || k.starts_with("x-")
                })
                .map(|(k, v)| json!([k, v]))
                .collect();
            steps_out.push(json!({
                "status": resp.status,
                "headers": headers,
                "body": String::from_utf8_lossy(&body_bytes).into_owned(),
                "calls": calls,
            }));
        }
    }

    // Final KV state (registry + shared doc) for scenarios that
    // assert on what was written.
    let kv_dump = match &mem_handle {
        Some(mem) => {
            let map = mem.map.lock().unwrap();
            let mut obj = serde_json::Map::new();
            for (k2, v) in map.iter() {
                obj.insert(k2.clone(), Value::String(v.clone()));
            }
            Value::Object(obj)
        }
        None => Value::Null,
    };

    json!({ "steps": steps_out, "kv": kv_dump })
}
