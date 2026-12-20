use wow_domain::EntityId;

/// Choose the nearest candidate and break equal-distance ties by entity ID.
pub(crate) fn nearest_entity_id(
    candidates: impl Iterator<Item = (EntityId, f32)>,
) -> Option<EntityId> {
    candidates
        .filter(|(_, distance)| distance.is_finite() && *distance >= 0.0)
        .min_by(|(left_id, left_distance), (right_id, right_distance)| {
            left_distance
                .total_cmp(right_distance)
                .then_with(|| left_id.cmp(right_id))
        })
        .map(|(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_candidate_ignores_invalid_distances() {
        let invalid = [
            (EntityId(1), -f32::NAN),
            (EntityId(2), f32::INFINITY),
            (EntityId(3), -1.0),
        ];
        assert_eq!(nearest_entity_id(invalid.into_iter()), None);
        assert_eq!(
            nearest_entity_id(invalid.into_iter().chain([(EntityId(4), 6.0)])),
            Some(EntityId(4))
        );
    }

    #[test]
    fn nearest_candidate_uses_entity_id_for_distance_ties() {
        assert_eq!(
            nearest_entity_id(
                [(EntityId(8), 4.0), (EntityId(3), 4.0), (EntityId(9), 6.0)].into_iter()
            ),
            Some(EntityId(3))
        );
    }
}
