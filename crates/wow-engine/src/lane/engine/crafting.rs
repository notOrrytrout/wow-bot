use super::*;
use wow_policy::gathering::{
    craft_action,
    crafting::{CraftRecipe, craft_recipe},
};

const EVIDENCE_TIMEOUT: Duration = Duration::from_secs(35);

pub(super) struct CraftEvidence {
    recipe: u32,
    player: EntityId,
    output: u32,
    before_count: u32,
    output_min: u32,
    deadline: Instant,
    spell_finished: bool,
    stamp: ValidityStamp,
}

impl CraftEvidence {
    pub(super) fn new(recipe: &CraftRecipe, player: EntityId, state: &LaneState) -> Self {
        Self {
            recipe: recipe.spell_id,
            player,
            output: recipe.output_item,
            before_count: state.authoritative.inventory.count(recipe.output_item),
            output_min: recipe.output_min.max(1),
            deadline: Instant::now() + EVIDENCE_TIMEOUT,
            spell_finished: false,
            stamp: state.stamp(),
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
        let now = state.stamp();
        let stamp = self.stamp;
        if !state.runnable()
            || !state.authoritative.session.in_world
            || state.authoritative.session.character_guid != Some(self.player.0)
            || (
                stamp.worker,
                stamp.ownership,
                stamp.mission,
                stamp.permission,
                stamp.movement,
            ) != (
                now.worker,
                now.ownership,
                now.mission,
                now.permission,
                now.movement,
            )
        {
            return Some("craft_authority_changed");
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
        (Instant::now() >= self.deadline).then_some("craft_result_unconfirmed")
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

    pub(super) fn observe(&mut self, observation: &ProtocolObservation) {
        let evidence = match self {
            Self::Pending(evidence) | Self::LevelPending { evidence, .. } => evidence,
            _ => return,
        };
        if let Some(result) = evidence.observe(observation) {
            *self = Self::Done(result);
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
    ) -> bool {
        if !valid_profession_level_bounds(target_rank, max_crafts) {
            return self.finish_profession_level("profession_level_invalid_bounds");
        }
        if let CraftFlow::Done(reason) = self.craft {
            self.waiting(reason.into());
            return true;
        }
        if self.profession_materials.purchase_pending()
            && let Some(running) = self.poll_profession_materials()
        {
            return running;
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
                match evidence.result(&self.state) {
                    None => return true,
                    Some("craft_output_observed") => {}
                    Some(reason) => return self.finish_profession_level(reason),
                }
                // SkillInfo is emitted on change, not on every cast. Without a
                // newer rank, reagent-consuming retries could overshoot the target.
                if !ranks.is_some_and(|(rank, _)| rank > *rank_before) {
                    if Instant::now() >= evidence.deadline {
                        return self.finish_profession_level("profession_level_skill_unconfirmed");
                    }
                    self.waiting("profession_level_waiting_for_skill_gain".into());
                    return true;
                }
                *casts
            }
            CraftFlow::Ready => 0,
            _ => return self.finish_profession_level("craft_authority_changed"),
        };
        let Some((rank, cap)) = ranks else {
            self.waiting("profession_level_skill_unobserved".into());
            return true;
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
        running
    }

    fn finish_profession_level(&mut self, reason: &'static str) -> bool {
        self.craft = CraftFlow::Done(reason);
        self.waiting(reason.into());
        true
    }

    pub(super) async fn tick_craft(&mut self, recipe: u32, max_material_copper: u64) -> bool {
        if let CraftFlow::Pending(evidence) = &self.craft {
            let Some(result) = evidence.result(&self.state) else {
                return true;
            };
            self.craft = CraftFlow::Done(result);
        }
        if let CraftFlow::Done(result) = self.craft {
            self.waiting(result.into());
            return true;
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
            // Exactly one attempt for this mission; neither timeout nor reconnect retries it.
            self.craft = CraftFlow::Pending(evidence);
        }
        running
    }

    async fn prepare_mission_craft(
        &mut self,
        recipe: u32,
        max_material_copper: u64,
    ) -> Result<&'static CraftRecipe, bool> {
        if let Some(running) = self.poll_profession_materials() {
            return Err(running);
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        match craft_action::ready(&snapshot, recipe) {
            Ok(recipe) => Ok(recipe),
            Err("craft_reagents_missing") => Err(self
                .tick_profession_materials(recipe, max_material_copper)
                .await),
            Err(reason) => {
                self.waiting(reason.into());
                Err(true)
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
        let evidence = CraftEvidence::new(verified, player, &self.state);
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
    async fn profession_level_times_out_and_does_not_reuse_stale_inventory_or_rank() {
        for (rank, output, reason) in [
            (100, 1, "profession_level_skill_unconfirmed"),
            (101, 0, "craft_result_unconfirmed"),
        ] {
            let (mut engine, mut out) = craft_fixture(2330);
            engine.state.mission = Mission::profession_level(MissionId(1), 2330, 115, 5);
            assert!(engine.tick_mission().await);
            verify_craft(&mut out);
            observe_rank(&mut engine, rank).await;
            observe_cast_and_output(&mut engine, output).await;
            let CraftFlow::LevelPending { evidence, .. } = &mut engine.craft else {
                panic!("expected an in-flight craft")
            };
            evidence.deadline = Instant::now() - Duration::from_secs(1);
            assert!(engine.tick_mission().await);
            assert!(matches!(engine.craft, CraftFlow::Done(actual) if actual == reason));
            observe_rank(&mut engine, 102).await;
            observe_cast_and_output(&mut engine, 2).await;
            assert!(engine.tick_mission().await);
            assert!(out.try_recv().is_err(), "late evidence must never resume");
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
        assert!(engine.tick_profession_materials(2330, 30).await);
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
