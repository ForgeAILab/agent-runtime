//! Retry policy and error classification.
//!
//! The retryability classifier and exponential backoff (with a rate-limit
//! floor and `retry-after` honoring) are adapted from Nyx
//! `crates/nyx-provider/src/retry.rs` (donor revision in `PROVENANCE.md`),
//! neutralized to drop the vendor error-substring matching. The runtime's
//! provider-call step uses these helpers so that **every attempt is recorded**
//! and no usage or retryability metadata is hidden (see the agent driver).

use agent_runtime_core::provider::{ProviderError, ProviderErrorKind};

/// The floor delay applied to rate-limit retries, mirroring the donor.
const RATE_LIMIT_FLOOR_MS: u64 = 2_000;

/// The longest gap between tries while waiting for a connection: a returning
/// network is noticed within a minute.
const OFFLINE_MAX_BACKOFF_MS: u64 = 60_000;

/// A retry policy for provider attempts.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// The ordinary attempt budget (including the first).
    pub max_attempts: u32,
    /// The initial backoff, doubled each attempt.
    pub initial_backoff_ms: u64,
    /// A cap on the computed backoff. Offline retries start from it.
    pub max_backoff_ms: u64,
    /// Time from the first confirmed connection failure during which a
    /// request may retry beyond `max_attempts`. Ordinary attempts count
    /// toward elapsed time. Zero (the default) or a zero backoff cap disables
    /// extra attempts. An available fallback takes precedence.
    pub offline_wait_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff_ms: 200,
            max_backoff_ms: 30_000,
            offline_wait_ms: 0,
        }
    }
}

impl RetryPolicy {
    /// A policy that never retries.
    pub fn none() -> Self {
        Self {
            max_attempts: 1,
            initial_backoff_ms: 0,
            max_backoff_ms: 0,
            offline_wait_ms: 0,
        }
    }

    /// A policy with no backoff delay (for deterministic tests).
    pub fn immediate(max_attempts: u32) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            initial_backoff_ms: 0,
            max_backoff_ms: 0,
            offline_wait_ms: 0,
        }
    }

    /// Whether another ordinary attempt is allowed after `attempt_index` (0-based).
    pub fn allows_retry(&self, attempt_index: u32) -> bool {
        attempt_index.saturating_add(1) < self.max_attempts
    }

    /// The backoff before a try beyond the ordinary budget, where `extra`
    /// counts those tries from zero. It keeps doubling from the ordinary cap
    /// to one minute.
    pub fn offline_backoff_ms(&self, extra: u32) -> u64 {
        self.max_backoff_ms
            .saturating_mul(2u64.saturating_pow(extra))
            .min(OFFLINE_MAX_BACKOFF_MS.max(self.max_backoff_ms))
    }

    /// The backoff before the attempt following `attempt_index`.
    pub fn backoff_ms(&self, attempt_index: u32, err: &ProviderError) -> u64 {
        // A zero cap means "no delay" (used by test policies).
        if self.max_backoff_ms == 0 {
            return 0;
        }
        let exp = self
            .initial_backoff_ms
            .saturating_mul(2u64.saturating_pow(attempt_index));
        let base = exp.min(self.max_backoff_ms);
        if let Some(retry_after) = err.retry_after_ms {
            let delay = retry_after.max(base);
            // Hosts may raise the delay for a failed connection. In offline
            // mode that hint cannot postpone a probe beyond the cap.
            return if self.offline_wait_ms > 0 && is_unreachable(err) {
                delay.min(self.max_backoff_ms)
            } else {
                delay
            };
        }
        if err.kind == ProviderErrorKind::RateLimited {
            return base.max(RATE_LIMIT_FLOOR_MS.min(self.max_backoff_ms));
        }
        base
    }
}

/// Only a transport-confirmed failure to establish a connection can use
/// the offline window. Network and timeout also cover post-connect errors.
pub fn is_unreachable(err: &ProviderError) -> bool {
    err.endpoint_reached == Some(false)
        && matches!(
            err.kind,
            ProviderErrorKind::Network | ProviderErrorKind::Timeout
        )
}

/// Whether a provider error is worth retrying.
///
/// [`ProviderErrorKind::LimitExhausted`] is excluded unconditionally, ahead of
/// the `retryable` flag: a spent usage window does not reopen because a
/// backoff elapsed, so every attempt spent on it is wasted. Recovering means
/// changing the credential, which is a policy decision for the host.
pub fn is_retryable(err: &ProviderError) -> bool {
    if matches!(
        err.kind,
        ProviderErrorKind::LimitExhausted | ProviderErrorKind::Unavailable
    ) {
        return false;
    }
    if err.retryable {
        return true;
    }
    matches!(
        err.kind,
        ProviderErrorKind::Network
            | ProviderErrorKind::Timeout
            | ProviderErrorKind::Server
            | ProviderErrorKind::RateLimited
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_errors_are_retryable_by_kind() {
        let e = ProviderError::new(ProviderErrorKind::Network, "reset");
        assert!(is_retryable(&e));
        let bad = ProviderError::new(ProviderErrorKind::BadRequest, "nope");
        assert!(!is_retryable(&bad));
    }

    #[test]
    fn offline_tries_back_off_from_the_ordinary_cap_to_a_minute() {
        let gaps = |max_backoff_ms| {
            let policy = RetryPolicy {
                max_backoff_ms,
                ..RetryPolicy::default()
            };
            [0, 1, 2, 3, u32::MAX].map(|extra| policy.offline_backoff_ms(extra))
        };
        assert_eq!(gaps(15_000), [15_000, 30_000, 60_000, 60_000, 60_000]);
        assert_eq!(gaps(90_000), [90_000; 5]);
    }

    #[test]
    fn only_offline_connection_hints_are_capped() {
        let normal = RetryPolicy::default();
        assert_eq!(normal.offline_wait_ms, 0);
        assert_eq!(RetryPolicy::none().offline_wait_ms, 0);
        assert_eq!(RetryPolicy::immediate(2).offline_wait_ms, 0);
        let policy = RetryPolicy {
            offline_wait_ms: 600_000,
            ..normal
        };
        let timeout = ProviderError::new(ProviderErrorKind::Timeout, "timeout").retry_after(45_000);
        assert_eq!(policy.backoff_ms(0, &timeout), 45_000);
        let connect = timeout.with_endpoint_reached(false);
        assert_eq!(normal.backoff_ms(0, &connect), 45_000);
        assert_eq!(policy.backoff_ms(0, &connect), 30_000);
        assert_eq!(policy.backoff_ms(0, &connect.retry_after(500)), 500);
        let server =
            ProviderError::new(ProviderErrorKind::Server, "503").with_endpoint_reached(false);
        assert!(!is_unreachable(&server));
        assert_eq!(policy.backoff_ms(0, &server.retry_after(45_000)), 45_000);
    }

    #[test]
    fn a_spent_window_is_never_retried_even_if_flagged() {
        let spent = ProviderError::new(ProviderErrorKind::LimitExhausted, "spent");
        assert!(!is_retryable(&spent));
        // The flag does not override the kind: waiting cannot reopen a window.
        let flagged =
            ProviderError::new(ProviderErrorKind::LimitExhausted, "spent").retry_after(5_000);
        assert!(!is_retryable(&flagged));
    }

    #[test]
    fn backoff_doubles_and_honors_retry_after() {
        let policy = RetryPolicy {
            max_attempts: 5,
            initial_backoff_ms: 100,
            max_backoff_ms: 10_000,
            offline_wait_ms: 0,
        };
        let e = ProviderError::new(ProviderErrorKind::Server, "500");
        assert_eq!(policy.backoff_ms(0, &e), 100);
        assert_eq!(policy.backoff_ms(1, &e), 200);
        assert_eq!(policy.backoff_ms(2, &e), 400);

        let ra = ProviderError::new(ProviderErrorKind::RateLimited, "429").retry_after(5_000);
        assert_eq!(policy.backoff_ms(0, &ra), 5_000);
    }

    #[test]
    fn rate_limit_has_a_floor() {
        let policy = RetryPolicy {
            max_attempts: 3,
            initial_backoff_ms: 100,
            max_backoff_ms: 30_000,
            offline_wait_ms: 0,
        };
        let e = ProviderError::new(ProviderErrorKind::RateLimited, "429");
        assert_eq!(policy.backoff_ms(0, &e), RATE_LIMIT_FLOOR_MS);
    }

    #[test]
    fn allows_retry_respects_max_attempts() {
        let policy = RetryPolicy::immediate(2);
        assert!(policy.allows_retry(0));
        assert!(!policy.allows_retry(1));
    }
}
