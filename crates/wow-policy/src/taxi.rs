//! Restrict automatic flight to observed, known direct same-map paths and an
//! client with an observed supported server-movement completion lifecycle.
use wow_domain::{EntityId, MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER, WorldPosition};
use wow_infra::world_knowledge::taxi::direct_taxi_catalog;
use wow_state::{Snapshot, entities::EntityKind};
pub fn can_prepare(s: &Snapshot, flightmaster: EntityId) -> bool {
    let st = &s.state;
    let Some(pos) = st.position.player else {
        return false;
    };
    let Some(npc) = st.entities.0.get(&flightmaster) else {
        return false;
    };
    crate::travel::service_travel_safe(s, wow_domain::time::Millis::wall_clock_now().0)
        && st.taxi.direct_flight_available()
        && !st.taxi.blocks_commands()
        && !st.position.moving
        && npc.kind == EntityKind::Unit
        && npc.interactable
        && !npc.hostile
        && npc.faction_reaction != wow_state::entities::FactionReaction::Hostile
        && npc.npc_flags.is_some_and(|flags| flags & 0x2000 != 0)
        && npc
            .position
            .is_some_and(|p| p.map == pos.map && p.point.distance(pos.point) <= 5.0)
}
pub fn select_direct(
    s: &Snapshot,
    flightmaster: EntityId,
    goal: WorldPosition,
) -> Option<(u32, u32)> {
    if !can_prepare(s, flightmaster) {
        return None;
    }
    let st = &s.state;
    let pos = st.position.player?;
    if goal.map != pos.map || !goal.point.is_finite() {
        return None;
    }
    let menu = st
        .taxi
        .menu
        .as_ref()
        .filter(|m| m.flightmaster == flightmaster)?;
    let c = direct_taxi_catalog();
    let from = c.node(menu.source)?;
    if from.map != pos.map
        || from.point.distance(pos.point) > 50.0
        || !menu.known_nodes.contains(&menu.source)
        || !st.inventory.money_authoritative
    {
        return None;
    }
    let dist = pos.point.distance(goal.point);
    if dist < 600.0 || !dist.is_finite() {
        return None;
    }
    // Only routes that save substantial ground travel after arrival.
    menu.known_nodes
        .iter()
        .copied()
        .filter(|to| *to != menu.source)
        .filter_map(|to| {
            let p = c.node(to)?;
            let fare = c.fare(menu.source, to)?;
            let remaining = p.point.distance(goal.point);
            (p.map == goal.map
                && remaining + 250.0 < dist
                && u64::from(fare)
                    <= st
                        .inventory
                        .money
                        .saturating_sub(MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER))
            .then_some((remaining, fare, to))
        })
        .min_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        })
        .map(|(_, _, to)| (menu.source, to))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{AuthoritativeState, entities::EntityState, taxi::TaxiMenu};
    fn fixture() -> (AuthoritativeState, WorldPosition, EntityId) {
        let catalog = direct_taxi_catalog();
        let from = catalog.node(2).unwrap();
        let goal = catalog.node(4).unwrap();
        let player = EntityId(1);
        let flightmaster = EntityId(2);
        let mut st = AuthoritativeState::default();
        st.session.in_world = true;
        st.session.character_guid = Some(player.0);
        st.position.player = Some(from);
        st.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                position: Some(from),
                ..Default::default()
            },
        );
        st.entities.0.insert(
            flightmaster,
            EntityState {
                id: flightmaster,
                kind: EntityKind::Unit,
                npc_flags: Some(0x2000),
                interactable: true,
                position: Some(from),
                ..Default::default()
            },
        );
        st.inventory.money = 2_000;
        st.inventory.money_authoritative = true;
        st.taxi.attended = true;
        st.taxi.menu = Some(TaxiMenu {
            flightmaster,
            source: 2,
            known_nodes: vec![2, 4],
        });
        (st, goal, flightmaster)
    }
    #[test]
    fn direct_flight_requires_supported_client_known_nodes_and_reserve() {
        let (mut st, goal, npc) = fixture();
        assert_eq!(
            select_direct(&Snapshot::from_state(&st), npc, goal),
            Some((2, 4))
        );
        st.taxi.attended = false;
        assert!(select_direct(&Snapshot::from_state(&st), npc, goal).is_none());
        st.taxi.headless_completion = true;
        assert_eq!(
            select_direct(&Snapshot::from_state(&st), npc, goal),
            Some((2, 4))
        );
        st.taxi.attended = true;
        st.taxi.headless_completion = false;
        st.inventory.money = MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER + 109;
        assert!(select_direct(&Snapshot::from_state(&st), npc, goal).is_none());
        st.inventory.money += 1;
        assert_eq!(
            select_direct(&Snapshot::from_state(&st), npc, goal),
            Some((2, 4))
        );
        st.taxi.menu.as_mut().unwrap().known_nodes = vec![2];
        assert!(select_direct(&Snapshot::from_state(&st), npc, goal).is_none());
    }
}
