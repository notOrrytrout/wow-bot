use std::time::{Duration, Instant};
#[derive(Clone, Debug)]
pub struct RiskEvidence {
    pub source: String,
    pub score: f32,
    pub observed_at: Instant,
    pub ttl: Duration,
}
impl RiskEvidence {
    pub fn current(&self, now: Instant) -> bool {
        self.score.is_finite()
            && now
                .checked_duration_since(self.observed_at)
                .is_some_and(|age| age <= self.ttl)
    }
}
pub fn bounded_current(evidence: &[RiskEvidence], now: Instant, max: usize) -> Vec<&RiskEvidence> {
    evidence
        .iter()
        .rev()
        .filter(|e| e.current(now))
        .take(max)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risk_evidence_rejects_future_observations_and_invalid_scores() {
        let now = Instant::now();
        let mut evidence = RiskEvidence {
            source: String::new(),
            score: 5.0,
            observed_at: now + Duration::from_secs(1),
            ttl: Duration::from_secs(1),
        };
        assert!(!evidence.current(now));
        evidence.observed_at = now;
        assert!(evidence.current(now));
        evidence.score = f32::NAN;
        assert!(!evidence.current(now));
    }
}
