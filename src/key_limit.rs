//! The limits an owner sets on an API key (`grt_...`): daily, weekly and monthly, kept and
//! enforced by billing (its `docs/api-key-limits.md`). The router only says which key a request
//! came with, and turns a refusal into an answer a client and its SDK understand.
//!
//! - A limit that is used up, or a request larger than what is left of it, is 429 `billing_error`
//!   `key_limit_exceeded` with `x-should-retry: false` and `Retry-After` until the period resets:
//!   asking again before then cannot pass, so an SDK must not retry.
//! - Room taken for now by the key's other requests still running is 429 `rate_limit_error`
//!   `key_limit_held` with a short `Retry-After` and no `x-should-retry`: it frees within moments,
//!   so an SDK retrying is right.
//!
//! Both come before any provider is called and before a stream opens: always a status, never an
//! error inside a stream.

use axum::http::StatusCode;
use serde_json::json;

use crate::error::ApiError;
use crate::meter::{KeyLimitReached, KeyLimitRefusal};

const MICRO_PER_CREDIT: i64 = 1_000_000;

/// The `grt_` key a request came with, as billing verified it. Put on the request by the guard.
#[derive(Debug, Clone)]
pub struct UsedKey {
    /// The key's id in billing.
    pub id: String,
    /// A limit of the key that is used up, when billing said so on `keys/verify`.
    pub limit_reached: Option<KeyLimitReached>,
}

/// Credits as a person reads them: whole with thousands separators from 100 up, two decimals
/// under it (a request often costs less than one credit, and "0 credits left" would be wrong).
fn credits(micro: i64) -> String {
    let micro = micro.max(0);
    let whole = micro / MICRO_PER_CREDIT;
    if whole < 100 {
        let cents = (micro % MICRO_PER_CREDIT) / 10_000;
        return format!("{whole}.{cents:02}");
    }
    let digits = whole.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Days since 1970-01-01 of a civil date (Howard Hinnant's algorithm), and back.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

/// `2026-12-23T17:00:00Z` as a person in Indonesia reads it: `00.00 WIB, 24 Dec 2026`. Anything
/// that is not such a UTC time is given back as it came.
#[must_use]
pub fn wib(resets_at: &str) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let text = || -> Option<String> {
        let minutes = reset_unix(resets_at)?.div_euclid(60) + 7 * 60;
        let (y, m, day) = civil_from_days(minutes.div_euclid(1440));
        let in_day = minutes.rem_euclid(1440);
        let month = MONTHS.get(usize::try_from(m - 1).ok()?)?;
        Some(format!(
            "{:02}.{:02} WIB, {day} {month} {y}",
            in_day / 60,
            in_day % 60
        ))
    };
    text().unwrap_or_else(|| resets_at.to_owned())
}

fn where_to_change(console_url: Option<&str>) -> String {
    match console_url {
        Some(url) => format!("; the owner of the key can change it at {url}/keys"),
        None => String::new(),
    }
}

/// The answer to a hold billing refused for a limit of the key.
#[must_use]
pub fn refusal_error(r: &KeyLimitRefusal, console_url: Option<&str>) -> ApiError {
    let period = r.period.as_str();
    let error = if r.code == "key_limit_held" {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "key_limit_held",
            format!(
                "the {period} limit of this API key is taken for now by its requests still running; try again in a few seconds"
            ),
        )
        .with_retry_after(Some(r.retry_after_secs))
    } else {
        let when = wib(&r.resets_at);
        let why = if r.reason == "too_large" {
            format!(
                "this request may cost up to {} credits, more than the {} credits left of the {period} limit of this API key; lower max_tokens or wait for the reset at {when}",
                credits(r.requested_micro),
                credits(r.available_micro),
            )
        } else {
            format!(
                "the {period} limit of this API key is used up ({} of {} credits); it resets at {when}",
                credits(r.used_micro),
                credits(r.limit_micro),
            )
        };
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "billing_error",
            "key_limit_exceeded",
            format!("{why}{}", where_to_change(console_url)),
        )
        .with_retry_after(Some(r.retry_after_secs))
        .without_retry()
    };
    error
        .with_extra("period", json!(r.period))
        .with_extra("reason", json!(r.reason))
        .with_extra("requested_micro", json!(r.requested_micro))
        .with_extra("used_micro", json!(r.used_micro))
        .with_extra("held_micro", json!(r.held_micro))
        .with_extra("limit_micro", json!(r.limit_micro))
        .with_extra("available_micro", json!(r.available_micro))
        .with_extra("resets_at", json!(r.resets_at))
        .with_extra("resumable", json!(false))
}

/// The answer to a request on the caller's own provider key (no hold) with a key whose limit is
/// used up. `secs_to_reset` comes from the reset time and the clock of this router.
#[must_use]
pub fn reached_error(r: &KeyLimitReached, now_unix: i64, console_url: Option<&str>) -> ApiError {
    let secs = reset_unix(&r.resets_at).map_or(60, |at| (at - now_unix).max(1));
    refusal_error(
        &KeyLimitRefusal {
            code: "key_limit_exceeded",
            period: r.period.clone(),
            reason: "used_up".into(),
            requested_micro: 0,
            used_micro: r.used_micro,
            held_micro: 0,
            limit_micro: r.limit_micro,
            available_micro: 0,
            resets_at: r.resets_at.clone(),
            retry_after_secs: u64::try_from(secs).unwrap_or(60),
        },
        console_url,
    )
}

/// Unix seconds of `YYYY-MM-DDTHH:MM:SSZ`.
fn reset_unix(at: &str) -> Option<i64> {
    let (date, time) = at.strip_suffix('Z')?.split_once('T')?;
    let mut d = date.split('-').map(str::parse::<i64>);
    let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let mut t = time.split(':');
    let h: i64 = t.next()?.parse().ok()?;
    let mi: i64 = t.next()?.parse().ok()?;
    let s: i64 = t
        .next()
        .and_then(|s| s.split('.').next()?.parse().ok())
        .unwrap_or(0);
    Some(days_from_civil(y, m, day) * 86_400 + h * 3600 + mi * 60 + s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;

    fn refusal(code: &'static str, reason: &str) -> KeyLimitRefusal {
        KeyLimitRefusal {
            code,
            period: "daily".into(),
            reason: reason.into(),
            requested_micro: 32_200 * MICRO_PER_CREDIT,
            used_micro: 50_000 * MICRO_PER_CREDIT,
            held_micro: 0,
            limit_micro: 50_000 * MICRO_PER_CREDIT,
            available_micro: 0,
            resets_at: "2026-12-23T17:00:00Z".into(),
            retry_after_secs: 25_200,
        }
    }

    #[test]
    fn small_amounts_keep_their_cents() {
        assert_eq!(credits(960_415), "0.96");
        assert_eq!(credits(3_338_331), "3.33");
        assert_eq!(credits(99_990_000), "99.99");
        assert_eq!(credits(100 * MICRO_PER_CREDIT), "100");
        assert_eq!(credits(50_000 * MICRO_PER_CREDIT), "50,000");
        assert_eq!(credits(-5), "0.00");
    }

    #[test]
    fn resets_read_in_wib() {
        assert_eq!(wib("2026-12-23T17:00:00Z"), "00.00 WIB, 24 Dec 2026");
        assert_eq!(wib("2026-12-31T17:00:00Z"), "00.00 WIB, 1 Jan 2027");
        assert_eq!(wib("2028-02-28T17:00:00Z"), "00.00 WIB, 29 Feb 2028");
        assert_eq!(wib("not a time"), "not a time");
        assert_eq!(
            reset_unix("1970-01-02T00:00:00Z"),
            Some(86_400),
            "the epoch arithmetic"
        );
    }

    #[test]
    fn a_used_up_limit_is_429_that_no_sdk_retries_until_the_reset() {
        let e = refusal_error(
            &refusal("key_limit_exceeded", "used_up"),
            Some("https://console.example.com"),
        );
        let body = e.body();
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.starts_with("key_limit_exceeded: the daily limit of this API key is used up (50,000 of 50,000 credits); it resets at 00.00 WIB, 24 Dec 2026"), "{message}");
        assert!(message.ends_with("https://console.example.com/keys"));
        assert_eq!(body["error"]["type"], "billing_error");
        assert_eq!(body["error"]["resumable"], false);
        let res = e.into_response();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(res.headers()["retry-after"], "25200");
        assert_eq!(res.headers()["x-should-retry"], "false");
    }

    #[test]
    fn a_request_larger_than_what_is_left_says_so() {
        let mut r = refusal("key_limit_exceeded", "too_large");
        r.available_micro = 20_000 * MICRO_PER_CREDIT;
        let message = refusal_error(&r, None).body()["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(
            message.contains("up to 32,200 credits, more than the 20,000 credits left"),
            "{message}"
        );
        assert!(!message.contains("console"));
    }

    #[test]
    fn room_held_by_running_requests_is_worth_a_retry() {
        let mut r = refusal("key_limit_held", "held");
        r.retry_after_secs = 5;
        let res = refusal_error(&r, None).into_response();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(res.headers()["retry-after"], "5");
        assert!(!res.headers().contains_key("x-should-retry"));
    }

    #[test]
    fn a_reached_limit_waits_until_its_reset() {
        let r = KeyLimitReached {
            period: "monthly".into(),
            used_micro: 10 * MICRO_PER_CREDIT,
            limit_micro: 10 * MICRO_PER_CREDIT,
            resets_at: "1970-01-02T00:00:00Z".into(),
        };
        let res = reached_error(&r, 86_400 - 90, None).into_response();
        assert_eq!(res.headers()["retry-after"], "90");
        assert_eq!(res.headers()["x-should-retry"], "false");
    }
}
