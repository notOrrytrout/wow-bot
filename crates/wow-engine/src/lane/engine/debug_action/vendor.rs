use super::*;
use wow_state::inventory::InventoryState;

pub(super) struct VendorEvidence {
    vendor: EntityId,
    item: u32,
    expected_items: u32,
    expected_copper: u64,
    sold_stack: Option<(EntityId, u32)>,
    observed_inventory: bool,
    observed_money: bool,
}

impl VendorEvidence {
    fn backpack_count(inventory: &InventoryState, item: u32) -> Option<u32> {
        inventory.instances_authoritative.then_some(())?;
        inventory
            .instances
            .values()
            .filter(|stack| {
                stack.item == item
                    && wow_policy::economy::bank::BACKPACK_SLOT_RANGE.contains(&stack.backpack_slot)
            })
            .try_fold(0_u32, |total, stack| total.checked_add(stack.count))
    }

    pub(super) fn check_nearby_vendor(
        state: &wow_state::AuthoritativeState,
        player: EntityId,
        vendor: EntityId,
    ) -> Result<(), &'static str> {
        let snapshot = Snapshot::from_state(state);
        if !state
            .entities
            .0
            .get(&player)
            .is_some_and(|entity| entity.in_combat() == Some(false))
            || state.inventory.current_loot.is_some()
            || state.inventory.trade.open
            || state.transport.attached == Some(true)
            || !wow_policy::combat::engagement::attackers(&snapshot).is_empty()
        {
            return Err("vendor_requires_confirmed_calm");
        }
        if vendor == EntityId(0)
            || !wow_policy::gathering::materials::nearby_seller(&snapshot, vendor)
        {
            return Err("vendor_not_current_or_in_range");
        }
        Ok(())
    }

    pub(super) fn prepare(
        state: &wow_state::AuthoritativeState,
        player: EntityId,
        action: &DebugGameplayAction,
    ) -> Result<(GameplayCommand, Self), &'static str> {
        let (vendor, item, quantity, guard) = match *action {
            DebugGameplayAction::VendorBuy {
                vendor,
                item,
                lots,
                max_total_copper,
                ..
            } => (vendor, item, lots, max_total_copper),
            DebugGameplayAction::VendorSell {
                vendor,
                item,
                count,
                min_total_copper,
                ..
            } => (vendor, item, count, min_total_copper),
            _ => return Err("invalid_action"),
        };
        if vendor == EntityId(0)
            || item == 0
            || guard == 0
            || !(1..=MAX_DEBUG_VENDOR_QUANTITY).contains(&quantity)
            || (matches!(action, DebugGameplayAction::VendorBuy { .. }) && quantity != 1)
        {
            return Err("invalid_vendor_arguments");
        }
        let inv = &state.inventory;
        if !inv.money_authoritative {
            return Err("money_not_authoritative");
        }
        Self::check_nearby_vendor(state, player, vendor)?;
        if inv.vendor != Some(vendor) {
            return Err("vendor_not_current_or_in_range");
        }
        let current = Self::backpack_count(inv, item).ok_or("backpack_not_authoritative")?;
        let (command, expected_items, expected_copper, sold_stack) = match *action {
            DebugGameplayAction::VendorBuy { slot, .. } => {
                let list = inv
                    .vendor_inventory
                    .as_ref()
                    .filter(|list| list.vendor == vendor)
                    .ok_or("vendor_list_unavailable")?;
                let mut matches = list.offers.iter().filter(|offer| offer.slot == slot);
                let offer = matches
                    .next()
                    .filter(|offer| offer.item == item && matches.next().is_none())
                    .ok_or("vendor_offer_changed")?;
                let cost = u64::from(offer.price_copper) * u64::from(quantity);
                let units = offer
                    .buy_count
                    .checked_mul(quantity)
                    .filter(|qty| *qty > 0)
                    .ok_or("invalid_vendor_quantity")?;
                if cost == 0
                    || cost > guard
                    || offer.extended_cost != 0
                    || offer.stock.is_some_and(|stock| stock < units)
                    || inv.money < cost.saturating_add(MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER)
                {
                    return Err("vendor_price_stock_or_budget_mismatch");
                }
                (
                    GameplayCommand::VendorBuy {
                        vendor,
                        item,
                        slot,
                        count: quantity,
                    },
                    current
                        .checked_add(units)
                        .ok_or("invalid_vendor_quantity")?,
                    inv.money - cost,
                    None,
                )
            }
            DebugGameplayAction::VendorSell { item_guid, .. } => {
                let exact = inv
                    .instances
                    .get(&item_guid)
                    .filter(|stack| {
                        item_guid != EntityId(0)
                            && stack.guid == item_guid
                            && stack.item == item
                            && stack.count >= quantity
                            && wow_policy::economy::bank::BACKPACK_SLOT_RANGE
                                .contains(&stack.backpack_slot)
                            && !inv
                                .equipped_item_instances
                                .values()
                                .any(|equipped| equipped.guid == item_guid)
                    })
                    .ok_or("sale_stack_unavailable")?;
                let safe = state.quests.active.keys().all(|id| {
                    state.quests.definitions.get(id).is_some_and(|quest| {
                        quest.items.iter().all(|objective| objective.item != item)
                            && quest
                                .targets
                                .iter()
                                .all(|objective| objective.item_drop != item)
                    })
                });
                let metadata = inv
                    .item_metadata
                    .get(&item)
                    .filter(|md| {
                        // Only trade goods or gray miscellaneous items, never gear/quest items.
                        md.inventory_type == 0
                            && (md.item_class == 7 || (md.item_class == 15 && md.quality == 0))
                    })
                    .filter(|_| safe)
                    .ok_or("sale_item_protected_or_unverified")?;
                let proceeds = u64::from(metadata.sell_price) * u64::from(quantity);
                if proceeds < guard {
                    return Err("sale_quote_below_minimum");
                }
                (
                    GameplayCommand::VendorSell {
                        vendor,
                        item,
                        item_guid,
                        count: quantity,
                    },
                    current
                        .checked_sub(quantity)
                        .ok_or("invalid_vendor_quantity")?,
                    inv.money
                        .checked_add(proceeds)
                        .ok_or("invalid_vendor_price")?,
                    Some((item_guid, exact.count - quantity)),
                )
            }
            _ => return Err("invalid_action"),
        };
        Ok((
            command,
            Self {
                vendor,
                item,
                expected_items,
                expected_copper,
                sold_stack,
                observed_inventory: false,
                observed_money: false,
            },
        ))
    }

    pub(super) fn observe(&mut self, obs: &ProtocolObservation) -> bool {
        match obs {
            ProtocolObservation::LeftWorld
            | ProtocolObservation::EnteredWorld { .. }
            | ProtocolObservation::WorldChanged { .. } => return false,
            ProtocolObservation::VendorOpened { vendor }
            | ProtocolObservation::VendorInventory { vendor, .. }
                if *vendor != self.vendor =>
            {
                return false;
            }
            ProtocolObservation::InventoryInstances { .. } => self.observed_inventory = true,
            ProtocolObservation::Money { .. } => self.observed_money = true,
            _ => {}
        }
        true
    }

    pub(super) fn corroborated(&self, state: &wow_state::AuthoritativeState) -> bool {
        let inv = &state.inventory;
        self.observed_money
            && self.observed_inventory
            && inv.vendor == Some(self.vendor)
            && inv.money == self.expected_copper
            && Self::backpack_count(inv, self.item) == Some(self.expected_items)
            && self
                .sold_stack
                .is_none_or(|(guid, expected)| match inv.instances.get(&guid) {
                    Some(stack) => stack.item == self.item && stack.count == expected,
                    None => expected == 0,
                })
    }
}
