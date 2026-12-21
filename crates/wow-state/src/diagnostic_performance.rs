//! Run-local observations of projection cost. These do not change gameplay state.
use serde::{Deserialize, Serialize};

pub const TIMING_BUCKET_UPPER_US: [u64; 16] = [
    25,
    50,
    100,
    200,
    350,
    500,
    750,
    1_000,
    1_500,
    2_000,
    3_000,
    4_000,
    6_000,
    10_000,
    25_000,
    u64::MAX,
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProjectionHistogram {
    pub count: u64,
    pub total_us: u64,
    pub min_us: Option<u64>,
    pub max_us: Option<u64>,
    pub buckets: [u64; 16],
}

impl ProjectionHistogram {
    pub fn record(&mut self, us: u64) {
        self.count = self.count.saturating_add(1);
        self.total_us = self.total_us.saturating_add(us);
        self.min_us = Some(self.min_us.map_or(us, |old| old.min(us)));
        self.max_us = Some(self.max_us.map_or(us, |old| old.max(us)));
        let index = TIMING_BUCKET_UPPER_US.partition_point(|&upper| upper < us);
        self.buckets[index] = self.buckets[index].saturating_add(1);
    }

    pub fn upper_quantile_us(&self, percentile: u64) -> Option<u64> {
        if self.count == 0 {
            return None;
        }
        let rank = self
            .count
            .saturating_mul(percentile.clamp(1, 100))
            .div_ceil(100);
        let mut seen = 0u64;
        for (n, upper) in self.buckets.iter().zip(TIMING_BUCKET_UPPER_US) {
            seen = seen.saturating_add(*n);
            if seen >= rank {
                return self.max_us.map(|max| upper.min(max));
            }
        }
        self.max_us
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProjectionPerformance {
    pub frames_received: u64,
    pub frames_without_observation_changes: u64,
    pub world_projection_count: u64,
    pub world_projection_objects: u64,
    pub projection_skipped_count: u64,
    pub motion_refresh_count: u64,
    pub motion_refresh_age_ms: Option<u64>,
    pub world_projection_us: ProjectionHistogram,
    pub inventory_projection_us: ProjectionHistogram,
    pub recent_projection_us: ProjectionHistogram,
}
