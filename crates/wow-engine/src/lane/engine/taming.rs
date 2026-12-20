//! Slotless dwarf hunter lesson facts verified against the legacy scripted
//! quest table. Credit is exclusively the authoritative quest journal.
use super::*;
use wow_policy::questing::objectives::{ItemUseMetadataStatus, item_use_metadata_status};

#[derive(Clone, Copy)]
pub(super) struct TamingLesson {
    item: u32,
    spell: u32,
    creature: u32,
}

impl TamingLesson {
    pub(super) fn for_quest(quest: u32) -> Option<Self> {
        let (item, spell, creature) = match quest {
            6064 => (15_911, 19_674, 1_126), // Large Crag Boar
            6084 => (15_913, 19_687, 1_201), // Snow Leopard
            6085 => (15_908, 19_548, 1_196), // Ice Claw Bear
            _ => return None,
        };
        Some(Self {
            item,
            spell,
            creature,
        })
    }
}

impl LaneEngine {
    pub(super) async fn tick_hunter_taming(&mut self, quest: u32, lesson: TamingLesson) -> bool {
        let state = &self.state.authoritative;
        let Some(player) = self.authoritative_player_id() else {
            return true;
        };
        if self.state.activation != ActivationStage::Act
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::QUEST)
            || !state.session.in_world
            || state.capabilities.class_id != Some(3)
            || self.player_life_status() != PlayerLifeStatus::Alive
            || state.control.mover.is_some()
            || !state.pet.control_known
            || state.pet.guid.is_some()
            || !self.player_is_on_foot()
            || state.position.moving
            || self.pending_dismount.is_some()
            || self.pending_movement.is_some()
            || self.pending_quest_action.is_some()
            || state
                .active_cast_at(player, wow_domain::time::Millis::wall_clock_now().0)
                .is_some()
            || state.entities.0.get(&player).and_then(|e| e.in_combat()) != Some(false)
        {
            self.waiting(format!("hunter quest {quest} requires a confirmed safe on-foot hunter without a pet or active work"));
            return true;
        }
        if !state
            .quests
            .active
            .get(&quest)
            .is_some_and(|progress| !progress.complete)
            || !state
                .quests
                .definitions
                .get(&quest)
                .is_some_and(|definition| {
                    definition.targets.is_empty()
                        && definition
                            .items
                            .iter()
                            .any(|objective| objective.item == lesson.item)
                })
        {
            self.waiting(format!(
                "hunter quest {quest} is missing its authoritative active rod objective definition"
            ));
            return true;
        }
        if self.taming_lesson_attempts.contains(&quest) {
            self.waiting(format!("hunter quest {quest} already used its rod once; waiting for authoritative completion"));
            return true;
        }
        let snapshot = Snapshot::from_state(state);
        if !wow_policy::combat::engagement::attackers(&snapshot).is_empty() {
            return true;
        }
        let Some(instance) = state.inventory.usable_instance(lesson.item).cloned() else {
            self.waiting(format!(
                "hunter quest {quest} is waiting for an observed rod in the backpack"
            ));
            return true;
        };
        match item_use_metadata_status(&snapshot, lesson.item, lesson.spell) {
            ItemUseMetadataStatus::Matches => {}
            ItemUseMetadataStatus::Missing => {
                if self.queried_item_templates.insert(lesson.item) {
                    return self
                        .propose_command(GameplayCommand::QueryItem { item: lesson.item }, false)
                        .await;
                }
                self.waiting(format!(
                    "hunter quest {quest} is waiting for authoritative rod metadata"
                ));
                return true;
            }
            ItemUseMetadataStatus::Mismatch { .. } => {
                self.waiting(format!(
                    "hunter quest {quest} rod metadata differs from the verified lesson"
                ));
                return true;
            }
        }
        let Some(position) = self.active_mover_position() else {
            return true;
        };
        let action = |target| GameplayCommand::UseItemInstance {
            item: lesson.item,
            item_guid: instance.guid,
            backpack_slot: instance.backpack_slot,
            spell: lesson.spell,
            target: Some(target),
            cast_count: 0,
        };
        // This path never attacks, chases, or substitutes a beast. The
        // shared short interaction envelope applies instead of guessing a
        // spell range or automatically approaching a hostile creature.
        let target = state
            .entities
            .0
            .values()
            .filter(|entity| {
                entity.entry == lesson.creature
                    && entity.kind == wow_state::entities::EntityKind::Unit
                    && entity.health.is_some_and(|(health, _)| health > 0)
                    && !self.los_blocked.contains(&entity.id)
            })
            .filter_map(|entity| {
                let target_position = entity.position?;
                (target_position.map == position.map
                    && (target_position.point.z - position.point.z).abs() <= 3.0
                    && crate::action::spatial::is_in_range(&snapshot, &action(entity.id))
                        == Some(true))
                .then_some((entity.id, position.point.distance(target_position.point)))
            })
            .min_by(|(left, a), (right, b)| a.total_cmp(b).then_with(|| left.cmp(right)))
            .map(|(target, _)| target);
        if let Some(target) = target {
            self.last_dispatch = DispatchOutcome::Rejected;
            let running = self.propose_command(action(target), true).await;
            if running && self.last_dispatch == DispatchOutcome::Sent {
                self.taming_lesson_attempts.insert(quest);
            }
            return running;
        }
        self.waiting(format!("hunter quest {quest} is waiting for the correct living beast in the local interaction envelope"));
        true
    }
}
