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
pub fn partner_nearby(state: &Snapshot, partner: EntityId) -> bool {
    let world = &state.state;
    if world.session.character_guid == Some(partner.0) {
        return false;
    }
    let Some(from) = world.position.player else {
        return false;
    };
    world.entities.0.get(&partner).is_some_and(|entity| {
        entity.kind == wow_state::entities::EntityKind::Player
            && !entity.hostile
            && entity.health.is_some_and(|(hp, max)| hp > 0 && hp <= max)
            && entity.position.is_some_and(|to| {
                from.map == to.map
                    && wow_domain::distance::Yards::between(from.point, to.point)
                        .is_some_and(|d| d.0 <= 10.0)
            })
    })
}

pub fn clear_gift_acceptable(state: &Snapshot, generation: u64, partner: EntityId) -> bool {
    let inventory = &state.state.inventory;
    let t = &inventory.trade;
    // With no stock stack-size guarantee, reserve one free slot per unit.
    let required_slots = t.their_items.iter().try_fold(0u32, |sum, (&item, &count)| {
        (item != 0 && count > 0).then_some(())?;
        sum.checked_add(count)
    });
    t.open
        && t.generation == generation
        && t.partner == Some(partner)
        && t.offer_authoritative
        && t.partner_accepted
        && !t.nontraded_item
        && t.our_items.is_empty()
        && t.our_money == 0
        && partner_nearby(state, partner)
        && t.their_items.len() <= 6
        && (!t.their_items.is_empty() || t.their_money > 0)
        && required_slots.is_some_and(|slots| {
            slots == 0
                || (inventory.free_slots_authoritative && slots <= u32::from(inventory.free_slots))
        })
        && (t.their_money == 0
            || (inventory.money_authoritative
                && inventory
                    .money
                    .checked_add(t.their_money)
                    .is_some_and(|total| total <= i32::MAX as u64)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::AuthoritativeState;

    #[test]
    fn gifts_require_exact_fresh_accepted_offer_and_capacity_only_for_items() {
        use wow_domain::{Vec3, WorldPosition};
        use wow_state::entities::{EntityKind, EntityState};
        let partner = EntityId(7);
        let mut state = AuthoritativeState::default();
        let pos = WorldPosition {
            map: 0,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        state.position.player = Some(pos);
        state.entities.0.insert(
            partner,
            EntityState {
                id: partner,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                position: Some(pos),
                ..Default::default()
            },
        );
        state.inventory.trade.open = true;
        state.inventory.trade.generation = 12;
        state.inventory.trade.partner = Some(partner);
        state.inventory.trade.offer_authoritative = true;
        state.inventory.trade.partner_accepted = true;
        state.inventory.money_authoritative = true;
        state.inventory.trade.their_money = 10;
        let allowed = |state: &AuthoritativeState, generation| {
            clear_gift_acceptable(&Snapshot::from_state(state), generation, partner)
        };
        assert!(allowed(&state, 12));
        assert!(!allowed(&state, 11));
        state.inventory.trade.their_items.insert(42, 2);
        state.inventory.free_slots = 2;
        assert!(!allowed(&state, 12));
        state.inventory.free_slots_authoritative = true;
        assert!(allowed(&state, 12));
        state.inventory.trade.nontraded_item = true;
        assert!(!allowed(&state, 12));
        state.inventory.trade.nontraded_item = false;
        state.inventory.trade.our_money = 1;
        assert!(!allowed(&state, 12));
        state.inventory.trade.our_money = 0;
        state.inventory.trade.partner_accepted = false;
        assert!(!allowed(&state, 12));
    }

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
