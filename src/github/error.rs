//! GitHub API errors, classified by what the caller should do about them
//! (SPEC §7). Treating a bad token as "try again in 60 s" is how the bash
//! fleet drained silently (L4), so the class is part of the type.

use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Retrying won't help: bad credentials, missing permission, unknown org,
    /// repo or runner. The pool should go `down` and alert.
    #[error("GitHub refused the request ({status}): {message}")]
    Fatal { status: u16, message: String },

    /// Primary or secondary rate limit. Retry after `retry_after`.
    #[error("GitHub rate limit; retry in {}s", retry_after.as_secs())]
    RateLimited { retry_after: Duration },

    /// Network failure or a 5xx. Retry with backoff.
    #[error("transient GitHub error: {0}")]
    Transient(String),

    /// GitHub answered, but not with what the API documents.
    #[error("unexpected response from GitHub: {0}")]
    Decode(String),
}

impl Error {
    #[must_use]
    pub fn is_fatal(&self) -> bool {
        matches!(self, Error::Fatal { .. })
    }

    /// Classifies a non-success response. `now_epoch` is the current Unix
    /// time, passed in so tests don't depend on the clock.
    #[must_use]
    pub fn from_response(
        status: u16,
        headers: &reqwest::header::HeaderMap,
        body: &str,
        now_epoch: u64,
    ) -> Self {
        let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        let message = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(str::to_owned))
            .unwrap_or_else(|| body.chars().take(200).collect());

        if status == 403 || status == 429 {
            if let Some(secs) = header("retry-after").and_then(|v| v.parse::<u64>().ok()) {
                return Error::RateLimited {
                    retry_after: Duration::from_secs(secs),
                };
            }
            if header("x-ratelimit-remaining") == Some("0") {
                let reset = header("x-ratelimit-reset").and_then(|v| v.parse::<u64>().ok());
                let wait = reset.map_or(60, |r| r.saturating_sub(now_epoch).max(1));
                return Error::RateLimited {
                    retry_after: Duration::from_secs(wait),
                };
            }
            if status == 429 {
                return Error::RateLimited {
                    retry_after: Duration::from_secs(60),
                };
            }
        }
        match status {
            500..=599 => Error::Transient(format!("HTTP {status}: {message}")),
            _ => Error::Fatal { status, message },
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        if e.is_decode() {
            Error::Decode(e.to_string())
        } else {
            Error::Transient(e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Error;
    use reqwest::header::{HeaderMap, HeaderValue};
    use std::time::Duration;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn bad_credentials_is_fatal() {
        let e = Error::from_response(
            401,
            &HeaderMap::new(),
            r#"{"message":"Bad credentials"}"#,
            0,
        );
        assert!(e.is_fatal());
        assert!(e.to_string().contains("Bad credentials"));
    }

    #[test]
    fn unknown_org_is_fatal() {
        assert!(
            Error::from_response(404, &HeaderMap::new(), r#"{"message":"Not Found"}"#, 0)
                .is_fatal()
        );
    }

    #[test]
    fn permission_403_is_fatal_but_rate_limit_403_is_not() {
        let plain = Error::from_response(
            403,
            &HeaderMap::new(),
            r#"{"message":"Resource not accessible"}"#,
            0,
        );
        assert!(plain.is_fatal());
        let limited = Error::from_response(
            403,
            &headers(&[
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", "1100"),
            ]),
            "{}",
            1000,
        );
        assert!(
            matches!(limited, Error::RateLimited { retry_after } if retry_after == Duration::from_secs(100))
        );
    }

    #[test]
    fn retry_after_wins() {
        let e = Error::from_response(429, &headers(&[("retry-after", "7")]), "{}", 0);
        assert!(
            matches!(e, Error::RateLimited { retry_after } if retry_after == Duration::from_secs(7))
        );
    }

    #[test]
    fn server_errors_are_transient() {
        assert!(matches!(
            Error::from_response(502, &HeaderMap::new(), "bad gateway", 0),
            Error::Transient(_)
        ));
    }
}
