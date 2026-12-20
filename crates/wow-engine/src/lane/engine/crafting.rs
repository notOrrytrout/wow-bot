use super::*;
use wow_policy::gathering::{craft_action, crafting::CraftRecipe};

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
    Done(&'static str),
}

impl CraftFlow {
    pub(super) fn pending(&self) -> bool {
        matches!(self, Self::Pending(_))
    }

    pub(super) fn observe(&mut self, observation: &ProtocolObservation) {
        if let Self::Pending(evidence) = self
            && let Some(result) = evidence.observe(observation)
        {
            *self = Self::Done(result);
        }
    }
}

impl LaneEngine {
    pub(super) async fn tick_craft(&mut self, recipe: u32) -> bool {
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
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let verified = match craft_action::ready(&snapshot, recipe) {
            Ok(recipe) => recipe,
            Err(reason) => {
                self.waiting(reason.into());
                return true;
            }
        };
        let Some(player) = self.authoritative_player_id() else {
            return true;
        };
        let evidence = CraftEvidence::new(verified, player, &self.state);
        self.last_dispatch = DispatchOutcome::Rejected;
        let running = self
            .propose_command(GameplayCommand::CraftRecipe { recipe }, false)
            .await;
        if self.last_dispatch == DispatchOutcome::Sent {
            // Exactly one attempt for this mission; neither timeout nor reconnect retries it.
            self.craft = CraftFlow::Pending(evidence);
            self.waiting("craft_waiting_for_server_cast_and_inventory".into());
        }
        running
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
}
