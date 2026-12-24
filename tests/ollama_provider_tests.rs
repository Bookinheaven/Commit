//! Deterministic mock-HTTP tests for M5.1 Provider Abstraction & Ollama Local Adapter.
//!
//! All ordinary tests run strictly against an in-process loopback `TcpListener`
//! and never require a running Ollama instance or network access.

use commit::provider::{
    AiProvider, DEFAULT_OLLAMA_ENDPOINT, OllamaConfig, OllamaProvider, OllamaRequestOptions,
    OllamaStreamParser, OllamaThinkMode, ProviderErrorKind, ProviderEvent, ProviderMessage,
    ProviderRequest, ProviderSpecificOptions, validate_loopback_endpoint,
};
use serde_json::{Map, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    body: String,
}

async fn spawn_mock_server<F, Fut>(handler: F) -> (String, Arc<Mutex<Vec<CapturedRequest>>>)
where
    F: Fn(CapturedRequest, tokio::net::TcpStream) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback mock server");
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured);
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let captured_inner = Arc::clone(&captured_clone);
            let handler_inner = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_length = 0usize;

                loop {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let end = pos + 4;
                        header_end = Some(end);
                        let headers_str = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers_str.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }

                let end = header_end.unwrap_or(buf.len());
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let first_line = head.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                let body = String::from_utf8_lossy(&buf[end..]).into_owned();

                let req = CapturedRequest { method, path, body };
                captured_inner.lock().unwrap().push(req.clone());
                handler_inner(req, stream).await;
            });
        }
    });

    (format!("http://{addr}"), captured)
}

async fn write_http_json(stream: &mut tokio::net::TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn write_chunked_headers(stream: &mut tokio::net::TcpStream) {
    let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(headers.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn write_chunk(stream: &mut tokio::net::TcpStream, data: &[u8]) {
    let prefix = format!("{:x}\r\n", data.len());
    let _ = stream.write_all(prefix.as_bytes()).await;
    let _ = stream.write_all(data).await;
    let _ = stream.write_all(b"\r\n").await;
    let _ = stream.flush().await;
}

async fn finish_chunked(stream: &mut tokio::net::TcpStream) {
    let _ = stream.write_all(b"0\r\n\r\n").await;
    let _ = stream.flush().await;
}

#[test]
fn test_01_provider_request_serialization_and_ollama_isolation() {
    let mut generic_req = ProviderRequest::new(
        "qwen2.5-coder:3b",
        vec![
            ProviderMessage::system("You write commits."),
            ProviderMessage::user("diff here"),
        ],
    )
    .with_max_output_tokens(256)
    .with_temperature(0.2)
    .with_top_p(0.9)
    .with_stop(vec!["END".to_string()]);

    // Generic serialized JSON must NOT contain Ollama-specific fields.
    let generic_json = serde_json::to_value(&generic_req).unwrap();
    assert!(generic_json.get("num_ctx").is_none());
    assert!(generic_json.get("keep_alive").is_none());
    assert_eq!(generic_json["messages"].as_array().unwrap().len(), 2);

    // Provider-neutral response_schema and context_window_tokens map cleanly to Ollama fields.
    let schema = json!({
        "type": "object",
        "properties": { "subject": { "type": "string" } },
        "required": ["subject"]
    });
    let schema_req = ProviderRequest::new("qwen2.5-coder:3b", vec![ProviderMessage::user("diff")])
        .with_response_schema(schema.clone())
        .with_context_window_tokens(6144);
    let (schema_payload, schema_warn) = OllamaProvider::build_chat_payload(&schema_req).unwrap();
    assert!(schema_warn.is_none());
    assert_eq!(schema_payload["format"], schema);
    assert_eq!(schema_payload["options"]["num_ctx"], 6144);

    // Ollama adapter maps options cleanly when explicitly provided (and overrides generic fields).
    generic_req = generic_req
        .with_response_schema(schema)
        .with_context_window_tokens(6144)
        .with_provider_options(
            OllamaRequestOptions {
                num_ctx: Some(8192),
                keep_alive: Some("5m".to_string()),
                think: Some(OllamaThinkMode::Bool(false)),
                format: Some(json!("json")),
            }
            .into_provider_options(),
        );

    let (payload, warning) = OllamaProvider::build_chat_payload(&generic_req).unwrap();
    assert!(warning.is_none());
    assert_eq!(payload["model"], "qwen2.5-coder:3b");
    assert_eq!(payload["stream"], true);
    assert_eq!(payload["keep_alive"], "5m");
    assert_eq!(payload["think"], false);
    assert_eq!(payload["format"], "json");
    assert_eq!(payload["options"]["num_predict"], 256);
    assert_eq!(payload["options"]["num_ctx"], 8192);

    // Foreign provider options emit a warning and are ignored.
    let mut foreign_map = Map::new();
    foreign_map.insert("reasoning_effort".to_string(), json!("high"));
    let foreign_req = ProviderRequest::new("m", vec![ProviderMessage::user("hi")])
        .with_provider_options(ProviderSpecificOptions {
            provider_id: "other_provider".to_string(),
            values: foreign_map,
        });
    let (payload2, warn2) = OllamaProvider::build_chat_payload(&foreign_req).unwrap();
    assert!(warn2.is_some());
    assert!(payload2.get("reasoning_effort").is_none());
}

#[tokio::test]
async fn test_02_server_unavailable() {
    // Bind and drop to obtain a closed loopback port.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let provider = OllamaProvider::new(
        OllamaConfig::default()
            .with_endpoint(format!("http://127.0.0.1:{port}"))
            .with_timeouts(
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(1),
            ),
    )
    .unwrap();

    let err = provider
        .health_check(&CancellationToken::new())
        .await
        .expect_err("closed port must fail");
    assert!(matches!(
        err.kind,
        ProviderErrorKind::ConnectionFailed | ProviderErrorKind::ConnectionTimeout
    ));
}

#[tokio::test]
async fn test_03_server_version_response() {
    let (url, captured) = spawn_mock_server(|req, mut s| async move {
        if req.path == "/api/version" {
            write_http_json(&mut s, "200 OK", r#"{"version":"0.40.16"}"#).await;
        }
    })
    .await;

    let provider = OllamaProvider::new(OllamaConfig::default().with_endpoint(url)).unwrap();
    let health = provider
        .health_check(&CancellationToken::new())
        .await
        .unwrap();
    assert!(health.available);
    assert_eq!(health.version.as_deref(), Some("0.40.16"));
    assert_eq!(captured.lock().unwrap()[0].method, "GET");
    assert_eq!(captured.lock().unwrap()[0].path, "/api/version");
}

#[tokio::test]
async fn test_04_installed_model_parsing() {
    let (url, _cap) = spawn_mock_server(|_req, mut s| async move {
        let body = json!({
            "models": [{
                "name": "qwen2.5-coder:3b",
                "model": "qwen2.5-coder:3b",
                "digest": "sha256:abc123",
                "size": 1929912320u64,
                "modified_at": "2026-12-01T00:00:00Z",
                "details": {
                    "format": "gguf",
                    "family": "qwen2",
                    "families": ["qwen2"],
                    "parameter_size": "3.1B",
                    "quantization_level": "Q4_K_M"
                }
            }]
        })
        .to_string();
        write_http_json(&mut s, "200 OK", &body).await;
    })
    .await;

    let provider = OllamaProvider::new(OllamaConfig::default().with_endpoint(url)).unwrap();
    let models = provider
        .list_models(&CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].name, "qwen2.5-coder:3b");
    assert_eq!(models[0].digest.as_deref(), Some("sha256:abc123"));
    assert_eq!(models[0].parameter_size.as_deref(), Some("3.1B"));
    assert_eq!(models[0].quantization_level.as_deref(), Some("Q4_K_M"));
    assert_eq!(models[0].family.as_deref(), Some("qwen2"));
}

#[tokio::test]
async fn test_05_and_06_model_metadata_and_runtime_context_distinction() {
    let (url, cap) = spawn_mock_server(|req, mut s| async move {
        if req.path == "/api/show" {
            let body = json!({
                "digest": "sha256:showdigest",
                "parameters": "temperature 0.2\nnum_ctx 8192\n",
                "capabilities": ["completion", "tools", "thinking"],
                "details": {
                    "format": "gguf",
                    "family": "qwen3",
                    "families": ["qwen3"],
                    "parameter_size": "2B",
                    "quantization_level": "Q4_K_M"
                },
                "model_info": {
                    "qwen3.context_length": 32768
                }
            })
            .to_string();
            write_http_json(&mut s, "200 OK", &body).await;
        } else if req.path == "/api/ps" {
            let body = json!({
                "models": [{
                    "name": "qwen3:2b",
                    "digest": "sha256:showdigest",
                    "size": 2100000000u64,
                    "size_vram": 1950000000u64,
                    "context_length": 4096,
                    "expires_at": "2026-12-23T15:00:00Z",
                    "details": {
                        "family": "qwen3",
                        "parameter_size": "2B",
                        "quantization_level": "Q4_K_M"
                    }
                }]
            })
            .to_string();
            write_http_json(&mut s, "200 OK", &body).await;
        }
    })
    .await;

    let provider = OllamaProvider::new(OllamaConfig::default().with_endpoint(url)).unwrap();
    let info = provider
        .inspect_model("qwen3:2b", &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(info.architecture_context_length, Some(32768));
    assert_eq!(info.configured_context_length, Some(8192));
    assert_eq!(info.capabilities.supports_completion, Some(true));
    assert_eq!(info.capabilities.supports_tools, Some(true));
    assert_eq!(info.capabilities.supports_thinking, Some(true));
    assert_eq!(info.capabilities.supports_vision, Some(false));
    assert!(info.thinking_controls.is_some());

    let loaded = provider
        .list_loaded_models(&CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].runtime_context_length, Some(4096));
    assert_ne!(
        info.architecture_context_length,
        loaded[0].runtime_context_length
    );
    let show_req = &cap.lock().unwrap()[0];
    assert_eq!(show_req.method, "POST");
    assert!(show_req.body.contains("qwen3:2b"));
}

#[tokio::test]
async fn test_07_10_11_streaming_generation_empty_deltas_and_metrics() {
    let (url, _cap) = spawn_mock_server(|_req, mut s| async move {
        write_chunked_headers(&mut s).await;
        // Empty delta first (must NOT set first_text_latency or emit TextDelta)
        write_chunk(
            &mut s,
            b"{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":false}\n",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(25)).await;
        write_chunk(
            &mut s,
            b"{\"message\":{\"role\":\"assistant\",\"content\":\"feat: \"},\"done\":false}\n",
        )
        .await;
        write_chunk(
            &mut s,
            b"{\"message\":{\"role\":\"assistant\",\"content\":\"add adapter\"},\"done\":false}\n",
        )
        .await;
        write_chunk(
            &mut s,
            concat!(
                "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true,",
                "\"done_reason\":\"stop\",",
                "\"prompt_eval_count\":120,\"eval_count\":10,",
                "\"total_duration\":2500000000,\"load_duration\":500000000,",
                "\"prompt_eval_duration\":1000000000,\"eval_duration\":1000000000}\n"
            )
            .as_bytes(),
        )
        .await;
        finish_chunked(&mut s).await;
    })
    .await;

    let provider = OllamaProvider::new(OllamaConfig::default().with_endpoint(url)).unwrap();
    let req = ProviderRequest::new("qwen2.5-coder:3b", vec![ProviderMessage::user("hi")]);
    let mut events = Vec::new();
    let resp = provider
        .stream_chat(&req, &CancellationToken::new(), |ev| events.push(ev))
        .await
        .unwrap();

    assert_eq!(resp.text, "feat: add adapter");
    assert_eq!(resp.done_reason.as_deref(), Some("stop"));
    let usage = resp.usage.as_ref().unwrap();
    assert_eq!(usage.input_tokens, Some(120));
    assert_eq!(usage.output_tokens, Some(10));

    let metrics = resp.metrics.as_ref().unwrap();
    assert_eq!(metrics.total_duration_ns, Some(2_500_000_000));
    assert_eq!(metrics.load_duration_ns, Some(500_000_000));
    assert_eq!(metrics.prompt_eval_duration_ns, Some(1_000_000_000));
    assert_eq!(metrics.eval_duration_ns, Some(1_000_000_000));
    assert_eq!(metrics.output_tokens_per_second(usage), Some(10.0));
    assert!(metrics.first_byte_latency_ns.is_some());
    assert!(metrics.first_text_latency_ns.is_some());
    assert!(metrics.first_text_latency_ns.unwrap() >= metrics.first_byte_latency_ns.unwrap());

    let deltas: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, vec!["feat: ", "add adapter"]);
    assert!(matches!(
        events.first(),
        Some(ProviderEvent::Started { .. })
    ));
    assert!(matches!(
        events.last(),
        Some(ProviderEvent::Completed { .. })
    ));
}

#[tokio::test]
async fn test_08_and_09_multiple_and_split_json_chunks() {
    let (url, _cap) = spawn_mock_server(|_req, mut s| async move {
        write_chunked_headers(&mut s).await;
        // Multiple records in a single chunk:
        write_chunk(
            &mut s,
            concat!(
                "{\"message\":{\"content\":\"A\"},\"done\":false}\n",
                "{\"message\":{\"content\":\"B\"},\"done\":false}\n"
            )
            .as_bytes(),
        )
        .await;
        // Single JSON record split across 3 chunks including a multi-byte UTF-8 char (✓ = E2 9C 93):
        let utf8_line = "{\"message\":{\"content\":\"✓\"},\"done\":false}\n".as_bytes();
        let mid1 = utf8_line.iter().position(|&b| b == 0xE2).unwrap() + 1;
        let mid2 = mid1 + 1;
        write_chunk(&mut s, &utf8_line[..mid1]).await;
        write_chunk(&mut s, &utf8_line[mid1..mid2]).await;
        write_chunk(&mut s, &utf8_line[mid2..]).await;
        write_chunk(&mut s, b"{\"message\":{\"content\":\"\"},\"done\":true}\n").await;
        finish_chunked(&mut s).await;
    })
    .await;

    let provider = OllamaProvider::new(OllamaConfig::default().with_endpoint(url)).unwrap();
    let req = ProviderRequest::new("m", vec![ProviderMessage::user("hi")]);
    let resp = provider
        .stream_chat(&req, &CancellationToken::new(), |_| {})
        .await
        .unwrap();
    assert_eq!(resp.text, "AB✓");
}

#[tokio::test]
async fn test_12_missing_optional_metrics_stay_none() {
    let (url, _cap) = spawn_mock_server(|_req, mut s| async move {
        write_chunked_headers(&mut s).await;
        write_chunk(
            &mut s,
            b"{\"message\":{\"content\":\"ok\"},\"done\":true}\n",
        )
        .await;
        finish_chunked(&mut s).await;
    })
    .await;

    let provider = OllamaProvider::new(OllamaConfig::default().with_endpoint(url)).unwrap();
    let req = ProviderRequest::new("m", vec![ProviderMessage::user("hi")]);
    let resp = provider
        .stream_chat(&req, &CancellationToken::new(), |_| {})
        .await
        .unwrap();
    assert!(resp.usage.is_none());
    let metrics = resp.metrics.unwrap();
    assert_eq!(metrics.total_duration_ns, None);
    assert_eq!(metrics.load_duration_ns, None);
    assert_eq!(metrics.prompt_eval_duration_ns, None);
    assert_eq!(metrics.eval_duration_ns, None);
}

#[tokio::test]
async fn test_13_and_19_malformed_json_preserves_partial_output() {
    let (url, _cap) = spawn_mock_server(|_req, mut s| async move {
        write_chunked_headers(&mut s).await;
        write_chunk(
            &mut s,
            b"{\"message\":{\"content\":\"partial text\"},\"done\":false}\n",
        )
        .await;
        write_chunk(&mut s, b"{not valid json\n").await;
        finish_chunked(&mut s).await;
    })
    .await;

    let provider = OllamaProvider::new(OllamaConfig::default().with_endpoint(url)).unwrap();
    let req = ProviderRequest::new("m", vec![ProviderMessage::user("hi")]);
    let err = provider
        .stream_chat(&req, &CancellationToken::new(), |_| {})
        .await
        .expect_err("malformed JSON must error");
    assert_eq!(err.kind, ProviderErrorKind::MalformedResponse);
    assert_eq!(err.partial_text, "partial text");
}

#[tokio::test]
async fn test_14_premature_stream_termination_preserves_partial_output() {
    let (url, _cap) = spawn_mock_server(|_req, mut s| async move {
        write_chunked_headers(&mut s).await;
        write_chunk(
            &mut s,
            b"{\"message\":{\"content\":\"halfway\"},\"done\":false}\n",
        )
        .await;
        finish_chunked(&mut s).await;
    })
    .await;

    let provider = OllamaProvider::new(OllamaConfig::default().with_endpoint(url)).unwrap();
    let req = ProviderRequest::new("m", vec![ProviderMessage::user("hi")]);
    let err = provider
        .stream_chat(&req, &CancellationToken::new(), |_| {})
        .await
        .expect_err("EOF before done=true must fail");
    assert_eq!(err.kind, ProviderErrorKind::PrematureStreamEnd);
    assert_eq!(err.partial_text, "halfway");
}

#[tokio::test]
async fn test_15_http_errors_and_missing_model() {
    let (url, _cap) = spawn_mock_server(|req, mut s| async move {
        if req.path == "/api/show" {
            write_http_json(
                &mut s,
                "404 Not Found",
                r#"{"error":"model 'missing:tag' not found"}"#,
            )
            .await;
        } else {
            write_http_json(
                &mut s,
                "500 Internal Server Error",
                r#"{"error":"backend error"}"#,
            )
            .await;
        }
    })
    .await;

    let provider = OllamaProvider::new(OllamaConfig::default().with_endpoint(url)).unwrap();
    let err404 = provider
        .inspect_model("missing:tag", &CancellationToken::new())
        .await
        .expect_err("404 must error");
    assert_eq!(err404.kind, ProviderErrorKind::ModelNotFound);
    assert_eq!(err404.http_status, Some(404));

    let req = ProviderRequest::new("x", vec![ProviderMessage::user("hi")]);
    let err500 = provider
        .stream_chat(&req, &CancellationToken::new(), |_| {})
        .await
        .expect_err("500 must error");
    assert_eq!(err500.kind, ProviderErrorKind::HttpError);
    assert_eq!(err500.http_status, Some(500));
}

#[tokio::test]
async fn test_16_and_17_request_deadline_and_stream_idle_timeout() {
    let (url, _cap) = spawn_mock_server(|req, mut s| async move {
        if req.path == "/api/version" {
            tokio::time::sleep(Duration::from_millis(300)).await;
            write_http_json(&mut s, "200 OK", r#"{"version":"0.40.16"}"#).await;
        } else {
            write_chunked_headers(&mut s).await;
            write_chunk(
                &mut s,
                b"{\"message\":{\"content\":\"start\"},\"done\":false}\n",
            )
            .await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await;

    // Overall request deadline before headers.
    let p_deadline = OllamaProvider::new(
        OllamaConfig::default()
            .with_endpoint(url.clone())
            .with_timeouts(
                Duration::from_secs(1),
                Duration::from_millis(100),
                Duration::from_secs(1),
            ),
    )
    .unwrap();
    let err = p_deadline
        .health_check(&CancellationToken::new())
        .await
        .expect_err("deadline should expire");
    assert_eq!(err.kind, ProviderErrorKind::RequestTimeout);

    // Stream idle timeout preserving partial output.
    let p_idle = OllamaProvider::new(OllamaConfig::default().with_endpoint(url).with_timeouts(
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_millis(120),
    ))
    .unwrap();
    let req = ProviderRequest::new("m", vec![ProviderMessage::user("hi")]);
    let err_idle = p_idle
        .stream_chat(&req, &CancellationToken::new(), |_| {})
        .await
        .expect_err("idle timeout should expire");
    assert_eq!(err_idle.kind, ProviderErrorKind::StreamIdleTimeout);
    assert_eq!(err_idle.partial_text, "start");
}

#[tokio::test]
async fn test_18_cancellation_during_streaming_preserves_partial_output() {
    let (url, _cap) = spawn_mock_server(|_req, mut s| async move {
        write_chunked_headers(&mut s).await;
        write_chunk(
            &mut s,
            b"{\"message\":{\"content\":\"before-cancel\"},\"done\":false}\n",
        )
        .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    })
    .await;

    let provider = OllamaProvider::new(OllamaConfig::default().with_endpoint(url)).unwrap();
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();

    let req = ProviderRequest::new("m", vec![ProviderMessage::user("hi")]);
    let mut events = Vec::new();
    let err = provider
        .stream_chat(&req, &cancel, |ev| {
            if matches!(ev, ProviderEvent::TextDelta { .. }) {
                cancel_trigger.cancel();
            }
            events.push(ev);
        })
        .await
        .expect_err("cancellation must return error");

    assert_eq!(err.kind, ProviderErrorKind::Cancelled);
    assert_eq!(err.partial_text, "before-cancel");
    assert!(matches!(
        events.last(),
        Some(ProviderEvent::Failed {
            error: ProviderErrorKind::Cancelled,
            ..
        })
    ));
}

#[test]
fn test_buffer_limit_enforced_for_oversized_record() {
    let mut parser = OllamaStreamParser::new(32);
    let mut timing = commit::provider::ollama::PartialMetricsTracker::new(Instant::now());
    let oversized = vec![b'a'; 64];
    let err = parser
        .push_chunk(&oversized, &mut timing)
        .expect_err("oversized record must be rejected");
    assert_eq!(err.kind, ProviderErrorKind::BufferLimitExceeded);
}

#[test]
fn test_20_and_21_loopback_enforced_no_remote_or_cloud_fallback() {
    for allowed in [
        DEFAULT_OLLAMA_ENDPOINT,
        "http://127.0.0.1:11434/",
        "http://127.0.0.2:11434",
        "http://localhost:11434",
        "http://[::1]:11434",
    ] {
        assert!(
            validate_loopback_endpoint(allowed).is_ok(),
            "expected allowed: {allowed}"
        );
    }

    for rejected in [
        "",
        "https://ollama.com",
        "http://192.168.1.10:11434",
        "http://10.0.0.5:11434",
        "http://0.0.0.0:11434",
        "http://[::]:11434",
        "http://127.0.0.1.evil.com:11434",
        "http://localhost.evil.com:11434",
        "http://user:pass@127.0.0.1:11434",
        "http://127.0.0.1:11434?redirect=https://evil.com",
        "ftp://127.0.0.1:11434",
    ] {
        let err = validate_loopback_endpoint(rejected).expect_err("must reject remote/unsafe URL");
        assert_eq!(
            err.kind,
            ProviderErrorKind::InvalidEndpoint,
            "url={rejected}"
        );
        let cfg = OllamaConfig::default().with_endpoint(rejected);
        assert!(OllamaProvider::new(cfg).is_err());
    }
}

#[tokio::test]
#[ignore = "optional real-Ollama smoke test; requires local Ollama and an already-installed model"]
async fn test_optional_real_ollama_smoke() {
    let provider = OllamaProvider::new_default().expect("default loopback provider");
    let cancel = CancellationToken::new();
    let Ok(health) = provider.health_check(&cancel).await else {
        eprintln!("skipping real Ollama smoke test: server unavailable");
        return;
    };
    assert!(health.available);

    let models = provider.list_models(&cancel).await.unwrap_or_default();
    let Some(first) = models.first() else {
        eprintln!("skipping real Ollama smoke test: no models installed (will not download)");
        return;
    };

    let info = provider.inspect_model(&first.name, &cancel).await.unwrap();
    let loaded = provider.list_loaded_models(&cancel).await.unwrap();
    let mut req = ProviderRequest::new(
        &first.name,
        vec![ProviderMessage::user("Reply with one word: ok")],
    )
    .with_max_output_tokens(64);
    if info.capabilities.supports_thinking == Some(true) {
        req = req.with_provider_options(
            OllamaRequestOptions {
                think: Some(OllamaThinkMode::Bool(false)),
                ..Default::default()
            }
            .into_provider_options(),
        );
    }
    let resp = provider.stream_chat(&req, &cancel, |_| {}).await.unwrap();
    eprintln!(
        "smoke model={} supports_thinking={:?} arch_ctx={:?} loaded_count={} done_reason={:?} text_len={} thinking_len={} usage={:?}",
        first.name,
        info.capabilities.supports_thinking,
        info.architecture_context_length,
        loaded.len(),
        resp.done_reason,
        resp.text.len(),
        resp.thinking.as_ref().map(|t| t.len()).unwrap_or(0),
        resp.usage
    );
    assert!(
        !resp.text.trim().is_empty()
            || resp
                .thinking
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
    );
}
