//! Stock item eligibility is supplemental; ownership/readiness always comes from this session.
use wow_domain::gathering::{ProfessionItemSelection, ProfessionProcess};
use wow_state::Snapshot;

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/data/processing-items.rs"
));

pub fn minimum_skill(operation: ProfessionProcess, item: u32) -> Option<u16> {
    let rows = match operation {
        ProfessionProcess::Disenchant => DISENCHANT_ITEMS,
        ProfessionProcess::Milling => MILLING_ITEMS,
        ProfessionProcess::Prospecting => PROSPECTING_ITEMS,
    };
    rows.binary_search_by_key(&item, |row| row.0)
        .ok()
        .map(|index| rows[index].1.max(1))
}

pub fn ready(
    snapshot: &Snapshot,
    operation: ProfessionProcess,
    selection: ProfessionItemSelection,
) -> Result<(), &'static str> {
    if !selection.valid_for(operation) {
        return Err("processing_exact_stack_required");
    }
    let rank = minimum_skill(operation, selection.item).ok_or("processing_item_ineligible")?;
    let state = &snapshot.state;
    if !state
        .position
        .player
        .is_some_and(|position| position.point.is_finite())
        || !super::resource::safe_to_gather(snapshot)
    {
        return Err("processing_player_not_ready");
    }
    if !state.professions.known
        || state.professions.skill(operation.skill()) < rank
        || !state.capabilities.spells.contains(&operation.spell())
    {
        return Err("processing_spell_or_skill_missing");
    }
    if state
        .capabilities
        .spell_cooldowns
        .get(&operation.spell())
        .is_some_and(|until| *until > wow_domain::time::Millis::wall_clock_now().0)
    {
        return Err("processing_spell_on_cooldown");
    }
    let inventory = &state.inventory;
    if !inventory.instances_authoritative
        || inventory.trade.open
        || inventory.count(selection.item) < selection.stack_count
        || inventory
            .instances
            .get(&selection.item_guid)
            .is_none_or(|stack| {
                stack.item != selection.item
                    || stack.backpack_slot != selection.backpack_slot
                    || stack.count != selection.stack_count
            })
    {
        return Err("processing_exact_stack_unconfirmed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ProfessionProcess::*;

    #[test]
    fn stock_items_match_only_their_processing_operation() {
        for (kind, stock_item) in [(Disenchant, 727), (Milling, 2447), (Prospecting, 2770)] {
            assert_eq!(minimum_skill(kind, stock_item), Some(1));
            for other in [Disenchant, Milling, Prospecting] {
                if other != kind {
                    assert_eq!(minimum_skill(other, stock_item), None);
                }
            }
        }
        assert_eq!(minimum_skill(Disenchant, 647), Some(200));
        assert_eq!(minimum_skill(Disenchant, 6948), None);
    }
}
