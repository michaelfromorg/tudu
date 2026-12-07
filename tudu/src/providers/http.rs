//! Retrying HTTP sends shared by every provider.
//!
//! Trackers rate limit (Notion at about three requests a second) and have
//! transient server errors. A bulk run that surfaced the first `429` would
//! drop TODOs instead of slowing to the tracker's pace, so every provider
//! sends through [`send_with_retry`].

use std::time::Duration;

use super::ProviderError;

/// How a request is retried after a rate limit or a transient server error.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetryPolicy {
    /// Attempts after the first before the response is returned as-is.
    pub max_retries: u32,
    /// Delay before the first retry, doubled on each attempt.
    pub base_delay: Duration,
    /// Longest wait tudu will sit through. A tracker asking for more (e.g. a
    /// GitHub limit that resets in 40 minutes) gets its error surfaced at
    /// once rather than stalling the run.
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 5,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    /// Sends each request once.
    #[cfg(test)]
    pub const NEVER: Self = Self {
        max_retries: 0,
        base_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
    };
}

/// Sends `request`, retrying `429`, `5xx`, a `403` that carries
/// `Retry-After` (GitHub's secondary rate limit) and transport errors other
/// than a refused connection. An unreachable tracker stays unreachable for
/// longer than any backoff here, and retrying it would cost every TODO the
/// full backoff.
///
/// The wait is the response's `Retry-After` when present, else exponential
/// backoff. Once retries run out, or the tracker asks for a wait longer than
/// `max_delay`, the last response is returned for the caller to map to an
/// error, so status handling stays in one place per provider.
pub(crate) async fn send_with_retry(
    policy: &RetryPolicy,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, ProviderError> {
    let mut attempt = 0;
    loop {
        // A body that cannot be cloned (a stream) can only be sent once.
        let Some(this_try) = request.try_clone() else {
            return request.send().await.map_err(ProviderError::from);
        };
        let wait = match this_try.send().await {
            Ok(response) => {
                let asked = retry_after_of(&response);
                let status = response.status();
                let retryable = status == reqwest::StatusCode::TOO_MANY_REQUESTS
                    || status.is_server_error()
                    || (status == reqwest::StatusCode::FORBIDDEN && asked.is_some());
                let wait = asked.unwrap_or(policy.base_delay * 2u32.pow(attempt));
                if !retryable || attempt >= policy.max_retries || wait > policy.max_delay {
                    return Ok(response);
                }
                wait
            }
            Err(error) => {
                if error.is_connect() || attempt >= policy.max_retries {
                    return Err(ProviderError::from(error));
                }
                (policy.base_delay * 2u32.pow(attempt)).min(policy.max_delay)
            }
        };
        tokio::time::sleep(wait).await;
        attempt += 1;
    }
}

/// The `Retry-After` delay a response asks for, when it names one in seconds.
pub(crate) fn retry_after_of(response: &reqwest::Response) -> Option<Duration> {
    response
        .headers()
        .get("Retry-After")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn fast() -> RetryPolicy {
        RetryPolicy {
            max_retries: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_secs(1),
        }
    }

    async fn server_answering(first: ResponseTemplate, times: u64) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/x"))
            .respond_with(first)
            .up_to_n_times(times)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    }

    async fn get(policy: RetryPolicy, server: &MockServer) -> u16 {
        let request = reqwest::Client::new().get(format!("{}/x", server.uri()));
        send_with_retry(&policy, request)
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    #[tokio::test]
    async fn retries_429_until_success() {
        let server = server_answering(ResponseTemplate::new(429), 2).await;

        assert_eq!(get(fast(), &server).await, 200);
    }

    #[tokio::test]
    async fn retries_server_errors() {
        let server = server_answering(ResponseTemplate::new(502), 1).await;

        assert_eq!(get(fast(), &server).await, 200);
    }

    #[tokio::test]
    async fn retries_403_that_asks_to_wait() {
        let server = server_answering(
            ResponseTemplate::new(403).insert_header("Retry-After", "0"),
            1,
        )
        .await;

        assert_eq!(get(fast(), &server).await, 200);
    }

    #[tokio::test]
    async fn plain_403_is_returned_at_once() {
        let server = server_answering(ResponseTemplate::new(403), 1).await;

        assert_eq!(get(fast(), &server).await, 403);
    }

    #[tokio::test]
    async fn gives_up_after_max_retries() {
        let server = server_answering(ResponseTemplate::new(503), 10).await;

        assert_eq!(get(fast(), &server).await, 503);
    }

    #[tokio::test]
    async fn wait_longer_than_max_delay_is_returned_at_once() {
        let server = server_answering(
            ResponseTemplate::new(429).insert_header("Retry-After", "3600"),
            1,
        )
        .await;

        assert_eq!(get(fast(), &server).await, 429);
    }

    #[tokio::test]
    async fn refused_connection_fails_without_waiting() {
        let slow = RetryPolicy {
            max_retries: 5,
            base_delay: Duration::from_secs(10),
            max_delay: Duration::from_secs(30),
        };
        let request = reqwest::Client::new().get("http://127.0.0.1:1/x");

        let result = tokio::time::timeout(Duration::from_secs(5), send_with_retry(&slow, request))
            .await
            .expect("returns without backing off");

        assert!(
            matches!(result, Err(ProviderError::Network(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn never_policy_sends_once() {
        let server = server_answering(ResponseTemplate::new(429), 1).await;

        assert_eq!(get(RetryPolicy::NEVER, &server).await, 429);
    }
}
