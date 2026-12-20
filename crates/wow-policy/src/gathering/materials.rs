use super::{craft_action, crafting::craft_recipe};
use wow_domain::{EntityId, GameplayCommand, MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER};
use wow_infra::world_knowledge::{VendorKind, embedded_azerothcore_catalog};
use wow_state::Snapshot;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MaterialOffer {
    pub vendor: EntityId,
    pub slot: u32,
    pub item: u32,
    pub units: u32,
    pub price: u64,
}

impl MaterialOffer {
    pub fn command(self) -> GameplayCommand {
        GameplayCommand::VendorBuy {
            vendor: self.vendor,
            item: self.item,
            slot: self.slot,
            count: 1,
        }
    }
}

pub fn backpack_count(snapshot: &Snapshot, item: u32) -> u32 {
    snapshot
        .state
        .inventory
        .instances
        .values()
        .filter(|stack| stack.item == item)
        .fold(0, |sum, stack| sum.saturating_add(stack.count))
}

pub fn nearby_seller(snapshot: &Snapshot, vendor: EntityId) -> bool {
    snapshot.state.position.player.is_some_and(|position| {
        snapshot
            .state
            .entities
            .0
            .get(&vendor)
            .is_some_and(|entity| {
                crate::interaction::is_nearby_interactable_unit(entity, position, 5.0)
                    && embedded_azerothcore_catalog()
                        .vendor_offers_service(entity.entry, VendorKind::Sell)
            })
    })
}

/// Only current normally priced stock that fills at most the one-craft deficit.
pub fn eligible_offers(
    snapshot: &Snapshot,
    recipe: u32,
    vendor: EntityId,
    budget: u64,
) -> impl Iterator<Item = MaterialOffer> + '_ {
    let inventory = &snapshot.state.inventory;
    let has_room = inventory.free_slots > 0;
    let can_buy = budget > 0
        && inventory.money_authoritative
        && has_room
        && inventory.vendor == Some(vendor)
        && nearby_seller(snapshot, vendor)
        && matches!(
            craft_action::ready(snapshot, recipe),
            Err("craft_reagents_missing")
        );
    let recipe = craft_recipe(recipe);
    inventory
        .vendor_inventory
        .iter()
        .filter(move |list| can_buy && list.vendor == vendor)
        .flat_map(|list| &list.offers)
        .filter_map(move |offer| {
            let needed = recipe?
                .reagents
                .iter()
                .find(|(item, _)| *item == offer.item)?
                .1
                .saturating_sub(backpack_count(snapshot, offer.item));
            let price = u64::from(offer.price_copper);
            let units = offer.buy_count;
            (units > 0
                && units <= needed
                && price > 0
                && price <= budget
                && price.saturating_add(MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER)
                    <= inventory.money
                && offer.extended_cost == 0
                && offer.stock.is_none_or(|stock| stock >= units))
            .then_some(MaterialOffer {
                vendor,
                slot: offer.slot,
                item: offer.item,
                units,
                price,
            })
        })
}

/// Return the first lot of a complete one-craft plan, or no purchase at all.
/// Prefer a single live vendor and an exact, integral number of lots per line;
/// no speculative substitutes, overbuying, or shopping across vendors.
pub fn shopping_plan(
    snapshot: &Snapshot,
    recipe: u32,
    vendor: EntityId,
    budget: u64,
) -> Option<MaterialOffer> {
    let requirements = craft_recipe(recipe)?.reagents;
    let inventory = &snapshot.state.inventory;
    let offers = eligible_offers(snapshot, recipe, vendor, budget).collect::<Vec<_>>();
    let mut first = None;
    let mut total = 0u64;
    let mut slots = 0u16;
    for &(item, required) in requirements {
        let missing = required.saturating_sub(backpack_count(snapshot, item));
        if missing == 0 {
            continue;
        }
        slots = slots.checked_add(1)?;
        let (cost, offer) = offers
            .iter()
            .filter(|offer| offer.item == item)
            .filter_map(|offer| {
                if !missing.is_multiple_of(offer.units) {
                    return None;
                }
                let row = inventory
                    .vendor_inventory
                    .as_ref()?
                    .offers
                    .iter()
                    .find(|row| row.slot == offer.slot && row.item == offer.item)?;
                if row.stock.is_some_and(|stock| stock < missing) {
                    return None;
                }
                Some((
                    offer.price.checked_mul(u64::from(missing / offer.units))?,
                    *offer,
                ))
            })
            .min_by_key(|(cost, offer)| (*cost, offer.slot))?;
        total = total.checked_add(cost)?;
        first.get_or_insert(offer);
    }
    (inventory.free_slots >= slots
        && total <= budget
        && total.checked_add(MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER)? <= inventory.money)
        .then_some(first)
        .flatten()
}
