use super::*;
use wow_policy::gathering::{
    craft_action,
    crafting::{CraftRecipe, craft_recipe},
};

pub(super) struct CraftEvidence {
    recipe: u32,
    player: EntityId,
    output: u32,
    before_count: u32,
    output_min: u32,
    spell_finished: bool,
    stamp: ValidityStamp,
    retired: bool,
    action: Option<ActionId>,
}

impl CraftEvidence {
    pub(super) fn new(recipe: &CraftRecipe, player: EntityId, state: &LaneState) -> Self {
        Self {
            recipe: recipe.spell_id,
            player,
            output: recipe.output_item,
            before_count: state.authoritative.inventory.count(recipe.output_item),
            output_min: recipe.output_min.max(1),
            spell_finished: false,
            stamp: state.stamp(),
            retired: false,
            action: None,
        }
    }

    pub(super) fn observe(&mut self, observation: &ProtocolObservation) -> Option<&'static str> {
        match *observation {
            ProtocolObservation::CastFinished { caster, spell }
                if caster == self.player && spell == self.recipe =>
            {
                self.spell_finished = true
            }
            ProtocolObservation::CastFailed { spell, target, .. }
                if spell == self.recipe && target.is_none_or(|player| player == self.player) =>
            {
                return Some("craft_cast_rejected");
            }
            ProtocolObservation::WorldChanged { .. }
            | ProtocolObservation::EnteredWorld { .. }
            | ProtocolObservation::LeftWorld => return Some("craft_world_changed"),
            _ => {}
        }
        None
    }

    pub(super) fn result(&self, state: &LaneState) -> Option<&'static str> {
        if !state.authoritative.session.in_world
            || state.authoritative.session.character_guid != Some(self.player.0)
        {
            return None;
        }
        let inventory = &state.authoritative.inventory;
        if self.spell_finished
            && inventory.instances_authoritative
            && inventory
                .count(self.output)
                .saturating_sub(self.before_count)
                >= self.output_min
        {
            return Some("craft_output_observed");
        }
        None
    }
}

#[derive(Default)]
pub(super) enum CraftFlow {
    #[default]
    Ready,
    Pending(CraftEvidence),
    LevelPending {
        evidence: CraftEvidence,
        rank_before: u16,
        casts: u16,
    },
    Done(&'static str),
}

impl CraftFlow {
    pub(super) fn pending(&self) -> bool {
        matches!(self, Self::Pending(_) | Self::LevelPending { .. })
    }

    /// Semantic replacement cannot erase a still-unresolved material-consuming cast.
    pub(super) fn reset_for_new_mission(&mut self) {
        match self {
            Self::Pending(evidence) | Self::LevelPending { evidence, .. } => {
                evidence.retired = true
            }
            _ => *self = Self::Ready,
        }
    }

    pub(super) fn reconcile(&mut self, state: &LaneState) {
        let evidence = match self {
            Self::Pending(evidence) | Self::LevelPending { evidence, .. } => evidence,
            _ => return,
        };
        let stamp = state.stamp();
        if evidence.stamp.mission != stamp.mission {
            evidence.retired = true;
        }
        if evidence.retired && evidence.result(state).is_some() {
            *self = Self::Ready;
        }
    }

    pub(super) fn transport_rejected(&mut self, action: ActionId) {
        let evidence = match self {
            Self::Pending(evidence) | Self::LevelPending { evidence, .. } => evidence,
            _ => return,
        };
        if evidence.action == Some(action) {
            *self = if evidence.retired {
                Self::Ready
            } else {
                Self::Done("craft_transport_rejected")
            };
        }
    }

    pub(super) fn observe(&mut self, observation: &ProtocolObservation) {
        let evidence = match self {
            Self::Pending(evidence) | Self::LevelPending { evidence, .. } => evidence,
            _ => return,
        };
        if let Some(result) = evidence.observe(observation) {
            *self = if evidence.retired {
                Self::Ready
            } else {
                Self::Done(result)
            };
        }
    }
}

impl LaneEngine {
    pub(super) async fn tick_profession_level(
        &mut self,
        recipe: u32,
        target_rank: u16,
        max_crafts: u16,
        max_material_copper: u64,
    ) -> Option<bool> {
        self.craft.reconcile(&self.state);
        if !valid_profession_level_bounds(target_rank, max_crafts) {
            return self.finish_profession_level("profession_level_invalid_bounds");
        }
        if let CraftFlow::Done(reason) = self.craft {
            self.waiting(reason.into());
            return None;
        }
        if self.poll_profession_materials() {
            return None;
        }
        let Some(stock) = craft_recipe(recipe) else {
            return self.finish_profession_level("craft_recipe_unverified");
        };
        let professions = &self.state.authoritative.professions;
        let ranks = professions
            .known
            .then(|| professions.skills.get(&stock.skill_line).copied())
            .flatten()
            .filter(|&(current, cap)| current > 0 && current <= cap);
        let casts = match &self.craft {
            CraftFlow::LevelPending {
                evidence,
                rank_before,
                casts,
            } => {
                if evidence.retired {
                    self.waiting("craft_previous_result_pending".into());
                    return None;
                }
                match evidence.result(&self.state) {
                    None => {
                        self.waiting("craft_waiting_for_server_cast_and_inventory".into());
                        return None;
                    }
                    Some("craft_output_observed") => {}
                    Some(reason) => return self.finish_profession_level(reason),
                }
                // SkillInfo is emitted on change, not on every cast. Without a
                // newer rank, reagent-consuming retries could overshoot the target.
                if !ranks.is_some_and(|(rank, _)| rank > *rank_before) {
                    self.waiting("profession_level_waiting_for_skill_gain".into());
                    return None;
                }
                *casts
            }
            CraftFlow::Ready => 0,
            CraftFlow::Pending(_) => {
                self.waiting("craft_previous_result_pending".into());
                return None;
            }
            CraftFlow::Done(reason) => return self.finish_profession_level(reason),
        };
        let Some((rank, cap)) = ranks else {
            self.waiting("profession_level_skill_unobserved".into());
            return None;
        };
        if rank >= target_rank {
            return self.finish_profession_level("profession_level_target_reached");
        }
        if casts >= max_crafts {
            return self.finish_profession_level("profession_level_craft_limit_reached");
        }
        if target_rank > cap {
            return self.finish_profession_level("profession_level_target_above_trained_cap");
        }
        let verified = match self
            .prepare_mission_craft(recipe, max_material_copper)
            .await
        {
            Ok(recipe) => recipe,
            Err(running) => return running,
        };
        let (running, evidence) = self.dispatch_verified_craft(verified).await;
        if let Some(evidence) = evidence {
            self.craft = CraftFlow::LevelPending {
                evidence,
                rank_before: rank,
                casts: casts + 1,
            };
        }
        (!running || self.last_dispatch == DispatchOutcome::Sent).then_some(running)
    }

    fn finish_profession_level(&mut self, reason: &'static str) -> Option<bool> {
        self.craft = CraftFlow::Done(reason);
        self.waiting(reason.into());
        None
    }

    pub(super) async fn tick_craft(
        &mut self,
        recipe: u32,
        max_material_copper: u64,
    ) -> Option<bool> {
        self.craft.reconcile(&self.state);
        if matches!(self.craft, CraftFlow::LevelPending { .. }) {
            self.waiting("craft_previous_result_pending".into());
            return None;
        }
        if let CraftFlow::Pending(evidence) = &self.craft {
            if evidence.retired {
                self.waiting("craft_previous_result_pending".into());
                return None;
            }
            let Some(result) = evidence.result(&self.state) else {
                self.waiting("craft_waiting_for_server_cast_and_inventory".into());
                return None;
            };
            self.craft = CraftFlow::Done(result);
        }
        if let CraftFlow::Done(result) = self.craft {
            self.waiting(result.into());
            return None;
        }
        let verified = match self
            .prepare_mission_craft(recipe, max_material_copper)
            .await
        {
            Ok(recipe) => recipe,
            Err(running) => return running,
        };
        let (running, evidence) = self.dispatch_verified_craft(verified).await;
        if let Some(evidence) = evidence {
            // Exactly one attempt for this mission; only actual result evidence settles it.
            self.craft = CraftFlow::Pending(evidence);
        }
        (!running || self.last_dispatch == DispatchOutcome::Sent).then_some(running)
    }

    async fn prepare_mission_craft(
        &mut self,
        recipe: u32,
        max_material_copper: u64,
    ) -> Result<&'static CraftRecipe, Option<bool>> {
        if self.poll_profession_materials() {
            return Err(None);
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        match craft_action::ready(&snapshot, recipe) {
            Ok(recipe) => Ok(recipe),
            Err("craft_reagents_missing") => Err(self
                .tick_profession_materials(recipe, max_material_copper)
                .await),
            Err(reason) => {
                self.waiting(reason.into());
                Err(None)
            }
        }
    }

    async fn dispatch_verified_craft(
        &mut self,
        verified: &CraftRecipe,
    ) -> (bool, Option<CraftEvidence>) {
        let Some(player) = self.authoritative_player_id() else {
            return (true, None);
        };
        let mut evidence = CraftEvidence::new(verified, player, &self.state);
        evidence.action = Some(ActionId(self.next_action));
        self.last_dispatch = DispatchOutcome::Rejected;
        let running = self
            .propose_command(
                GameplayCommand::CraftRecipe {
                    recipe: verified.spell_id,
                },
                false,
            )
            .await;
        if self.last_dispatch == DispatchOutcome::Sent {
            self.waiting("craft_waiting_for_server_cast_and_inventory".into());
            (running, Some(evidence))
        } else {
            (running, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_control_proto::WorkerToProxy;
    use wow_state::{
        AuthoritativeState,
        entities::{EntityKind, EntityState},
        inventory::InventoryItemInstance,
    };

    fn craft_fixture(spell: u32) -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let (tx, rx) = mpsc::channel(6);
        let (_, inbox) = mpsc::channel(1);
        let mut authoritative = AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.position.player = Some(WorldPosition::default());
        authoritative.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                shapeshift_form: Some(0),
                ..Default::default()
            },
        );
        let data = wow_policy::gathering::crafting::craft_recipe(spell).unwrap();
        authoritative.capabilities.spells.insert(spell);
        authoritative.professions.known = true;
        authoritative
            .professions
            .skills
            .insert(data.skill_line, (100, 150));
        authoritative.inventory.instances_authoritative = true;
        for (idx, &(item, count)) in data.reagents.iter().enumerate() {
            let guid = EntityId(10 + idx as u64);
            authoritative.inventory.instances.insert(
                guid,
                InventoryItemInstance {
                    item,
                    guid,
                    count,
                    backpack_slot: 23 + idx as u8,
                },
            );
        }
        (
            LaneEngine::new(
                LaneState {
                    lane: LaneId(1),
                    worker: WorkerGeneration(1),
                    ownership: OwnershipGeneration::ZERO,
                    movement_epoch: MovementEpoch::ZERO,
                    mission: Mission::craft(MissionId(1), spell),
                    mission_revision: MissionRevision::ZERO,
                    permission_revision: PermissionRevision::ZERO,
                    pause: PauseReasons::empty(),
                    activation: ActivationStage::Act,
                    authoritative,
                    activity: crate::activity::ActivityArbiter::default(),
                },
                inbox,
                tx,
            ),
            rx,
        )
    }

    #[tokio::test]
    async fn pending_physical_step_yields_to_one_ready_craft_in_the_mission_tick() {
        let (mut engine, mut out) = craft_fixture(2330);
        engine.state.mission.permissions |= PermissionSet::MOVE;
        let origin = engine.state.authoritative.position.player.unwrap();
        let destination = Vec3::new(20.0, 0.0, 0.0);
        engine.queue_movement(
            destination,
            1.0,
            None,
            PlanOrigin::SystemPolicy,
            QuestWorkRuntime {
                id: QuestWorkId(1),
                key: QuestWorkKey::AcquireQuest { quest: None },
            },
            MovementPurpose::SearchArea,
        );
        let route = engine.pending_movement.as_mut().expect("admitted route");
        route.awaiting_progress = true;
        let movement = route.runtime.id;
        let action = ActionId(engine.next_action);
        engine.next_action += 1;
        engine.pending_physical_step = Some(OwnedPhysicalStep {
            sent: ShortRecoveryDispatch {
                action,
                stamp: engine.state.stamp(),
                mover: EntityId(1),
                requested: Vec3::new(2.0, 0.0, 0.0),
                transport: Some(true),
                server_conflict: false,
            },
            context: QuestReceiptContext::capture(&engine.state),
            movement,
            origin,
            client_time: Some(engine.state.authoritative.position.client_time),
            observation: None,
        });

        for tick in 1..=2 {
            assert!(engine.tick_mission().await);
            if tick == 1 {
                verify_craft(&mut out);
            }
            assert!(
                matches!(out.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
                "no second craft or physical command without new evidence"
            );
            assert!(engine.craft.pending());
            let receipt = engine
                .pending_physical_step
                .expect("retain the original movement receipt");
            assert_eq!(receipt.sent.action, action);
            assert_eq!(receipt.movement, movement);
            assert_eq!(receipt.sent.transport, Some(true));
            assert!(receipt.observation.is_none());
            assert!(engine.physical_step_pending());
        }
    }

    #[tokio::test]
    async fn craft_mission_waits_for_stock_reagents_and_confirms_one_cast_plus_inventory() {
        let (mut engine, mut out) = craft_fixture(2330);
        let reagent = engine
            .state
            .authoritative
            .inventory
            .instances
            .remove(&EntityId(10))
            .unwrap();
        assert!(engine.tick_mission().await);
        assert!(out.try_recv().is_err());
        engine
            .state
            .authoritative
            .inventory
            .instances
            .insert(EntityId(10), reagent);
        assert!(engine.tick_mission().await);
        assert!(
            matches!(out.try_recv().unwrap(), WorkerToProxy::Action(action)
            if action.command() == &GameplayCommand::CraftRecipe { recipe: 2330 })
        );
        assert!(engine.tick_mission().await);
        assert!(engine.craft.pending());
        engine.state.authoritative.inventory.items.insert(118, 1);
        assert!(engine.tick_mission().await);
        assert!(
            engine.craft.pending(),
            "inventory alone does not prove the cast"
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::CastFinished {
                        caster: EntityId(1),
                        spell: 2330,
                    }
                ))
                .await
        );
        assert!(engine.tick_mission().await);
        assert!(matches!(
            engine.craft,
            CraftFlow::Done("craft_output_observed")
        ));
        assert!(out.try_recv().is_err());
    }

    #[tokio::test]
    async fn active_recipe_withdraws_only_from_confirmed_bank_and_requires_both_receipts() {
        let (mut engine, mut out) = craft_fixture(2330);
        let banker = EntityId(90);
        let inventory = &mut engine.state.authoritative.inventory;
        let reagent = inventory.instances.remove(&EntityId(10)).unwrap();
        let entry = wow_state::inventory::BankItemInstance {
            bank_slot: 39,
            guid: reagent.guid,
            item: reagent.item,
            count: reagent.count,
        };
        inventory.totals_authoritative = true;
        inventory.free_slots = 3;
        inventory.free_slots_authoritative = true;
        inventory.bank_items = Some([(entry.bank_slot, entry)].into());
        engine.state.authoritative.entities.0.insert(
            banker,
            EntityState {
                id: banker,
                kind: EntityKind::Unit,
                position: Some(WorldPosition::default()),
                interactable: true,
                npc_flags: Some(0x0002_0000),
                ..Default::default()
            },
        );

        assert!(engine.tick_mission().await);
        assert!(out.try_recv().is_err(), "a closed bank is not actionable");
        let _ = engine
            .handle(LaneMessage::Observation(ProtocolObservation::BankOpened {
                banker,
            }))
            .await;
        assert!(engine.tick_mission().await);
        assert!(
            matches!(out.try_recv().unwrap(), WorkerToProxy::Action(action)
            if action.command() == &GameplayCommand::BankWithdraw {
                banker, item: reagent.item, item_guid: reagent.guid, bank_slot: 39,
            })
        );
        let _ = engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::BankItemTransferRejected {
                    item_guid: EntityId(999),
                },
            ))
            .await;
        assert!(engine.tick_mission().await);
        assert!(
            out.try_recv().is_err(),
            "unrelated errors cannot release the bank receipt"
        );

        // Backpack/carried arrival can be observed before the new bank field.
        engine
            .state
            .authoritative
            .inventory
            .items
            .insert(reagent.item, reagent.count);
        engine
            .state
            .authoritative
            .inventory
            .instances
            .insert(reagent.guid, reagent);
        assert!(engine.tick_mission().await);
        assert!(
            out.try_recv().is_err(),
            "carried gain alone cannot settle withdrawal"
        );
        let _ = engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::BankItemsObserved {
                    items: Some(Vec::new()),
                },
            ))
            .await;
        assert!(engine.tick_mission().await);
        verify_craft(&mut out);
    }

    #[tokio::test]
    async fn auction_surplus_uses_verified_fee_and_quote_through_scheduler_once() {
        auction_listing_scenario(false).await;
    }

    #[tokio::test]
    async fn auction_listing_prequeue_rejection_is_not_an_ambiguous_sale() {
        auction_listing_scenario(true).await;
    }

    async fn auction_listing_scenario(rejected: bool) {
        use wow_state::inventory::{
            AuctionInspection, AuctionMarketRow, AuctionOwnedEvidence, AuctionSessionScope,
            AuctionTemplateEvidence, ItemTemplateMetadata,
        };
        let (mut engine, mut out) = craft_fixture(2330);
        engine.state.mission = Mission::quest(MissionId(1));
        engine.state.mission.permissions |= PermissionSet::ECONOMY | PermissionSet::ASSET_TRANSFER;
        let state = &mut engine.state.authoritative;
        state.session.realm = Some("TestRealm".into());
        state.session.world_entry_revision = Some(StateRevision(1));
        state.quests.journal_authoritative = true;
        state.professions = Default::default();
        state.professions.known = true;
        let banker = EntityId(90);
        state.entities.0.insert(
            banker,
            EntityState {
                id: banker,
                kind: EntityKind::Unit,
                position: Some(WorldPosition::default()),
                interactable: true,
                npc_flags: Some(0x0020_0000),
                ..Default::default()
            },
        );
        let i = &mut state.inventory;
        i.instances_authoritative = true;
        i.totals_authoritative = true;
        i.money_authoritative = true;
        i.free_slots_authoritative = true;
        i.free_slots = 2;
        i.money = 5000;
        i.instances.clear();
        let guid = EntityId(91);
        i.instances.insert(
            guid,
            InventoryItemInstance {
                item: 2589,
                guid,
                count: 5,
                backpack_slot: 23,
            },
        );
        i.items.insert(2589, 5);
        i.item_metadata.insert(
            2589,
            ItemTemplateMetadata {
                name: "Linen Cloth".into(),
                item_class: 7,
                quality: 1,
                sell_price: 10,
                auction_template: Some(AuctionTemplateEvidence {
                    flags: 0,
                    flags2: 0,
                    max_count: 0,
                    stackable: 20,
                    bonding: 0,
                }),
                ..Default::default()
            },
        );
        i.auction_owned_evidence.insert(
            guid,
            AuctionOwnedEvidence {
                guid,
                item: 2589,
                count: 5,
                backpack_slot: 23,
                created_at: 1,
                flags: 0,
                duration: 0,
                random_property: 0,
                has_enchant: false,
            },
        );
        assert!(
            engine
                .tick_auction_surplus(&Snapshot::from_state(&engine.state.authoritative))
                .await
                .is_none()
        );
        engine.runtime_tuning.maintenance.auction_fee_terms =
            Some(wow_infra::config::runtime_data::AuctionFeeTerms {
                realm: "TestRealm".into(),
                house: 1,
                deposit_percent: 15,
                cut_percent: 5,
                minimum_deposit: 100,
            });
        engine
            .state
            .authoritative
            .inventory
            .auction_owned_evidence
            .get_mut(&guid)
            .unwrap()
            .flags = 1;
        assert!(
            engine
                .tick_auction_surplus(&Snapshot::from_state(&engine.state.authoritative))
                .await
                .is_none()
        );
        engine
            .state
            .authoritative
            .inventory
            .auction_owned_evidence
            .get_mut(&guid)
            .unwrap()
            .flags = 0;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        let fees = engine
            .runtime_tuning
            .maintenance
            .auction_fee_terms
            .clone()
            .unwrap();
        let mut unknown = snapshot.clone();
        unknown
            .state
            .inventory
            .item_metadata
            .get_mut(&2589)
            .unwrap()
            .auction_template = None;
        assert!(
            wow_policy::economy::auction::surplus_candidates(&unknown, &fees, 1000)
                .unwrap()
                .is_empty()
        );
        let mut wrong_realm = snapshot.clone();
        wrong_realm.state.session.realm = Some("OtherRealm".into());
        assert!(
            wow_policy::economy::auction::surplus_candidates(&wrong_realm, &fees, 1000).is_none()
        );
        let mut unknown_quest = snapshot.clone();
        unknown_quest
            .state
            .quests
            .active
            .insert(99, Default::default());
        assert!(
            wow_policy::economy::auction::surplus_candidates(&unknown_quest, &fees, 1000).is_none()
        );
        let mut no_owner = snapshot.clone();
        no_owner.state.session.character_guid = None;
        assert!(wow_policy::economy::auction::surplus_candidates(&no_owner, &fees, 1000).is_none());
        engine
            .state
            .mission
            .permissions
            .remove(PermissionSet::ASSET_TRANSFER);
        assert!(engine.tick_auction_surplus(&snapshot).await.is_none());
        engine
            .state
            .mission
            .permissions
            .insert(PermissionSet::ASSET_TRANSFER);
        engine
            .runtime_tuning
            .maintenance
            .bank_keep_item_ids
            .push(2589);
        assert!(engine.tick_auction_surplus(&snapshot).await.is_none());
        engine.runtime_tuning.maintenance.bank_keep_item_ids.clear();
        assert!(engine.tick_auction_surplus(&snapshot).await.is_some());
        assert!(
            matches!(out.try_recv().unwrap(),WorkerToProxy::Action(action) if matches!(action.command(),GameplayCommand::AuctionInspect(_)))
        );
        assert!(engine.tick_auction_surplus(&snapshot).await.is_none());
        let _ = engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::AuctionInspectionObserved(AuctionInspection {
                    scope: AuctionSessionScope {
                        writer: 1,
                        world: 1,
                        owner: EntityId(1),
                        auctioneer: banker,
                        house: 1,
                    },
                    source_guid: guid,
                    source_count: 5,
                    source_created_at: 1,
                    observed_at_ms: wow_domain::time::Millis::wall_clock_now().0,
                    item: 2589,
                    total: 1,
                    rows: vec![AuctionMarketRow {
                        id: 99,
                        item: 2589,
                        count: 5,
                        owner: EntityId(8),
                        bid: 1000,
                        buyout: 1000,
                        expires_ms: 5000,
                        random_property: 0,
                        suffix: 0,
                        has_enchant: false,
                    }],
                }),
            ))
            .await;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        let work = wow_policy::economy::auction::surplus_candidates(&snapshot, &fees, 1000)
            .unwrap()
            .remove(0);
        assert!(wow_policy::economy::auction::listing_profitable(
            &snapshot, &work
        ));
        let mut stale = snapshot.clone();
        stale
            .state
            .inventory
            .auction
            .inspection
            .as_mut()
            .unwrap()
            .observed_at_ms = 1;
        assert!(!wow_policy::economy::auction::listing_profitable(
            &stale, &work
        ));
        let mut wrong_source = snapshot.clone();
        wrong_source
            .state
            .inventory
            .auction
            .inspection
            .as_mut()
            .unwrap()
            .source_guid = EntityId(111);
        assert!(!wow_policy::economy::auction::listing_profitable(
            &wrong_source,
            &work
        ));
        let mut wrong_house = snapshot.clone();
        wrong_house
            .state
            .inventory
            .auction
            .inspection
            .as_mut()
            .unwrap()
            .scope
            .house = 7;
        assert!(!wow_policy::economy::auction::listing_profitable(
            &wrong_house,
            &work
        ));
        let poor = AuctionSurplusWork {
            wallet: 500,
            ..work.clone()
        };
        assert!(!wow_policy::economy::auction::listing_profitable(
            &snapshot, &poor
        ));
        assert!(engine.tick_auction_surplus(&snapshot).await.is_some());
        let WorkerToProxy::Action(listing) = out.try_recv().unwrap() else {
            panic!()
        };
        assert!(matches!(
            listing.command(),
            GameplayCommand::AuctionListSurplus(_)
        ));
        engine
            .handle(LaneMessage::DebugTransportResult {
                action: ActionId(listing.id().0 + 1),
                accepted: false,
            })
            .await;
        assert!(engine.auction_attempt.is_some());
        if !rejected {
            engine
                .handle(LaneMessage::DebugTransportResult {
                    action: listing.id(),
                    accepted: true,
                })
                .await;
        }
        engine
            .handle(LaneMessage::DebugTransportResult {
                action: listing.id(),
                accepted: false,
            })
            .await;
        assert_eq!(engine.auction_attempt.is_none(), rejected);
        assert!(engine.tick_auction_surplus(&snapshot).await.is_none());
        // Simulate a new world with the same still-observed stack but no
        // definitive listing result. Never replay that physical listing.
        engine.state.authoritative.session.world_entry_revision = Some(StateRevision(2));
        engine.state.authoritative.inventory.auction.inspection = None;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        let next = engine.tick_auction_surplus(&snapshot).await;
        assert_eq!(engine.auction_ambiguous.contains(&(1, guid)), !rejected);
        if rejected {
            assert!(
                !matches!(out.try_recv(),Ok(WorkerToProxy::Action(a)) if matches!(a.command(),GameplayCommand::AuctionListSurplus(_)))
            );
            return;
        }
        assert!(next.is_none());
        assert!(
            out.try_recv().is_err(),
            "ambiguous sale did not replay on re-entry"
        );
    }

    async fn observe_rank(engine: &mut LaneEngine, rank: u16) {
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::Skill {
                    skill: 171,
                    current: rank,
                    max: 150,
                }))
                .await
        );
    }

    async fn observe_cast_and_output(engine: &mut LaneEngine, total: u32) {
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::CastFinished {
                        caster: EntityId(1),
                        spell: 2330,
                    }
                ))
                .await
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::InventoryCount {
                        item: 118,
                        count: total,
                    }
                ))
                .await
        );
    }

    fn verify_craft(out: &mut mpsc::Receiver<WorkerToProxy>) {
        assert!(matches!(out.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::CraftRecipe { recipe: 2330 })));
    }

    #[tokio::test]
    async fn profession_level_requires_confirmed_output_and_new_rank_before_next_cast() {
        let (mut engine, mut out) = craft_fixture(2330);
        engine.state.mission = Mission::profession_level(MissionId(1), 2330, 102, 5);
        assert!(engine.tick_mission().await);
        verify_craft(&mut out);

        observe_cast_and_output(&mut engine, 1).await;
        assert!(engine.tick_mission().await);
        assert!(out.try_recv().is_err());
        observe_rank(&mut engine, 100).await; // Same rank is not evidence of a skill-up.
        assert!(engine.tick_mission().await);
        assert!(out.try_recv().is_err());
        observe_rank(&mut engine, 101).await;
        assert!(engine.tick_mission().await);
        verify_craft(&mut out);

        observe_rank(&mut engine, 102).await; // Can't release an unconfirmed cast.
        assert!(engine.tick_mission().await);
        assert!(engine.craft.pending());
        assert!(out.try_recv().is_err());
        observe_cast_and_output(&mut engine, 2).await;
        assert!(engine.tick_mission().await);
        assert!(matches!(
            engine.craft,
            CraftFlow::Done("profession_level_target_reached")
        ));
        assert!(out.try_recv().is_err());
    }

    #[tokio::test]
    async fn profession_level_rechecks_bounds_at_start_and_stops_at_explicit_budget() {
        for (target, max, reason) in [
            (100, 1, "profession_level_target_reached"),
            (151, 1, "profession_level_target_above_trained_cap"),
            (101, 0, "profession_level_invalid_bounds"),
        ] {
            let (mut engine, mut out) = craft_fixture(2330);
            engine.state.mission = Mission::profession_level(MissionId(1), 2330, target, max);
            assert!(engine.tick_mission().await);
            assert!(matches!(engine.craft, CraftFlow::Done(result) if result == reason));
            assert!(out.try_recv().is_err());
        }
        let (mut engine, mut out) = craft_fixture(2330);
        engine.state.mission = Mission::profession_level(MissionId(1), 2330, 102, 1);
        assert!(engine.tick_mission().await);
        verify_craft(&mut out);
        observe_rank(&mut engine, 101).await;
        observe_cast_and_output(&mut engine, 1).await;
        assert!(engine.tick_mission().await);
        assert!(matches!(
            engine.craft,
            CraftFlow::Done("profession_level_craft_limit_reached")
        ));
        assert!(out.try_recv().is_err());
    }

    #[tokio::test]
    async fn profession_level_defers_and_requires_changed_rank_and_inventory() {
        for (rank, output) in [(100, 1), (101, 0)] {
            let (mut engine, mut out) = craft_fixture(2330);
            engine.state.mission = Mission::profession_level(MissionId(1), 2330, 115, 5);
            assert!(engine.tick_mission().await);
            verify_craft(&mut out);
            observe_rank(&mut engine, rank).await;
            observe_cast_and_output(&mut engine, output).await;
            assert_eq!(engine.tick_profession_level(2330, 115, 5, 0).await, None);
            assert!(engine.craft.pending());
            assert!(
                out.try_recv().is_err(),
                "unchanged evidence cannot duplicate a cast"
            );
            observe_rank(&mut engine, 102).await;
            observe_cast_and_output(&mut engine, 2).await;
            assert!(engine.tick_mission().await);
            // Now both conditions changed, so the next verified attempt may proceed.
            verify_craft(&mut out);
        }
    }

    #[tokio::test]
    async fn cooking_requires_observed_fire_and_does_not_retry_after_world_changes() {
        let (mut engine, mut out) = craft_fixture(2538);
        assert!(engine.tick_mission().await);
        assert!(out.try_recv().is_err());
        let focus = EntityId(8);
        let position = WorldPosition {
            map: 1,
            ..Default::default()
        };
        engine.state.authoritative.entities.0.insert(
            focus,
            EntityState {
                id: focus,
                entry: 186972,
                kind: EntityKind::GameObject,
                interactable: true,
                position: Some(position),
                ..Default::default()
            },
        );
        assert!(engine.tick_mission().await);
        assert!(
            out.try_recv().is_err(),
            "different map cannot provide focus"
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&focus)
            .unwrap()
            .position = Some(WorldPosition::default());
        assert!(engine.tick_mission().await);
        assert!(
            matches!(out.try_recv().unwrap(), WorkerToProxy::Action(action)
            if action.command() == &GameplayCommand::CraftRecipe { recipe: 2538 })
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::LeftWorld))
                .await
        );
        assert!(matches!(
            engine.craft,
            CraftFlow::Done("craft_world_changed")
        ));
        assert!(engine.tick_mission().await);
        assert!(out.try_recv().is_err());
        // The same explicit craft mission is still installed. A return of
        // authoritative world state cannot make its prior uncertain cast new.
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::EnteredWorld {
                        character_guid: 1,
                        position: Some(WorldPosition::default()),
                    }
                ))
                .await
        );
        assert!(engine.tick_mission().await);
        assert!(matches!(
            engine.craft,
            CraftFlow::Done("craft_world_changed")
        ));
        assert!(
            out.try_recv().is_err(),
            "world reentry cannot duplicate an unresolved craft"
        );
    }

    fn materials_fixture(
        budget: u64,
    ) -> (
        LaneEngine,
        mpsc::Receiver<WorkerToProxy>,
        InventoryItemInstance,
        EntityId,
    ) {
        let (mut engine, out) = craft_fixture(2330);
        engine.state.mission = Mission::craft(MissionId(1), 2330).with_material_budget(budget);
        let vendor = EntityId(22);
        let vendor_entry = wow_infra::world_knowledge::embedded_azerothcore_catalog()
            .world()
            .vendor_services
            .iter()
            .find(|service| service.can_sell)
            .unwrap()
            .entry_id;
        let state = &mut engine.state.authoritative;
        let missing = state.inventory.instances.remove(&EntityId(10)).unwrap();
        state.inventory.money = 1_000_000;
        state.inventory.money_authoritative = true;
        state.inventory.free_slots = 4;
        for item in state
            .inventory
            .instances
            .values()
            .map(|stack| stack.item)
            .chain([missing.item])
        {
            state
                .inventory
                .item_metadata
                .insert(item, Default::default());
        }
        state.entities.0.insert(
            vendor,
            EntityState {
                id: vendor,
                kind: EntityKind::Unit,
                entry: vendor_entry,
                interactable: true,
                position: Some(WorldPosition {
                    point: Vec3::new(crate::action::spatial::NPC_FRONT_STANDOFF, 0.0, 0.0),
                    orientation: std::f32::consts::PI,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        (engine, out, missing, vendor)
    }

    fn material_list(
        vendor: EntityId,
        reagent: &InventoryItemInstance,
        lot_size: u32,
        price: u32,
    ) -> ProtocolObservation {
        ProtocolObservation::VendorInventory {
            vendor,
            offers: vec![wow_state::inventory::VendorOffer {
                slot: 1,
                item: reagent.item,
                stock: None,
                buy_count: lot_size,
                price_copper: price,
                extended_cost: 0,
            }],
        }
    }

    fn assert_command(out: &mut mpsc::Receiver<WorkerToProxy>, expected: GameplayCommand) {
        assert!(
            matches!(out.try_recv().unwrap(), WorkerToProxy::Action(action) if action.command() == &expected)
        );
    }

    #[tokio::test]
    async fn budgeted_crafting_waits_for_fresh_stock_and_confirmed_purchase_before_craft() {
        let (mut engine, mut out, reagent, vendor) = materials_fixture(7);
        let list = material_list(vendor, &reagent, reagent.count, 7);
        engine.handle(LaneMessage::Observation(list.clone())).await;
        assert!(engine.tick_mission().await);
        assert_command(&mut out, GameplayCommand::VendorList { vendor });
        assert!(engine.tick_mission().await);
        assert!(
            out.try_recv().is_err(),
            "stale list cannot authorize purchase"
        );

        engine.handle(LaneMessage::Observation(list)).await;
        assert!(engine.tick_mission().await);
        assert_command(
            &mut out,
            GameplayCommand::VendorBuy {
                vendor,
                slot: 1,
                item: reagent.item,
                count: 1,
            },
        );
        let mut items: Vec<_> = engine
            .state
            .authoritative
            .inventory
            .instances
            .values()
            .cloned()
            .collect();
        items.push(reagent);
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::InventoryInstances { items },
            ))
            .await;
        assert!(engine.tick_mission().await);
        assert!(
            out.try_recv().is_err(),
            "inventory alone does not prove the purchase"
        );

        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::VendorStockUpdated {
                    vendor,
                    slot: 2,
                    stock: None,
                    purchased_lots: 1,
                },
            ))
            .await;
        assert!(engine.tick_mission().await);
        assert!(
            out.try_recv().is_err(),
            "a different slot cannot prove this purchase"
        );

        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::VendorStockUpdated {
                    vendor,
                    slot: 1,
                    stock: None,
                    purchased_lots: 1,
                },
            ))
            .await;
        assert!(engine.tick_mission().await);
        assert!(
            out.try_recv().is_err(),
            "quoted copper must be observed before another action"
        );
        engine
            .handle(LaneMessage::Observation(ProtocolObservation::Money {
                copper: 999_993,
            }))
            .await;
        assert!(engine.tick_mission().await);
        assert_command(&mut out, GameplayCommand::CraftRecipe { recipe: 2330 });
    }

    #[tokio::test]
    async fn bounded_leveling_uses_the_same_material_budget_and_confirmation() {
        let (mut engine, mut out, reagent, vendor) = materials_fixture(7);
        engine.state.mission =
            Mission::profession_level(MissionId(2), 2330, 101, 2).with_material_budget(7);
        assert!(engine.tick_mission().await);
        assert_command(&mut out, GameplayCommand::VendorList { vendor });
        engine
            .handle(LaneMessage::Observation(material_list(
                vendor,
                &reagent,
                reagent.count,
                7,
            )))
            .await;
        assert!(engine.tick_mission().await);
        assert_command(
            &mut out,
            GameplayCommand::VendorBuy {
                vendor,
                slot: 1,
                item: reagent.item,
                count: 1,
            },
        );
        assert!(engine.tick_mission().await);
        assert!(out.try_recv().is_err());
        let mut items: Vec<_> = engine
            .state
            .authoritative
            .inventory
            .instances
            .values()
            .cloned()
            .collect();
        items.push(reagent);
        for evidence in [
            ProtocolObservation::InventoryInstances { items },
            ProtocolObservation::VendorStockUpdated {
                vendor,
                slot: 1,
                stock: None,
                purchased_lots: 1,
            },
            ProtocolObservation::Money { copper: 999_993 },
        ] {
            assert!(engine.handle(LaneMessage::Observation(evidence)).await);
        }
        assert!(engine.tick_mission().await);
        assert_command(&mut out, GameplayCommand::CraftRecipe { recipe: 2330 });
    }

    #[tokio::test]
    async fn material_buy_rejects_over_budget_and_oversized_lots_and_never_retries_ambiguous_send()
    {
        let (mut engine, mut out, reagent, vendor) = materials_fixture(7);
        assert!(engine.tick_mission().await);
        assert_command(&mut out, GameplayCommand::VendorList { vendor });
        for list in [
            material_list(vendor, &reagent, reagent.count, 8),
            material_list(vendor, &reagent, reagent.count + 1, 7),
        ] {
            engine.handle(LaneMessage::Observation(list)).await;
            assert!(engine.tick_mission().await);
            assert!(out.try_recv().is_err());
        }
        engine
            .handle(LaneMessage::Observation(material_list(
                vendor,
                &reagent,
                reagent.count,
                7,
            )))
            .await;
        assert!(engine.tick_mission().await);
        assert_command(
            &mut out,
            GameplayCommand::VendorBuy {
                vendor,
                slot: 1,
                item: reagent.item,
                count: 1,
            },
        );
        engine
            .handle(LaneMessage::Observation(ProtocolObservation::VendorClosed))
            .await;
        engine
            .handle(LaneMessage::Observation(material_list(
                vendor,
                &reagent,
                reagent.count,
                7,
            )))
            .await;
        for _ in 0..3 {
            assert!(engine.tick_mission().await);
            assert!(
                out.try_recv().is_err(),
                "an ambiguous purchase is never retried"
            );
        }

        assert!(
            engine
                .handle(LaneMessage::ReplaceMission(
                    Mission::craft(MissionId(2), 2330).with_material_budget(7)
                ))
                .await
        );
        assert!(engine.tick_mission().await);
        assert!(
            out.try_recv().is_err(),
            "a replacement cannot race the old acknowledgement"
        );
    }

    #[tokio::test]
    async fn material_buy_requires_opt_in_current_mission_and_no_travel() {
        let (mut engine, mut out, _, vendor) = materials_fixture(0);
        assert!(engine.tick_mission().await);
        assert!(out.try_recv().is_err());
        engine.state.mission = Mission::idle();
        assert_eq!(engine.tick_profession_materials(2330, 30).await, None);
        assert!(out.try_recv().is_err());
        engine.state.mission = Mission::craft(MissionId(2), 2330).with_material_budget(30);
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&vendor)
            .unwrap()
            .position = Some(WorldPosition {
            map: 1,
            ..Default::default()
        });
        assert!(engine.tick_mission().await);
        assert!(engine.pending_movement.is_none());
        assert!(out.try_recv().is_err());
    }

    #[tokio::test]
    async fn material_buy_requires_fresh_copper_even_if_cached_balance_is_sufficient() {
        let (mut engine, mut out, reagent, vendor) = materials_fixture(7);
        engine.state.authoritative.inventory.money_authoritative = false;
        assert!(engine.tick_mission().await);
        assert_command(&mut out, GameplayCommand::VendorList { vendor });
        assert!(
            engine
                .handle(LaneMessage::Observation(material_list(
                    vendor,
                    &reagent,
                    reagent.count,
                    7
                )))
                .await
        );
        assert!(engine.tick_mission().await);
        assert!(out.try_recv().is_err());
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::Money {
                    copper: 1_000_000
                }))
                .await
        );
        assert!(engine.tick_mission().await);
        assert_command(
            &mut out,
            GameplayCommand::VendorBuy {
                vendor,
                slot: 1,
                item: reagent.item,
                count: 1,
            },
        );
    }

    #[tokio::test]
    async fn materials_do_not_buy_a_partial_or_unaffordable_whole_recipe_plan() {
        let (mut engine, mut out, first, vendor) = materials_fixture(7);
        let other = engine
            .state
            .authoritative
            .inventory
            .instances
            .pop_first()
            .expect("reviewed potion must have both ingredients")
            .1;
        assert_ne!(first.item, other.item);
        assert!(engine.tick_mission().await);
        assert_command(&mut out, GameplayCommand::VendorList { vendor });
        let incomplete = material_list(vendor, &first, first.count, 7);
        engine.handle(LaneMessage::Observation(incomplete)).await;
        assert!(engine.tick_mission().await);
        assert!(out.try_recv().is_err());
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::VendorInventory {
                    vendor,
                    offers: vec![
                        wow_state::inventory::VendorOffer {
                            slot: 1,
                            item: first.item,
                            buy_count: first.count,
                            price_copper: 7,
                            ..Default::default()
                        },
                        wow_state::inventory::VendorOffer {
                            slot: 2,
                            item: other.item,
                            buy_count: other.count,
                            price_copper: 1,
                            ..Default::default()
                        },
                    ],
                },
            ))
            .await;
        assert!(
            engine.tick_mission().await,
            "combined total is over budget, despite each lot fitting"
        );
        assert!(out.try_recv().is_err());
    }
}
