//! A fake provider API for the OpenAI and Gemini adapters. It answers whatever path it is
//! asked on and records every request.

#![allow(dead_code, clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use serde_json::Value;

#[derive(Clone)]
pub enum Answer {
    Json(Value),
    Status(u16, Value, Option<&'static str>),
    /// Raw SSE bytes, sent in chunks of this size.
    Sse(String, usize),
}

pub struct Seen {
    pub uri: String,
    pub headers: HeaderMap,
    pub body: Value,
    /// The body as it was sent, for one that is not JSON (a form).
    pub raw: String,
}

#[derive(Clone)]
pub struct HttpFake {
    pub reply: Arc<Mutex<Answer>>,
    pub seen: Arc<Mutex<Vec<Seen>>>,
}

impl HttpFake {
    pub fn set(&self, reply: Answer) {
        *self.reply.lock().unwrap() = reply;
    }

    pub fn last(&self) -> (String, HeaderMap, Value) {
        let seen = self.seen.lock().unwrap();
        let s = seen.last().expect("a request was made");
        (s.uri.clone(), s.headers.clone(), s.body.clone())
    }

    /// The body of the last request as it was sent.
    pub fn last_raw(&self) -> String {
        let seen = self.seen.lock().unwrap();
        seen.last().expect("a request was made").raw.clone()
    }

    pub fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

async fn handle(State(f): State<HttpFake>, uri: Uri, headers: HeaderMap, body: String) -> Response {
    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    f.seen.lock().unwrap().push(Seen {
        uri: uri.to_string(),
        headers,
        body: parsed,
        raw: body,
    });
    let reply = f.reply.lock().unwrap().clone();
    match reply {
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

pub async fn start(reply: Answer) -> (String, HttpFake) {
    let fake = HttpFake {
        reply: Arc::new(Mutex::new(reply)),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new().fallback(handle).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, fake)
}

/// `data:` lines of an OpenAI or Gemini stream.
pub fn sse_lines(items: &[Value]) -> String {
    items.iter().map(|v| format!("data: {v}\n\n")).collect()
}
