use super::*;
use wow_policy::gathering::{
    craft_action,
    materials::{self, MaterialOffer},
};

#[derive(Clone, Copy)]
struct Authority {
    stamp: ValidityStamp,
    player: u64,
}

impl Authority {
    fn valid(self, state: &LaneState) -> bool {
        let a = self.stamp;
        let b = state.stamp();
        state.runnable()
            && state.authoritative.session.in_world
            && state.authoritative.session.character_guid == Some(self.player)
            && (a.mission, a.permission, a.worker, a.ownership, a.movement)
                == (b.mission, b.permission, b.worker, b.ownership, b.movement)
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Listing {
        vendor: EntityId,
        action: ActionId,
        observed: bool,
    },
    Listed(EntityId),
    Buying {
        offer: MaterialOffer,
        before: u32,
        carried_before: Option<u32>,
        money_before: u64,
        action: ActionId,
        ack: bool,
    },
    Withdrawing {
        player: u64,
        entry: wow_state::inventory::BankItemInstance,
        before: u32,
        backpack_before: u32,
        action: ActionId,
    },
    Stopped(&'static str),
}

#[derive(Clone, PartialEq, Eq)]
struct SellerEvidence {
    money: Option<u64>,
    free_slots: u16,
    reagents: Vec<(u32, u32)>,
    quote: Option<wow_state::inventory::VendorInventory>,
}

impl SellerEvidence {
    fn current(snapshot: &Snapshot, recipe: u32, vendor: EntityId) -> Self {
        let inventory = &snapshot.state.inventory;
        Self {
            money: inventory.money_authoritative.then_some(inventory.money),
            free_slots: inventory.free_slots,
            reagents: wow_policy::gathering::crafting::craft_recipe(recipe)
                .map(|recipe| {
                    recipe
                        .reagents
                        .iter()
                        .map(|&(item, _)| (item, materials::backpack_count(snapshot, item)))
                        .collect()
                })
                .unwrap_or_default(),
            quote: inventory
                .vendor_inventory
                .as_ref()
                .filter(|quote| quote.vendor == vendor)
                .cloned(),
        }
    }

    fn unchanged(&self, mut actual: Self) -> bool {
        if actual.quote.is_none() {
            // Looking at another seller does not itself amend the old quote.
            actual.quote = self.quote.clone();
        }
        *self == actual
    }
}

#[derive(Default)]
pub(super) struct MaterialFlow {
    phase: Phase,
    authority: Option<Authority>,
    spent: u64,
    retired_purchase: bool,
    seller_deferrals: BTreeMap<EntityId, SellerEvidence>,
    last_attempt: Option<(EntityId, SellerEvidence)>,
    failed_bank_entries: BTreeMap<u8, wow_state::inventory::BankItemInstance>,
}

impl MaterialFlow {
    pub(super) fn bank_withdrawal_pending(&self) -> bool {
        matches!(self.phase, Phase::Withdrawing { .. })
    }

    pub(super) fn purchase_pending(&self) -> bool {
        matches!(self.phase, Phase::Buying { .. } | Phase::Withdrawing { .. })
    }

    pub(super) fn reset_for_new_mission(&mut self) {
        // A vendor acknowledgement has no request ID. Preserve the old
        // physical receipt through mission replacement until exact settlement.
        if self.purchase_pending() {
            self.retired_purchase = true;
            self.spent = 0;
            self.seller_deferrals.clear();
        } else {
            *self = Self::default();
        }
    }

    fn defer_last_seller(&mut self) {
        if let Some((vendor, evidence)) = self.last_attempt.take() {
            self.seller_deferrals.insert(vendor, evidence);
        }
    }

    fn disconnect(&mut self, _reason: &'static str) {
        if self.purchase_pending() {
            self.retired_purchase = true;
        } else if !matches!(self.phase, Phase::Stopped(_)) {
            self.defer_last_seller();
            self.phase = Phase::Idle;
            self.authority = None;
        }
    }

    pub(super) fn transport_rejected(&mut self, action: ActionId) {
        match self.phase {
            Phase::Withdrawing {
                action: pending,
                entry,
                ..
            } if pending == action => {
                self.failed_bank_entries.insert(entry.bank_slot, entry);
                self.phase = Phase::Idle;
            }
            Phase::Listing {
                action: pending, ..
            } if action == pending => {
                self.defer_last_seller();
                self.phase = Phase::Idle;
            }
            Phase::Buying {
                action: pending,
                offer,
                ..
            } if action == pending => {
                self.spent = self.spent.saturating_sub(offer.price);
                self.defer_last_seller();
                self.retired_purchase = false;
                self.phase = Phase::Idle;
            }
            _ => {}
        }
    }

    pub(super) fn observe(&mut self, observation: &ProtocolObservation) {
        match (&mut self.phase, observation) {
            (
                Phase::Withdrawing { entry, .. },
                ProtocolObservation::BankItemTransferRejected { item_guid },
            ) if entry.guid == *item_guid => {
                self.failed_bank_entries.insert(entry.bank_slot, *entry);
                self.phase = Phase::Idle;
            }
            (
                Phase::Withdrawing { .. },
                ProtocolObservation::EnteredWorld { .. } | ProtocolObservation::LeftWorld,
            ) => {
                // A new realm session re-reads inventory before any successor action.
                self.phase = Phase::Idle;
            }
            (
                _,
                ProtocolObservation::WorldChanged { .. }
                | ProtocolObservation::EnteredWorld { .. }
                | ProtocolObservation::LeftWorld,
            ) if self.authority.is_some() => {
                self.disconnect("craft_material_world_changed");
            }
            (
                Phase::Listing {
                    vendor, observed, ..
                },
                ProtocolObservation::VendorInventory {
                    vendor: current, ..
                },
            ) if vendor == current => *observed = true,
            (
                Phase::Buying { offer, ack, .. },
                ProtocolObservation::VendorStockUpdated {
                    vendor,
                    slot,
                    purchased_lots,
                    ..
                },
            ) if offer.vendor == *vendor && offer.slot == *slot => {
                if *purchased_lots == 1 {
                    *ack = true;
                } else {
                    // Contradictory stock evidence cannot settle this purchase.
                    *ack = false;
                }
            }
            (_, ProtocolObservation::VendorClosed) if self.authority.is_some() => {
                self.disconnect("craft_material_vendor_closed");
            }
            _ => {}
        }
    }
}

impl LaneEngine {
    /// Wait for matching vendor acknowledgement and backpack gain before the
    /// next purchase or craft; neither source alone authorizes another action.
    pub(super) fn poll_profession_materials(&mut self) -> bool {
        if let Some(authority) = self.profession_materials.authority
            && !authority.valid(&self.state)
        {
            self.profession_materials
                .disconnect("craft_material_authority_changed");
        }
        if matches!(self.profession_materials.phase, Phase::Idle) {
            return false;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if self.profession_materials.purchase_pending()
            && self.profession_materials.authority.is_none_or(|authority| {
                snapshot.state.session.character_guid != Some(authority.player)
            })
        {
            self.waiting("craft_material_previous_purchase_pending".into());
            return true;
        }
        let next = match self.profession_materials.phase {
            Phase::Idle => return false,
            Phase::Withdrawing {
                player,
                entry,
                before,
                backpack_before,
                ..
            } => {
                let inventory = &snapshot.state.inventory;
                let done = snapshot.state.session.character_guid == Some(player)
                    && inventory.bank_items.as_ref().is_some_and(|items| {
                        !items.values().any(|current| current.guid == entry.guid)
                    })
                    && inventory
                        .carried_count(entry.item)
                        .is_some_and(|after| after.checked_sub(before) == Some(entry.count));
                if !done {
                    self.waiting("craft_material_waiting_for_bank_and_carried_inventory".into());
                    return true;
                }
                let retired = std::mem::take(&mut self.profession_materials.retired_purchase);
                if !retired
                    && materials::backpack_count(&snapshot, entry.item)
                        < backpack_before.saturating_add(entry.count)
                {
                    Phase::Stopped("craft_material_withdrawn_to_equipped_bag")
                } else {
                    Phase::Idle
                }
            }
            Phase::Stopped(reason) => {
                // Confirmed carried stock must not be purchased again, but a
                // later authoritative backpack update may make crafting ready.
                let recipe = match self.state.mission.intent {
                    MissionIntent::Craft { recipe, .. }
                    | MissionIntent::ProfessionLevel { recipe, .. } => Some(recipe),
                    _ => None,
                };
                if recipe.is_some_and(|recipe| craft_action::ready(&snapshot, recipe).is_ok()) {
                    return false;
                }
                self.waiting(reason.into());
                return true;
            }
            Phase::Listed(vendor)
                if snapshot.state.inventory.vendor == Some(vendor)
                    && materials::nearby_seller(&snapshot, vendor) =>
            {
                return false;
            }
            Phase::Listed(_) => {
                self.profession_materials.defer_last_seller();
                Phase::Idle
            }
            Phase::Listing {
                vendor,
                observed: true,
                ..
            } if snapshot.state.inventory.vendor == Some(vendor)
                && materials::nearby_seller(&snapshot, vendor) =>
            {
                Phase::Listed(vendor)
            }
            Phase::Listing { vendor, .. } if !materials::nearby_seller(&snapshot, vendor) => {
                Phase::Idle
            }
            Phase::Listing { .. } => {
                self.waiting("craft_material_waiting_for_vendor_list".into());
                return true;
            }
            Phase::Buying {
                offer,
                before,
                money_before,
                ack: true,
                ..
            } if snapshot.state.inventory.money_authoritative
                && snapshot.state.inventory.money == money_before - offer.price
                && snapshot.state.inventory.instances_authoritative
                && materials::backpack_count(&snapshot, offer.item).saturating_sub(before)
                    >= offer.units =>
            {
                if self.profession_materials.retired_purchase {
                    self.profession_materials.retired_purchase = false;
                    Phase::Idle
                } else {
                    Phase::Listed(offer.vendor)
                }
            }
            Phase::Buying {
                offer,
                carried_before: Some(before),
                money_before,
                ack: true,
                ..
            } if snapshot.state.inventory.money_authoritative
                && snapshot.state.inventory.money == money_before - offer.price
                && snapshot
                    .state
                    .inventory
                    .carried_count(offer.item)
                    .is_some_and(|after| after.checked_sub(before) == Some(offer.units)) =>
            {
                self.profession_materials.retired_purchase = false;
                // Stock may fill an equipped bag. This purchase succeeded;
                // do not buy it again while recipes require backpack stacks.
                Phase::Stopped("craft_material_purchase_observed_in_carried_bag")
            }
            Phase::Buying { .. } => {
                self.waiting("craft_material_waiting_for_purchase_and_inventory".into());
                return true;
            }
        };
        self.profession_materials.phase = next;
        if let Phase::Stopped(reason) = self.profession_materials.phase {
            self.waiting(reason.into());
            true
        } else {
            false
        }
    }

    pub(super) async fn tick_profession_materials(
        &mut self,
        recipe: u32,
        budget: u64,
    ) -> Option<bool> {
        if !matches!(self.state.mission.intent, MissionIntent::Craft { recipe: authorized_recipe, max_material_copper } | MissionIntent::ProfessionLevel { recipe: authorized_recipe, max_material_copper, .. } if recipe == authorized_recipe && budget == max_material_copper)
        {
            return None;
        }
        if self.profession_materials.purchase_pending() {
            self.waiting("craft_material_previous_purchase_pending".into());
            return None;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if let Some(result) = self.tick_open_bank_reagent(&snapshot, recipe).await {
            return Some(result);
        }
        let remaining = budget.saturating_sub(self.profession_materials.spent);
        if remaining == 0 {
            self.waiting(
                if budget == 0 {
                    "craft_reagents_missing"
                } else {
                    "craft_material_budget_exhausted"
                }
                .into(),
            );
            return None;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if !matches!(
            craft_action::ready(&snapshot, recipe),
            Err("craft_reagents_missing")
        ) {
            return None;
        }
        if snapshot.state.inventory.free_slots == 0 {
            self.waiting("craft_material_bags_full".into());
            return None;
        }
        match self.profession_materials.phase {
            Phase::Withdrawing { .. } => None,
            Phase::Idle => {
                self.profession_materials
                    .seller_deferrals
                    .retain(|vendor, old| {
                        materials::nearby_seller(&snapshot, *vendor)
                            && old.unchanged(SellerEvidence::current(&snapshot, recipe, *vendor))
                    });
                let eligible = |vendor| {
                    !self
                        .profession_materials
                        .seller_deferrals
                        .contains_key(&vendor)
                };
                let vendor = snapshot
                    .state
                    .inventory
                    .vendor
                    .filter(|vendor| {
                        eligible(*vendor) && materials::nearby_seller(&snapshot, *vendor)
                    })
                    .or_else(|| nearby_sell_vendor_if(&snapshot, eligible));
                let Some(vendor) = vendor else {
                    self.waiting("craft_material_no_nearby_vendor".into());
                    return None;
                };
                let action = ActionId(self.next_action);
                let running = self
                    .dispatch_material_service(
                        &snapshot,
                        vendor,
                        GameplayCommand::VendorList { vendor },
                        None,
                    )
                    .await;
                if self.last_dispatch == DispatchOutcome::Sent {
                    let Some(player) = self.state.authoritative.session.character_guid else {
                        return (!running).then_some(running);
                    };
                    self.profession_materials.last_attempt =
                        Some((vendor, SellerEvidence::current(&snapshot, recipe, vendor)));
                    self.profession_materials.authority = Some(Authority {
                        stamp: self.state.stamp(),
                        player,
                    });
                    self.profession_materials.phase = Phase::Listing {
                        vendor,
                        action,
                        observed: false,
                    };
                }
                (!running || self.last_dispatch == DispatchOutcome::Sent).then_some(running)
            }
            Phase::Listed(vendor) => {
                let Some(offer) = materials::shopping_plan(&snapshot, recipe, vendor, remaining)
                else {
                    // Missing copper evidence says nothing about this seller's stock.
                    // Keep the grounded quote until the balance arrives. With no
                    // alternate seller, also keep listening for amended quotes.
                    if snapshot.state.inventory.money_authoritative
                        && nearby_sell_vendor_if(&snapshot, |candidate| {
                            candidate != vendor
                                && !self
                                    .profession_materials
                                    .seller_deferrals
                                    .get(&candidate)
                                    .is_some_and(|old| {
                                        old.unchanged(SellerEvidence::current(
                                            &snapshot, recipe, candidate,
                                        ))
                                    })
                        })
                        .is_some()
                    {
                        self.profession_materials
                            .seller_deferrals
                            .insert(vendor, SellerEvidence::current(&snapshot, recipe, vendor));
                        self.profession_materials.phase = Phase::Idle;
                    }
                    self.waiting("craft_material_no_complete_affordable_vendor_supply".into());
                    return None;
                };
                let before = materials::backpack_count(&snapshot, offer.item);
                let action = ActionId(self.next_action);
                let running = self
                    .dispatch_material_service(
                        &snapshot,
                        vendor,
                        offer.command(),
                        Some((recipe, remaining, offer)),
                    )
                    .await;
                if self.last_dispatch == DispatchOutcome::Sent {
                    self.profession_materials.last_attempt =
                        Some((vendor, SellerEvidence::current(&snapshot, recipe, vendor)));
                    self.profession_materials.spent += offer.price;
                    self.profession_materials.retired_purchase = false;
                    self.profession_materials.phase = Phase::Buying {
                        offer,
                        before,
                        carried_before: snapshot.state.inventory.carried_count(offer.item),
                        money_before: snapshot.state.inventory.money,
                        action,
                        ack: false,
                    };
                }
                (!running || self.last_dispatch == DispatchOutcome::Sent).then_some(running)
            }
            _ => None,
        }
    }

    async fn tick_open_bank_reagent(&mut self, snapshot: &Snapshot, recipe: u32) -> Option<bool> {
        let inventory = &snapshot.state.inventory;
        let banker = inventory.bank.banker?;
        let player = snapshot.state.session.character_guid?;
        if self.bank_open_pending.is_some()
            || self.bank_deposit_pending.is_some()
            || self.pending_debug.is_some()
            || self.pending_movement.is_some()
            || self.pending_facing.is_some()
            || self.travel_cleanup_required()
            || self.los_blocked.contains(&banker)
            || self.server_range_recovery.contains_key(&banker)
        {
            return None;
        }
        self.profession_materials
            .failed_bank_entries
            .retain(|slot, entry| {
                inventory
                    .bank_items
                    .as_ref()
                    .is_none_or(|items| items.get(slot) == Some(entry))
            });
        let entry = wow_policy::economy::bank::reagent_withdrawals(snapshot, recipe, banker)
            .into_iter()
            .find(|candidate| {
                !self
                    .profession_materials
                    .failed_bank_entries
                    .contains_key(&candidate.bank_slot)
            })?;
        let before = inventory.carried_count(entry.item)?;
        let backpack_before = materials::backpack_count(snapshot, entry.item);
        let id = ActionId(self.next_action);
        let action = ProposedAction {
            id,
            task: TaskId(self.next_task),
            origin: PlanOrigin::SystemPolicy,
            stamp: self.state.stamp(),
            command: GameplayCommand::BankWithdraw {
                banker,
                item: entry.item,
                item_guid: entry.guid,
                bank_slot: entry.bank_slot,
            },
        };
        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        let ValidationOutcome::Sendable(action) =
            crate::action::ActionValidator::validate_bank_reagent(
                snapshot,
                self.validation_context(),
                action,
                recipe,
            )
        else {
            return None;
        };
        let running = self.send_validated_action(action).await;
        if self.last_dispatch == DispatchOutcome::Sent {
            self.profession_materials.authority = Some(Authority {
                stamp: self.state.stamp(),
                player,
            });
            self.profession_materials.phase = Phase::Withdrawing {
                player,
                entry,
                before,
                backpack_before,
                action: id,
            };
        }
        Some(running)
    }

    /// Use existing final validation and send accounting, without invoking
    /// spatial recovery that could walk/fly to a vendor on an opt-in purchase.
    async fn dispatch_material_service(
        &mut self,
        snapshot: &Snapshot,
        vendor: EntityId,
        command: GameplayCommand,
        permit: Option<(u32, u64, MaterialOffer)>,
    ) -> bool {
        self.last_dispatch = DispatchOutcome::Rejected;
        if self.pending_debug.is_some()
            || self.pending_movement.is_some()
            || self.pending_facing.is_some()
            || self.travel_cleanup_required()
            || self.los_blocked.contains(&vendor)
            || self.server_range_recovery.contains_key(&vendor)
            || !materials::nearby_seller(snapshot, vendor)
        {
            self.waiting("craft_material_vendor_not_ready".into());
            return true;
        }
        let action = ProposedAction {
            id: ActionId(self.next_action),
            task: TaskId(self.next_task),
            origin: PlanOrigin::SystemPolicy,
            stamp: self.state.stamp(),
            command,
        };
        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        match crate::action::ActionValidator::validate_with_materials(
            snapshot,
            self.validation_context(),
            action,
            permit,
        ) {
            ValidationOutcome::Sendable(action) => self.send_validated_action(action).await,
            _ => {
                self.waiting("craft_material_vendor_not_ready".into());
                true
            }
        }
    }
}
