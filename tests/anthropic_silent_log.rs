#![allow(clippy::expect_used, clippy::unwrap_used)]
//! A call to Anthropic that goes quiet and is dropped before its first token (the router's first
//! token timeout) leaves one line with Anthropic's own request id, so Anthropic can be asked about
//! that very call. Own test binary on purpose: the capturing subscriber is thread local and
//! tracing caches which callsites are on.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::response::Response;
use axum::routing::post;
use futures_util::StreamExt;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::provider::{Credentials, NormMessage, NormalizedRequest, Provider, Role};

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Anthropic that says `message_start` and then nothing, ever.
async fn quiet() -> Response {
    let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":4,\"cache_read_input_tokens\":32196,\"cache_creation_input_tokens\":0,\"output_tokens\":1}}}\n\n";
    let body = futures_util::stream::iter([Ok::<_, std::io::Error>(start.as_bytes().to_vec())])
        .chain(futures_util::stream::pending());
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("request-id", "req_011CQuietCall")
        .body(Body::from_stream(body))
        .unwrap()
}

/// Anthropic that sends its headers and then nothing at all (no `message_start`).
async fn mute() -> Response {
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("request-id", "req_011CMuteCall")
        .body(Body::from_stream(futures_util::stream::pending::<
            Result<Vec<u8>, std::io::Error>,
        >()))
        .unwrap()
}

fn request() -> NormalizedRequest {
    NormalizedRequest {
        model: "claude-opus-5-5".into(),
        system: None,
        messages: vec![NormMessage::text(Role::User, "a-secret-prompt-text")],
        max_tokens: 10,
        temperature: None,
        top_p: None,
        stop: Vec::new(),
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
        seed: None,
        reasoning_effort: None,
        response_format: None,
        cache: Default::default(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_call_with_no_message_start_is_dropped_with_the_usage_fields_left_out() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::WARN)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let app = Router::new().route("/v1/messages", post(mute));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = AnthropicProvider::new(url, Some("sk-test".into())).expect("client");
    let stream = provider
        .chat_stream(&request(), &Credentials::default())
        .await
        .expect("headers came");
    drop(stream);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let out = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let line: serde_json::Value =
        serde_json::from_str(out.lines().next().expect("a line")).unwrap();
    let f = &line["fields"];
    assert_eq!(f["provider_request_id"], "req_011CMuteCall");
    assert_eq!(f["bytes_received"], false);
    for key in [
        "message_start_ms",
        "input_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
    ] {
        assert!(f.get(key).is_none(), "{key} must be absent, got {f}");
    }
    assert!(!out.contains("a-secret-prompt-text"));
}

#[tokio::test(flavor = "current_thread")]
async fn a_quiet_call_dropped_before_its_first_token_leaves_the_anthropic_request_id() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::WARN)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let app = Router::new().route("/v1/messages", post(quiet));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let provider = AnthropicProvider::new(url, Some("sk-test".into())).expect("client");
    let request = NormalizedRequest {
        model: "claude-opus-5-5".into(),
        system: None,
        messages: vec![NormMessage::text(Role::User, "a-secret-prompt-text")],
        max_tokens: 10,
        temperature: None,
        top_p: None,
        stop: Vec::new(),
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
        seed: None,
        reasoning_effort: None,
        response_format: None,
        cache: Default::default(),
    };
    let mut stream = provider
        .chat_stream(&request, &Credentials::default())
        .await
        .expect("headers came");
    // The usage of message_start arrives; no token follows. The router gives up here.
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("message_start came");
    assert!(first.is_some());
    drop(stream);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let out = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let line: serde_json::Value =
        serde_json::from_str(out.lines().next().expect("a line")).unwrap();
    let f = &line["fields"];
    assert_eq!(
        f["message"],
        "provider stream dropped before its first token"
    );
    assert_eq!(f["provider"], "anthropic");
    assert_eq!(f["model"], "claude-opus-5-5");
    assert_eq!(f["provider_request_id"], "req_011CQuietCall");
    assert_eq!(f["bytes_received"], true);
    assert!(f["waited_ms"].is_u64());
    // What message_start said, and when it came.
    assert_eq!(f["input_tokens"], 4);
    assert_eq!(f["cache_read_tokens"], 32196);
    assert_eq!(f["cache_write_tokens"], 0);
    assert!(f["message_start_ms"].is_u64());
    assert!(f["message_start_ms"].as_u64() <= f["waited_ms"].as_u64());
    assert!(!out.contains("a-secret-prompt-text"));
}
