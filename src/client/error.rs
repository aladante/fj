use reqwest::StatusCode;
use thiserror::Error;

/// A non-2xx response from the Forgejo API. We surface the parsed `message`
/// when one is available and keep the raw body for `--debug` style output.
#[derive(Debug, Error)]
#[error("HTTP {status} from {url}: {message}")]
pub struct ApiError {
    pub status: StatusCode,
    pub url: String,
    pub message: String,
    pub body: String,
}

/// A 2xx response whose body is markup rather than JSON: an HTML content
/// type or a leading `<`, usually a proxy's or a login page. It sits in the
/// error chain under "decoding JSON response", so a caller can tell a passing
/// glitch from JSON that does not fit the expected shape.
#[derive(Debug, Error)]
#[error("the response body is not JSON")]
pub struct NonJsonBody;

/// Whether a body that failed to decode looks like markup, not JSON.
pub fn looks_like_markup(content_type: Option<&str>, body: &[u8]) -> bool {
    content_type.is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"))
        || body.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'<')
}
