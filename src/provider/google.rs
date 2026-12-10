//! Access tokens for Google Cloud (Vertex AI) without a key file.
//!
//! In production the router runs on AWS, so it proves who it is with its ECS task role
//! (workload identity federation): it signs an AWS `GetCallerIdentity` request without sending
//! it, Google's security token service sends it to AWS itself, sees the role, and answers with a
//! token of the workload identity pool. That token is then traded for one of a service account
//! (`roles/aiplatform.user`), when one is named. Nothing long lived is stored anywhere.
//!
//! A fixed token (`VERTEX_ACCESS_TOKEN`) is for a local run and for tests: it lasts an hour.

use std::fmt;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::aws::{self, AwsCredentials};

pub const STS_URL: &str = "https://sts.googleapis.com/v1/token";
pub const IAM_CREDENTIALS_URL: &str = "https://iamcredentials.googleapis.com";
const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
/// A token is asked again this long before Google would stop taking it.
const MARGIN: Duration = Duration::from_secs(300);
/// The lifetime asked of a service account token, and assumed of a federated one that names
/// none.
const LIFETIME: Duration = Duration::from_secs(3600);
/// After a failed exchange the next one waits this long: a broken setup must not turn every
/// request into three calls to AWS and Google.
const RETRY_AFTER: Duration = Duration::from_secs(5);

/// The AWS side and the Google side of the federation.
pub struct AwsFederation {
    /// The task role. `None` outside an ECS task: no token can be had.
    pub credentials: Option<AwsCredentials>,
    /// The AWS region whose STS is named in the signed request.
    pub region: String,
    /// The workload identity pool provider, as
    /// `//iam.googleapis.com/projects/<number>/locations/global/workloadIdentityPools/<pool>/providers/<provider>`.
    pub audience: String,
    /// The service account whose token is used. Without one the federated token itself is.
    pub service_account: Option<String>,
    /// Google's token endpoints. Only a test changes them.
    pub sts_url: String,
    pub iam_url: String,
}

impl AwsFederation {
    pub fn new(
        credentials: Option<AwsCredentials>,
        region: impl Into<String>,
        audience: impl Into<String>,
        service_account: Option<String>,
    ) -> Self {
        Self {
            credentials,
            region: region.into(),
            audience: audience.into(),
            service_account,
            sts_url: STS_URL.to_owned(),
            iam_url: IAM_CREDENTIALS_URL.to_owned(),
        }
    }
}

enum Source {
    Fixed(String),
    Aws(Box<AwsFederation>),
}

#[derive(Default)]
struct Cache {
    token: Option<(Instant, String)>,
    failed_at: Option<Instant>,
}

/// Where the router's Google access token comes from. `Debug` shows nothing of it.
pub struct GoogleTokens {
    source: Source,
    cache: Mutex<Cache>,
}

impl fmt::Debug for GoogleTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.source {
            Source::Fixed(_) => "fixed",
            Source::Aws(_) => "aws federation",
        };
        f.debug_struct("GoogleTokens")
            .field("source", &kind)
            .finish()
    }
}

impl GoogleTokens {
    pub fn fixed(token: impl Into<String>) -> Self {
        Self {
            source: Source::Fixed(token.into()),
            cache: Mutex::new(Cache::default()),
        }
    }

    pub fn aws(federation: AwsFederation) -> Self {
        Self {
            source: Source::Aws(Box::new(federation)),
            cache: Mutex::new(Cache::default()),
        }
    }

    /// The token to call Google with now. `None` when none could be had; why is in the log.
    pub async fn token(&self, http: &reqwest::Client) -> Option<String> {
        let federation = match &self.source {
            Source::Fixed(token) => return Some(token.clone()),
            Source::Aws(f) => f,
        };
        let mut cache = self.cache.lock().await;
        if let Some((until, token)) = cache.token.as_ref()
            && Instant::now() < *until
        {
            return Some(token.clone());
        }
        if cache.failed_at.is_some_and(|at| at.elapsed() < RETRY_AFTER) {
            return None;
        }
        match exchange(federation, http).await {
            Ok((token, lifetime)) => {
                let keep = lifetime.saturating_sub(MARGIN).max(Duration::from_secs(60));
                *cache = Cache {
                    token: Some((Instant::now() + keep, token.clone())),
                    failed_at: None,
                };
                Some(token)
            }
            Err(step) => {
                tracing::warn!(
                    target: "graphrt_router::provider",
                    step = step.step,
                    status = step.status,
                    reason = step.reason.as_deref().unwrap_or(""),
                    detail = step.detail.as_deref().unwrap_or(""),
                    "no Google access token for Vertex AI"
                );
                *cache = Cache {
                    token: None,
                    failed_at: Some(Instant::now()),
                };
                None
            }
        }
    }

    /// Google refused the token: the next call asks for a new one.
    pub async fn forget(&self) {
        self.cache.lock().await.token = None;
    }
}

/// Where an exchange stopped. `reason` is Google's error code (`invalid_grant`,
/// `PERMISSION_DENIED`) and `detail` the start of its own sentence about it, for whoever sets
/// the federation up. Neither holds a token or a key.
struct Stopped {
    step: &'static str,
    status: u16,
    reason: Option<String>,
    detail: Option<String>,
}

impl Stopped {
    fn at(step: &'static str) -> Self {
        Self {
            step,
            status: 0,
            reason: None,
            detail: None,
        }
    }
}

async fn exchange(
    f: &AwsFederation,
    http: &reqwest::Client,
) -> Result<(String, Duration), Stopped> {
    let credentials = f.credentials.as_ref().ok_or(Stopped::at("no task role"))?;
    let keys = credentials
        .keys(http)
        .await
        .ok_or(Stopped::at("task role credentials"))?;
    let subject = subject_token(&f.region, &f.audience, &keys, SystemTime::now());
    let res = http
        .post(&f.sts_url)
        .timeout(Duration::from_secs(10))
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("audience", f.audience.as_str()),
            ("scope", SCOPE),
            (
                "requested_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
            (
                "subject_token_type",
                "urn:ietf:params:aws:token-type:aws4_request",
            ),
            ("subject_token", subject.as_str()),
        ])
        .send()
        .await
        .map_err(|_| Stopped::at("token exchange"))?;
    let body = read(res, "token exchange", |b| {
        (b["error"].as_str(), b["error_description"].as_str())
    })
    .await?;
    let federated = body["access_token"]
        .as_str()
        .ok_or(Stopped::at("token exchange"))?
        .to_owned();
    let Some(account) = &f.service_account else {
        let lifetime = body["expires_in"]
            .as_u64()
            .map_or(LIFETIME, Duration::from_secs);
        return Ok((federated, lifetime));
    };
    let url = format!(
        "{}/v1/projects/-/serviceAccounts/{account}:generateAccessToken",
        f.iam_url.trim_end_matches('/')
    );
    let res = http
        .post(url)
        .timeout(Duration::from_secs(10))
        .bearer_auth(&federated)
        .json(&json!({ "scope": [SCOPE], "lifetime": format!("{}s", LIFETIME.as_secs()) }))
        .send()
        .await
        .map_err(|_| Stopped::at("service account token"))?;
    let body = read(res, "service account token", |b| {
        (
            b["error"]["status"].as_str(),
            b["error"]["message"].as_str(),
        )
    })
    .await?;
    let token = body["accessToken"]
        .as_str()
        .ok_or(Stopped::at("service account token"))?
        .to_owned();
    Ok((token, LIFETIME))
}

async fn read(
    res: reqwest::Response,
    step: &'static str,
    why: impl Fn(&Value) -> (Option<&str>, Option<&str>),
) -> Result<Value, Stopped> {
    let status = res.status();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(body);
    }
    let (reason, detail) = why(&body);
    Err(Stopped {
        step,
        status: status.as_u16(),
        reason: reason.map(|r| r.chars().take(64).collect()),
        detail: detail.map(|d| d.chars().take(200).collect()),
    })
}

/// What Google's token service takes as proof of an AWS role: a signed `GetCallerIdentity`
/// request, described as JSON and percent encoded. Google sends it to AWS; the router never
/// does. The audience is one of the signed headers, so the proof is good for this pool only.
fn subject_token(region: &str, audience: &str, keys: &aws::AwsKeys, at: SystemTime) -> String {
    const QUERY: &str = "Action=GetCallerIdentity&Version=2011-06-15";
    let host = format!("sts.{region}.amazonaws.com");
    let signed = aws::sign(
        &aws::ToSign {
            method: "POST",
            host: &host,
            path: "/",
            query: QUERY,
            headers: &[("x-goog-cloud-target-resource", audience)],
            body: b"",
            region,
            service: "sts",
        },
        keys,
        at,
    );
    let mut headers = vec![
        json!({ "key": "host", "value": host }),
        json!({ "key": "x-goog-cloud-target-resource", "value": audience }),
    ];
    headers.extend(signed.iter().map(|(name, value)| {
        // Spelled as Google's own libraries spell it.
        let key = if *name == "authorization" {
            "Authorization"
        } else {
            name
        };
        json!({ "key": key, "value": value })
    }));
    let request = json!({
        "url": format!("https://{host}/?{QUERY}"),
        "method": "POST",
        "headers": headers,
    });
    percent_encode(&request.to_string())
}

/// Everything but the unreserved characters of RFC 3986, as `%XX`.
fn percent_encode(text: &str) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len() * 3);
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(DIGITS[usize::from(b >> 4)]));
            out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    const AUDIENCE: &str =
        "//iam.googleapis.com/projects/1/locations/global/workloadIdentityPools/p/providers/aws";

    fn keys() -> aws::AwsKeys {
        aws::AwsKeys {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: Some("SESSION".into()),
        }
    }

    fn decode(encoded: &str) -> String {
        let bytes = encoded.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn the_proof_is_a_signed_get_caller_identity_for_this_pool_only() {
        let at = UNIX_EPOCH + Duration::from_secs(1_440_938_160);
        let token = subject_token("ap-southeast-1", AUDIENCE, &keys(), at);
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~%".contains(&b)),
            "percent encoded as a whole"
        );
        let request: Value = serde_json::from_str(&decode(&token)).unwrap();
        assert_eq!(
            request["url"],
            "https://sts.ap-southeast-1.amazonaws.com/?Action=GetCallerIdentity&Version=2011-06-15"
        );
        assert_eq!(request["method"], "POST");
        let header = |name: &str| {
            request["headers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["key"] == name)
                .map(|h| h["value"].as_str().unwrap().to_owned())
                .unwrap_or_default()
        };
        assert_eq!(header("host"), "sts.ap-southeast-1.amazonaws.com");
        assert_eq!(header("x-goog-cloud-target-resource"), AUDIENCE);
        assert_eq!(header("x-amz-date"), "20150830T123600Z");
        assert_eq!(header("x-amz-security-token"), "SESSION");
        let auth = header("Authorization");
        assert!(
            auth.contains("/20150830/ap-southeast-1/sts/aws4_request"),
            "{auth}"
        );
        assert!(
            auth.contains(
                "SignedHeaders=host;x-amz-date;x-amz-security-token;x-goog-cloud-target-resource"
            ),
            "the audience is signed: {auth}"
        );
        // The secret key is what signs; it is not in the proof.
        assert!(!decode(&token).contains("wJalr"));
        // Another pool is another signature.
        let other = subject_token("ap-southeast-1", "//iam.googleapis.com/other", &keys(), at);
        assert_ne!(token, other);
    }

    #[tokio::test]
    async fn a_fixed_token_is_given_as_it_is_and_never_printed() {
        let tokens = GoogleTokens::fixed("ya29.SECRET");
        let http = reqwest::Client::new();
        assert_eq!(tokens.token(&http).await.as_deref(), Some("ya29.SECRET"));
        tokens.forget().await;
        assert_eq!(tokens.token(&http).await.as_deref(), Some("ya29.SECRET"));
        assert!(!format!("{tokens:?}").contains("SECRET"));
    }

    #[tokio::test]
    async fn outside_a_task_there_is_no_token_and_no_call() {
        let tokens = GoogleTokens::aws(AwsFederation {
            // Nothing listens here: a call would fail the test by taking its time.
            sts_url: "http://127.0.0.1:9/token".into(),
            iam_url: "http://127.0.0.1:9".into(),
            ..AwsFederation::new(None, "ap-southeast-1", AUDIENCE, None)
        });
        assert!(tokens.token(&reqwest::Client::new()).await.is_none());
    }
}
