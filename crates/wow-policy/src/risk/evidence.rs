use std::time::Instant;
#[derive(Clone, Debug)]
pub struct RiskEvidence {
    pub source: String,
    pub score: f32,
    pub observed_at: Instant,
}
impl RiskEvidence {
    pub fn current(&self, now: Instant) -> bool {
        self.score.is_finite() && self.observed_at <= now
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
    use std::time::Duration;

    #[test]
    fn risk_evidence_rejects_future_observations_and_invalid_scores() {
        let now = Instant::now();
        let mut evidence = RiskEvidence {
            source: String::new(),
            score: 5.0,
            observed_at: now + Duration::from_secs(1),
        };
        assert!(!evidence.current(now));
        evidence.observed_at = now;
        assert!(evidence.current(now));
        assert!(evidence.current(now + Duration::from_secs(100_000)));
        evidence.score = f32::NAN;
        assert!(!evidence.current(now));
    }
}
