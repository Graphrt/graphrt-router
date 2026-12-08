#![allow(clippy::expect_used, clippy::unwrap_used)]
//! A picture (its bytes, its base64, a signed address) never reaches a log line, on a served
//! request and on a refused one. Own test binary on purpose: the capturing subscriber is thread
//! local and a callsite seen by another test first would stay off.

mod common;

use std::sync::Arc;

use base64::Engine;
use common::http_fake::{Answer, start};
use common::*;
use graphrt_router::meter::NoopMeter;
use graphrt_router::provider::Registry;
use graphrt_router::provider::openai::OpenAiProvider;
use serde_json::{Value, json};

fn image(url: &str) -> Value {
    json!({"type": "image_url", "image_url": {"url": url}})
}

fn openai_reply() -> Value {
    json!({
        "id": "c", "model": "gpt-4o-mini",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "a cat"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 37_000, "completion_tokens": 3}
    })
}

fn openai_router(url: &str) -> axum::Router {
    let p = OpenAiProvider::new(url, Some("sk-test".into())).unwrap();
    router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    )
}

#[derive(Clone, Default)]
struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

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

#[tokio::test(flavor = "current_thread")]
async fn a_picture_never_reaches_the_log() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    // A distinctive picture: the PNG signature then a canary that base64 turns into text.
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    bytes.extend_from_slice(b"PIXEL-CANARY-9f3a");
    let canary_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let signed = "https://img.example.com/a.png?token=URL-CANARY-77";

    let (url, _f) = start(Answer::Json(openai_reply())).await;
    let router = openai_router(&url);
    let body = json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": [
        image(&format!("data:image/png;base64,{canary_b64}")), image(signed)]}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // And a refused one.
    let bad = json!({"model": "gpt-3.5-turbo", "messages": [{"role": "user", "content": [
        image(&format!("data:image/png;base64,{canary_b64}")), image(signed)]}]});
    let r = send(&router, post(&bad, &[])).await;
    assert_eq!(r.status, 400);
    assert!(
        !r.body.contains(&canary_b64) && !r.body.contains("URL-CANARY"),
        "{}",
        r.body
    );

    let mut logs = String::new();
    for _ in 0..200 {
        logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        if logs.matches("request done").count() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(logs.matches("request done").count() >= 2, "{logs}");
    assert!(
        logs.contains("model_no_vision"),
        "the refusal is logged by its code"
    );
    for secret in [
        canary_b64.as_str(),
        "PIXEL-CANARY",
        "URL-CANARY",
        "iVBORw0KGgo",
    ] {
        assert!(!logs.contains(secret), "the log holds {secret:?}:\n{logs}");
    }
}
