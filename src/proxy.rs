use std::collections::HashMap;
use std::env;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures_util::TryStreamExt;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use thiserror::Error;
use tokio::net::TcpListener;

use crate::adapter::{TranslateRequest, Translator};
use crate::protect::{FallbackReason, translate_preserving_literals};

pub const DEFAULT_PROXY_HOST: &str = "127.0.0.1";
pub const DEFAULT_PROXY_PORT: u16 = 41973;
pub const DEFAULT_UPSTREAM_URL: &str = "https://api.anthropic.com";

pub const PROXY_HOST_ENV: &str = "LAAM_PROXY_HOST";
pub const PROXY_PORT_ENV: &str = "LAAM_PROXY_PORT";
pub const UPSTREAM_URL_ENV: &str = "LAAM_UPSTREAM_URL";

const HEALTH_PATH: &str = "/_laam/health";
const MAX_CACHE_ENTRIES: usize = 2048;

type ProxyBody = BoxBody<Bytes, io::Error>;

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub host: String,
    pub port: u16,
    pub upstream_url: String,
    pub source: Option<String>,
    pub target: String,
}

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("invalid {name}: {detail}")]
    InvalidConfig { name: &'static str, detail: String },

    #[error("failed to bind proxy listener on {addr}: {source}")]
    Bind { addr: String, source: io::Error },
}

impl ProxyConfig {
    pub fn resolve(
        host: Option<String>,
        port: Option<u16>,
        upstream_url: Option<String>,
        source: Option<String>,
        target: String,
    ) -> Result<Self, ProxyError> {
        let host = host
            .or_else(|| non_empty_env(PROXY_HOST_ENV))
            .unwrap_or_else(|| DEFAULT_PROXY_HOST.to_string());

        let port = match port {
            Some(p) => p,
            None => match non_empty_env(PROXY_PORT_ENV) {
                Some(raw) => raw
                    .parse::<u16>()
                    .map_err(|err| ProxyError::InvalidConfig {
                        name: PROXY_PORT_ENV,
                        detail: format!("expected u16 port, got `{raw}` ({err})"),
                    })?,
                None => DEFAULT_PROXY_PORT,
            },
        };

        let upstream_raw = upstream_url
            .or_else(|| non_empty_env(UPSTREAM_URL_ENV))
            .unwrap_or_else(|| DEFAULT_UPSTREAM_URL.to_string());
        let upstream_url = upstream_raw.trim_end_matches('/').to_string();
        if !upstream_url.starts_with("http://") && !upstream_url.starts_with("https://") {
            return Err(ProxyError::InvalidConfig {
                name: UPSTREAM_URL_ENV,
                detail: format!("must start with http:// or https://, got `{upstream_url}`"),
            });
        }

        Ok(Self {
            host,
            port,
            upstream_url,
            source,
            target,
        })
    }

    pub fn bind_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

struct ProxyState {
    client: reqwest::Client,
    translator: Arc<dyn Translator>,
    upstream_url: String,
    source: Option<String>,
    target: String,
    // ponytail: bounded HashMap cleared at MAX_CACHE_ENTRIES avoids an LRU dep;
    // keeps prior user turns byte-identical for upstream prompt caching without re-calling MT.
    cache: Mutex<HashMap<String, String>>,
}

impl ProxyState {
    fn new(config: &ProxyConfig, translator: Arc<dyn Translator>) -> Self {
        Self {
            client: reqwest::Client::new(),
            translator,
            upstream_url: config.upstream_url.clone(),
            source: config.source.clone(),
            target: config.target.clone(),
            cache: Mutex::new(HashMap::new()),
        }
    }

    async fn translate_user_text(&self, text: &str) -> Option<String> {
        if let Some(raw) = strip_bypass_prefix(text) {
            return Some(raw.to_string());
        }

        if is_harness_metadata(text) {
            return None;
        }

        if let Ok(guard) = self.cache.lock()
            && let Some(cached) = guard.get(text)
        {
            return (cached != text).then(|| cached.clone());
        }

        let req = TranslateRequest::new(text, self.source.clone(), &self.target);
        let outcome = translate_preserving_literals(self.translator.as_ref(), &req).await;

        if let Some(reason) = outcome.fallback {
            let detail = match reason {
                FallbackReason::Adapter(msg) => msg,
                FallbackReason::Validation(err) => err.to_string(),
            };
            eprintln!("laam proxy warning: {detail}; forwarding original text");
            return None;
        }

        if let Ok(mut guard) = self.cache.lock() {
            if guard.len() >= MAX_CACHE_ENTRIES {
                guard.clear();
            }
            guard.insert(text.to_string(), outcome.text.clone());
        }

        (outcome.text != text).then_some(outcome.text)
    }
}

/// Binds the proxy listener and returns its actual local address alongside the server state.
async fn bind_proxy(
    config: ProxyConfig,
    translator: Arc<dyn Translator>,
) -> Result<(SocketAddr, TcpListener, Arc<ProxyState>), ProxyError> {
    let bind_str = config.bind_addr();
    let listener = TcpListener::bind(&bind_str)
        .await
        .map_err(|source| ProxyError::Bind {
            addr: bind_str,
            source,
        })?;
    let local_addr = listener.local_addr().map_err(|source| ProxyError::Bind {
        addr: config.bind_addr(),
        source,
    })?;
    let state = Arc::new(ProxyState::new(&config, translator));
    Ok((local_addr, listener, state))
}

/// Runs the local HTTP proxy until Ctrl-C shutdown.
pub async fn serve(config: ProxyConfig, translator: Arc<dyn Translator>) -> Result<(), ProxyError> {
    let (local_addr, listener, state) = bind_proxy(config, translator).await?;
    eprintln!(
        "laam proxy listening on http://{local_addr} -> {}",
        state.upstream_url
    );

    serve_until(listener, state, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await;
    Ok(())
}

async fn serve_until<F>(listener: TcpListener, state: Arc<ProxyState>, shutdown: F)
where
    F: std::future::Future<Output = ()>,
{
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(conn) => conn,
                    Err(err) => {
                        eprintln!("laam proxy accept error: {err}");
                        continue;
                    }
                };
                let io = TokioIo::new(stream);
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let svc = service_fn(move |req| handle_request(req, Arc::clone(&state)));
                    if let Err(err) = http1::Builder::new().serve_connection(io, svc).await {
                        eprintln!("laam proxy connection error: {err}");
                    }
                });
            }
        }
    }
}

async fn handle_request(
    req: Request<Incoming>,
    state: Arc<ProxyState>,
) -> Result<Response<ProxyBody>, hyper::Error> {
    let method = req.method().clone();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();

    if method == Method::GET && path_and_query == HEALTH_PATH {
        let payload = serde_json::json!({
            "status": "ok",
            "upstream": state.upstream_url,
        })
        .to_string();
        return Ok(json_response(StatusCode::OK, payload));
    }

    let headers = req.headers().clone();
    let is_json = headers
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));

    let raw_body = req.into_body().collect().await?.to_bytes();

    let forward_body = if method == Method::POST && is_json && !raw_body.is_empty() {
        rewrite_llm_request_body(&raw_body, &state).await
    } else {
        raw_body
    };

    let target_url = format!("{}{}", state.upstream_url, path_and_query);
    let reqwest_method =
        reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::POST);

    let mut upstream_req = state.client.request(reqwest_method, &target_url);
    for (name, value) in &headers {
        if should_strip_request_header(name.as_str()) {
            continue;
        }
        upstream_req = upstream_req.header(name.as_str(), value.as_bytes());
    }
    if !forward_body.is_empty() {
        upstream_req = upstream_req.body(forward_body);
    }

    let upstream_res = match upstream_req.send().await {
        Ok(res) => res,
        Err(err) => {
            let payload = serde_json::json!({
                "error": format!("upstream request failed: {err}")
            })
            .to_string();
            return Ok(json_response(StatusCode::BAD_GATEWAY, payload));
        }
    };

    let status = StatusCode::from_u16(upstream_res.status().as_u16())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = Response::builder().status(status);
    for (name, value) in upstream_res.headers() {
        if should_strip_response_header(name.as_str()) {
            continue;
        }
        if let (Ok(hname), Ok(hval)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            builder = builder.header(hname, hval);
        }
    }

    let stream = upstream_res
        .bytes_stream()
        .map_ok(Frame::data)
        .map_err(io::Error::other);
    let body = BodyExt::boxed(StreamBody::new(stream));

    Ok(builder
        .body(body)
        .unwrap_or_else(|_| json_response(StatusCode::INTERNAL_SERVER_ERROR, "{}".to_string())))
}

fn json_response(status: StatusCode, body: String) -> Response<ProxyBody> {
    let body = Full::new(Bytes::from(body))
        .map_err(|never| match never {})
        .boxed();
    Response::builder()
        .status(status)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(body)
        .expect("static response builder")
}

fn should_strip_request_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "content-length"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn should_strip_response_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn strip_bypass_prefix(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    let head = trimmed.as_bytes().get(..5)?;
    if head.eq_ignore_ascii_case(b"/raw ") || head.eq_ignore_ascii_case(b"!raw ") {
        Some(&trimmed[5..])
    } else {
        None
    }
}

fn is_harness_metadata(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<system-reminder>")
        || trimmed.starts_with("<command-message>")
        || trimmed.starts_with("<local-command-")
}

/// Rewrites user prompt text fields in Anthropic Messages, OpenAI Chat, and OpenAI Responses JSON.
/// Fails open by returning `raw` untouched on invalid JSON or serialization errors.
async fn rewrite_llm_request_body(raw: &Bytes, state: &ProxyState) -> Bytes {
    let Ok(mut root) = serde_json::from_slice::<Value>(raw) else {
        return raw.clone();
    };
    let Some(obj) = root.as_object_mut() else {
        return raw.clone();
    };

    let mut changed = false;

    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages {
            if rewrite_message_item(msg, state, false).await {
                changed = true;
            }
        }
    }

    if let Some(input) = obj.get_mut("input") {
        match input {
            Value::String(s) => {
                if let Some(replaced) = state.translate_user_text(s).await {
                    *s = replaced;
                    changed = true;
                }
            }
            Value::Array(items) => {
                for item in items {
                    if rewrite_message_item(item, state, true).await {
                        changed = true;
                    }
                }
            }
            _ => {}
        }
    }

    if !changed {
        return raw.clone();
    }

    serde_json::to_vec(&root)
        .map(Bytes::from)
        .unwrap_or_else(|_| raw.clone())
}

async fn rewrite_message_item(
    item: &mut Value,
    state: &ProxyState,
    allow_missing_role: bool,
) -> bool {
    let Some(obj) = item.as_object_mut() else {
        return false;
    };

    let is_user = match obj.get("role").and_then(Value::as_str) {
        Some("user") => true,
        Some(_) => false,
        None => allow_missing_role,
    };
    if !is_user {
        return false;
    }

    let Some(content) = obj.get_mut("content") else {
        return false;
    };

    match content {
        Value::String(s) => {
            if let Some(replaced) = state.translate_user_text(s).await {
                *s = replaced;
                return true;
            }
            false
        }
        Value::Array(blocks) => {
            let mut changed = false;
            for block in blocks {
                let Some(bobj) = block.as_object_mut() else {
                    continue;
                };
                let is_text = bobj
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| matches!(t, "text" | "input_text"));
                if !is_text {
                    continue;
                }
                if let Some(Value::String(text)) = bobj.get_mut("text")
                    && let Some(replaced) = state.translate_user_text(text).await
                {
                    *text = replaced;
                    changed = true;
                }
            }
            changed
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{AdapterError, TranslateResponse};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;

    struct CountingTranslator {
        calls: AtomicUsize,
    }

    impl CountingTranslator {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl Translator for CountingTranslator {
        fn name(&self) -> &'static str {
            "counting-stub"
        }

        async fn translate(
            &self,
            req: &TranslateRequest,
        ) -> Result<TranslateResponse, AdapterError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let translated = req
                .text
                .replace("ช่วยแก้บั๊กใน", "Fix bug in")
                .replace("เช็กไฟล์", "Check file");
            Ok(TranslateResponse {
                translated_text: translated,
                detected_source_language: Some("th".to_string()),
            })
        }
    }

    fn test_state(translator: Arc<dyn Translator>) -> ProxyState {
        let cfg = ProxyConfig {
            host: DEFAULT_PROXY_HOST.to_string(),
            port: 0,
            upstream_url: DEFAULT_UPSTREAM_URL.to_string(),
            source: Some("th".to_string()),
            target: "en".to_string(),
        };
        ProxyState::new(&cfg, translator)
    }

    #[tokio::test]
    async fn rewrites_anthropic_messages_caches_history_and_skips_non_user_blocks() {
        let translator = Arc::new(CountingTranslator::new());
        let state = test_state(translator.clone());

        let req_body = serde_json::json!({
            "model": "claude-sonnet-4",
            "messages": [
                { "role": "user", "content": "ช่วยแก้บั๊กใน src/main.rs" },
                { "role": "assistant", "content": "ช่วยแก้บั๊กใน src/main.rs" },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "<system-reminder>ช่วยคงไว้</system-reminder>" },
                        { "type": "tool_result", "content": "ช่วยคงไว้" },
                        { "type": "text", "text": "/raw ช่วยคงไว้ตรงๆ" },
                        { "type": "text", "text": "เช็กไฟล์ Cargo.toml" }
                    ]
                }
            ]
        });

        let raw = Bytes::from(serde_json::to_vec(&req_body).unwrap());
        let rewritten = rewrite_llm_request_body(&raw, &state).await;
        let parsed: Value = serde_json::from_slice(&rewritten).unwrap();

        assert_eq!(parsed["messages"][0]["content"], "Fix bug in src/main.rs");
        assert_eq!(parsed["messages"][1]["content"], "ช่วยแก้บั๊กใน src/main.rs");
        assert_eq!(
            parsed["messages"][2]["content"][0]["text"],
            "<system-reminder>ช่วยคงไว้</system-reminder>"
        );
        assert_eq!(parsed["messages"][2]["content"][1]["content"], "ช่วยคงไว้");
        assert_eq!(parsed["messages"][2]["content"][2]["text"], "ช่วยคงไว้ตรงๆ");
        assert_eq!(
            parsed["messages"][2]["content"][3]["text"],
            "Check file Cargo.toml"
        );
        assert_eq!(translator.calls.load(Ordering::SeqCst), 2);

        // Second turn repeating the same history hits in-memory cache with 0 extra MT calls.
        let _ = rewrite_llm_request_body(&raw, &state).await;
        assert_eq!(translator.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn rewrites_openai_responses_input_string_and_array() {
        let translator = Arc::new(CountingTranslator::new());
        let state = test_state(translator);

        let body_str = serde_json::json!({
            "model": "gpt-5",
            "input": "ช่วยแก้บั๊กใน src/proxy.rs"
        });
        let out = rewrite_llm_request_body(&Bytes::from(body_str.to_string()), &state).await;
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["input"], "Fix bug in src/proxy.rs");

        let body_arr = serde_json::json!({
            "model": "gpt-5",
            "input": [
                {
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "เช็กไฟล์ .env.example" }]
                }
            ]
        });
        let out2 = rewrite_llm_request_body(&Bytes::from(body_arr.to_string()), &state).await;
        let parsed2: Value = serde_json::from_slice(&out2).unwrap();
        assert_eq!(
            parsed2["input"][0]["content"][0]["text"],
            "Check file .env.example"
        );
    }

    #[tokio::test]
    async fn proxy_end_to_end_translates_request_and_streams_sse_response() {
        // Mock upstream LLM server returning an SSE stream and capturing the received body.
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_clone = Arc::clone(&captured);

        let (up_tx, up_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let mut up_rx = up_rx;
            tokio::select! {
                _ = &mut up_rx => {},
                Ok((stream, _)) = upstream_listener.accept() => {
                    let io = TokioIo::new(stream);
                    let captured_clone = Arc::clone(&captured_clone);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let captured_clone = Arc::clone(&captured_clone);
                        async move {
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            *captured_clone.lock().unwrap() =
                                String::from_utf8_lossy(&bytes).into_owned();
                            let sse = "event: message_start\ndata: {\"ok\":true}\n\n";
                            let body = Full::new(Bytes::from(sse))
                                .map_err(|never| match never {})
                                .boxed();
                            Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(body)
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                }
            }
        });

        let cfg = ProxyConfig {
            host: DEFAULT_PROXY_HOST.to_string(),
            port: 0,
            upstream_url: format!("http://{upstream_addr}"),
            source: Some("th".to_string()),
            target: "en".to_string(),
        };
        let translator = Arc::new(CountingTranslator::new());
        let (proxy_addr, listener, state) = bind_proxy(cfg, translator).await.unwrap();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            serve_until(listener, state, async {
                let _ = stop_rx.await;
            })
            .await;
        });

        let client = reqwest::Client::new();

        // 1. Health check
        let health = client
            .get(format!("http://{proxy_addr}{HEALTH_PATH}"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::OK);

        // 2. Proxied Anthropic message
        let resp = client
            .post(format!("http://{proxy_addr}/v1/messages"))
            .header("x-api-key", "sk-test")
            .json(&serde_json::json!({
                "model": "claude-sonnet-4",
                "messages": [{ "role": "user", "content": "ช่วยแก้บั๊กใน src/main.rs" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
        let text = resp.text().await.unwrap();
        assert!(text.contains("event: message_start"));

        let upstream_seen: Value = serde_json::from_str(&captured.lock().unwrap()).unwrap();
        assert_eq!(
            upstream_seen["messages"][0]["content"],
            "Fix bug in src/main.rs"
        );

        let _ = stop_tx.send(());
        let _ = up_tx.send(());
    }
}
