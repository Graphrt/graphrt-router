//! F5: SIGTERM must not cut a running stream. These tests start the real binary, point it at a
//! mock upstream (no paid model is called), send a real SIGTERM in the middle of a stream and
//! check what the client sees.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::response::Response;
use axum::routing::post;
use futures_util::StreamExt;
use serde_json::json;

fn event(name: &str, data: &serde_json::Value) -> Vec<u8> {
    format!("event: {name}\ndata: {data}\n\n").into_bytes()
}

/// An Anthropic style stream: the first half now, the second half after `pause`.
async fn slow_upstream(pause: Duration) -> String {
    let handler = move || async move {
        let first = vec![
            event(
                "message_start",
                &json!({"type": "message_start", "message": {"id": "m", "model": "claude-haiku-5-5",
                "usage": {"input_tokens": 5, "output_tokens": 1}}}),
            ),
            event(
                "content_block_start",
                &json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            ),
            event(
                "content_block_delta",
                &json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "before "}}),
            ),
        ];
        let second = vec![
            event(
                "content_block_delta",
                &json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "after"}}),
            ),
            event(
                "message_delta",
                &json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 4}}),
            ),
            event("message_stop", &json!({"type": "message_stop"})),
        ];
        let stream = futures_util::stream::iter(first)
            .chain(futures_util::stream::once(async move {
                tokio::time::sleep(pause).await;
                Vec::new()
            }))
            .chain(futures_util::stream::iter(second))
            .map(Ok::<_, std::io::Error>);
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream))
            .unwrap()
    };
    let app = Router::new().route("/v1/messages", post(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    url
}

struct RouterProcess {
    child: Child,
    base: String,
}

impl Drop for RouterProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl RouterProcess {
    async fn start(upstream: &str, drain_secs: u64) -> Self {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let child = Command::new(env!("CARGO_BIN_EXE_graphrt-router"))
            .env_clear()
            .env("ROUTER_BIND", format!("127.0.0.1:{port}"))
            .env("ROUTER_INSECURE_NO_AUTH", "1")
            .env("ANTHROPIC_BASE_URL", upstream)
            .env("ANTHROPIC_API_KEY", "not-a-real-key")
            .env("ROUTER_DRAIN_SECS", drain_secs.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let me = Self {
            child,
            base: format!("http://127.0.0.1:{port}"),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(r) = reqwest::get(format!("{}/healthz", me.base)).await
                && r.status() == 200
            {
                return me;
            }
            assert!(Instant::now() < deadline, "router did not start");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn sigterm(&self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    async fn wait_exit(&mut self, within: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

fn chat_body() -> serde_json::Value {
    json!({"model": "claude-haiku-5-5", "stream": true,
           "messages": [{"role": "user", "content": "hello"}]})
}

#[tokio::test]
async fn sigterm_in_the_middle_of_a_stream_lets_it_finish() {
    let upstream = slow_upstream(Duration::from_millis(1500)).await;
    let mut router = RouterProcess::start(&upstream, 30).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{}/v1/chat/completions", router.base))
        .json(&chat_body())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.bytes_stream();
    let mut seen = String::new();
    while !seen.contains("before") {
        let chunk = body.next().await.expect("stream ended early").unwrap();
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }

    router.sigterm();

    // Draining: a new request is not served (refused, or 503 on a kept connection)...
    tokio::time::sleep(Duration::from_millis(200)).await;
    let health = reqwest::Client::new()
        .get(format!("{}/healthz", router.base))
        .timeout(Duration::from_secs(2))
        .send()
        .await;
    assert!(
        health.map_or(true, |r| r.status() != 200),
        "/healthz must not answer 200 while draining"
    );
    let fresh = client
        .post(format!("{}/v1/chat/completions", router.base))
        .json(&chat_body())
        .timeout(Duration::from_secs(2))
        .send()
        .await;
    assert!(
        fresh.is_err(),
        "a new connection must be refused while draining"
    );
    // ...and the process is still alive, serving the stream that was running.
    assert!(
        router.child.try_wait().unwrap().is_none(),
        "exited before the stream ended"
    );

    while let Some(chunk) = body.next().await {
        seen.push_str(&String::from_utf8_lossy(
            &chunk.expect("stream was cut by SIGTERM"),
        ));
    }
    assert!(
        seen.contains("after"),
        "second half of the stream is missing: {seen}"
    );
    assert!(
        seen.contains("[DONE]"),
        "stream did not end cleanly: {seen}"
    );

    let status = router.wait_exit(Duration::from_secs(5)).await;
    assert!(
        status.is_some_and(|s| s.success()),
        "router must exit 0 once drained"
    );
}

#[tokio::test]
async fn drain_limit_ends_the_process_even_with_a_stuck_stream() {
    let upstream = slow_upstream(Duration::from_secs(120)).await;
    let mut router = RouterProcess::start(&upstream, 1).await;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", router.base))
        .json(&chat_body())
        .send()
        .await
        .unwrap();
    let mut body = response.bytes_stream();
    let mut seen = String::new();
    while !seen.contains("before") {
        let chunk = body.next().await.expect("stream ended early").unwrap();
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
    router.sigterm();
    let started = Instant::now();
    let status = router.wait_exit(Duration::from_secs(8)).await;
    assert!(status.is_some(), "router ignored the drain limit");
    assert!(
        started.elapsed() >= Duration::from_millis(800),
        "exited before the drain limit"
    );
}

#[tokio::test]
async fn healthz_answers_503_once_draining() {
    use axum::http::Request;
    use graphrt_router::app::{AppState, app};
    use graphrt_router::meter::NoopMeter;
    use graphrt_router::provider::Registry;
    use std::sync::Arc;
    use tower::ServiceExt;

    let state = AppState::new(
        Registry::new(),
        Arc::new(NoopMeter),
        &graphrt_router::config::Config::from_lookup(|k| {
            (k == "ROUTER_INSECURE_NO_AUTH").then(|| "1".to_owned())
        })
        .unwrap(),
    );
    let drain = state.drain();
    let router = app(state);
    let ask = || Request::get("/healthz").body(Body::empty()).unwrap();
    assert_eq!(router.clone().oneshot(ask()).await.unwrap().status(), 200);
    drain.start();
    assert_eq!(router.oneshot(ask()).await.unwrap().status(), 503);
}
