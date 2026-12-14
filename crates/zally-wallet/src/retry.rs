//! Retry policy and helper for wallet IO.
//!
//! [`RetryPolicy`] configures *how* the wallet retries (attempt count, backoff cadence).
//! [`HasFailurePosture`] reports *whether* an error class earns a retry, an operator
//! intervention, or no retry at all. The helper [`with_retry`] consults the posture and
//! gives up on the first non-retryable error.
//!
//! The wallet's circuit breaker counts [`FailurePosture::Retryable`] failures and nothing
//! else. Operator-action, caller-bug, and expired-boundary failures leave it exactly as they
//! found it: none of them is a symptom of a flaky backend, and none of them is evidence that a
//! flaky backend recovered. A source that rotates its chain epoch once per block returns
//! [`FailurePosture::Restartable`] on every attempt that outlives one block, so counting those
//! would park a wallet whose only problem is that it is behind, and crediting them would let a
//! genuinely broken source clear its own half-open probe once per block.

use std::future::Future;
use std::time::Duration;

use tokio::time::sleep;
use tracing::warn;

use zally_chain::{ChainSourceError, FailurePosture, SubmitterError};
use zally_keys::SealingError;
use zally_pczt::PcztError;
use zally_storage::StorageError;

use crate::circuit_breaker::CircuitBreaker;
use crate::error::WalletError;

/// Retry policy applied to outbound wallet IO.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RetryPolicy {
    /// Maximum number of attempts including the initial call. `1` disables retries.
    pub max_attempts: u32,
    /// Backoff between the first retry and the second attempt, in milliseconds.
    pub initial_backoff_ms: u32,
    /// Cap on the backoff duration, in milliseconds.
    pub max_backoff_ms: u32,
    /// Multiplier applied to the prior backoff between successive retries.
    pub backoff_multiplier_x10: u32,
}

impl RetryPolicy {
    /// No retries: a single attempt, never sleeps. Failed calls surface immediately.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            max_attempts: 1,
            initial_backoff_ms: 0,
            max_backoff_ms: 0,
            backoff_multiplier_x10: 10,
        }
    }

    /// `max_attempts` attempts with a fixed `delay_ms` between every retry.
    #[must_use]
    pub const fn linear(max_attempts: u32, delay_ms: u32) -> Self {
        Self {
            max_attempts,
            initial_backoff_ms: delay_ms,
            max_backoff_ms: delay_ms,
            backoff_multiplier_x10: 10,
        }
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff_ms: 100,
            max_backoff_ms: 2_000,
            backoff_multiplier_x10: 20,
        }
    }
}

/// Posture introspection: which class of failure is this?
///
/// Implementations return the canonical [`FailurePosture`] for the error, which drives
/// retry, circuit-breaker, and alerting decisions at the wallet boundary.
pub trait HasFailurePosture {
    /// Returns the failure posture for this error.
    fn failure_posture(&self) -> FailurePosture;
}

impl HasFailurePosture for ChainSourceError {
    fn failure_posture(&self) -> FailurePosture {
        Self::posture(self)
    }
}

impl HasFailurePosture for SubmitterError {
    fn failure_posture(&self) -> FailurePosture {
        Self::posture(self)
    }
}

impl HasFailurePosture for WalletError {
    fn failure_posture(&self) -> FailurePosture {
        Self::posture(self)
    }
}

impl HasFailurePosture for StorageError {
    fn failure_posture(&self) -> FailurePosture {
        bool_to_posture(self.is_retryable())
    }
}

impl HasFailurePosture for SealingError {
    fn failure_posture(&self) -> FailurePosture {
        bool_to_posture(self.is_retryable())
    }
}

impl HasFailurePosture for PcztError {
    fn failure_posture(&self) -> FailurePosture {
        bool_to_posture(self.is_retryable())
    }
}

const fn bool_to_posture(is_retryable: bool) -> FailurePosture {
    if is_retryable {
        FailurePosture::Retryable
    } else {
        FailurePosture::NotRetryable
    }
}

/// Retries `operation` up to `policy.max_attempts` times when `operation` returns an error
/// whose posture allows a retry.
///
/// A [`FailurePosture::Restartable`] error only clears once `operation` re-acquires the
/// source boundary it pins, so pass a closure that starts the bounded operation from
/// scratch. Non-retryable and operator-action errors surface immediately; the policy never
/// sleeps after the final attempt. `operation_label` is recorded in tracing breadcrumbs so
/// operators can diagnose retry storms by call site.
///
/// # Errors
///
/// Returns the last error from `operation` once retries are exhausted or `operation`
/// returns a non-retryable error.
pub async fn with_retry<T, E, F, Fut>(
    policy: RetryPolicy,
    operation_label: &'static str,
    mut operation: F,
) -> Result<T, E>
where
    E: HasFailurePosture + std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let mut attempts: u32 = 0;
    let mut delay_ms = policy.initial_backoff_ms;
    loop {
        attempts = attempts.saturating_add(1);
        match operation().await {
            Ok(outcome) => return Ok(outcome),
            Err(err) => {
                if !err.failure_posture().allows_retry() || attempts >= policy.max_attempts {
                    return Err(err);
                }
                warn!(
                    target: "zally::retry",
                    event = "retry_attempt",
                    op = operation_label,
                    posture = err.failure_posture().label(),
                    attempts,
                    delay_ms,
                    reason = %err,
                    "boundary failure; backing off before the next attempt"
                );
                sleep(Duration::from_millis(u64::from(delay_ms))).await;
                delay_ms = next_backoff_ms(policy, delay_ms);
            }
        }
    }
}

/// Backoff after `delay_ms` under `policy`: grown by the multiplier, capped at the maximum.
pub(crate) fn next_backoff_ms(policy: RetryPolicy, delay_ms: u32) -> u32 {
    let next = u64::from(delay_ms).saturating_mul(u64::from(policy.backoff_multiplier_x10)) / 10;
    u32::try_from(next.min(u64::from(policy.max_backoff_ms))).unwrap_or(policy.max_backoff_ms)
}

/// Wraps [`with_retry`] with a [`CircuitBreaker`] check.
///
/// Returns [`WalletError::CircuitBroken`] immediately when the breaker is open. A call that
/// completes records success. A failure whose posture reports
/// [`FailurePosture::trips_circuit_breaker`] records failure. Every other failure records
/// nothing at all, which is the only outcome that both keeps a closed breaker off its
/// threshold and leaves a half-open probe undecided: a half-open probe asks whether the source
/// can finish a unit of work, and only a completed call answers it.
///
/// # Errors
///
/// Returns [`WalletError::CircuitBroken`] when the breaker is open. Otherwise returns
/// whatever the inner operation returns (mapped to [`WalletError`] by `lift_err`).
pub(crate) async fn with_breaker_and_retry<T, InnerError, F, Fut, LiftFn>(
    breaker: &CircuitBreaker,
    policy: RetryPolicy,
    operation_label: &'static str,
    operation: F,
    lift_err: LiftFn,
) -> Result<T, WalletError>
where
    InnerError: HasFailurePosture + std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, InnerError>>,
    LiftFn: FnOnce(InnerError) -> WalletError,
{
    if !breaker.allow_call() {
        return Err(WalletError::CircuitBroken {
            operation: operation_label,
        });
    }
    match with_retry(policy, operation_label, operation).await {
        Ok(outcome) => {
            breaker.record_success();
            Ok(outcome)
        }
        Err(err) => {
            if err.failure_posture().trips_circuit_breaker() {
                breaker.record_failure();
            }
            Err(lift_err(err))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use crate::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerState};

    #[derive(Debug, thiserror::Error)]
    enum FakeError {
        #[error("retryable: {0}")]
        Retryable(String),
        #[error("requires operator: {0}")]
        RequiresOperator(String),
        #[error("not retryable: {0}")]
        NotRetryable(String),
    }

    impl HasFailurePosture for FakeError {
        fn failure_posture(&self) -> FailurePosture {
            match self {
                Self::Retryable(_) => FailurePosture::Retryable,
                Self::RequiresOperator(_) => FailurePosture::RequiresOperator,
                Self::NotRetryable(_) => FailurePosture::NotRetryable,
            }
        }
    }

    #[tokio::test]
    async fn with_retry_returns_immediately_on_success() {
        let counter = Arc::new(AtomicU32::new(0));
        let c = Arc::clone(&counter);
        let outcome: Result<u32, FakeError> =
            with_retry(RetryPolicy::default(), "test", move || {
                let c = Arc::clone(&c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, FakeError>(42)
                }
            })
            .await;
        assert!(matches!(outcome, Ok(42)));
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn with_retry_retries_retryable_errors_then_succeeds() {
        let counter = Arc::new(AtomicU32::new(0));
        let c = Arc::clone(&counter);
        let policy = RetryPolicy {
            max_attempts: 5,
            initial_backoff_ms: 1,
            max_backoff_ms: 1,
            backoff_multiplier_x10: 10,
        };
        let outcome: Result<u32, FakeError> = with_retry(policy, "test", move || {
            let c = Arc::clone(&c);
            async move {
                let attempt = c.fetch_add(1, Ordering::SeqCst);
                if attempt < 2 {
                    Err(FakeError::Retryable("flaky".into()))
                } else {
                    Ok(7)
                }
            }
        })
        .await;
        assert!(matches!(outcome, Ok(7)));
        assert_eq!(
            counter.load(Ordering::SeqCst),
            3,
            "two failures then success"
        );
    }

    #[tokio::test]
    async fn with_retry_does_not_retry_not_retryable_errors() {
        let counter = Arc::new(AtomicU32::new(0));
        let c = Arc::clone(&counter);
        let outcome: Result<u32, FakeError> =
            with_retry(RetryPolicy::default(), "test", move || {
                let c = Arc::clone(&c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Err::<u32, _>(FakeError::NotRetryable("config".into()))
                }
            })
            .await;
        assert!(matches!(outcome, Err(FakeError::NotRetryable(_))));
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn with_retry_does_not_retry_operator_action_errors() {
        let counter = Arc::new(AtomicU32::new(0));
        let c = Arc::clone(&counter);
        let outcome: Result<u32, FakeError> =
            with_retry(RetryPolicy::default(), "test", move || {
                let c = Arc::clone(&c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Err::<u32, _>(FakeError::RequiresOperator("schema mismatch".into()))
                }
            })
            .await;
        assert!(matches!(outcome, Err(FakeError::RequiresOperator(_))));
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "operator-action errors must not be retried"
        );
    }

    #[tokio::test]
    async fn with_retry_gives_up_after_max_attempts() {
        let counter = Arc::new(AtomicU32::new(0));
        let c = Arc::clone(&counter);
        let policy = RetryPolicy::linear(3, 1);
        let outcome: Result<u32, FakeError> = with_retry(policy, "test", move || {
            let c = Arc::clone(&c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Err::<u32, _>(FakeError::Retryable("flaky".into()))
            }
        })
        .await;
        assert!(matches!(outcome, Err(FakeError::Retryable(_))));
        assert_eq!(counter.load(Ordering::SeqCst), 3);
    }

    /// A breaker whose cooldown has already elapsed, so the next `allow_call` probes.
    fn breaker_ready_to_probe() -> CircuitBreaker {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            failure_threshold: 1,
            cooldown: Duration::ZERO,
        });
        breaker.record_failure();
        breaker
    }

    /// Runs one breaker-wrapped call that fails with `make_error`.
    async fn fail_one_call(
        breaker: &CircuitBreaker,
        make_error: impl Fn() -> ChainSourceError + Send + Sync,
    ) {
        let outcome: Result<(), WalletError> = with_breaker_and_retry(
            breaker,
            RetryPolicy::none(),
            "test",
            || async { Err::<(), _>(make_error()) },
            WalletError::ChainSource,
        )
        .await;
        assert!(outcome.is_err(), "the call must surface its failure");
    }

    #[tokio::test]
    async fn half_open_probe_that_expires_a_boundary_stays_undecided() {
        let breaker = breaker_ready_to_probe();
        fail_one_call(&breaker, || ChainSourceError::ChainEpochPinUnavailable).await;
        assert!(
            matches!(breaker.state(), CircuitBreakerState::HalfOpen),
            "an expired epoch pin says nothing about a broken source, so the probe must stand, got {:?}",
            breaker.state()
        );
    }

    #[tokio::test]
    async fn half_open_probe_that_hits_an_operator_dead_end_stays_undecided() {
        let breaker = breaker_ready_to_probe();
        fail_one_call(&breaker, || ChainSourceError::CapabilitiesUnavailable {
            capabilities: vec!["wallet.compact_block.range.v1".to_owned()],
        })
        .await;
        assert!(
            matches!(breaker.state(), CircuitBreakerState::HalfOpen),
            "a missing capability says nothing about a broken source, so the probe must stand, got {:?}",
            breaker.state()
        );
    }

    #[tokio::test]
    async fn half_open_probe_that_completes_closes_the_breaker() {
        let breaker = breaker_ready_to_probe();
        let outcome: Result<u32, WalletError> = with_breaker_and_retry(
            &breaker,
            RetryPolicy::none(),
            "test",
            || async { Ok::<_, ChainSourceError>(1) },
            WalletError::ChainSource,
        )
        .await;
        assert!(matches!(outcome, Ok(1)));
        assert!(matches!(
            breaker.state(),
            CircuitBreakerState::Closed {
                consecutive_failures: 0
            }
        ));
    }

    #[tokio::test]
    async fn an_expired_boundary_neither_advances_nor_clears_the_failure_streak() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            failure_threshold: 5,
            cooldown: Duration::ZERO,
        });
        for _ in 0..2_u32 {
            fail_one_call(&breaker, || ChainSourceError::Unavailable {
                reason: "flaky".to_owned(),
            })
            .await;
        }
        fail_one_call(&breaker, || ChainSourceError::ChainEpochPinUnavailable).await;
        assert!(
            matches!(
                breaker.state(),
                CircuitBreakerState::Closed {
                    consecutive_failures: 2
                }
            ),
            "a rotation must neither count toward the threshold nor absolve the streak, got {:?}",
            breaker.state()
        );
    }
}
