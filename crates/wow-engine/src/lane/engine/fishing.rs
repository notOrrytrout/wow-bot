use super::*;
use wow_policy::gathering::fishing::{
    can_start_cast, is_fishing_bobber, ready_owned_bobber, stationary_angling_player,
};

const ATTEMPT_LIMIT: Duration = Duration::from_secs(25);
const RETRY_DELAY: Duration = Duration::from_secs(5);

struct CastAttempt {
    started: Instant,
    owner: EntityId,
    map: u32,
    preexisting_bobbers: BTreeSet<EntityId>,
}

#[derive(Default)]
pub(super) struct FishingCycle {
    cast: Option<CastAttempt>,
    retry_after: Option<Instant>,
}

impl FishingCycle {
    pub(super) fn waiting_for_bobber(&self) -> bool {
        self.cast.is_some()
    }

    pub(super) fn observe(&mut self, observation: &ProtocolObservation, now: Instant) -> bool {
        let ProtocolObservation::CastFailed { spell, target, .. } = *observation else {
            return false;
        };
        if spell == wow_domain::fishing::SPELL_ID
            && self
                .cast
                .as_ref()
                .is_some_and(|attempt| target.is_none_or(|id| id == attempt.owner))
        {
            self.cast = None;
            self.retry_after = Some(now + RETRY_DELAY);
            return true;
        }
        false
    }
}

impl LaneEngine {
    pub(super) async fn tick_fishing(&mut self) -> bool {
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let Some((player, position)) = stationary_angling_player(&snapshot).filter(|_| {
            self.state
                .mission
                .permissions
                .contains(PermissionSet::GATHER | PermissionSet::LOOT)
        }) else {
            self.fishing = Default::default();
            self.waiting(
                "fishing is waiting for permission, known spell, and a stationary living player"
                    .into(),
            );
            return true;
        };

        let now = Instant::now();
        if let Some(attempt) = self.fishing.cast.as_ref() {
            if attempt.owner != player
                || attempt.map != position.map
                || now.saturating_duration_since(attempt.started) >= ATTEMPT_LIMIT
            {
                self.fishing.cast = None;
                self.fishing.retry_after = Some(now + RETRY_DELAY);
                self.waiting("fishing attempt no longer has current bobber evidence".into());
                return true;
            }
            let mut ready = snapshot.state.entities.0.values().filter(|entity| {
                !attempt.preexisting_bobbers.contains(&entity.id)
                    && ready_owned_bobber(entity, player, position)
            });
            if !self.solo_item_collection_blocked()
                && !self.physical_loot_blocks_new()
                && let Some(bobber) = ready.next().filter(|_| ready.next().is_none())
            {
                let running = self
                    .propose_command(GameplayCommand::UseFishingBobber(bobber.id), false)
                    .await;
                if self.last_dispatch == DispatchOutcome::Sent {
                    self.fishing.cast = None;
                    self.fishing.retry_after = Some(now + RETRY_DELAY);
                }
                return running;
            }
            self.waiting("waiting for one new, ready, owned fishing bobber".into());
            return true;
        }

        if self.fishing.retry_after.is_some_and(|retry| now < retry)
            || snapshot.state.inventory.current_loot.is_some()
        {
            return true;
        }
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
        let running = self.propose_command(GameplayCommand::Fish, false).await;
        if self.last_dispatch == DispatchOutcome::Sent {
            self.fishing.cast = Some(CastAttempt {
                started: now,
                owner: player,
                map: position.map,
                preexisting_bobbers,
            });
        }
        running
    }
}
