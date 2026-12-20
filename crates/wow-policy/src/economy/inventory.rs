use std::collections::BTreeMap;
use wow_state::Snapshot;

/// Check total quantities across repeated rows; never wrap an oversized request.
pub(crate) fn has_item_quantities(
    state: &Snapshot,
    quantities: impl IntoIterator<Item = (u32, u32)>,
) -> bool {
    let mut totals = BTreeMap::<u32, u32>::new();
    quantities.into_iter().all(|(item, count)| {
        let total = totals.entry(item).or_default();
        let Some(next) = total.checked_add(count) else {
            return false;
        };
        *total = next;
        state.state.inventory.has(item, next)
    })
}
pub fn has_item(state: &Snapshot, item: u32, count: u32) -> bool {
    state.state.inventory.has(item, count)
}
pub fn has_space(state: &Snapshot) -> bool {
    state.state.inventory.free_slots > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::AuthoritativeState;

    #[test]
    fn quantity_check_does_not_saturate_a_request_larger_than_the_inventory_counter() {
        let mut state = AuthoritativeState::default();
        state.inventory.items.insert(8, u32::MAX);
        let snapshot = Snapshot::from_state(&state);
        assert!(has_item_quantities(&snapshot, [(8, u32::MAX - 1), (8, 1)]));
        assert!(!has_item_quantities(&snapshot, [(8, u32::MAX), (8, 1)]));
    }
}
