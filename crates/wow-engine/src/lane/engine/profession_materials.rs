use super::*;
use wow_policy::gathering::{
    craft_action,
    materials::{self, MaterialOffer},
};

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(8);
const SELLER_RETRY_DELAY: Duration = Duration::from_secs(30);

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
        expires: Instant,
        observed: bool,
    },
    Listed(EntityId),
    Buying {
        offer: MaterialOffer,
        before: u32,
        carried_before: Option<u32>,
        money_before: u64,
        expires: Instant,
        ack: bool,
    },
    Unavailable(&'static str),
    Stopped(&'static str),
}

#[derive(Default)]
pub(super) struct MaterialFlow {
    phase: Phase,
    authority: Option<Authority>,
    spent: u64,
    ambiguity_until: Option<Instant>,
    seller_retry_after: BTreeMap<EntityId, Instant>,
}

impl MaterialFlow {
    pub(super) fn purchase_pending(&self) -> bool {
        self.ambiguity_until
            .is_some_and(|until| until > Instant::now())
    }

    pub(super) fn reset_for_new_mission(&mut self) {
        // The acknowledgement has no request ID, so do not let an old in-flight
        // buy settle against a new mission's purchase.
        *self = Self {
            ambiguity_until: self.ambiguity_until,
            ..Self::default()
        };
    }

    fn disconnect(&mut self, reason: &'static str) {
        if matches!(self.phase, Phase::Stopped(_) | Phase::Unavailable(_)) {
            return;
        }
        self.phase = if matches!(self.phase, Phase::Buying { .. }) {
            Phase::Stopped(reason)
        } else {
            Phase::Unavailable(reason)
        };
    }

    pub(super) fn observe(&mut self, observation: &ProtocolObservation) {
        match (&mut self.phase, observation) {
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
                    self.phase = Phase::Stopped("craft_material_purchase_unconfirmed");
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
    pub(super) fn poll_profession_materials(&mut self) -> Option<bool> {
        if let Some(authority) = self.profession_materials.authority
            && !authority.valid(&self.state)
        {
            self.profession_materials
                .disconnect("craft_material_authority_changed");
        }
        if matches!(
            self.profession_materials.phase,
            Phase::Idle | Phase::Unavailable(_)
        ) {
            return None;
        }
        let now = Instant::now();
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let next = match self.profession_materials.phase {
            Phase::Idle | Phase::Unavailable(_) => return None,
            Phase::Stopped(reason) => {
                self.waiting(reason.into());
                return Some(true);
            }
            Phase::Listed(vendor)
                if snapshot.state.inventory.vendor == Some(vendor)
                    && materials::nearby_seller(&snapshot, vendor) =>
            {
                return None;
            }
            Phase::Listed(_) => Phase::Unavailable("craft_material_vendor_closed"),
            Phase::Listing {
                vendor, expires, ..
            } if now >= expires => {
                self.profession_materials
                    .seller_retry_after
                    .insert(vendor, now + SELLER_RETRY_DELAY);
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
                Phase::Unavailable("craft_material_vendor_closed")
            }
            Phase::Listing { .. } => {
                self.waiting("craft_material_waiting_for_vendor_list".into());
                return Some(true);
            }
            Phase::Buying { expires, .. } if now >= expires => {
                Phase::Stopped("craft_material_purchase_unconfirmed")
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
                self.profession_materials.ambiguity_until = None;
                Phase::Listed(offer.vendor)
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
                self.profession_materials.ambiguity_until = None;
                // Stock may fill an equipped bag. This purchase succeeded;
                // do not buy it again while recipes require backpack stacks.
                Phase::Stopped("craft_material_purchase_observed_in_carried_bag")
            }
            Phase::Buying {
                offer,
                money_before,
                ack: true,
                ..
            } if snapshot.state.inventory.money_authoritative
                && snapshot.state.inventory.money < money_before - offer.price =>
            {
                Phase::Stopped("craft_material_price_unconfirmed")
            }
            Phase::Buying { offer, .. }
                if snapshot.state.inventory.vendor != Some(offer.vendor)
                    || !materials::nearby_seller(&snapshot, offer.vendor) =>
            {
                Phase::Stopped("craft_material_purchase_unconfirmed")
            }
            Phase::Buying { .. } => {
                self.waiting("craft_material_waiting_for_purchase_and_inventory".into());
                return Some(true);
            }
        };
        self.profession_materials.phase = next;
        if let Phase::Stopped(reason) = self.profession_materials.phase {
            self.waiting(reason.into());
            Some(true)
        } else {
            None
        }
    }

    pub(super) async fn tick_profession_materials(&mut self, recipe: u32, budget: u64) -> bool {
        if !matches!(self.state.mission.intent, MissionIntent::Craft { recipe: authorized_recipe, max_material_copper } | MissionIntent::ProfessionLevel { recipe: authorized_recipe, max_material_copper, .. } if recipe == authorized_recipe && budget == max_material_copper)
        {
            return true;
        }
        if self.profession_materials.purchase_pending() {
            self.waiting("craft_material_previous_purchase_pending".into());
            return true;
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
            return true;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if !matches!(
            craft_action::ready(&snapshot, recipe),
            Err("craft_reagents_missing")
        ) {
            return true;
        }
        if snapshot.state.inventory.free_slots == 0 {
            self.waiting("craft_material_bags_full".into());
            return true;
        }
        match self.profession_materials.phase {
            Phase::Idle => {
                let now = Instant::now();
                self.profession_materials
                    .seller_retry_after
                    .retain(|_, deadline| *deadline > now);
                let eligible = |vendor| {
                    !self
                        .profession_materials
                        .seller_retry_after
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
                    return true;
                };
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
                        return running;
                    };
                    self.profession_materials.authority = Some(Authority {
                        stamp: self.state.stamp(),
                        player,
                    });
                    self.profession_materials.phase = Phase::Listing {
                        vendor,
                        expires: Instant::now() + RESPONSE_TIMEOUT,
                        observed: false,
                    };
                }
                running
            }
            Phase::Listed(vendor) => {
                let Some(offer) = materials::shopping_plan(&snapshot, recipe, vendor, remaining)
                else {
                    // Missing copper evidence says nothing about this seller's stock.
                    // Keep the grounded quote until the balance arrives. With no
                    // alternate seller, also keep listening for amended quotes.
                    let now = Instant::now();
                    if snapshot.state.inventory.money_authoritative
                        && nearby_sell_vendor_if(&snapshot, |candidate| {
                            candidate != vendor
                                && self
                                    .profession_materials
                                    .seller_retry_after
                                    .get(&candidate)
                                    .is_none_or(|deadline| *deadline <= now)
                        })
                        .is_some()
                    {
                        self.profession_materials
                            .seller_retry_after
                            .insert(vendor, now + SELLER_RETRY_DELAY);
                        self.profession_materials.phase = Phase::Idle;
                    }
                    self.waiting("craft_material_no_complete_affordable_vendor_supply".into());
                    return true;
                };
                let before = materials::backpack_count(&snapshot, offer.item);
                let running = self
                    .dispatch_material_service(
                        &snapshot,
                        vendor,
                        offer.command(),
                        Some((recipe, remaining, offer)),
                    )
                    .await;
                if self.last_dispatch == DispatchOutcome::Sent {
                    self.profession_materials.spent += offer.price;
                    let expires = Instant::now() + RESPONSE_TIMEOUT;
                    self.profession_materials.ambiguity_until = Some(expires);
                    self.profession_materials.phase = Phase::Buying {
                        offer,
                        before,
                        carried_before: snapshot.state.inventory.carried_count(offer.item),
                        money_before: snapshot.state.inventory.money,
                        expires,
                        ack: false,
                    };
                }
                running
            }
            Phase::Unavailable(reason) => {
                self.waiting(reason.into());
                true
            }
            _ => true,
        }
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
