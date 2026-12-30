use super::*;
use wow_policy::gathering::fishing::{
    can_start_cast, is_fishing_bobber, is_owned_bobber, ready_owned_bobber,
    stationary_angling_player,
};

#[derive(Clone, Copy)]
struct FishingWitness {
    owner: EntityId,
    position: WorldPosition,
    pole: Option<u32>,
}

impl FishingWitness {
    fn unchanged(self, other: Self) -> bool {
        self.owner == other.owner
            && self.position.map == other.position.map
            && self.position.point.distance(other.position.point) < 1.0
            && ((self.position.orientation - other.position.orientation + std::f32::consts::PI)
                .rem_euclid(std::f32::consts::TAU)
                - std::f32::consts::PI)
                .abs()
                < 0.25
            && self.pole == other.pole
    }
}

struct CastAttempt {
    action: ActionId,
    witness: FishingWitness,
    preexisting_bobbers: BTreeSet<EntityId>,
    observed_bobbers: BTreeSet<EntityId>,
    clicked: Option<(EntityId, ActionId)>,
    click_deferred: Option<(EntityId, FishingWitness, usize)>,
}

#[derive(Default)]
pub(super) struct FishingCycle {
    cast: Option<CastAttempt>,
    deferred: Option<FishingWitness>,
    unsent_deferred: Option<(FishingWitness, usize)>,
}

impl FishingCycle {
    pub(super) fn waiting_for_bobber(&self) -> bool {
        self.cast.is_some()
    }

    fn reject_cast(&mut self) {
        if let Some(attempt) = self.cast.take() {
            self.deferred = Some(attempt.witness);
        }
    }

    pub(super) fn transport_rejected(&mut self, action: ActionId) {
        if self
            .cast
            .as_ref()
            .is_some_and(|attempt| attempt.action == action)
        {
            self.reject_cast();
        }
        // An explicitly rejected bobber click is not a completed catch. Keep
        // the bobber excluded until actual removal; do not replay it blindly.
    }

    pub(super) fn observe(&mut self, observation: &ProtocolObservation, _now: Instant) -> bool {
        let Some(attempt) = self.cast.as_mut() else {
            return false;
        };
        match observation {
            ProtocolObservation::CastFailed { spell, target, .. }
                if *spell == wow_domain::fishing::SPELL_ID
                    && target.is_none_or(|id| id == attempt.witness.owner) =>
            {
                self.reject_cast();
                true
            }
            ProtocolObservation::EntityUpsert { entity }
                if !attempt.preexisting_bobbers.contains(&entity.id)
                    && is_owned_bobber(entity, attempt.witness.owner) =>
            {
                attempt.observed_bobbers.insert(entity.id);
                if !entity.interactable
                    && attempt
                        .click_deferred
                        .is_some_and(|(id, _, _)| id == entity.id)
                {
                    attempt.click_deferred = None;
                }
                false
            }
            ProtocolObservation::EntityRemoved { entity }
                if attempt.observed_bobbers.remove(entity)
                    && attempt.observed_bobbers.is_empty() =>
            {
                self.cast = None;
                false
            }
            ProtocolObservation::LootReleasedWithoutWindow { target, action }
                if attempt.clicked == Some((*target, *action)) =>
            {
                self.cast = None;
                false
            }
            ProtocolObservation::LootInterrupted {
                target,
                server_confirmed: true,
            } if attempt.clicked.is_some_and(|(bobber, _)| bobber == *target) => {
                self.cast = None;
                false
            }
            _ => false,
        }
    }
}

impl LaneEngine {
    pub(super) async fn tick_fishing(&mut self) -> bool {
        if !self.state.runnable() || self.state.activation != ActivationStage::Act {
            return true;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let Some((player, position)) = stationary_angling_player(&snapshot).filter(|_| {
            self.state
                .mission
                .permissions
                .contains(PermissionSet::GATHER | PermissionSet::LOOT)
        }) else {
            // Eligibility loss defers this task, not a previously sent cast
            // receipt. Character/world/ownership retirement is explicit.
            self.waiting(
                "fishing is deferred: permission, known spell, and stationary living player not confirmed"
                    .into(),
            );
            return true;
        };
        let witness = FishingWitness {
            owner: player,
            position,
            pole: snapshot.state.inventory.equipped_items.get(&15).copied(),
        };

        if let Some(attempt) = self.fishing.cast.as_mut() {
            if attempt.witness.owner != player || attempt.witness.position.map != position.map {
                self.fishing.cast = None;
                self.waiting("fishing attempt retired by changed world or character".into());
                return true;
            }
            if attempt.clicked.is_some() {
                self.waiting("fishing deferred: matching bobber/loot result not observed".into());
                return true;
            }
            // Retain exact owned observations even if the bobber is not ready.
            attempt
                .observed_bobbers
                .extend(snapshot.state.entities.0.values().filter_map(|entity| {
                    (!attempt.preexisting_bobbers.contains(&entity.id)
                        && is_owned_bobber(entity, player))
                    .then_some(entity.id)
                }));
            let capacity = self.proxy.capacity();
            let mut ready = snapshot.state.entities.0.values().filter(|entity| {
                attempt.observed_bobbers.contains(&entity.id)
                    && ready_owned_bobber(entity, player, position)
                    && !attempt
                        .click_deferred
                        .is_some_and(|(id, prior, prior_capacity)| {
                            id == entity.id
                                && prior.unchanged(witness)
                                && prior_capacity == capacity
                        })
            });
            let target = ready
                .next()
                .filter(|_| ready.next().is_none())
                .map(|bobber| bobber.id);
            if !self.solo_item_collection_blocked()
                && !self.physical_loot_blocks_new()
                && let Some(target) = target
            {
                let action = ActionId(self.next_action);
                let running = self
                    .propose_command(GameplayCommand::UseFishingBobber(target), false)
                    .await;
                if let Some(attempt) = self.fishing.cast.as_mut() {
                    if self.last_dispatch == DispatchOutcome::Sent {
                        attempt.clicked = Some((target, action));
                    } else {
                        attempt.click_deferred = Some((target, witness, capacity));
                    }
                }
                return running;
            }
            self.waiting("fishing deferred: one new, ready, owned bobber not observed".into());
            return true;
        }

        if self
            .fishing
            .deferred
            .is_some_and(|prior| prior.unchanged(witness))
            || self
                .fishing
                .unsent_deferred
                .is_some_and(|(prior, capacity)| {
                    prior.unchanged(witness) && capacity == self.proxy.capacity()
                })
            || snapshot.state.inventory.current_loot.is_some()
            || self.physical_loot_blocks_new()
        {
            self.waiting("fishing deferred: previous rejection evidence or unresolved loot".into());
            return true;
        }
        self.fishing.deferred = None;
        self.fishing.unsent_deferred = None;
        if self.solo_item_collection_blocked() {
            self.waiting("fishing deferred until space is available".into());
            return true;
        }
        if !can_start_cast(&snapshot, player) {
            self.waiting("fishing requires an observed equipped pole and no active cast".into());
            return true;
        }

        let preexisting_bobbers = snapshot
            .state
            .entities
            .0
            .values()
            .filter(|entity| is_fishing_bobber(entity))
            .map(|entity| entity.id)
            .collect();
        let action = ActionId(self.next_action);
        let capacity = self.proxy.capacity();
        let running = self.propose_command(GameplayCommand::Fish, false).await;
        if self.last_dispatch == DispatchOutcome::Sent {
            self.fishing.cast = Some(CastAttempt {
                action,
                witness,
                preexisting_bobbers,
                observed_bobbers: BTreeSet::new(),
                clicked: None,
                click_deferred: None,
            });
        } else if running {
            self.fishing.unsent_deferred = Some((witness, capacity));
        }
        running
    }
}
