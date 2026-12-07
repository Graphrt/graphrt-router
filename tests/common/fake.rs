#![allow(dead_code, clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post as route_post;
use graphrt_router::meter::NoopMeter;
use graphrt_router::provider::Registry;
use graphrt_router::provider::anthropic::AnthropicProvider;
use serde_json::{Value, json};

use super::{config, router_with};

#[derive(Clone)]
pub enum Answer {
    Json(Value),
    Status(u16, Value, Option<&'static str>),
    /// Raw SSE bytes, sent in chunks of this size.
    Sse(String, usize),
}

#[derive(Clone)]
pub struct Fake {
    pub answer: Arc<Mutex<Answer>>,
    pub seen: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
}

async fn messages(State(fake): State<Fake>, headers: HeaderMap, body: String) -> Response {
    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    fake.seen.lock().unwrap().push((headers, parsed));
    let answer = fake.answer.lock().unwrap().clone();
    match answer {
        Answer::Json(v) => Response::builder()
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        Answer::Status(code, v, retry) => {
            let mut b = Response::builder()
                .status(StatusCode::from_u16(code).unwrap())
                .header("content-type", "application/json");
            if let Some(r) = retry {
                b = b.header("retry-after", r);
            }
            b.body(Body::from(v.to_string())).unwrap()
        }
        Answer::Sse(text, size) => {
            let chunks: Vec<Result<Vec<u8>, std::io::Error>> = text
                .as_bytes()
                .chunks(size)
                .map(|c| Ok(c.to_vec()))
                .collect();
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(futures_util::stream::iter(chunks)))
                .unwrap()
        }
    }
}

pub async fn start_fake(answer: Answer) -> (String, Fake) {
    let fake = Fake {
        answer: Arc::new(Mutex::new(answer)),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route("/v1/messages", route_post(messages))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, fake)
}

pub fn router_for(url: &str, key: Option<&str>) -> Router {
    let provider = AnthropicProvider::new(url, key.map(str::to_owned)).unwrap();
    let registry = Registry::new().with(Arc::new(provider));
    router_with(registry, Arc::new(NoopMeter), &config(&[]))
}

pub fn claude(extra: Value) -> Value {
    let mut body = json!({
        "model": "claude-haiku-5-5",
        "messages": [{"role": "user", "content": "hello there"}]
    });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    body
}

pub fn sse(events: &[(&str, Value)]) -> String {
    events
        .iter()
        .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
        .collect()
}
