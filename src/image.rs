//! Pictures in a chat request (`{"type": "image_url", "image_url": {"url", "detail"}}`).
//!
//! The router never downloads a picture. A data URL is checked here (type, size, that the bytes
//! really are that type) and sent on inline; an `https` address is checked (no private or local
//! host, no credentials in it) and handed to a provider that fetches URLs itself. Because the
//! router makes no request to the address, a client cannot point it at an internal service.
//!
//! Nothing here puts a picture or an address in an error message or a log line.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::Url;
use serde_json::Value;

use crate::config::Limits;
use crate::error::ApiError;
use crate::provider::{Image, ImageSource};

/// MIME types a picture may have. Every provider of the router takes these four.
pub const ALLOWED_MIME: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

/// Longest address accepted.
const MAX_URL_BYTES: usize = 2048;

fn bad(code: &'static str, message: &str) -> ApiError {
    ApiError::invalid_request(code, message.to_owned())
}

/// Turn the `image_url` of a content part into an [`Image`] sitting at byte `at` of the text.
pub fn parse(raw: Option<&Value>, at: usize, limits: &Limits) -> Result<Image, ApiError> {
    let raw = raw.ok_or_else(|| bad("invalid_image", "an image_url part needs image_url"))?;
    let (url, detail) = match raw {
        Value::String(u) => (u.as_str(), None),
        Value::Object(o) => (
            o.get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| bad("invalid_image", "image_url needs a url"))?,
            match o.get("detail") {
                None | Some(Value::Null) => None,
                Some(Value::String(d)) if ["low", "high", "auto"].contains(&d.as_str()) => {
                    Some(d.clone())
                }
                Some(_) => {
                    return Err(bad(
                        "invalid_image",
                        "image_url.detail must be low, high or auto",
                    ));
                }
            },
        ),
        _ => {
            return Err(bad(
                "invalid_image",
                "image_url must be an object with a url",
            ));
        }
    };
    let source = if let Some(rest) = url.strip_prefix("data:") {
        data_source(rest, limits)?
    } else {
        ImageSource::Url(check_https(url)?)
    };
    Ok(Image { at, source, detail })
}

fn data_source(rest: &str, limits: &Limits) -> Result<ImageSource, ApiError> {
    let (head, payload) = rest.split_once(',').ok_or_else(|| {
        bad(
            "invalid_image",
            "a data URL looks like data:image/png;base64,<data>",
        )
    })?;
    let mut parts = head.split(';');
    let mime = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    if parts.next().map(str::trim) != Some("base64") || parts.next().is_some() {
        return Err(bad(
            "invalid_image",
            "a data URL image must be base64 encoded, with no other parameter",
        ));
    }
    if !ALLOWED_MIME.contains(&mime.as_str()) {
        return Err(ApiError::invalid_request(
            "unsupported_image_type",
            format!("image type must be one of: {}", ALLOWED_MIME.join(", ")),
        ));
    }
    // Decoded size is 3/4 of the text: refuse an oversized one before decoding it.
    let max = limits.max_image_bytes;
    if payload.len() / 4 * 3 > max.saturating_add(3) {
        return Err(too_large(max));
    }
    let bytes = STANDARD
        .decode(payload.as_bytes())
        .map_err(|_| bad("invalid_image", "the image is not valid base64"))?;
    if bytes.is_empty() {
        return Err(bad("invalid_image", "the image is empty"));
    }
    if bytes.len() > max {
        return Err(too_large(max));
    }
    if sniff(&bytes) != Some(mime.as_str()) {
        return Err(bad(
            "invalid_image",
            "the image bytes are not of the type the data URL says",
        ));
    }
    Ok(ImageSource::Data {
        mime,
        base64: payload.to_owned(),
    })
}

fn too_large(max: usize) -> ApiError {
    ApiError::invalid_request(
        "image_too_large",
        format!("an image may be at most {max} bytes"),
    )
}

/// The type of a picture from its first bytes.
fn sniff(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if b.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// An address a provider may be asked to fetch: `https`, port 443, a host name (never an IP
/// number, which is how the AWS metadata address, loopback and private networks are written),
/// no user name or password, and not a name that is local by convention.
fn check_https(raw: &str) -> Result<String, ApiError> {
    let denied = || {
        ApiError::invalid_request(
            "invalid_image",
            "an image address must be a public https URL (no IP address, no local host, no credentials); send the picture as a data URL otherwise",
        )
    };
    if raw.len() > MAX_URL_BYTES {
        return Err(denied());
    }
    let url = Url::parse(raw).map_err(|_| denied())?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some_and(|p| p != 443)
    {
        return Err(denied());
    }
    let host = match url.host() {
        Some(url::Host::Domain(d)) => d.trim_end_matches('.').to_ascii_lowercase(),
        _ => return Err(denied()),
    };
    let local_suffix = [
        ".localhost",
        ".local",
        ".localdomain",
        ".internal",
        ".intranet",
        ".lan",
        ".home",
        ".corp",
    ];
    if !host.contains('.')
        || host == "localhost"
        || local_suffix.iter().any(|s| host.ends_with(s))
        || host.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return Err(denied());
    }
    Ok(url.to_string())
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use serde_json::json;

    use super::*;

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

    fn limits() -> Limits {
        Limits::default()
    }

    fn code(v: Value) -> &'static str {
        parse(Some(&v), 0, &limits())
            .err()
            .map_or("ok", |e| e.code())
    }

    #[test]
    fn accepts_a_png_data_url_in_both_shapes() {
        let url = format!("data:image/png;base64,{PNG}");
        assert_eq!(code(json!({"url": url, "detail": "low"})), "ok");
        assert_eq!(code(json!(url)), "ok");
    }

    #[test]
    fn refuses_the_wrong_type_bytes_size_and_shape() {
        assert_eq!(
            code(json!({"url": format!("data:image/svg+xml;base64,{PNG}")})),
            "unsupported_image_type"
        );
        assert_eq!(
            code(json!({"url": format!("data:image/jpeg;base64,{PNG}")})),
            "invalid_image"
        );
        assert_eq!(
            code(json!({"url": "data:image/png;base64,@@@@"})),
            "invalid_image"
        );
        assert_eq!(
            code(json!({"url": "data:image/png;base64,"})),
            "invalid_image"
        );
        assert_eq!(code(json!({"url": "data:image/png,abc"})), "invalid_image");
        assert_eq!(
            code(json!({"url": format!("data:image/png;base64,{PNG}"), "detail": "ultra"})),
            "invalid_image"
        );
        assert_eq!(code(json!({"detail": "low"})), "invalid_image");
        assert_eq!(code(json!(7)), "invalid_image");
        let mut small = limits();
        small.max_image_bytes = 10;
        let v = json!({"url": format!("data:image/png;base64,{PNG}")});
        assert_eq!(
            parse(Some(&v), 0, &small).err().map_or("ok", |e| e.code()),
            "image_too_large"
        );
    }

    #[test]
    fn https_only_and_no_way_to_reach_an_internal_service() {
        for ok in [
            "https://example.com/a.png",
            "https://cdn.example.com:443/a.png?sig=abc",
        ] {
            assert_eq!(code(json!({ "url": ok })), "ok", "{ok}");
        }
        for denied in [
            "http://example.com/a.png",
            "ftp://example.com/a.png",
            "file:///etc/passwd",
            "https://169.254.169.254/latest/meta-data/",
            "https://[::1]/a.png",
            "https://[::ffff:169.254.169.254]/a.png",
            "https://127.0.0.1/a.png",
            "https://2130706433/a.png",
            "https://0x7f.1/a.png",
            "https://10.0.0.5/a.png",
            "https://localhost/a.png",
            "https://metadata.google.internal/a.png",
            "https://printer.local/a.png",
            "https://intranet/a.png",
            "https://user:pw@example.com/a.png",
            "https://example.com:8443/a.png",
            "https://example.com./a.png/../..",
            "not a url",
            "",
        ] {
            let c = code(json!({ "url": denied }));
            // `example.com.` with a trailing dot is a public name and fine; the rest are refused.
            if denied.starts_with("https://example.com./") {
                assert_eq!(c, "ok", "{denied}");
            } else {
                assert_eq!(c, "invalid_image", "{denied}");
            }
        }
    }

    #[test]
    fn debug_never_shows_the_picture_or_the_address() {
        let img = parse(
            Some(&json!({"url": "https://secret.example.com/a.png?token=hunter2"})),
            0,
            &limits(),
        )
        .expect("ok");
        let shown = format!("{img:?}");
        assert!(
            !shown.contains("hunter2") && !shown.contains("secret"),
            "{shown}"
        );
        let data = parse(
            Some(&json!({"url": format!("data:image/png;base64,{PNG}")})),
            0,
            &limits(),
        )
        .expect("ok");
        assert!(!format!("{data:?}").contains(&PNG[..20]));
    }
}
