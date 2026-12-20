pub fn acceptable(score: f32, limit: f32) -> bool {
    score.is_finite() && score <= limit
}
pub fn should_replace(
    current: f32,
    candidate: f32,
    material_improvement: f32,
    immediate_danger: bool,
) -> bool {
    candidate.is_finite()
        && (immediate_danger
            || (current.is_finite()
                && material_improvement.is_finite()
                && candidate < current
                && current - candidate >= material_improvement.max(0.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_needs_a_valid_candidate_even_in_danger() {
        assert!(!should_replace(10.0, f32::NAN, 1.0, true));
        assert!(!should_replace(10.0, 10.0, 0.0, false));
        assert!(!should_replace(10.0, 11.0, -2.0, false));
        assert!(should_replace(10.0, 9.0, 1.0, false));
        assert!(should_replace(f32::INFINITY, 9.0, 1.0, true));
    }
}
