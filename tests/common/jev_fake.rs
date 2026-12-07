//! A stand-in for Jev's `POST /v1/systemone`. It never leaves the machine: no test calls the
//! real service.

#![allow(dead_code, clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};

#[derive(Clone)]
pub enum JevMode {
    /// A good answer: weights for lite, standard, pro, and the confidence.
    Answer {
        weights: [f64; 3],
        confidence: f64,
    },
    Status(u16),
    /// A 200 that is not an answer.
    Garbage,
    /// Wait, then answer well.
    Slow(Duration),
}

struct Inner {
    mode: JevMode,
    model: String,
    bodies: Vec<Value>,
    auth: Vec<String>,
}

#[derive(Clone)]
pub struct FakeJev {
    inner: Arc<Mutex<Inner>>,
    pub url: String,
}

pub const JEV_KEY: &str = "jev-test-key";

impl FakeJev {
    pub async fn start(mode: JevMode) -> Self {
        let inner = Arc::new(Mutex::new(Inner {
            mode,
            model: "jev-1.14.0".to_owned(),
            bodies: Vec::new(),
            auth: Vec::new(),
        }));
        let app = Router::new()
            .route("/v1/systemone", post(answer))
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { inner, url }
    }

    pub fn set(&self, mode: JevMode) {
        self.inner.lock().unwrap().mode = mode;
    }

    /// The versioned model name Jev says answered.
    pub fn set_model(&self, model: &str) {
        self.inner.lock().unwrap().model = model.to_owned();
    }

    pub fn bodies(&self) -> Vec<Value> {
        self.inner.lock().unwrap().bodies.clone()
    }

    pub fn auth(&self) -> Vec<String> {
        self.inner.lock().unwrap().auth.clone()
    }
}

fn good(model: &str, weights: [f64; 3], confidence: f64) -> Response {
    Json(json!({
        "model": model,
        "answers": {"tier": {
            "type": "choice", "choice": "lite", "confidence": confidence,
            "probabilities": {"lite": weights[0], "standard": weights[1], "pro": weights[2]}
        }},
        "usage": {"input_tokens": 120, "output_tokens": 0}
    }))
    .into_response()
}

async fn answer(
    State(st): State<Arc<Mutex<Inner>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let (mode, model) = {
        let mut s = st.lock().unwrap();
        s.bodies.push(body);
        s.auth.push(
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned(),
        );
        (s.mode.clone(), s.model.clone())
    };
    match mode {
        JevMode::Answer {
            weights,
            confidence,
        } => good(&model, weights, confidence),
        JevMode::Status(code) => StatusCode::from_u16(code).unwrap().into_response(),
        JevMode::Garbage => Json(json!({"hello": "world"})).into_response(),
        JevMode::Slow(d) => {
            tokio::time::sleep(d).await;
            good(&model, [1.0, 0.0, 0.0], 0.9)
        }
    }
}
