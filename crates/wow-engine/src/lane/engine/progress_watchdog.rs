//! Bounded progress notices; callers retain ownership of recovery policy.
use super::*;
use serde_json::{Value, json};

// Bounded, lane-local state; no clock or work crosses a world/session reset.
const CAPACITY: usize = 64;
const KEEP: Duration = Duration::from_secs(120);
const FAILURES: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProgressKey {
    Entity {
        entity: u64,
    },
    Route {
        map: u32,
        cell: [i32; 3],
        purpose: &'static str,
        scope: Option<RouteRecoveryScope>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RouteRecoveryScope {
    origin: [u32; 3],
    goal: [u32; 3],
    target: EntityId,
    quest: Option<u32>,
    epoch: MovementEpoch,
}

impl From<EntityId> for ProgressKey {
    fn from(entity: EntityId) -> Self {
        Self::Entity { entity: entity.0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Activity {
    QuestInteraction,
    Loot,
    Movement,
    Facing,
}

#[derive(Clone, Copy)]
pub(super) enum Outcome {
    Unconfirmed,
    Answered,
    Confirmed,
}

struct Entry {
    activity: Activity,
    key: ProgressKey,
    // Only the first three observations of a reported streak are retained.
    recent_failures: std::collections::VecDeque<Instant>,
    last_outcome: Instant,
    last_confirmed: Option<Instant>,
    failures: u8,
}

#[derive(Default)]
pub(super) struct ProgressWatchdog(Vec<Entry>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Recovery {
    DeferGiver { attempts: u8 },
    SuppressLoot { attempts: u8 },
    ReassessMovement,
}

struct Notice {
    activity: Activity,
    key: ProgressKey,
    attempts: u8,
    elapsed_ms: u128,
    last_confirmed_progress_ms_ago: Option<u128>,
    meaningful_progress: bool,
    repeated_failure: bool,
    recommended_action: &'static str,
}

impl Notice {
    fn recovery(&self) -> Option<Recovery> {
        if !self.repeated_failure {
            return None;
        }
        match self.activity {
            Activity::QuestInteraction => Some(Recovery::DeferGiver {
                attempts: self.attempts,
            }),
            Activity::Loot => Some(Recovery::SuppressLoot {
                attempts: self.attempts,
            }),
            Activity::Movement if matches!(self.key, ProgressKey::Route { scope: Some(_), .. }) => {
                Some(Recovery::ReassessMovement)
            }
            Activity::Movement | Activity::Facing => None,
        }
    }

    fn fields(&self) -> Value {
        let activity = match self.activity {
            Activity::QuestInteraction => "quest_interaction",
            Activity::Loot => "loot",
            Activity::Movement => "movement",
            Activity::Facing => "facing",
        };
        let key = match self.key {
            ProgressKey::Entity { entity } => json!({"entity":entity}),
            ProgressKey::Route {
                map, cell, purpose, ..
            } => {
                json!({"map":map,"cell":cell,"purpose":purpose})
            }
        };
        json!({
            "activity":activity,"key":key,"attempts":self.attempts,"elapsed_ms":self.elapsed_ms,
            "last_confirmed_progress_ms_ago":self.last_confirmed_progress_ms_ago,
            "meaningful_progress":self.meaningful_progress,"repeated_failure":self.repeated_failure,
            "recommended_action":self.recommended_action,
        })
    }
}

impl ProgressWatchdog {
    fn note(
        &mut self,
        activity: Activity,
        key: ProgressKey,
        outcome: Outcome,
        now: Instant,
    ) -> Option<Notice> {
        // Observation recency only: no action is held or retried by this clock.
        self.0
            .retain(|entry| now.saturating_duration_since(entry.last_outcome) < KEEP);
        let entry = if let Some(index) = self
            .0
            .iter()
            .position(|e| e.activity == activity && e.key == key)
        {
            self.0.remove(index)
        } else {
            if self.0.len() == CAPACITY {
                self.0.remove(0);
            }
            Entry {
                activity,
                key,
                recent_failures: Default::default(),
                last_outcome: now,
                last_confirmed: None,
                failures: 0,
            }
        };
        self.0.push(entry);
        let entry = self.0.last_mut().expect("recorded progress key");
        entry.last_outcome = now;
        let (attempts, first_failure, emit) = match outcome {
            Outcome::Unconfirmed => {
                if entry.failures < FAILURES {
                    entry
                        .recent_failures
                        .retain(|at| now.saturating_duration_since(*at) < KEEP);
                    entry.recent_failures.push_back(now);
                    entry.failures = entry.recent_failures.len() as u8;
                } else {
                    entry.failures = entry.failures.saturating_add(1);
                }
                let first = entry.recent_failures[0];
                (entry.failures, first, entry.failures == FAILURES)
            }
            Outcome::Answered => {
                entry.failures = 0;
                entry.recent_failures.clear();
                return None;
            }
            Outcome::Confirmed => {
                entry.last_confirmed = Some(now);
                let attempts = std::mem::take(&mut entry.failures);
                let first = entry.recent_failures.front().copied().unwrap_or(now);
                entry.recent_failures.clear();
                (attempts, first, attempts >= FAILURES)
            }
        };
        let confirmed = matches!(outcome, Outcome::Confirmed);
        emit.then(|| Notice {
            activity,
            key,
            attempts,
            elapsed_ms: now.saturating_duration_since(first_failure).as_millis(),
            last_confirmed_progress_ms_ago: entry
                .last_confirmed
                .map(|at| now.saturating_duration_since(at).as_millis()),
            meaningful_progress: confirmed,
            repeated_failure: !confirmed,
            recommended_action: if confirmed {
                "none"
            } else {
                "defer_and_reassess"
            },
        })
    }
}

impl LaneEngine {
    pub(super) fn watch_progress(
        &mut self,
        activity: Activity,
        key: impl Into<ProgressKey>,
        outcome: Outcome,
    ) {
        self.observe_progress(activity, key, outcome);
    }

    pub(super) fn observe_progress(
        &mut self,
        activity: Activity,
        key: impl Into<ProgressKey>,
        outcome: Outcome,
    ) -> Option<Recovery> {
        // Facing remains diagnostic-only. Recovery cannot depend on
        // the observer being enabled or a log write succeeding.
        if self.diagnostics.is_none() && matches!(activity, Activity::Facing) {
            return None;
        }
        let notice = self
            .progress_watchdog
            .note(activity, key.into(), outcome, Instant::now())?;
        let recovery = notice.recovery();
        if self.diagnostics.is_some() {
            self.diagnostic(
                DiagnosticStream::Transition,
                "progress_watchdog",
                notice.fields(),
            );
        }
        recovery
    }

    pub(super) fn watch_route_progress(
        &mut self,
        movement: &PendingMovement,
        outcome: Outcome,
    ) -> Option<Recovery> {
        let destination = movement.destination;
        let p = destination.point;
        if !p.is_finite() {
            return None;
        }
        let purpose = match movement.purpose {
            MovementPurpose::SearchArea => "search_area",
            MovementPurpose::BattlegroundEscort(_) => "escort",
            MovementPurpose::GroupFollow(_) => "group_follow",
            MovementPurpose::EmptyQuestHub => "empty_quest_hub",
            MovementPurpose::EmptyQuestField(_) => "empty_quest_field",
            MovementPurpose::LocalExploration => "exploration",
            MovementPurpose::FrostmaneExploration => "frostmane",
            MovementPurpose::ApproachGroundedTarget => "approach",
            MovementPurpose::SurvivalApproach => "survival_approach",
            MovementPurpose::TacticalReposition => "tactical_reposition",
            MovementPurpose::Escape => "escape",
            MovementPurpose::CorpseRun => "corpse_run",
            MovementPurpose::RepairVendor => "repair",
            MovementPurpose::RepairFundingVendor => "repair_funding_vendor",
            MovementPurpose::GearVendor(_) => "gear_vendor",
            MovementPurpose::BagVendor(_) => "bag_vendor",
            MovementPurpose::ClassTrainer => "class_trainer",
            MovementPurpose::ClassTrainingVendor => "class_training_vendor",
            MovementPurpose::ProfessionTrainer => "profession_trainer",
            MovementPurpose::Banker => "banker",
            MovementPurpose::Mailbox => "mailbox",
        };
        let cell = [p.x, p.y, p.z].map(|value| value.round() as i32);
        // Only an exact same-position, same-target, system-owned approach
        // can use the observational streak as fallback recovery evidence.
        let scope = (movement.resume_origin == PlanOrigin::SystemPolicy
            && movement.purpose == MovementPurpose::ApproachGroundedTarget
            && movement.runtime.epoch == self.state.movement_epoch)
            .then(|| {
                let origin = self.active_mover_position()?;
                if origin.map != destination.map || !origin.point.is_finite() {
                    return None;
                }
                let target = crate::action::spatial::profile(movement.resume.as_ref()?)?.target;
                let bits = |p: Vec3| [p.x, p.y, p.z].map(f32::to_bits);
                Some(RouteRecoveryScope {
                    origin: bits(origin.point),
                    goal: bits(p),
                    target,
                    quest: movement.exact_turn_in_giver().map(|(quest, _)| quest),
                    epoch: movement.runtime.epoch,
                })
            })
            .flatten();
        self.observe_progress(
            Activity::Movement,
            ProgressKey::Route {
                map: destination.map,
                cell,
                purpose,
                scope,
            },
            outcome,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_attempts_never_count_as_progress_and_confirmation_rearms() {
        let mut watch = ProgressWatchdog::default();
        let now = Instant::now();
        let key = EntityId(9).into();
        let mut note = |outcome, seconds| {
            watch.note(
                Activity::Loot,
                key,
                outcome,
                now + Duration::from_secs(seconds),
            )
        };
        assert!(note(Outcome::Unconfirmed, 1).is_none());
        assert!(note(Outcome::Unconfirmed, 2).is_none());
        let warning = note(Outcome::Unconfirmed, 3).unwrap();
        assert_eq!(warning.attempts, 3);
        assert_eq!(warning.elapsed_ms, 2000);
        assert!(warning.repeated_failure && !warning.meaningful_progress);
        assert_eq!(warning.last_confirmed_progress_ms_ago, None);
        assert!(note(Outcome::Unconfirmed, 4).is_none());
        assert!(note(Outcome::Confirmed, 5).unwrap().meaningful_progress);
        assert!(note(Outcome::Unconfirmed, 6).is_none());
        assert!(note(Outcome::Unconfirmed, 7).is_none());
        assert_eq!(
            note(Outcome::Unconfirmed, 8)
                .unwrap()
                .last_confirmed_progress_ms_ago,
            Some(3000)
        );
    }

    #[test]
    fn activity_keys_are_isolated_and_old_observations_expire() {
        let mut watch = ProgressWatchdog::default();
        let now = Instant::now();
        for id in 1..=CAPACITY as u64 + 6 {
            assert!(
                watch
                    .note(
                        Activity::Loot,
                        EntityId(id).into(),
                        Outcome::Unconfirmed,
                        now
                    )
                    .is_none()
            );
        }
        assert_eq!(watch.0.len(), CAPACITY);
        assert!(
            watch
                .note(
                    Activity::Facing,
                    EntityId(CAPACITY as u64).into(),
                    Outcome::Unconfirmed,
                    now
                )
                .is_none()
        );
        assert!(
            watch
                .note(
                    Activity::Loot,
                    EntityId(CAPACITY as u64).into(),
                    Outcome::Unconfirmed,
                    now + Duration::from_secs(1000)
                )
                .is_none()
        );
        assert_eq!(watch.0.len(), 1);
    }

    #[test]
    fn three_failures_must_fit_in_one_rolling_observation_window() {
        let mut watch = ProgressWatchdog::default();
        let now = Instant::now();
        let mut note = |seconds| {
            watch.note(
                Activity::QuestInteraction,
                EntityId(9).into(),
                Outcome::Unconfirmed,
                now + Duration::from_secs(seconds),
            )
        };
        assert!(note(0).is_none());
        assert!(note(60).is_none());
        assert!(note(120).is_none());
        let notice = note(121).unwrap();
        assert_eq!(
            notice.recovery(),
            Some(Recovery::DeferGiver { attempts: 3 })
        );
        assert_eq!(notice.elapsed_ms, 61_000);
        assert!(note(122).is_none());
        assert!(note(242).is_none());
    }
}
