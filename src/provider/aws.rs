//! What a call to AWS needs and the router does not get from a crate: the credentials of the
//! task role, and the SigV4 signature of a request. Only what the router signs: one `POST` with a
//! JSON body to Amazon Bedrock's OpenAI compatible endpoint, and the `GetCallerIdentity` request
//! Google takes as proof of the task role (`provider/google.rs`). No static access key is ever read.
//!
//! On ECS and Fargate the credentials of the task role are served inside the task, at
//! `http://169.254.170.2$AWS_CONTAINER_CREDENTIALS_RELATIVE_URI`. They rotate, so they are asked
//! again every few minutes and never stored anywhere else.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio::time::Instant;

/// How long fetched credentials are used before they are asked again. Far under their lifetime
/// (hours), so a rotated role is picked up without reading the expiry.
const KEEP: Duration = Duration::from_secs(300);
const ECS_HOST: &str = "http://169.254.170.2";

/// Temporary credentials of a role. `Debug` shows nothing of them.
#[derive(Clone, PartialEq, Eq)]
pub struct AwsKeys {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl fmt::Debug for AwsKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AwsKeys(<redacted>)")
    }
}

/// Where the credentials of the task role come from.
pub struct AwsCredentials {
    source: Source,
    cache: Mutex<Option<(Instant, AwsKeys)>>,
}

enum Source {
    /// The container credentials endpoint, with the token it wants when it is not the ECS one.
    Container { url: String, token: Option<String> },
    /// Fixed keys, for tests.
    Fixed(AwsKeys),
}

impl fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.source {
            Source::Container { .. } => "container",
            Source::Fixed(_) => "fixed",
        };
        f.debug_struct("AwsCredentials")
            .field("source", &kind)
            .finish()
    }
}

/// Where a task reads the credentials of its role, from the variables ECS sets in the container:
/// the address, and the token it wants when it is not the ECS one. `None` outside a task.
#[derive(Clone, PartialEq, Eq)]
pub struct TaskRole {
    pub url: String,
    pub token: Option<String>,
}

impl fmt::Debug for TaskRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TaskRole(..)")
    }
}

impl TaskRole {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let set = |name: &str| get(name).filter(|v| !v.trim().is_empty());
        let (url, token) = match set("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI") {
            Some(path) if path.starts_with('/') => (format!("{ECS_HOST}{path}"), None),
            Some(_) => return None,
            None => (
                set("AWS_CONTAINER_CREDENTIALS_FULL_URI")?,
                set("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
            ),
        };
        Some(Self { url, token })
    }
}

impl AwsCredentials {
    pub fn task_role(role: TaskRole) -> Self {
        Self {
            source: Source::Container {
                url: role.url,
                token: role.token,
            },
            cache: Mutex::new(None),
        }
    }

    pub fn fixed(keys: AwsKeys) -> Self {
        Self {
            source: Source::Fixed(keys),
            cache: Mutex::new(None),
        }
    }

    /// The credentials to sign with now. `None` when the endpoint did not give any.
    pub async fn keys(&self, http: &reqwest::Client) -> Option<AwsKeys> {
        let (url, token) = match &self.source {
            Source::Fixed(keys) => return Some(keys.clone()),
            Source::Container { url, token } => (url, token),
        };
        let mut cache = self.cache.lock().await;
        if let Some((at, keys)) = cache.as_ref()
            && at.elapsed() < KEEP
        {
            return Some(keys.clone());
        }
        let mut req = http.get(url).timeout(Duration::from_secs(2));
        if let Some(t) = token {
            req = req.header("authorization", t);
        }
        let fetched = match req.send().await {
            Ok(res) if res.status().is_success() => res.json::<serde_json::Value>().await.ok(),
            _ => None,
        }
        .and_then(|v| {
            Some(AwsKeys {
                access_key_id: v["AccessKeyId"].as_str()?.to_owned(),
                secret_access_key: v["SecretAccessKey"].as_str()?.to_owned(),
                session_token: v["Token"].as_str().map(str::to_owned),
            })
        });
        match fetched {
            Some(keys) => {
                *cache = Some((Instant::now(), keys.clone()));
                Some(keys)
            }
            None => {
                tracing::warn!(
                    target: "graphrt_router::provider",
                    "the task role credentials could not be read"
                );
                // Credentials that were good a moment ago still are: a blip of the endpoint
                // does not stop the calls.
                cache.as_ref().map(|(_, keys)| keys.clone())
            }
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    // HMAC takes a key of any length, so this cannot fail; an empty MAC would only make the
    // signature wrong, which AWS refuses.
    Hmac::<Sha256>::new_from_slice(key)
        .map(|mut mac| {
            mac.update(data);
            mac.finalize().into_bytes().to_vec()
        })
        .unwrap_or_default()
}

/// `(YYYYMMDD, YYYYMMDDTHHMMSSZ)` of a moment, in UTC.
pub fn amz_date(at: SystemTime) -> (String, String) {
    let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm), all in u64: the era
    // starts on 0000-03-01.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let date = format!("{year:04}{month:02}{day:02}");
    let stamp = format!(
        "{date}T{:02}{:02}{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    );
    (date, stamp)
}

/// One request to sign.
pub struct ToSign<'a> {
    pub method: &'a str,
    pub host: &'a str,
    /// The path as it is sent, made of unreserved characters and `/` only.
    pub path: &'a str,
    /// The query string as it is sent, already in canonical form (names in order, values
    /// encoded), or empty.
    pub query: &'a str,
    /// Headers to sign next to `host` and the `x-amz-*` ones: lowercase names. The caller sends
    /// them itself.
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
    pub region: &'a str,
    pub service: &'a str,
}

/// The headers that sign a request (SigV4): `x-amz-date`, `authorization`, and
/// `x-amz-security-token` for temporary credentials. `host` is signed too and is the one the
/// client sends anyway.
pub fn sign(req: &ToSign<'_>, keys: &AwsKeys, at: SystemTime) -> Vec<(&'static str, String)> {
    let (date, stamp) = amz_date(at);
    let mut headers: Vec<(&str, &str)> = vec![("host", req.host), ("x-amz-date", &stamp)];
    if let Some(token) = &keys.session_token {
        headers.push(("x-amz-security-token", token));
    }
    headers.extend_from_slice(req.headers);
    // SigV4 wants the signed headers in the order of their names.
    headers.sort_by(|a, b| a.0.cmp(b.0));
    let canonical_headers: String = headers
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", value.trim()))
        .collect();
    let signed: Vec<&str> = headers.iter().map(|(name, _)| *name).collect();
    let signed = signed.join(";");
    let canonical = format!(
        "{}\n{}\n{}\n{canonical_headers}\n{signed}\n{}",
        req.method,
        req.path,
        req.query,
        sha256_hex(req.body)
    );
    let scope = format!("{date}/{}/{}/aws4_request", req.region, req.service);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let key = signing_key(&keys.secret_access_key, &date, req.region, req.service);
    let signature = hex(&hmac(&key, to_sign.as_bytes()));
    let mut out = vec![
        ("x-amz-date", stamp.clone()),
        (
            "authorization",
            format!(
                "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
                keys.access_key_id
            ),
        ),
    ];
    if let Some(token) = &keys.session_token {
        out.push(("x-amz-security-token", token.clone()));
    }
    out
}

fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> Vec<u8> {
    let k = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, service.as_bytes());
    hmac(&k, b"aws4_request")
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";

    fn keys(token: Option<&str>) -> AwsKeys {
        AwsKeys {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: SECRET.into(),
            session_token: token.map(str::to_owned),
        }
    }

    #[test]
    fn the_signing_key_is_the_one_of_the_aws_documentation() {
        // "Examples of how to derive a signing key for Signature Version 4".
        assert_eq!(
            hex(&signing_key(SECRET, "20120215", "us-east-1", "iam")),
            "f4780e2d9f65fa895f9c67b32ce1baf0b0d8a43505a000a1a9e090d414db404d"
        );
    }

    #[test]
    fn a_request_is_signed_like_the_aws_test_suite() {
        // get-vanilla of the SigV4 test suite: GET / at 2015-08-30T12:36:00Z, service "service".
        let at = UNIX_EPOCH + Duration::from_secs(1_440_938_160);
        assert_eq!(
            amz_date(at),
            ("20150830".to_owned(), "20150830T123600Z".to_owned())
        );
        let req = ToSign {
            method: "GET",
            host: "example.amazonaws.com",
            path: "/",
            query: "",
            headers: &[],
            body: b"",
            region: "us-east-1",
            service: "service",
        };
        let headers = sign(&req, &keys(None), at);
        let auth = &headers
            .iter()
            .find(|(n, _)| *n == "authorization")
            .unwrap()
            .1;
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, \
             Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        assert!(headers.iter().all(|(n, _)| *n != "x-amz-security-token"));
    }

    #[test]
    fn a_session_token_is_sent_and_signed() {
        let at = UNIX_EPOCH + Duration::from_secs(1_440_938_160);
        let req = ToSign {
            method: "POST",
            host: "bedrock-runtime.ap-southeast-3.amazonaws.com",
            path: "/openai/v1/chat/completions",
            query: "",
            headers: &[],
            body: br#"{"model":"m"}"#,
            region: "ap-southeast-3",
            service: "bedrock",
        };
        let with = sign(&req, &keys(Some("TOKEN")), at);
        let auth = &with.iter().find(|(n, _)| *n == "authorization").unwrap().1;
        assert!(auth.contains("/20150830/ap-southeast-3/bedrock/aws4_request"));
        assert!(auth.contains("SignedHeaders=host;x-amz-date;x-amz-security-token"));
        assert!(with.contains(&("x-amz-security-token", "TOKEN".to_owned())));
        // Another body is another signature.
        let other = sign(&ToSign { body: b"{}", ..req }, &keys(Some("TOKEN")), at);
        assert_ne!(with[1].1, other[1].1);
    }

    #[test]
    fn a_query_and_more_headers_are_signed_in_the_order_of_their_names() {
        // get-vanilla-query-order-key-case of the SigV4 test suite: the query is part of what is
        // signed.
        let at = UNIX_EPOCH + Duration::from_secs(1_440_938_160);
        let req = ToSign {
            method: "GET",
            host: "example.amazonaws.com",
            path: "/",
            query: "Param1=value1&Param2=value2",
            headers: &[],
            body: b"",
            region: "us-east-1",
            service: "service",
        };
        let auth = |r: &ToSign<'_>, k: &AwsKeys| {
            sign(r, k, at)
                .into_iter()
                .find(|(n, _)| *n == "authorization")
                .unwrap()
                .1
        };
        assert!(
            auth(&req, &keys(None)).ends_with(
                "Signature=b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500"
            ),
            "{}",
            auth(&req, &keys(None))
        );
        // A header of the caller is signed, between the others by name, and changes the signature.
        let more = ToSign {
            headers: &[("x-goog-cloud-target-resource", "//iam.googleapis.com/x")],
            ..req
        };
        let with = auth(&more, &keys(Some("TOKEN")));
        assert!(
            with.contains(
                "SignedHeaders=host;x-amz-date;x-amz-security-token;x-goog-cloud-target-resource"
            ),
            "{with}"
        );
        let plain = ToSign {
            headers: &[],
            ..more
        };
        assert_ne!(with, auth(&plain, &keys(Some("TOKEN"))));
    }

    #[test]
    fn dates_around_a_leap_day_and_a_year_end() {
        let at = |secs: u64| amz_date(UNIX_EPOCH + Duration::from_secs(secs)).1;
        assert_eq!(at(0), "19700101T000000Z");
        assert_eq!(at(1_709_164_800), "20240229T000000Z");
        assert_eq!(at(1_798_761_599), "20261231T235959Z");
        assert_eq!(at(1_798_761_600), "20270101T000000Z");
    }

    #[test]
    fn the_task_role_address_comes_from_what_ecs_sets_and_keys_never_print() {
        assert!(TaskRole::from_lookup(|_| None).is_none());
        let ecs = TaskRole::from_lookup(|k| {
            (k == "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI").then(|| "/v2/credentials/abc".into())
        })
        .unwrap();
        assert_eq!(ecs.url, "http://169.254.170.2/v2/credentials/abc");
        assert!(ecs.token.is_none());
        // A relative address that is not a path is not turned into a request somewhere else.
        assert!(
            TaskRole::from_lookup(|k| {
                (k == "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI").then(|| "@evil.example/x".into())
            })
            .is_none()
        );
        let full = TaskRole::from_lookup(|k| match k {
            "AWS_CONTAINER_CREDENTIALS_FULL_URI" => Some("http://127.0.0.1:9/creds".into()),
            "AWS_CONTAINER_AUTHORIZATION_TOKEN" => Some("SECRET-TOKEN".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(full.token.as_deref(), Some("SECRET-TOKEN"));
        assert!(!format!("{full:?}").contains("SECRET"));
        let shown = format!(
            "{:?} {:?}",
            keys(Some("TOKEN")),
            AwsCredentials::fixed(keys(None))
        );
        assert!(
            !shown.contains("wJalr") && !shown.contains("TOKEN"),
            "{shown}"
        );
    }
}
