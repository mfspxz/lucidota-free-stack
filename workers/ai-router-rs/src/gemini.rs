//! gemini — the one non-OpenAI-compatible lane's translation,
//! ported from the JS `openaiToGemini` / `geminiToOpenAI` /
//! `msgText` functions. The translation lives in a transport
//! wrapper (the APPLICATION.md prescription: a translating
//! transport in front of org-035), so org-035 sees an ordinary
//! OpenAI-shaped exchange.
//!
//! Two JS behaviors cannot be byte-identical by construction
//! and are not faked: the response `id` is
//! `"chatcmpl-" + Math.random()` in the JS (random per call —
//! the port uses its own random suffix; neither is predictable)
//! and `created` is the wall clock. Everything else — message
//! mapping, generationConfig mapping, finish-reason mapping,
//! usage mapping — is a line-for-line port.

use serde_json::{json, Map, Value};

/// The JS `msgText`: string content as-is; array content joins
/// the `text` of parts that are text-shaped (type "text" OR any
/// part carrying a string `text`); anything else stringifies.
pub fn msg_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| {
                p.get("type").and_then(|t| t.as_str()) == Some("text")
                    || p.get("text").map(|t| t.is_string()).unwrap_or(false)
            })
            .map(|p| {
                p.get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join(""),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The JS `openaiToGemini`: system messages fold into
/// `systemInstruction`; assistant → `model`, everything else →
/// `user`; temperature / max_tokens / top_p / stop map into
/// `generationConfig` (only the fields present).
pub fn openai_to_gemini(body: &Value) -> Value {
    let mut contents: Vec<Value> = vec![];
    let mut system_text: Option<String> = None;
    if let Some(messages) = body.get("messages").and_then(|m| m.as_array()) {
        for m in messages {
            let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("");
            let text = msg_text(m.get("content").unwrap_or(&Value::Null));
            if role == "system" {
                system_text = Some(match system_text {
                    Some(prev) => format!("{prev}\n{text}"),
                    None => text,
                });
                continue;
            }
            contents.push(json!({
                "role": if role == "assistant" { "model" } else { "user" },
                "parts": [{ "text": text }],
            }));
        }
    }
    let mut generation_config = Map::new();
    if let Some(t) = body.get("temperature") {
        generation_config.insert("temperature".to_string(), t.clone());
    }
    if let Some(t) = body.get("max_tokens") {
        generation_config.insert("maxOutputTokens".to_string(), t.clone());
    }
    if let Some(t) = body.get("top_p") {
        generation_config.insert("topP".to_string(), t.clone());
    }
    if let Some(stop) = body.get("stop") {
        let seqs = match stop {
            Value::Array(_) => stop.clone(),
            other => json!([other]),
        };
        generation_config.insert("stopSequences".to_string(), seqs);
    }
    let mut out = Map::new();
    out.insert("contents".to_string(), Value::Array(contents));
    if let Some(sys) = system_text {
        out.insert(
            "systemInstruction".to_string(),
            json!({ "parts": [{ "text": sys }] }),
        );
    }
    if !generation_config.is_empty() {
        out.insert(
            "generationConfig".to_string(),
            Value::Object(generation_config),
        );
    }
    Value::Object(out)
}

/// The JS `geminiToOpenAI`. `id_suffix` stands in for the JS
/// `Math.random().toString(36).slice(2)`; `created_unix_s` for
/// its `Date.now()/1000` — both supplied by the caller so the
/// function stays a pure port.
pub fn gemini_to_openai(g: &Value, model: &str, id_suffix: &str, created_unix_s: i64) -> Value {
    let cand = g
        .get("candidates")
        .and_then(|c| c.get(0))
        .cloned()
        .unwrap_or(Value::Null);
    let text: String = cand
        .get("content")
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
        .map(|parts| {
            parts
                .iter()
                .map(|p| p.get("text").and_then(|t| t.as_str()).unwrap_or(""))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    let finish = match cand.get("finishReason").and_then(|f| f.as_str()) {
        Some("STOP") => "stop",
        Some("MAX_TOKENS") => "length",
        Some("SAFETY") | Some("RECITATION") => "content_filter",
        _ => "stop",
    };
    let u = g.get("usageMetadata").cloned().unwrap_or(Value::Null);
    let count = |k: &str| u.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
    json!({
        "id": format!("chatcmpl-{id_suffix}"),
        "object": "chat.completion",
        "created": created_unix_s,
        "model": model,
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": text },
            "finish_reason": finish,
        }],
        "usage": {
            "prompt_tokens": count("promptTokenCount"),
            "completion_tokens": count("candidatesTokenCount"),
            "total_tokens": count("totalTokenCount"),
        },
    })
}

/// True when a Gemini response body is an error payload (the JS
/// lane's `isErrorPayload`). Such bodies pass through the
/// translating transport untranslated on a 2xx, where org-035's
/// completion parser rejects them (no `choices[0].message`) and
/// the walk fails over — the same outcome the JS reaches via its
/// explicit check, by a different mechanism (named in the
/// report).
pub fn is_error_payload(data: &Value) -> bool {
    data.get("error").map(|e| !e.is_null()).unwrap_or(false)
}
