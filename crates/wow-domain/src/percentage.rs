use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Percentage(pub f32);

impl Percentage {
    pub fn clamped(value: f32) -> Self {
        // An unknown numeric value must not leak a NaN into decisions or JSON.
        Self(if value.is_nan() {
            0.0
        } else {
            value.clamp(0.0, 1.0)
        })
    }
    pub fn ratio(numerator: u64, denominator: u64) -> Self {
        if denominator == 0 {
            return Self(0.0);
        }
        Self::clamped(numerator as f32 / denominator as f32)
    }
}

/// Calculate a whole percentage from unsigned resource counters.
/// A zero maximum has no percentage. The result is not clamped.
pub fn whole_percent(current: u32, maximum: u32) -> Option<u64> {
    (u64::from(current) * 100).checked_div(u64::from(maximum))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn whole_percent_handles_zero_floor_and_large_counters() {
        assert_eq!(whole_percent(12, 0), None);
        assert_eq!(whole_percent(0, 1), Some(0));
        assert_eq!(whole_percent(1, 3), Some(33));
        assert_eq!(whole_percent(u32::MAX, u32::MAX), Some(100));
        assert_eq!(whole_percent(u32::MAX, 1), Some(429_496_729_500));
    }

    #[test]
    fn zero_denominator_is_zero() {
        assert_eq!(Percentage::ratio(10, 0), Percentage(0.0));
    }
    #[test]
    fn clamped_percentage_is_finite_for_nonfinite_inputs() {
        assert_eq!(Percentage::clamped(f32::NAN), Percentage(0.0));
        assert_eq!(Percentage::clamped(f32::NEG_INFINITY), Percentage(0.0));
        assert_eq!(Percentage::clamped(f32::INFINITY), Percentage(1.0));
    }

    #[test]
    fn ratio_clamps() {
        assert_eq!(Percentage::ratio(2, 1), Percentage(1.0));
    }
}
