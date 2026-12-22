//! Neutral, caller-driven offline review advice. No action, mission, or live
//! provider integration belongs here. The output is a fixed human-review focus.

use super::{
    provider::{ProviderBounds, ProviderError, validate_response_body},
    sanitize::{ContextPolicy, bounded_json},
};
use serde::{Deserialize, Serialize};
use std::{future::Future, pin::Pin};
use tokio::sync::watch;

const MAX_CHECKS: u32 = 10_000;

/// Allowlisted context: four aggregate counts, not an arbitrary snapshot or text.
/// There are deliberately no identifiers, paths, prompts, credentials, or logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ReviewSummary {
    passed: u32,
    failed: u32,
    skipped: u32,
    pending: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidSummary;

impl ReviewSummary {
    pub fn new(
        passed: u32,
        failed: u32,
        skipped: u32,
        pending: u32,
    ) -> Result<Self, InvalidSummary> {
        let total = u64::from(passed) + u64::from(failed) + u64::from(skipped) + u64::from(pending);
        if total > u64::from(MAX_CHECKS) {
            return Err(InvalidSummary);
        }
        Ok(Self {
            passed,
            failed,
            skipped,
            pending,
        })
    }

    fn deterministic_focus(self) -> ReviewFocus {
        if self.failed > 0 {
            ReviewFocus::Failures
        } else if self.skipped > 0 || self.pending > 0 || self.passed == 0 {
            ReviewFocus::IncompleteEvidence
        } else {
            ReviewFocus::Summary
        }
    }

    fn supports(self, focus: ReviewFocus) -> bool {
        match focus {
            ReviewFocus::Failures => self.failed > 0,
            ReviewFocus::IncompleteEvidence => {
                self.skipped > 0 || self.pending > 0 || self.passed == 0
            }
            // Summary is a request to review, never an acceptance result.
            ReviewFocus::Summary => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFocus {
    Failures,
    IncompleteEvidence,
    Summary,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdvisoryResponse {
    focus: ReviewFocus,
}

/// Caller-owned generation. Advance monotonically for new or changed review
/// input; never reuse a generation. Cancellation stays set for that generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdvisoryValidity {
    pub generation: u64,
    pub cancelled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdvisoryRequest {
    pub generation: u64,
    pub summary: ReviewSummary,
}

/// A cooperative, in-process source of synthetic advisory responses.
/// This module does not provide a network adapter, spawn a task, or execute anything.
pub type AdvisoryFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<u8>, ProviderError>> + Send + 'a>>;

pub trait AdvisoryProvider: Send + Sync {
    fn review<'a>(&'a self, context: &'a [u8]) -> AdvisoryFuture<'a>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    NoProvider,
    InvalidBounds,
    InputLimit,
    Timeout,
    ProviderFailure,
    OutputLimit,
    InvalidResponse,
    UnsupportedFocus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdvisorySource {
    Provider,
    DeterministicFallback(FallbackReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdvisoryResult {
    generation: u64,
    focus: ReviewFocus,
    source: AdvisorySource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdvisoryRejection {
    Cancelled,
    StaleGeneration,
    ValidityClosed,
}

impl AdvisoryResult {
    pub fn generation(self) -> u64 {
        self.generation
    }
    pub fn focus(self) -> ReviewFocus {
        self.focus
    }
    pub fn source(self) -> AdvisorySource {
        self.source
    }

    /// Recheck at the point of display; the caller may have changed review
    /// input after this result was returned. This conveys no execution authority.
    pub fn validate_current(self, validity: AdvisoryValidity) -> Result<Self, AdvisoryRejection> {
        check_validity(self.generation, validity)?;
        Ok(self)
    }
}

fn check_validity(generation: u64, validity: AdvisoryValidity) -> Result<(), AdvisoryRejection> {
    if validity.generation != generation {
        return Err(AdvisoryRejection::StaleGeneration);
    }
    if validity.cancelled {
        return Err(AdvisoryRejection::Cancelled);
    }
    Ok(())
}

fn check_receiver(
    generation: u64,
    validity: &watch::Receiver<AdvisoryValidity>,
) -> Result<(), AdvisoryRejection> {
    check_validity(generation, *validity.borrow())?;
    if validity.has_changed().is_err() {
        return Err(AdvisoryRejection::ValidityClosed);
    }
    Ok(())
}

fn result(request: AdvisoryRequest, focus: ReviewFocus, source: AdvisorySource) -> AdvisoryResult {
    AdvisoryResult {
        generation: request.generation,
        focus,
        source,
    }
}

fn fallback(request: AdvisoryRequest, reason: FallbackReason) -> AdvisoryResult {
    result(
        request,
        request.summary.deterministic_focus(),
        AdvisorySource::DeterministicFallback(reason),
    )
}

fn decode_reply(
    request: AdvisoryRequest,
    bytes: &[u8],
    bounds: ProviderBounds,
) -> Result<ReviewFocus, FallbackReason> {
    let text = validate_response_body(bytes, bounds).map_err(|error| match error {
        ProviderError::TooLarge => FallbackReason::OutputLimit,
        _ => FallbackReason::InvalidResponse,
    })?;
    let decoded = serde_json::from_str::<AdvisoryResponse>(text)
        .map_err(|_| FallbackReason::InvalidResponse)?;
    if !request.summary.supports(decoded.focus) {
        return Err(FallbackReason::UnsupportedFocus);
    }
    Ok(decoded.focus)
}

/// Request one advisory result. Invalid, absent or timed-out providers yield a
/// deterministic human-review focus, not a passed check or action. A cancelled,
/// obsolete or ownerless request yields no advice, including no fallback.
/// Timeout and cancellation drop the cooperative provider future; they cannot
/// preempt a blocking poll or independently spawned provider work. This module
/// never spawns provider work and ships no live provider implementation.
pub async fn request_advice(
    request: AdvisoryRequest,
    provider: Option<&dyn AdvisoryProvider>,
    context_policy: ContextPolicy,
    bounds: ProviderBounds,
    mut validity: watch::Receiver<AdvisoryValidity>,
) -> Result<AdvisoryResult, AdvisoryRejection> {
    check_receiver(request.generation, &validity)?;
    let advice = if let Some(provider) = provider {
        // The shared defaults are also the maximum supported advisory limits.
        // A caller may tighten them, but may not turn this neutral boundary into
        // an unbounded wait or parse an arbitrarily large response.
        let ceiling = ProviderBounds::default();
        if bounds.total_timeout.is_zero()
            || bounds.total_timeout > ceiling.total_timeout
            || bounds.max_response_bytes == 0
            || bounds.max_response_bytes > ceiling.max_response_bytes
            || context_policy.max_json_bytes == 0
            || context_policy.max_json_bytes > ContextPolicy::default().max_json_bytes
        {
            fallback(request, FallbackReason::InvalidBounds)
        } else if let Ok(context) = bounded_json(&request.summary, context_policy) {
            // Old requests are not allowed to submit a context after replacement.
            check_receiver(request.generation, &validity)?;
            let response = tokio::time::timeout(bounds.total_timeout, async {
                provider.review(&context).await
            });
            tokio::pin!(response);
            let reply = loop {
                tokio::select! {
                    biased;
                    changed = validity.changed() => {
                        changed.map_err(|_| AdvisoryRejection::ValidityClosed)?;
                        check_receiver(request.generation, &validity)?;
                    }
                    reply = &mut response => break reply,
                }
            };
            check_receiver(request.generation, &validity)?;
            let focus = match reply {
                Err(_) | Ok(Err(ProviderError::Timeout)) => Err(FallbackReason::Timeout),
                Ok(Err(ProviderError::TooLarge)) => Err(FallbackReason::OutputLimit),
                Ok(Err(_)) => Err(FallbackReason::ProviderFailure),
                Ok(Ok(body)) => decode_reply(request, &body, bounds),
            };
            match focus {
                Ok(focus) => result(request, focus, AdvisorySource::Provider),
                Err(reason) => fallback(request, reason),
            }
        } else {
            fallback(request, FallbackReason::InputLimit)
        }
    } else {
        fallback(request, FallbackReason::NoProvider)
    };
    check_receiver(request.generation, &validity)?;
    Ok(advice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::pending,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tokio::sync::Notify;

    struct Mock {
        reply: Result<Vec<u8>, ProviderError>,
        seen: Mutex<Vec<Vec<u8>>>,
    }

    impl Mock {
        fn body(body: impl Into<Vec<u8>>) -> Self {
            Self {
                reply: Ok(body.into()),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl AdvisoryProvider for Mock {
        fn review<'a>(&'a self, context: &'a [u8]) -> AdvisoryFuture<'a> {
            self.seen.lock().unwrap().push(context.to_vec());
            Box::pin(async move { self.reply.clone() })
        }
    }

    fn request(summary: ReviewSummary) -> AdvisoryRequest {
        AdvisoryRequest {
            generation: 7,
            summary,
        }
    }

    fn valid() -> AdvisoryValidity {
        AdvisoryValidity {
            generation: 7,
            cancelled: false,
        }
    }

    async fn run(
        summary: ReviewSummary,
        provider: Option<&dyn AdvisoryProvider>,
    ) -> AdvisoryResult {
        let (_owner, validity) = watch::channel(valid());
        request_advice(
            request(summary),
            provider,
            ContextPolicy::default(),
            ProviderBounds::default(),
            validity,
        )
        .await
        .unwrap()
    }

    #[test]
    fn review_summary_has_a_bounded_count_domain() {
        assert!(ReviewSummary::new(10_000, 0, 0, 0).is_ok());
        assert!(ReviewSummary::new(10_000, 1, 0, 0).is_err());
        assert!(ReviewSummary::new(u32::MAX, u32::MAX, u32::MAX, u32::MAX).is_err());
    }

    #[tokio::test]
    async fn advisory_context_contains_only_allowlisted_counts() {
        let summary = ReviewSummary::new(2, 1, 3, 4).unwrap();
        let mock = Mock::body(br#"{"focus":"incomplete_evidence"}"#.to_vec());
        let advice = run(summary, Some(&mock)).await;
        assert_eq!(advice.focus, ReviewFocus::IncompleteEvidence);
        assert_eq!(advice.source, AdvisorySource::Provider);
        let seen = mock.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&seen[0]).unwrap(),
            serde_json::json!({"passed":2,"failed":1,"skipped":3,"pending":4})
        );
    }

    #[tokio::test]
    async fn absent_provider_deterministic_fallback_does_not_claim_acceptance() {
        for (summary, expected) in [
            (
                ReviewSummary::new(2, 1, 1, 1).unwrap(),
                ReviewFocus::Failures,
            ),
            (
                ReviewSummary::new(2, 0, 1, 0).unwrap(),
                ReviewFocus::IncompleteEvidence,
            ),
            (
                ReviewSummary::new(0, 0, 0, 0).unwrap(),
                ReviewFocus::IncompleteEvidence,
            ),
            (
                ReviewSummary::new(2, 0, 0, 0).unwrap(),
                ReviewFocus::Summary,
            ),
        ] {
            let advice = run(summary, None).await;
            assert_eq!(advice.focus, expected);
            assert_eq!(
                advice.source,
                AdvisorySource::DeterministicFallback(FallbackReason::NoProvider)
            );
        }
    }

    #[tokio::test]
    async fn input_limit_and_invalid_bounds_do_not_call_provider() {
        let request = request(ReviewSummary::new(1, 1, 0, 0).unwrap());
        let mock = Mock::body(br#"{"focus":"summary"}"#.to_vec());
        let (_owner, validity) = watch::channel(valid());
        let advice = request_advice(
            request,
            Some(&mock),
            ContextPolicy { max_json_bytes: 1 },
            ProviderBounds::default(),
            validity.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            advice.source,
            AdvisorySource::DeterministicFallback(FallbackReason::InputLimit)
        );
        let advice = request_advice(
            request,
            Some(&mock),
            ContextPolicy::default(),
            ProviderBounds {
                total_timeout: Duration::ZERO,
                ..ProviderBounds::default()
            },
            validity,
        )
        .await
        .unwrap();
        assert_eq!(
            advice.source,
            AdvisorySource::DeterministicFallback(FallbackReason::InvalidBounds)
        );
        let (_owner, validity) = watch::channel(valid());
        let advice = request_advice(
            request,
            Some(&mock),
            ContextPolicy::default(),
            ProviderBounds {
                max_response_bytes: usize::MAX,
                ..ProviderBounds::default()
            },
            validity,
        )
        .await
        .unwrap();
        assert_eq!(
            advice.source,
            AdvisorySource::DeterministicFallback(FallbackReason::InvalidBounds)
        );
        assert!(mock.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn malformed_unoffered_or_oversized_results_fall_back_without_payload_leak() {
        let summary = ReviewSummary::new(2, 0, 0, 0).unwrap();
        for (body, reason) in [
            (
                br#"{"focus":"summary","untrusted":"private text"}"#.to_vec(),
                FallbackReason::InvalidResponse,
            ),
            (
                br#"{"focus":"summary","focus":"failures"}"#.to_vec(),
                FallbackReason::InvalidResponse,
            ),
            (b"not json".to_vec(), FallbackReason::InvalidResponse),
            (vec![0xff], FallbackReason::InvalidResponse),
            (
                br#"{"focus":"failures"}"#.to_vec(),
                FallbackReason::UnsupportedFocus,
            ),
            (
                vec![b'x'; ProviderBounds::default().max_response_bytes + 1],
                FallbackReason::OutputLimit,
            ),
        ] {
            let mock = Mock::body(body);
            let advice = run(summary, Some(&mock)).await;
            assert_eq!(advice.focus, ReviewFocus::Summary);
            assert_eq!(advice.source, AdvisorySource::DeterministicFallback(reason));
        }
        let failed = Mock {
            reply: Err(ProviderError::Transport("untrusted private reason".into())),
            seen: Mutex::new(Vec::new()),
        };
        let advice = run(summary, Some(&failed)).await;
        assert_eq!(
            advice.source,
            AdvisorySource::DeterministicFallback(FallbackReason::ProviderFailure)
        );
        assert!(!format!("{advice:?}").contains("private"));
    }

    #[tokio::test]
    async fn preexisting_cancel_stale_or_closed_owner_rejects_without_provider() {
        let request = request(ReviewSummary::new(1, 0, 0, 0).unwrap());
        let mock = Mock::body(br#"{"focus":"summary"}"#.to_vec());
        for (initial, rejection) in [
            (
                AdvisoryValidity {
                    generation: 7,
                    cancelled: true,
                },
                AdvisoryRejection::Cancelled,
            ),
            (
                AdvisoryValidity {
                    generation: 8,
                    cancelled: false,
                },
                AdvisoryRejection::StaleGeneration,
            ),
        ] {
            let (_owner, validity) = watch::channel(initial);
            assert_eq!(
                request_advice(
                    request,
                    Some(&mock),
                    ContextPolicy::default(),
                    ProviderBounds::default(),
                    validity
                )
                .await,
                Err(rejection)
            );
        }
        let (owner, validity) = watch::channel(valid());
        drop(owner);
        assert_eq!(
            request_advice(
                request,
                Some(&mock),
                ContextPolicy::default(),
                ProviderBounds::default(),
                validity
            )
            .await,
            Err(AdvisoryRejection::ValidityClosed)
        );
        assert!(mock.seen.lock().unwrap().is_empty());
    }

    struct PendingMock {
        started: Notify,
        dropped: AtomicBool,
        calls: AtomicUsize,
    }

    struct DropNotice<'a>(&'a AtomicBool);
    impl Drop for DropNotice<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl PendingMock {
        fn new() -> Self {
            Self {
                started: Notify::new(),
                dropped: AtomicBool::new(false),
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl AdvisoryProvider for PendingMock {
        fn review<'a>(&'a self, _: &'a [u8]) -> AdvisoryFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let _notice = DropNotice(&self.dropped);
                self.started.notify_one();
                pending::<Result<Vec<u8>, ProviderError>>().await
            })
        }
    }

    #[tokio::test]
    async fn timeout_discards_cooperative_future_and_uses_deterministic_fallback() {
        let mock = PendingMock::new();
        let request = request(ReviewSummary::new(0, 1, 0, 0).unwrap());
        let (_owner, validity) = watch::channel(valid());
        let advice = request_advice(
            request,
            Some(&mock),
            ContextPolicy::default(),
            ProviderBounds {
                total_timeout: Duration::from_millis(1),
                ..ProviderBounds::default()
            },
            validity,
        )
        .await
        .unwrap();
        assert_eq!(advice.focus, ReviewFocus::Failures);
        assert_eq!(
            advice.source,
            AdvisorySource::DeterministicFallback(FallbackReason::Timeout)
        );
        assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
        assert!(mock.dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn pending_request_cancellation_or_replacement_discards_future_without_fallback() {
        for (updated, rejection) in [
            (
                AdvisoryValidity {
                    generation: 7,
                    cancelled: true,
                },
                AdvisoryRejection::Cancelled,
            ),
            (
                AdvisoryValidity {
                    generation: 8,
                    cancelled: false,
                },
                AdvisoryRejection::StaleGeneration,
            ),
        ] {
            let mock = PendingMock::new();
            let (owner, validity) = watch::channel(valid());
            let request = request(ReviewSummary::new(1, 1, 0, 0).unwrap());
            let send_change = async {
                mock.started.notified().await;
                owner.send_replace(updated);
            };
            let (advice, ()) = tokio::join!(
                request_advice(
                    request,
                    Some(&mock),
                    ContextPolicy::default(),
                    ProviderBounds::default(),
                    validity
                ),
                send_change
            );
            assert_eq!(advice, Err(rejection));
            assert!(mock.dropped.load(Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn pending_request_loses_owner_and_discards_cooperative_future() {
        let mock = PendingMock::new();
        let (owner, validity) = watch::channel(valid());
        let request = request(ReviewSummary::new(1, 1, 0, 0).unwrap());
        let close_owner = async {
            mock.started.notified().await;
            drop(owner);
        };
        let (advice, ()) = tokio::join!(
            request_advice(
                request,
                Some(&mock),
                ContextPolicy::default(),
                ProviderBounds::default(),
                validity
            ),
            close_owner
        );
        assert_eq!(advice, Err(AdvisoryRejection::ValidityClosed));
        assert!(mock.dropped.load(Ordering::SeqCst));
    }

    struct InvalidatingMock(watch::Sender<AdvisoryValidity>);
    impl AdvisoryProvider for InvalidatingMock {
        fn review<'a>(&'a self, _: &'a [u8]) -> AdvisoryFuture<'a> {
            Box::pin(async move {
                self.0.send_replace(AdvisoryValidity {
                    generation: 8,
                    cancelled: false,
                });
                Ok(br#"{"focus":"summary"}"#.to_vec())
            })
        }
    }

    #[tokio::test]
    async fn result_becoming_ready_after_generation_change_is_not_returned() {
        let (owner, validity) = watch::channel(valid());
        let mock = InvalidatingMock(owner);
        let request = request(ReviewSummary::new(1, 0, 0, 0).unwrap());
        assert_eq!(
            request_advice(
                request,
                Some(&mock),
                ContextPolicy::default(),
                ProviderBounds::default(),
                validity
            )
            .await,
            Err(AdvisoryRejection::StaleGeneration)
        );
        let advice = run(request.summary, None).await;
        assert_eq!(
            advice.validate_current(AdvisoryValidity {
                generation: 8,
                cancelled: false
            }),
            Err(AdvisoryRejection::StaleGeneration)
        );
    }
}
