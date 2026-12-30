//! Pooled HTTP transport and per-attempt retry policy.

use crate::config::Config;
use crate::endpoint::{Endpoint, LoadBalancer};
use crate::error::Result;
use crate::request::{ApiRequest, ApiResponse, ErrorResponse, RequestResult, ResponseMetadata};
use governor::{DefaultDirectRateLimiter, Quota, RateLimiter};
use reqwest::{Client, Response, StatusCode, header};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

/// Client clones share a connection pool and attempt budget.
#[derive(Debug, Clone)]
pub struct ApiClient {
    client: Client,
    config: Arc<Config>,
    limiter: Arc<DefaultDirectRateLimiter>,
}

struct AttemptError {
    message: String,
    status: Option<StatusCode>,
    transient: bool,
    retry_after: Option<Duration>,
}

impl AttemptError {
    fn transport(error: reqwest::Error) -> Self {
        Self {
            status: error.status(),
            transient: !error.is_builder(),
            message: error.without_url().to_string(),
            retry_after: None,
        }
    }
}

impl ApiClient {
    /// Create a new API client.
    ///
    /// # Errors
    /// Returns an error for invalid configuration or HTTP client initialization.
    pub fn new(config: Arc<Config>) -> Result<Self> {
        config.validate()?;
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );

        let client = Client::builder()
            .timeout(config.request.timeout)
            .pool_max_idle_per_host(config.request.workers)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(60))
            .default_headers(headers)
            // Keep retries inside our accounting, and credentials on the configured origin.
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let limiter = Arc::new(RateLimiter::direct(Quota::per_second(
            config.rate_limit_nonzero(),
        )));
        Ok(Self {
            client,
            config,
            limiter,
        })
    }

    /// Send via a single endpoint. As before, this consumes a manual slot if reserved.
    pub async fn send_with_retry(
        &self,
        request: &ApiRequest,
        endpoint: Arc<Endpoint>,
    ) -> RequestResult {
        endpoint.release();
        if let Err(error) = endpoint.config.validate() {
            return RequestResult::Failure(ErrorResponse::new(request, error.to_string(), 0));
        }
        self.send_balanced(
            request,
            &LoadBalancer::single(endpoint),
            &CancellationToken::new(),
        )
        .await
    }

    pub(crate) async fn send_balanced(
        &self,
        request: &ApiRequest,
        balancer: &LoadBalancer,
        cancel: &CancellationToken,
    ) -> RequestResult {
        let headers = match request_headers(request) {
            Ok(headers) => headers,
            Err(message) => return RequestResult::Failure(ErrorResponse::new(request, message, 0)),
        };
        let mut attempts = 0;
        tokio::select! {
            biased;
            () = cancel.cancelled() => RequestResult::Failure(ErrorResponse::new(request, "interrupted", attempts)),
            result = self.attempts(request, balancer, headers, &mut attempts) => result,
        }
    }

    async fn attempts(
        &self,
        request: &ApiRequest,
        balancer: &LoadBalancer,
        headers: header::HeaderMap,
        attempts: &mut u32,
    ) -> RequestResult {
        let start = Instant::now();
        let mut previous = None;
        loop {
            let slot = balancer.reserve(previous.as_ref()).await;
            self.limiter.until_ready().await;
            let endpoint = &slot.endpoint;
            // A concurrent response may have set Retry-After during the rate wait.
            // Discard that token so the next send still requires a fresh one.
            if !endpoint.should_retry(crate::endpoint::COOLDOWN) {
                continue;
            }
            *attempts += 1;
            let sent = Instant::now();
            let failure = match self.send_once(request, endpoint, headers.clone()).await {
                Ok(response) => {
                    endpoint.record_success(sent.elapsed());
                    let mut row = ApiResponse::new(request.input.clone(), response).with_metadata(
                        ResponseMetadata {
                            endpoint: endpoint.config.display_url().to_owned(),
                            latency_ms: u64::try_from(start.elapsed().as_millis())
                                .unwrap_or(u64::MAX),
                            attempts: *attempts,
                        },
                    );
                    row.line_number = request.line_number;
                    row.request_metadata.clone_from(&request.metadata);
                    return RequestResult::Success(row);
                }
                Err(failure) => failure,
            };
            if failure.transient {
                endpoint.record_transient(failure.retry_after);
            } else {
                endpoint.record_rejection();
            }
            if !failure.transient || *attempts >= self.config.retry.max_attempts {
                let mut row = ErrorResponse::new(request, failure.message, *attempts);
                row.status_code = failure.status.map(|s| s.as_u16());
                return RequestResult::Failure(row);
            }
            previous = Some(endpoint.clone());
            drop(slot);
            let delay = self
                .calculate_backoff(*attempts)
                .max(failure.retry_after.unwrap_or_default());
            tracing::debug!(attempt = *attempts, ?delay, "Retrying request");
            sleep(delay).await;
        }
    }

    async fn send_once(
        &self,
        request: &ApiRequest,
        endpoint: &Endpoint,
        headers: header::HeaderMap,
    ) -> std::result::Result<serde_json::Value, AttemptError> {
        let body = request.build_llm_body(endpoint.model());
        let mut builder = self
            .client
            .post(endpoint.url())
            .headers(headers)
            .json(&body);
        if let Some(key) = endpoint.api_key() {
            builder = builder.bearer_auth(key);
        }
        let response = builder.send().await.map_err(AttemptError::transport)?;
        let status = response.status();
        if status.is_success() {
            let bytes = response.bytes().await.map_err(AttemptError::transport)?;
            return serde_json::from_slice(&bytes).map_err(|error| AttemptError {
                message: format!("Invalid JSON response: {error}"),
                status: Some(status),
                transient: false,
                retry_after: None,
            });
        }
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(retry_delay);
        Err(AttemptError {
            message: format!(
                "HTTP {}: {}",
                status.as_u16(),
                error_preview(response).await
            ),
            status: Some(status),
            transient: status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS,
            retry_after,
        })
    }

    fn calculate_backoff(&self, attempt: u32) -> Duration {
        let retry = &self.config.retry;
        let factor = retry.multiplier.powf(f64::from(attempt.saturating_sub(1)));
        let seconds = retry.initial_backoff.as_secs_f64() * factor * rand::random_range(0.75..1.25);
        Duration::try_from_secs_f64(seconds)
            .unwrap_or(retry.max_backoff)
            .min(retry.max_backoff)
    }
}

fn retry_delay(value: &str) -> Option<Duration> {
    let delay = if let Ok(seconds) = value.parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        httpdate::parse_http_date(value)
            .ok()?
            .duration_since(SystemTime::now())
            .unwrap_or_default()
    };
    Instant::now().checked_add(delay).map(|_| delay)
}

fn request_headers(request: &ApiRequest) -> std::result::Result<header::HeaderMap, &'static str> {
    let mut headers = header::HeaderMap::new();
    if request.headers.as_ref().is_some_and(|h| h.len() > 256) {
        return Err("too many request headers");
    }
    for (name, value) in request.headers.iter().flatten() {
        let name = header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| "invalid request header name")?;
        if matches!(
            name,
            header::HOST
                | header::AUTHORIZATION
                | header::PROXY_AUTHORIZATION
                | header::CONTENT_LENGTH
                | header::TRANSFER_ENCODING
                | header::CONNECTION
                | header::UPGRADE
                | header::TRAILER
                | header::TE
        ) {
            return Err("reserved request header");
        }
        let value =
            header::HeaderValue::from_str(value).map_err(|_| "invalid request header value")?;
        if headers.insert(name, value).is_some() {
            return Err("duplicate request header");
        }
    }
    Ok(headers)
}

async fn error_preview(mut response: Response) -> String {
    const LIMIT: usize = 500;
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let take = chunk.len().min(LIMIT - bytes.len());
                bytes.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    // Preserve malformed bytes for lossy decoding. Only discard
                    // a partial character at the preview boundary.
                    let mut offset = 0;
                    while let Err(error) = std::str::from_utf8(&bytes[offset..]) {
                        offset += error.valid_up_to();
                        let Some(len) = error.error_len() else {
                            bytes.truncate(offset);
                            break;
                        };
                        offset += len;
                    }
                    return format!("{}...", String::from_utf8_lossy(&bytes));
                }
            }
            Ok(None) => return String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) => return format!("failed to read error body: {}", error.without_url()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{EndpointConfig, RequestConfig, RetryConfig};

    fn test_config() -> Config {
        Config {
            endpoints: vec![EndpointConfig {
                url: "http://localhost:8080".to_string(),
                weight: 1,
                api_key: None,
                model: None,
                max_concurrent: 100,
            }],
            request: RequestConfig::default(),
            retry: RetryConfig::default(),
        }
    }

    #[test]
    fn test_backoff_calculation() {
        let config = Arc::new(test_config());
        let client = ApiClient::new(config).unwrap();

        let b1 = client.calculate_backoff(1);
        let b2 = client.calculate_backoff(2);
        let b3 = client.calculate_backoff(3);

        // Backoff should generally increase (allowing for jitter)
        assert!(b1 < Duration::from_secs(1));
        assert!(b2 < Duration::from_secs(2));
        assert!(b3 < Duration::from_secs(5));
    }

    #[test]
    fn retry_after_accepts_http_dates_and_rejects_unrepresentable_delays() {
        let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(60));
        let delay = retry_delay(&date).unwrap();
        assert!((55..=60).contains(&delay.as_secs()));
        assert_eq!(retry_delay("bad"), None);
        assert_eq!(retry_delay(&u64::MAX.to_string()), None);
    }
}
