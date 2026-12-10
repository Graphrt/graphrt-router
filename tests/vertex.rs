#![allow(clippy::expect_used, clippy::unwrap_used)]
//! The router's own Gemini calls on Vertex AI, against fakes of Google's token endpoints and of
//! Vertex AI. No real call is made.

mod common;

use std::sync::Arc;

use common::http_fake::*;
use common::*;
use graphrt_router::meter::NoopMeter;
use graphrt_router::provider::Registry;
use graphrt_router::provider::aws::{AwsCredentials, AwsKeys};
use graphrt_router::provider::gemini::{GeminiProvider, Vertex};
use graphrt_router::provider::google::{AwsFederation, GoogleTokens};
use serde_json::{Value, json};

const AUDIENCE: &str =
    "//iam.googleapis.com/projects/1/locations/global/workloadIdentityPools/p/providers/aws";
const ACCOUNT: &str = "caller@my-project.iam.gserviceaccount.com";

fn body(extra: Value) -> Value {
    let mut b = json!({"model": "gemini-3.5-flash-lite", "messages": [{"role": "user", "content": "hello"}]});
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

fn answer() -> Value {
    json!({
        "responseId": "r1", "modelVersion": "gemini-3.5-flash-lite",
        "candidates": [{"content": {"role": "model", "parts": [{"text": "Halo"}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 4, "candidatesTokenCount": 1}
    })
}

fn router(studio: &str, studio_key: Option<&str>, vertex: Vertex) -> axum::Router {
    let p = GeminiProvider::new(studio, studio_key.map(str::to_owned))
        .unwrap()
        .with_vertex(vertex);
    router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    )
}

fn task_role() -> Option<AwsCredentials> {
    Some(AwsCredentials::fixed(AwsKeys {
        access_key_id: "AKIDEXAMPLE".into(),
        secret_access_key: "aws-secret-key".into(),
        session_token: Some("aws-session".into()),
    }))
}

fn federation(sts: &str, iam: &str, account: Option<&str>) -> GoogleTokens {
    GoogleTokens::aws(AwsFederation {
        sts_url: format!("{sts}/v1/token"),
        iam_url: iam.to_owned(),
        ..AwsFederation::new(
            task_role(),
            "ap-southeast-1",
            AUDIENCE,
            account.map(str::to_owned),
        )
    })
}

#[tokio::test]
async fn the_routers_own_call_goes_to_vertex_with_a_token_and_not_to_the_gemini_api() {
    let (studio, studio_fake) = start(Answer::Json(answer())).await;
    let (vertex, vertex_fake) = start(Answer::Json(answer())).await;
    let router = router(
        &studio,
        Some("studio-key"),
        Vertex::new(
            "my-project",
            "global",
            Some(&vertex),
            GoogleTokens::fixed("ya29.token"),
        ),
    );
    let r = send(&router, post(&body(json!({"max_tokens": 9})), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["choices"][0]["message"]["content"], "Halo");
    assert_eq!(r.json()["usage"]["prompt_tokens"], 4);

    let (uri, headers, sent) = vertex_fake.last();
    assert_eq!(
        uri,
        "/v1/projects/my-project/locations/global/publishers/google/models/gemini-3.5-flash-lite:generateContent"
    );
    assert_eq!(headers["authorization"], "Bearer ya29.token");
    assert!(
        headers.get("x-goog-api-key").is_none(),
        "the Gemini API key is not sent to Vertex AI"
    );
    // The same body as the Gemini API takes.
    assert_eq!(
        sent["contents"][0],
        json!({"role": "user", "parts": [{"text": "hello"}]})
    );
    assert_eq!(sent["generationConfig"]["maxOutputTokens"], 9);
    assert_eq!(studio_fake.count(), 0, "Vertex AI comes before the key");

    // A stream goes to the stream method of the same address.
    vertex_fake.set(Answer::Sse(sse_lines(&[answer()]), 16));
    let r = send(&router, post(&body(json!({"stream": true})), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("Halo"), "{}", r.body);
    assert!(
        vertex_fake
            .last()
            .0
            .ends_with("/models/gemini-3.5-flash-lite:streamGenerateContent?alt=sse")
    );
}

#[tokio::test]
async fn a_callers_own_key_still_goes_to_the_gemini_api() {
    let (studio, studio_fake) = start(Answer::Json(answer())).await;
    let (vertex, vertex_fake) = start(Answer::Json(answer())).await;
    let router = router(
        &studio,
        None,
        Vertex::new(
            "my-project",
            "global",
            Some(&vertex),
            GoogleTokens::fixed("ya29.token"),
        ),
    );
    let r = send(
        &router,
        post(&body(json!({})), &[("x-graphrt-provider-key", "AIza-mine")]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (uri, headers, _) = studio_fake.last();
    assert_eq!(uri, "/v1beta/models/gemini-3.5-flash-lite:generateContent");
    assert_eq!(headers["x-goog-api-key"], "AIza-mine");
    assert!(headers.get("authorization").is_none());
    assert_eq!(
        vertex_fake.count(),
        0,
        "the router's project is not billed for it"
    );
}

#[tokio::test]
async fn a_region_has_its_own_address() {
    // Only the address is looked at: nothing is sent.
    let at = |location: &str| {
        format!(
            "{:?}",
            Vertex::new("my-project", location, None, GoogleTokens::fixed("t"))
        )
    };
    assert!(
        at("global").contains(
            "https://aiplatform.googleapis.com/v1/projects/my-project/locations/global/publishers/google"
        ),
        "{}",
        at("global")
    );
    assert!(
        at("asia-southeast1").contains(
            "https://asia-southeast1-aiplatform.googleapis.com/v1/projects/my-project/locations/asia-southeast1/publishers/google"
        ),
        "{}",
        at("asia-southeast1")
    );
}

#[tokio::test]
async fn the_task_role_is_traded_for_a_service_account_token_once_and_kept() {
    let (sts, sts_fake) = start(Answer::Json(
        json!({"access_token": "federated", "expires_in": 3600}),
    ))
    .await;
    let (iam, iam_fake) = start(Answer::Json(
        json!({"accessToken": "ya29.account", "expireTime": "2026-12-10T10:00:00Z"}),
    ))
    .await;
    let (vertex, vertex_fake) = start(Answer::Json(answer())).await;
    let router = router(
        "http://127.0.0.1:9",
        None,
        Vertex::new(
            "my-project",
            "asia-southeast1",
            Some(&vertex),
            federation(&sts, &iam, Some(ACCOUNT)),
        ),
    );
    for _ in 0..3 {
        let r = send(&router, post(&body(json!({})), &[])).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    assert_eq!(vertex_fake.count(), 3);
    assert_eq!(vertex_fake.last().1["authorization"], "Bearer ya29.account");
    assert_eq!(
        (sts_fake.count(), iam_fake.count()),
        (1, 1),
        "one exchange serves the calls of the next hour"
    );

    // What Google's token service was sent: a form with the pool and the signed proof.
    assert_eq!(sts_fake.last().0, "/v1/token");
    let form: std::collections::HashMap<String, String> =
        url::form_urlencoded::parse(sts_fake.last_raw().as_bytes())
            .into_owned()
            .collect();
    assert_eq!(
        form["grant_type"],
        "urn:ietf:params:oauth:grant-type:token-exchange"
    );
    assert_eq!(form["audience"], AUDIENCE);
    assert_eq!(
        form["subject_token_type"],
        "urn:ietf:params:aws:token-type:aws4_request"
    );
    assert_eq!(
        form["requested_token_type"],
        "urn:ietf:params:oauth:token-type:access_token"
    );
    assert_eq!(
        form["scope"],
        "https://www.googleapis.com/auth/cloud-platform"
    );
    // The proof is percent encoded once more inside the form.
    let proof: String =
        url::form_urlencoded::parse(format!("p={}", form["subject_token"]).as_bytes())
            .next()
            .unwrap()
            .1
            .into_owned();
    let proof: Value = serde_json::from_str(&proof).unwrap();
    assert_eq!(
        proof["url"],
        "https://sts.ap-southeast-1.amazonaws.com/?Action=GetCallerIdentity&Version=2011-06-15"
    );
    assert!(
        !sts_fake.last_raw().contains("aws-secret-key"),
        "the secret key signs and is never sent"
    );

    // The federated token asks for the service account's.
    let (uri, headers, sent) = iam_fake.last();
    assert_eq!(
        uri,
        format!("/v1/projects/-/serviceAccounts/{ACCOUNT}:generateAccessToken")
    );
    assert_eq!(headers["authorization"], "Bearer federated");
    assert_eq!(
        sent["scope"],
        json!(["https://www.googleapis.com/auth/cloud-platform"])
    );
}

#[tokio::test]
async fn without_a_service_account_the_federated_token_is_the_one_used() {
    let (sts, _sts_fake) = start(Answer::Json(
        json!({"access_token": "federated", "expires_in": 3600}),
    ))
    .await;
    let (vertex, vertex_fake) = start(Answer::Json(answer())).await;
    let router = router(
        "http://127.0.0.1:9",
        None,
        Vertex::new(
            "my-project",
            "global",
            Some(&vertex),
            federation(&sts, "http://127.0.0.1:9", None),
        ),
    );
    let r = send(&router, post(&body(json!({})), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(vertex_fake.last().1["authorization"], "Bearer federated");
}

#[tokio::test]
async fn a_refused_exchange_is_the_provider_being_unavailable_and_is_not_asked_again_at_once() {
    let (sts, sts_fake) = start(Answer::Status(
        400,
        json!({"error": "invalid_grant", "error_description": "the role is not allowed"}),
        None,
    ))
    .await;
    let (vertex, vertex_fake) = start(Answer::Json(answer())).await;
    // The router has a Gemini API key too. It is not a silent way around Vertex AI.
    let (studio, studio_fake) = start(Answer::Json(answer())).await;
    let router = router(
        &studio,
        Some("studio-key"),
        Vertex::new(
            "my-project",
            "global",
            Some(&vertex),
            federation(&sts, "http://127.0.0.1:9", Some(ACCOUNT)),
        ),
    );
    for _ in 0..2 {
        let r = send(&router, post(&body(json!({})), &[])).await;
        assert_eq!(
            (r.status.as_u16(), r.json()["error"]["code"].as_str()),
            (502, Some("provider_unavailable")),
            "{}",
            r.body
        );
        assert!(
            !r.body.contains("the role is not allowed"),
            "Google's words stay in the log"
        );
    }
    assert_eq!(sts_fake.count(), 1, "the second call does not ask again");
    assert_eq!((vertex_fake.count(), studio_fake.count()), (0, 0));
}

#[tokio::test]
async fn a_token_vertex_refuses_is_dropped_and_asked_again() {
    let (sts, sts_fake) = start(Answer::Json(
        json!({"access_token": "federated", "expires_in": 3600}),
    ))
    .await;
    let (vertex, vertex_fake) = start(Answer::Status(
        401,
        json!({"error": {"code": 401, "status": "UNAUTHENTICATED", "message": "token expired"}}),
        None,
    ))
    .await;
    let router = router(
        "http://127.0.0.1:9",
        None,
        Vertex::new(
            "my-project",
            "global",
            Some(&vertex),
            federation(&sts, "http://127.0.0.1:9", None),
        ),
    );
    let r = send(&router, post(&body(json!({})), &[])).await;
    assert_ne!(r.status, 200);
    assert!(!r.body.contains("token expired"), "{}", r.body);
    vertex_fake.set(Answer::Json(answer()));
    let r = send(&router, post(&body(json!({})), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(sts_fake.count(), 2, "a new token was asked for");
}
