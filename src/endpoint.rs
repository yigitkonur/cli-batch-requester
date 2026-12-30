//! Weighted selection, endpoint health and cancellation-safe capacity.

use crate::config::EndpointConfig;
use crate::error::{CbrError, Result};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

pub(crate) const COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
struct Health {
    consecutive_failures: usize,
    unhealthy_since: Option<Instant>,
    retry_after: Option<Instant>,
}

/// A single API endpoint with health tracking.
#[derive(Debug)]
pub struct Endpoint {
    /// Endpoint configuration.
    pub config: EndpointConfig,
    /// Current number of in-flight requests.
    pub in_flight: AtomicUsize,
    /// Successful attempts.
    pub success_count: AtomicU64,
    /// Failed attempts (including rejected requests).
    pub failure_count: AtomicU64,
    /// Total successful attempt latency in microseconds.
    pub total_latency_us: AtomicU64,
    health: Mutex<Health>,
    slots: Arc<Semaphore>,
    available: Arc<Notify>,
    manual_slots: Mutex<Vec<OwnedSemaphorePermit>>,
}

impl Endpoint {
    /// Create a new endpoint from configuration.
    #[must_use]
    pub fn new(config: EndpointConfig) -> Self {
        let capacity = (config.max_concurrent as usize).min(Semaphore::MAX_PERMITS);
        Self {
            config,
            in_flight: AtomicUsize::new(0),
            success_count: AtomicU64::new(0),
            failure_count: AtomicU64::new(0),
            total_latency_us: AtomicU64::new(0),
            health: Mutex::default(),
            slots: Arc::new(Semaphore::new(capacity)),
            available: Arc::default(),
            manual_slots: Mutex::default(),
        }
    }

    /// Get the endpoint URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.config.url
    }

    /// Get the API key if configured.
    #[must_use]
    pub fn api_key(&self) -> Option<&str> {
        self.config.api_key.as_deref()
    }

    /// Get the model if configured.
    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.config.model.as_deref()
    }

    fn health(&self) -> std::sync::MutexGuard<'_, Health> {
        self.health
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Check if the endpoint is healthy.
    #[must_use]
    pub fn is_healthy(&self) -> bool {
        self.health().unhealthy_since.is_none()
    }

    /// Mark the endpoint as healthy without cancelling a server-requested delay.
    pub fn mark_healthy(&self) {
        let mut health = self.health();
        health.consecutive_failures = 0;
        if health.unhealthy_since.take().is_some() {
            self.available.notify_waiters();
        }
    }

    /// Mark the endpoint as unhealthy.
    pub fn mark_unhealthy(&self) {
        self.health().unhealthy_since = Some(Instant::now());
    }

    fn remaining_delay(&self, cooldown: Duration) -> Duration {
        let health = self.health();
        let circuit = health
            .unhealthy_since
            .map_or(Duration::ZERO, |t| cooldown.saturating_sub(t.elapsed()));
        let advised = health.retry_after.map_or(Duration::ZERO, |t| {
            t.saturating_duration_since(Instant::now())
        });
        circuit.max(advised)
    }

    /// Check whether both cooldown and Retry-After have elapsed.
    #[must_use]
    pub fn should_retry(&self, cooldown: Duration) -> bool {
        self.remaining_delay(cooldown).is_zero()
    }

    /// Record a successful request.
    pub fn record_success(&self, latency: Duration) {
        self.success_count.fetch_add(1, Ordering::Relaxed);
        self.total_latency_us.fetch_add(
            u64::try_from(latency.as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        self.mark_healthy();
    }

    /// Record a transient failure.
    pub fn record_failure(&self) {
        self.record_transient(None);
    }

    pub(crate) fn record_transient(&self, retry_after: Option<Duration>) {
        self.failure_count.fetch_add(1, Ordering::Relaxed);
        let mut health = self.health();
        let deadline = retry_after.and_then(|d| Instant::now().checked_add(d));
        health.retry_after = health.retry_after.max(deadline);
        health.consecutive_failures += 1;
        if health.consecutive_failures >= 3 {
            health.unhealthy_since = Some(Instant::now());
        }
    }

    pub(crate) fn record_rejection(&self) {
        self.failure_count.fetch_add(1, Ordering::Relaxed);
        self.mark_healthy();
    }

    /// Check if we can send more requests to this endpoint.
    #[must_use]
    pub fn can_accept(&self) -> bool {
        self.slots.available_permits() > 0
    }

    /// Manually reserve a slot. Pair with release or pass to `ApiClient::send_with_retry`.
    #[must_use]
    pub fn acquire(&self) -> bool {
        let Ok(permit) = self.slots.clone().try_acquire_owned() else {
            return false;
        };
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        self.manual_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(permit);
        true
    }

    /// Release one manually reserved slot.
    pub fn release(&self) {
        let permit = self
            .manual_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop();
        if let Some(permit) = permit {
            self.in_flight.fetch_sub(1, Ordering::Relaxed);
            drop(permit);
            self.available.notify_one();
        }
    }

    /// Get average latency in milliseconds.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "approximate mean of integral counters"
    )]
    pub fn avg_latency_ms(&self) -> f64 {
        let total = self.total_latency_us.load(Ordering::Relaxed);
        let count = self.success_count.load(Ordering::Relaxed);
        if count == 0 {
            0.0
        } else {
            total as f64 / count as f64 / 1000.0
        }
    }
}

/// The permit lives only for one attempt, including response consumption.
pub(crate) struct Slot {
    pub endpoint: Arc<Endpoint>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.endpoint.in_flight.fetch_sub(1, Ordering::Relaxed);
        drop(self.permit.take());
        self.endpoint.available.notify_one();
    }
}

/// Weighted load balancer for distributing requests across endpoints.
#[derive(Debug)]
pub struct LoadBalancer {
    endpoints: Vec<Arc<Endpoint>>,
    available: Arc<Notify>,
}

impl LoadBalancer {
    /// Create a new load balancer.
    ///
    /// # Errors
    /// Returns an error for empty or invalid endpoint configurations.
    pub fn new(configs: Vec<EndpointConfig>) -> Result<Self> {
        if configs.is_empty() {
            return Err(CbrError::NoEndpoints);
        }
        let available = Arc::new(Notify::new());
        let mut endpoints = Vec::with_capacity(configs.len());
        for config in configs {
            config.validate()?;
            let mut endpoint = Endpoint::new(config);
            endpoint.available = available.clone();
            endpoints.push(Arc::new(endpoint));
        }
        Ok(Self {
            endpoints,
            available,
        })
    }

    pub(crate) fn single(endpoint: Arc<Endpoint>) -> Self {
        Self {
            available: endpoint.available.clone(),
            endpoints: vec![endpoint],
        }
    }

    /// Select an immediately available endpoint.
    ///
    /// # Errors
    /// Returns an error if all endpoints are busy or cooling down.
    pub fn select(&self) -> Result<Arc<Endpoint>> {
        self.select_with_cooldown(COOLDOWN)
    }

    /// Select an endpoint with a custom cooldown.
    ///
    /// # Errors
    /// Returns an error if none is immediately available.
    pub fn select_with_cooldown(&self, cooldown: Duration) -> Result<Arc<Endpoint>> {
        self.choose(cooldown, None)
            .ok_or(CbrError::AllEndpointsUnhealthy)
    }

    fn choose(
        &self,
        cooldown: Duration,
        previous: Option<&Arc<Endpoint>>,
    ) -> Option<Arc<Endpoint>> {
        // Weighted reservoir sampling avoids a temporary list and u32 weight overflow.
        let mut total = 0_u64;
        let mut selected = None;
        let mut fallback = None;
        for endpoint in &self.endpoints {
            if !endpoint.can_accept() || !endpoint.should_retry(cooldown) {
                continue;
            }
            if previous.is_some_and(|last| Arc::ptr_eq(last, endpoint)) {
                fallback = Some(endpoint);
                continue;
            }
            let weight = u64::from(endpoint.config.weight);
            total += weight;
            if total == weight || rand::random_range(0..total) < weight {
                selected = Some(endpoint);
            }
        }
        selected.or(fallback).cloned()
    }

    pub(crate) async fn reserve(&self, previous: Option<&Arc<Endpoint>>) -> Slot {
        if let [endpoint] = self.endpoints.as_slice() {
            // A single target needs no election. Queue fairly on its semaphore.
            loop {
                let permit = endpoint
                    .slots
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("endpoint semaphore is never closed");
                let delay = endpoint.remaining_delay(COOLDOWN);
                if delay.is_zero() {
                    endpoint.in_flight.fetch_add(1, Ordering::Relaxed);
                    return Slot {
                        endpoint: endpoint.clone(),
                        permit: Some(permit),
                    };
                }
                drop(permit);
                tokio::time::sleep(delay).await;
            }
        }
        loop {
            // Register first so a release between selection and waiting cannot be lost.
            let notified = self.available.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(endpoint) = self.choose(COOLDOWN, previous) {
                if let Ok(permit) = endpoint.slots.clone().try_acquire_owned() {
                    endpoint.in_flight.fetch_add(1, Ordering::Relaxed);
                    return Slot {
                        endpoint,
                        permit: Some(permit),
                    };
                }
                continue;
            }
            let delay = self
                .endpoints
                .iter()
                .filter(|e| e.can_accept())
                .map(|e| e.remaining_delay(COOLDOWN))
                .min();
            if let Some(delay) = delay {
                if delay.is_zero() {
                    continue;
                }
                tokio::select! {
                    () = &mut notified => {},
                    () = tokio::time::sleep(delay) => {},
                }
            } else {
                notified.await;
            }
        }
    }

    /// Get all endpoints.
    #[must_use]
    pub fn endpoints(&self) -> &[Arc<Endpoint>] {
        &self.endpoints
    }

    /// Get the number of healthy endpoints.
    #[must_use]
    pub fn healthy_count(&self) -> usize {
        self.endpoints.iter().filter(|e| e.is_healthy()).count()
    }

    /// Get the total number of in-flight requests.
    #[must_use]
    pub fn total_in_flight(&self) -> usize {
        self.endpoints
            .iter()
            .map(|e| e.in_flight.load(Ordering::Relaxed))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_endpoint() -> EndpointConfig {
        EndpointConfig {
            url: "http://localhost:8080".to_string(),
            weight: 1,
            api_key: None,
            model: None,
            max_concurrent: 100,
        }
    }

    #[test]
    fn test_endpoint_health() {
        let endpoint = Endpoint::new(test_endpoint());
        assert!(endpoint.is_healthy());

        endpoint.mark_unhealthy();
        assert!(!endpoint.is_healthy());

        endpoint.mark_healthy();
        assert!(endpoint.is_healthy());
    }

    #[test]
    fn test_endpoint_stats() {
        let endpoint = Endpoint::new(test_endpoint());

        endpoint.record_success(Duration::from_millis(100));
        endpoint.record_success(Duration::from_millis(200));

        assert_eq!(endpoint.success_count.load(Ordering::Relaxed), 2);
        assert!((endpoint.avg_latency_ms() - 150.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_load_balancer() {
        let configs = vec![
            EndpointConfig {
                url: "http://a.test".to_string(),
                weight: 1,
                api_key: None,
                model: None,
                max_concurrent: 100,
            },
            EndpointConfig {
                url: "http://b.test".to_string(),
                weight: 2,
                api_key: None,
                model: None,
                max_concurrent: 100,
            },
        ];

        let lb = LoadBalancer::new(configs).unwrap();
        assert_eq!(lb.endpoints().len(), 2);
        assert_eq!(lb.healthy_count(), 2);
    }

    #[tokio::test]
    async fn full_pool_wakes_on_any_release_and_preserves_capacity() {
        use futures::poll;
        let config = EndpointConfig {
            max_concurrent: 1,
            weight: u32::MAX,
            ..test_endpoint()
        };
        let pool = LoadBalancer::new(vec![config.clone(), config]).unwrap();
        let first = pool.reserve(None).await;
        let second = pool.reserve(None).await;
        assert!(!Arc::ptr_eq(&first.endpoint, &second.endpoint));
        assert!(!first.endpoint.acquire());
        let pending = pool.reserve(None);
        tokio::pin!(pending);
        assert!(poll!(&mut pending).is_pending());
        let released = first.endpoint.clone();
        drop(first);
        let next = tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&next.endpoint, &released));
        assert_eq!(pool.total_in_flight(), 2);
        drop((next, second));
        assert_eq!(pool.total_in_flight(), 0);
        assert!(released.acquire());
        released.release();
        released.release();
        assert_eq!(pool.total_in_flight(), 0);
        assert_eq!(released.slots.available_permits(), 1);
    }
}
