use wow_state::Snapshot;
#[derive(Clone, Copy, Debug)]
pub struct AuctionIntent {
    pub query_generation: u64,
    pub listing_id: u64,
    pub max_buyout: u64,
}
pub fn purchase_valid(
    state: &Snapshot,
    intent: AuctionIntent,
    asset_mutation_allowed: bool,
) -> bool {
    if !asset_mutation_allowed {
        return false;
    }
    let a = &state.state.inventory.auction;
    if a.query_generation != intent.query_generation {
        return false;
    }
    a.listings.get(&intent.listing_id).is_some_and(|l| {
        l.count > 0
            && l.buyout > 0
            && l.buyout <= intent.max_buyout
            && l.buyout <= state.state.inventory.money
    })
}

/// Opt-in only, nearby and stationary. A complete item metadata and owned-object
/// witness is essential; no equipment, rare, unique, or unknown collectible is admitted.
pub fn surplus_candidates(
    snapshot: &Snapshot,
    fees: &wow_infra::config::runtime_data::AuctionFeeTerms,
    reserve: u64,
) -> Option<Vec<wow_domain::AuctionSurplusWork>> {
    let state = &snapshot.state;
    let inventory = &state.inventory;
    if !state.session.in_world || state.session.world_entry_revision.is_none() || state.session.realm.as_deref() != Some(fees.realm.as_str())
        || fees.realm.is_empty() || fees.house == 0 || fees.deposit_percent > 100
        || fees.cut_percent > 100 || fees.minimum_deposit == 0
        || !state.professions.known || !state.quests.journal_authoritative
        // Initial scope does not claim complete recipe valuation for trained
        // material-consuming professions. Fishing has no material inputs.
        || !state.professions.primary_professions.is_empty() || state.professions.cooking || state.professions.first_aid
        || !inventory.instances_authoritative
        || !inventory.totals_authoritative || !inventory.money_authoritative
        || !inventory.free_slots_authoritative || inventory.free_slots > 2
        || inventory.trade.open || inventory.current_loot.is_some()
        || !super::bank::bank_work_allowed(snapshot)
    {
        return None;
    }
    let position = state.position.player?;
    let auctioneer = state
        .entities
        .0
        .values()
        .filter(|ent| {
            ent.npc_flags.is_some_and(|flags| flags & 0x0020_0000 != 0)
                && crate::interaction::is_nearby_interactable_unit(ent, position, 5.0)
        })
        .map(|ent| ent.id)
        .min()?;
    let mut keep = super::inventory::protected_active_quest_items(&state.quests)?;
    keep.extend(
        crate::combat::spells::reagent_item_counts(state.capabilities.spells.iter().copied())
            .into_keys(),
    );
    for id in &state.professions.known_recipes {
        let recipe = crate::gathering::crafting::craft_recipe(*id)?;
        keep.extend(recipe.reagents.iter().map(|(item, _)| *item));
        keep.extend(recipe.tool_items.iter().copied());
    }
    inventory
        .instances
        .values()
        .filter_map(|source| {
            let owned = inventory.auction_owned_evidence.get(&source.guid)?;
            let template = inventory.item_metadata.get(&source.item)?;
            let proof = template.auction_template?;
            if source.count == 0
                || source.guid.0 == 0
                || owned.item != source.item
                || owned.count != source.count
                || owned.backpack_slot != source.backpack_slot
                || !(23..=38).contains(&source.backpack_slot)
                || owned.flags != 0
                || owned.duration != 0
                || owned.random_property != 0
                || owned.has_enchant
                || template.item_class != 7
                || !matches!(template.quality, 1 | 2)
                || template.sell_price == 0
                || template.name.is_empty()
                || template.use_spell_id != 0
                || proof.flags != 0
                || proof.flags2 != 0
                || proof.bonding != 0
                || proof.max_count > 0
                || proof.stackable < 2
                || source.count > proof.stackable as u32
                || keep.contains(&source.item)
                || inventory.trade.our_items.contains_key(&source.item)
                || inventory
                    .auction
                    .last_rejected_listing
                    .is_some_and(|rejection| {
                        rejection.source_guid == source.guid
                            && rejection.scope.auctioneer == auctioneer
                            && rejection.scope.house == fees.house
                            && rejection.count == source.count
                            && (rejection.error != 3 || rejection.wallet == inventory.money)
                    })
            {
                return None;
            }
            let count = inventory.carried_count(source.item)?;
            (count >= source.count).then(|| wow_domain::AuctionSurplusWork {
                auctioneer,
                item_guid: source.guid,
                item: source.item,
                count: source.count,
                slot: source.backpack_slot,
                created_at: owned.created_at,
                name: template.name.clone(),
                vendor_unit: template.sell_price,
                realm: fees.realm.clone(),
                house: fees.house,
                deposit_percent: fees.deposit_percent,
                cut_percent: fees.cut_percent,
                minimum_deposit: fees.minimum_deposit,
                wallet: inventory.money,
                reserve,
                carried_before: count,
            })
        })
        .collect::<Vec<_>>()
        .into()
}

/// Net price only from a complete scoped comparable market page.
pub fn listing_profitable(snapshot: &Snapshot, work: &wow_domain::AuctionSurplusWork) -> bool {
    let Some(view) = snapshot.state.inventory.auction.inspection.as_ref() else {
        return false;
    };
    if view.scope.auctioneer != work.auctioneer
        || view.scope.house != work.house
        || view.item != work.item
        || view.total as usize != view.rows.len()
        || view.source_guid != work.item_guid
        || view.source_count != work.count
        || view.source_created_at != work.created_at
        || snapshot.state.session.character_guid != Some(view.scope.owner.0)
    {
        return false;
    }
    let Some(age) = wow_domain::time::Millis::wall_clock_now()
        .0
        .checked_sub(view.observed_at_ms)
    else {
        return false;
    };
    let Some(price) = view
        .rows
        .iter()
        .filter(|row| {
            row.owner != view.scope.owner
                && row.item == work.item
                && row.count == work.count
                && !row.has_enchant
                && row.random_property == 0
                && row.suffix == 0
                && u64::from(row.expires_ms) > age
                && row.buyout > 0
        })
        .map(|row| row.buyout)
        .min()
    else {
        return false;
    };
    let vendor = u64::from(work.vendor_unit) * u64::from(work.count);
    let Some(raw_deposit) = vendor.checked_mul(u64::from(work.deposit_percent)) else {
        return false;
    };
    if raw_deposit % 100 != 0 && raw_deposit / 100 >= u64::from(work.minimum_deposit) {
        return false;
    }
    let deposit = raw_deposit
        .div_ceil(100)
        .max(u64::from(work.minimum_deposit));
    let cut = (u64::from(price) * u64::from(work.cut_percent)).div_ceil(100);
    u64::from(price)
        .checked_sub(cut)
        .and_then(|v| v.checked_sub(deposit))
        .is_some_and(|net| net > vendor)
        && work
            .wallet
            .checked_sub(deposit)
            .is_some_and(|remaining| remaining >= work.reserve)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{AuthoritativeState, inventory::AuctionListing};

    #[test]
    fn bid_only_listings_are_not_free_buyouts() {
        let mut state = AuthoritativeState::default();
        state.inventory.money = 5;
        let listing = AuctionListing {
            listing_id: 1,
            item: 10,
            count: 1,
            buyout: 0,
        };
        state.inventory.auction.listings.insert(1, listing);
        let intent = AuctionIntent {
            query_generation: 0,
            listing_id: 1,
            max_buyout: 5,
        };
        assert!(!purchase_valid(&Snapshot::from_state(&state), intent, true));
        state.inventory.auction.listings.get_mut(&1).unwrap().buyout = 5;
        assert!(purchase_valid(&Snapshot::from_state(&state), intent, true));
    }
}
