#![allow(dead_code, clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use graphrt_router::app::{AppState, app};
use graphrt_router::config::Config;
use graphrt_router::meter::{
    CommitRequest, Meter, MeterError, Reservation, ReserveRequest, Settlement,
};
use graphrt_router::provider::Registry;
use graphrt_router::provider::mock::MockProvider;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

pub mod billing_fake;
pub mod fake;

pub const TOKEN: &str = "test-token";

pub fn config(extra: &[(&str, &str)]) -> Config {
    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("ROUTER_SERVICE_TOKENS".into(), TOKEN.into());
    for (k, v) in extra {
        env.insert((*k).to_owned(), (*v).to_owned());
    }
    Config::from_lookup(|k| env.get(k).cloned()).expect("test config parses")
}

pub fn router_with(registry: Registry, meter: Arc<dyn Meter>, cfg: &Config) -> Router {
    app(AppState::new(registry, meter, cfg))
}

pub fn mock_router(meter: Arc<dyn Meter>) -> (Router, MockProvider) {
    let mock = MockProvider::new();
    let registry = Registry::new().with(Arc::new(mock.clone()));
    (router_with(registry, meter, &config(&[])), mock)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Reserve {
        owner_kind: &'static str,
        owner_ref: String,
        actor: String,
        request_id: String,
        model: String,
        input_tokens: u64,
        max_output_tokens: u64,
    },
    Commit {
        outcome: &'static str,
        usage: graphrt_router::provider::Usage,
        estimated: bool,
    },
    Release,
}

/// A meter that records calls and can be told how to answer.
pub struct TestMeter {
    pub events: Mutex<Vec<Event>>,
    pub held_micro: i64,
    pub available_after_micro: i64,
    pub reserve_error: Mutex<Option<MeterError>>,
    pub commit_balance: i64,
}

impl TestMeter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            held_micro: 1_000,
            available_after_micro: 99_000_000,
            reserve_error: Mutex::new(None),
            commit_balance: 98_000_000,
        })
    }

    pub fn with(held: i64, available_after: i64) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            held_micro: held,
            available_after_micro: available_after,
            reserve_error: Mutex::new(None),
            commit_balance: 1,
        })
    }

    pub fn fail_reserve(&self, err: MeterError) {
        *self.reserve_error.lock().unwrap() = Some(err);
    }

    pub fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    /// Wait until `n` events were recorded (stream settlement runs in a spawned task).
    pub async fn wait_for(&self, n: usize) -> Vec<Event> {
        for _ in 0..200 {
            let e = self.events();
            if e.len() >= n {
                return e;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        self.events()
    }
}

#[async_trait]
impl Meter for TestMeter {
    fn charges(&self) -> bool {
        true
    }

    async fn reserve(&self, req: &ReserveRequest) -> Result<Reservation, MeterError> {
        if let Some(err) = self.reserve_error.lock().unwrap().take() {
            return Err(err);
        }
        self.events.lock().unwrap().push(Event::Reserve {
            owner_kind: req.principal.kind.as_str(),
            owner_ref: req.principal.owner_ref.clone(),
            actor: req.principal.actor.clone(),
            request_id: req.request_id.clone(),
            model: req.model.clone(),
            input_tokens: req.input_tokens,
            max_output_tokens: req.max_output_tokens,
        });
        Ok(Reservation {
            hold_id: Some("hold-1".into()),
            request_id: req.request_id.clone(),
            held_micro: self.held_micro,
            available_after_micro: Some(self.available_after_micro),
        })
    }

    async fn commit(&self, _r: &Reservation, c: &CommitRequest) -> Result<Settlement, MeterError> {
        self.events.lock().unwrap().push(Event::Commit {
            outcome: c.outcome,
            usage: c.usage,
            estimated: c.usage_estimated,
        });
        Ok(Settlement {
            available_micro: Some(self.commit_balance),
        })
    }

    async fn release(&self, _r: &Reservation) -> Result<(), MeterError> {
        self.events.lock().unwrap().push(Event::Release);
        Ok(())
    }
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: axum::http::HeaderMap,
    pub body: String,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

pub fn chat_request(extra: Value) -> Value {
    let mut body = json!({
        "model": "mock-small",
        "messages": [{"role": "user", "content": "hello there"}]
    });
    if let (Some(base), Some(add)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in add {
            base.insert(k.clone(), v.clone());
        }
    }
    body
}

pub fn post(body: &Value, headers: &[(&str, &str)]) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {TOKEN}"));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    req.body(Body::from(body.to_string()))
        .expect("request builds")
}

pub async fn send(router: &Router, req: Request<Body>) -> Reply {
    let res = router.clone().oneshot(req).await.expect("router answers");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res
        .into_body()
        .collect()
        .await
        .expect("body reads")
        .to_bytes();
    Reply {
        status,
        headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

/// Split an SSE body into its `data:` payloads.
pub fn sse_data(body: &str) -> Vec<String> {
    body.split("\n\n")
        .filter_map(|e| e.strip_prefix("data: "))
        .map(str::to_owned)
        .collect()
}
