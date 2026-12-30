use super::ModelFailureKind;
#[cfg(feature = "agent")]
use super::{ModelFailure, ModelFailurePhase};
use std::time::Duration;
#[cfg(feature = "agent")]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "agent")]
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
pub(crate) struct ModelRetryPolicy {
    pub(crate) max_retries: usize,
    pub(crate) base_delay: Duration,
    pub(crate) max_delay: Duration,
    pub(crate) reason: &'static str,
}

pub(crate) fn model_retry_policy(kind: ModelFailureKind) -> Option<ModelRetryPolicy> {
    match kind {
        ModelFailureKind::RateLimit => Some(ModelRetryPolicy {
            max_retries: 20,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            reason: "rate limit",
        }),
        ModelFailureKind::Network => Some(ModelRetryPolicy {
            max_retries: 5,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(8),
            reason: "network error",
        }),
        ModelFailureKind::Server => Some(ModelRetryPolicy {
            max_retries: 5,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(15),
            reason: "server error",
        }),
        ModelFailureKind::Timeout => Some(ModelRetryPolicy {
            max_retries: 4,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(10),
            reason: "timeout",
        }),
        ModelFailureKind::Conflict => Some(ModelRetryPolicy {
            max_retries: 4,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(8),
            reason: "request conflict",
        }),
        ModelFailureKind::EmptyResponse => Some(ModelRetryPolicy {
            max_retries: 4,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(8),
            reason: "empty response",
        }),
        // Stochastic model output, not an endpoint defect: a fresh sample
        // usually parses. Keep the budget small so a deterministically
        // malformed caller still surfaces the failure.
        ModelFailureKind::MalformedToolInput => Some(ModelRetryPolicy {
            max_retries: 2,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(8),
            reason: "malformed tool arguments",
        }),
        ModelFailureKind::ContextOverflow
        | ModelFailureKind::Authentication
        | ModelFailureKind::Quota
        | ModelFailureKind::Client
        | ModelFailureKind::Other => None,
    }
}

#[cfg(feature = "agent")]
pub(crate) fn model_retry_delay(
    failure: &ModelFailure,
    policy: ModelRetryPolicy,
    retry: usize,
) -> Duration {
    if let Some(requested) = failure.retry_after() {
        return requested.min(MAX_RETRY_AFTER);
    }
    let multiplier = 1_u32 << retry.saturating_sub(1).min(31);
    let backoff = policy
        .base_delay
        .saturating_mul(multiplier)
        .min(policy.max_delay);
    let jitter_limit_ms = (backoff / 4).as_millis();
    let jitter_ms = if jitter_limit_ms == 0 {
        0
    } else {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            % (jitter_limit_ms + 1)
    };
    backoff
        .saturating_add(Duration::from_millis(
            jitter_ms.try_into().unwrap_or(u64::MAX),
        ))
        .min(policy.max_delay)
}

#[cfg(feature = "agent")]
pub(crate) fn model_retry_reason(failure: &ModelFailure, policy: ModelRetryPolicy) -> String {
    let phase = match failure.phase() {
        ModelFailurePhase::Request => "request",
        ModelFailurePhase::Stream => "stream",
        ModelFailurePhase::Response => "response",
    };
    let mut reason = failure.status().map_or_else(
        || format!("{} during {phase}", policy.reason),
        |status| {
            format!(
                "{} during {phase} (HTTP {})",
                policy.reason,
                status.as_u16()
            )
        },
    );
    if let Some(request_id) = failure.provider_request_id() {
        reason.push_str(&format!("; request id {request_id}"));
    }
    reason
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_policy_retries_with_capped_backoff() {
        let policy = model_retry_policy(ModelFailureKind::RateLimit).unwrap();
        assert_eq!(policy.max_retries, 20);
        assert_eq!(policy.base_delay, Duration::from_secs(1));
        assert_eq!(policy.max_delay, Duration::from_secs(30));
        assert_eq!(policy.reason, "rate limit");
    }

    #[test]
    fn authentication_failures_are_not_retried() {
        assert!(model_retry_policy(ModelFailureKind::Authentication).is_none());
    }
}
