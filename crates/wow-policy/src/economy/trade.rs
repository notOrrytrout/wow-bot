use wow_domain::EntityId;
use wow_state::Snapshot;
#[derive(Clone, Debug)]
pub struct TradeIntent {
    pub generation: u64,
    pub partner: EntityId,
    pub give_items: Vec<(u32, u32)>,
    pub give_money: u64,
}
pub fn valid(state: &Snapshot, intent: &TradeIntent, asset_mutation_allowed: bool) -> bool {
    if !asset_mutation_allowed {
        return false;
    }
    let t = &state.state.inventory.trade;
    t.open
        && t.generation == intent.generation
        && t.partner == Some(intent.partner)
        && super::inventory::has_item_quantities(state, intent.give_items.iter().copied())
        && state.state.inventory.money >= intent.give_money
}
pub fn clear_gift_acceptable(state: &Snapshot, generation: u64, partner: EntityId) -> bool {
    let t = &state.state.inventory.trade;
    t.open
        && t.generation == generation
        && t.partner == Some(partner)
        && t.our_items.is_empty()
        && t.our_money == 0
        && (!t.their_items.is_empty() || t.their_money > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::AuthoritativeState;

    #[test]
    fn trade_checks_total_quantity_for_repeated_item_rows() {
        let mut state = AuthoritativeState::default();
        state.inventory.trade.open = true;
        state.inventory.trade.partner = Some(EntityId(7));
        state.inventory.items.insert(11, 3);
        let mut intent = TradeIntent {
            generation: 0,
            partner: EntityId(7),
            give_items: vec![(11, 2), (11, 2)],
            give_money: 0,
        };
        assert!(!valid(&Snapshot::from_state(&state), &intent, true));
        intent.give_items[1].1 = 1;
        assert!(valid(&Snapshot::from_state(&state), &intent, true));
    }
}
