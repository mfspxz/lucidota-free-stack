//! transport — the decorating transport every provider call
//! rides on, plus the deterministic stub the parity harness uses.
//!
//! `RouterTransport` wraps any org-026 `HttpsTransport` and adds
//! the two per-lane wire behaviors org-035's generic request
//! builder cannot express:
//! - **Gemini translation**: requests to the Gemini base are
//!   rewritten to the `generateContent` URL with the translated
//!   body (crate::gemini); 2xx responses with candidates are
//!   translated back to the OpenAI shape. Error payloads pass
//!   through untranslated (org-035's parser then fails the
//!   attempt over, as the JS does via `isErrorPayload`).
//! - **OpenRouter attribution headers**: the JS lane builder
//!   adds `HTTP-Referer` / `X-Title`; org-035 has no per-lane
//!   header field, so they are attached here, keyed by the
//!   lane's base URL.
//!
//! `SharedTransport` boxes a transport so the app's caller type
//! is uniform across native (ureq), harness (stub), and wasm
//! (host) builds.

use std::sync::Arc;

use ref_https_transport::{
    ChunkStream, HttpsRequest, HttpsResponse, HttpsTransport, StreamResponse,
    SyncStreamResponse, TransportError,
};
use ref_model_call_live::{
    AsyncHttpsTransport, AsyncStreamTransport, StreamTransport, TransportFuture,
};
use serde_json::Value;

use crate::gemini::{gemini_to_openai, is_error_payload, openai_to_gemini};
use crate::jsapi::now_ms;

pub const GEMINI_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const OPENROUTER_BASE: &str = "https://openrouter.ai/api/v1";

/// A transport shared by reference (the app's uniform seam).
#[derive(Clone)]
pub struct SharedTransport(pub Arc<dyn HttpsTransport + Send + Sync>);

impl HttpsTransport for SharedTransport {
    fn send(&self, req: &HttpsRequest) -> Result<HttpsResponse, TransportError> {
        self.0.send(req)
    }
}

/// The async twin of `SharedTransport`: boxes an
/// `AsyncHttpsTransport` so the app's async caller type is
/// uniform across hosts.  On wasm this wraps org-026's
/// `HostTransport` (whose async send is the host fetch — the
/// only send a Worker can perform); in the harness it wraps
/// the stub.
#[derive(Clone)]
pub struct AsyncSharedTransport(pub Arc<dyn AsyncHttpsTransport + Send + Sync>);

impl AsyncHttpsTransport for AsyncSharedTransport {
    fn send_async<'a>(
        &'a self,
        req: &'a HttpsRequest,
    ) -> TransportFuture<'a, Result<HttpsResponse, TransportError>> {
        self.0.send_async(req)
    }
}

/// The streaming twin of `SharedTransport`: boxes a
/// `StreamTransport` (org-035's sync streaming seam) so the
/// app's streaming caller type is uniform across hosts.
#[derive(Clone)]
pub struct SharedStreamTransport(pub Arc<dyn StreamTransport + Send + Sync>);

impl StreamTransport for SharedStreamTransport {
    fn send_stream(&self, req: &HttpsRequest) -> Result<SyncStreamResponse, TransportError> {
        self.0.send_stream(req)
    }
}

/// The streaming twin of `AsyncSharedTransport`: boxes an
/// `AsyncStreamTransport` (org-035's async streaming seam). On
/// wasm this wraps org-026's `HostTransport`, whose async
/// stream send is the host fetch's ReadableStream.
#[derive(Clone)]
pub struct AsyncSharedStreamTransport(pub Arc<dyn AsyncStreamTransport + Send + Sync>);

impl AsyncStreamTransport for AsyncSharedStreamTransport {
    fn send_stream_async<'a>(
        &'a self,
        req: &'a HttpsRequest,
    ) -> TransportFuture<'a, Result<StreamResponse, TransportError>> {
        self.0.send_stream_async(req)
    }
}

/// Random-ish suffix for translated Gemini response ids (the JS
/// uses Math.random; both are unpredictable, neither is a
/// contract).
fn id_suffix() -> String {
    let mut x = (now_ms() as u64) ^ 0x9e3779b97f4a7c15;
    let mut out = String::new();
    let alphabet: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    for _ in 0..12 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push(alphabet[(x % 36) as usize] as char);
    }
    out
}

pub struct RouterTransport<T> {
    pub inner: T,
}

impl<T> RouterTransport<T> {
    pub fn new(inner: T) -> Self {
        RouterTransport { inner }
    }
}

/// What the wire plan decided for a request: pass it through
/// untouched, or (Gemini) translate a 2xx response back.
enum WirePlan {
    Passthrough,
    Gemini { model: String },
}

/// The request-side decoration, shared by the sync and async
/// transports: Gemini requests are rewritten to the
/// `generateContent` shape; OpenRouter requests gain the
/// attribution headers; everything else passes through.
fn plan_wire(req: &HttpsRequest) -> (HttpsRequest, WirePlan) {
    // --- Gemini lane: rewrite request, translate response ---
    if req.url.starts_with(GEMINI_BASE) {
        let body: Value = req
            .body
            .as_ref()
            .and_then(|b| serde_json::from_slice(b).ok())
            .unwrap_or(Value::Null);
        let model = body
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        let translated = openai_to_gemini(&body);
        let mut greq = req.clone();
        greq.url = format!(
            "{GEMINI_BASE}/models/{}:generateContent",
            url_encode_component(&model)
        );
        greq.body = Some(serde_json::to_vec(&translated).unwrap_or_default());
        return (greq, WirePlan::Gemini { model });
    }
    // --- OpenRouter lane: attribution headers ---
    if req.url.starts_with(OPENROUTER_BASE) {
        let mut oreq = req.clone();
        if !oreq
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("HTTP-Referer"))
        {
            oreq.headers.push((
                "HTTP-Referer".to_string(),
                "https://cutecity.cc".to_string(),
            ));
            oreq.headers
                .push(("X-Title".to_string(), "CuteTentacleCloudCity".to_string()));
        }
        return (oreq, WirePlan::Passthrough);
    }
    (req.clone(), WirePlan::Passthrough)
}

/// The response-side decoration, shared by both transports:
/// a Gemini 2xx with candidates is translated back to the
/// OpenAI shape; error payloads and everything else pass
/// through untranslated (org-035's parser then fails the
/// attempt over, as the JS does via `isErrorPayload`).
fn finish_wire(plan: &WirePlan, resp: HttpsResponse) -> HttpsResponse {
    match plan {
        WirePlan::Gemini { model } => {
            if (200..300).contains(&resp.status) {
                let data: Value =
                    serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
                if !is_error_payload(&data) {
                    let out = gemini_to_openai(&data, model, &id_suffix(), now_ms() / 1000);
                    return HttpsResponse {
                        status: resp.status,
                        headers: resp.headers.clone(),
                        body: serde_json::to_vec(&out).unwrap_or_default(),
                        truncated: false,
                    };
                }
            }
            resp
        }
        WirePlan::Passthrough => resp,
    }
}

impl<T: HttpsTransport> HttpsTransport for RouterTransport<T> {
    fn send(&self, req: &HttpsRequest) -> Result<HttpsResponse, TransportError> {
        let (wire, plan) = plan_wire(req);
        let resp = self.inner.send(&wire)?;
        Ok(finish_wire(&plan, resp))
    }
}

/// The async twin of `RouterTransport`: the same wire plan
/// around an async inner transport.  This is the transport
/// the wasm host's caller is built over — org-035's
/// `chat_async` drives it, and the sends land in org-026's
/// async host fetch.
pub struct AsyncRouterTransport<T> {
    pub inner: T,
}

impl<T> AsyncRouterTransport<T> {
    pub fn new(inner: T) -> Self {
        AsyncRouterTransport { inner }
    }
}

impl<T: AsyncHttpsTransport> AsyncHttpsTransport for AsyncRouterTransport<T> {
    fn send_async<'a>(
        &'a self,
        req: &'a HttpsRequest,
    ) -> TransportFuture<'a, Result<HttpsResponse, TransportError>> {
        Box::pin(async move {
            let (wire, plan) = plan_wire(req);
            let resp = self.inner.send_async(&wire).await?;
            Ok(finish_wire(&plan, resp))
        })
    }
}

/// Streaming through the decorating transport.  There is no
/// response-side decoration for a stream: a passthrough lane's
/// chunks are the provider's own bytes, exactly as the JS
/// proxies them.  The Gemini lane never reaches here (the
/// router excludes it from streaming walks — its wire shape is
/// a translated whole body); if a caller wires it directly
/// anyway, the refusal is loud rather than a silently buffered
/// or mistranslated stream.
impl<T: StreamTransport> StreamTransport for RouterTransport<T> {
    fn send_stream(&self, req: &HttpsRequest) -> Result<SyncStreamResponse, TransportError> {
        let (wire, plan) = plan_wire(req);
        match plan {
            WirePlan::Gemini { .. } => Err(TransportError::Unsupported(
                "streaming is not served on the gemini lane (no SSE translation); \
                 streaming walks exclude it"
                    .to_string(),
            )),
            WirePlan::Passthrough => self.inner.send_stream(&wire),
        }
    }
}

/// The async twin of the streaming `RouterTransport`.
impl<T: AsyncStreamTransport> AsyncStreamTransport for AsyncRouterTransport<T> {
    fn send_stream_async<'a>(
        &'a self,
        req: &'a HttpsRequest,
    ) -> TransportFuture<'a, Result<StreamResponse, TransportError>> {
        Box::pin(async move {
            let (wire, plan) = plan_wire(req);
            match plan {
                WirePlan::Gemini { .. } => Err(TransportError::Unsupported(
                    "streaming is not served on the gemini lane (no SSE translation); \
                     streaming walks exclude it"
                        .to_string(),
                )),
                WirePlan::Passthrough => self.inner.send_stream_async(&wire).await,
            }
        })
    }
}

/// encodeURIComponent, for the model id in the Gemini URL path.
fn url_encode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~'
            | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------------
// The parity harness's stub transport: URL-substring rules with
// canned responses, mirroring the JS harness's mock fetch. Every
// call is recorded (URL + the request's model field + which auth
// header NAMES were attached — never values).
// ---------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct StubRule {
    pub url_substring: String,
    pub status: u16,
    pub body: Vec<u8>,
    pub headers: Vec<(String, String)>,
    pub transport_error: Option<String>,
    /// Streaming shape: the body delivered as these chunks, in
    /// order (empty = the whole `body` as one chunk).
    pub chunks: Vec<Vec<u8>>,
    /// Streaming shape: after this many chunks, the stream
    /// dies with a transport error (the upstream-abort case).
    pub abort_after: Option<usize>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct StubCall {
    pub url: String,
    pub model: Option<String>,
    pub auth_header: Option<String>,
    pub stream: Option<bool>,
}

pub struct StubTransport {
    pub rules: Vec<StubRule>,
    pub calls: std::sync::Mutex<Vec<StubCall>>,
}

impl StubTransport {
    pub fn new(rules: Vec<StubRule>) -> Self {
        StubTransport {
            rules,
            calls: std::sync::Mutex::new(vec![]),
        }
    }
}

impl StubTransport {
    /// Record the call (the battery asserts on it) and return
    /// the matching rule, if any.  Shared by the whole-body and
    /// streaming sends, so a streamed call is recorded exactly
    /// like a buffered one — including its `stream` flag.
    fn record(&self, req: &HttpsRequest) -> Option<StubRule> {
        let body: Value = req
            .body
            .as_ref()
            .and_then(|b| serde_json::from_slice(b).ok())
            .unwrap_or(Value::Null);
        let auth_header = if req
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        {
            Some("authorization".to_string())
        } else if req
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-goog-api-key"))
        {
            Some("x-goog-api-key".to_string())
        } else {
            None
        };
        self.calls.lock().unwrap().push(StubCall {
            url: req.url.clone(),
            model: body
                .get("model")
                .and_then(|m| m.as_str())
                .map(|s| s.to_string()),
            auth_header,
            stream: body.get("stream").and_then(|s| s.as_bool()),
        });
        self.rules
            .iter()
            .find(|r| req.url.contains(&r.url_substring))
            .cloned()
    }

    fn no_rule_response(url: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
        (
            599,
            vec![("content-type".to_string(), "application/json".to_string())],
            serde_json::to_vec(&serde_json::json!({
                "error": {"message": format!("no stub rule for {url}")}
            }))
            .unwrap_or_default(),
        )
    }
}

impl HttpsTransport for StubTransport {
    fn send(&self, req: &HttpsRequest) -> Result<HttpsResponse, TransportError> {
        match self.record(req) {
            None => {
                let (status, headers, body) = StubTransport::no_rule_response(&req.url);
                Ok(HttpsResponse {
                    status,
                    headers,
                    body,
                    truncated: false,
                })
            }
            Some(r) => {
                if let Some(e) = &r.transport_error {
                    return Err(TransportError::Network(e.clone()));
                }
                Ok(HttpsResponse {
                    status: r.status,
                    headers: r.headers.clone(),
                    body: r.body.clone(),
                    truncated: false,
                })
            }
        }
    }
}

/// The chunk sequence a rule's stream yields: its declared
/// chunks (or the whole body as one chunk), with the abort
/// error appended after `abort_after` chunks when set.
fn stub_chunks(rule: &StubRule) -> Vec<Result<Vec<u8>, TransportError>> {
    let mut pieces: Vec<Result<Vec<u8>, TransportError>> = if !rule.chunks.is_empty() {
        rule.chunks.iter().cloned().map(Ok).collect()
    } else if !rule.body.is_empty() {
        vec![Ok(rule.body.clone())]
    } else {
        vec![]
    };
    if let Some(n) = rule.abort_after {
        pieces.truncate(n.min(pieces.len()));
        pieces.push(Err(TransportError::Network(
            "stub stream aborted".to_string(),
        )));
    }
    pieces
}

impl StreamTransport for StubTransport {
    fn send_stream(&self, req: &HttpsRequest) -> Result<SyncStreamResponse, TransportError> {
        match self.record(req) {
            None => {
                let (status, headers, body) = StubTransport::no_rule_response(&req.url);
                Ok(SyncStreamResponse {
                    status,
                    headers,
                    chunks: Box::new(std::iter::once(Ok(body))),
                })
            }
            Some(r) => {
                if let Some(e) = &r.transport_error {
                    return Err(TransportError::Network(e.clone()));
                }
                Ok(SyncStreamResponse {
                    status: r.status,
                    headers: r.headers.clone(),
                    chunks: Box::new(stub_chunks(&r).into_iter()),
                })
            }
        }
    }
}

struct StubChunkStream {
    items: std::collections::VecDeque<Result<Vec<u8>, TransportError>>,
}

impl futures_core::Stream for StubChunkStream {
    type Item = Result<Vec<u8>, TransportError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.items.pop_front())
    }
}

/// The stub through the async streaming seam: the identical
/// script and recording as the sync stream.
impl AsyncStreamTransport for StubTransport {
    fn send_stream_async<'a>(
        &'a self,
        req: &'a HttpsRequest,
    ) -> TransportFuture<'a, Result<StreamResponse, TransportError>> {
        Box::pin(async move {
            let resp = self.send_stream(req)?;
            let items: Vec<Result<Vec<u8>, TransportError>> = resp.chunks.collect();
            Ok(StreamResponse {
                status: resp.status,
                headers: resp.headers,
                chunks: Box::pin(StubChunkStream {
                    items: items.into(),
                }) as ChunkStream,
            })
        })
    }
}

/// The stub through the async seam: the identical script and
/// the identical call recording, so the parity battery can
/// drive the async walk against the same scenarios and diff
/// it against the same JS results.
impl AsyncHttpsTransport for StubTransport {
    fn send_async<'a>(
        &'a self,
        req: &'a HttpsRequest,
    ) -> TransportFuture<'a, Result<HttpsResponse, TransportError>> {
        Box::pin(async move { self.send(req) })
    }
}
