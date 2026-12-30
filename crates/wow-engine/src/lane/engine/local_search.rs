use super::*;
use serde_json::{Value, json};
use wow_policy::{combat::survival::ring, risk::routing::route_avoids_threats};

const MAX_SWEEPS: usize = 64;
const DIRECTIONS: usize = 8;
pub(super) const RADIUS: f32 = 25.0;
pub(super) const OUTER_RADIUS: f32 = 50.0;
pub(super) const ARRIVAL: f32 = 3.0;
const THREAT_CLEARANCE: f32 = 18.0;
const MAX_LIVE_PREEMPT_DISTANCE: f32 = 25.0;

#[derive(Debug)]
pub(super) struct LocalSweep {
    // Picked once from a trusted hint that the active mover actually reached.
    pub(super) origin: WorldPosition,
    progress: u32,
    wide: bool,
    attempted: u16,
    selected: Option<(usize, Vec3)>,
    visited: Vec<Vec3>,
    rejected: Vec<(Vec3, &'static str)>,
    status: &'static str,
}

impl LocalSweep {
    fn new(origin: WorldPosition, progress: u32) -> Self {
        Self {
            origin,
            progress,
            wide: false,
            attempted: 0,
            selected: None,
            visited: Vec::new(),
            rejected: Vec::new(),
            status: "ready",
        }
    }

    fn candidates(&self) -> impl Iterator<Item = (usize, Vec3)> + '_ {
        let count = if self.wide { 2 } else { 1 };
        [RADIUS, OUTER_RADIUS]
            .into_iter()
            .take(count)
            .flat_map(|radius| ring(self.origin.point, radius).step_by(2))
            .take(count * DIRECTIONS)
            .enumerate()
            .filter(|(index, _)| self.attempted & (1u16 << index) == 0)
    }

    fn select(&mut self) -> Option<Vec3> {
        let next = self.candidates().next();
        self.selected = next;
        self.status = if next.is_some() {
            "exploring"
        } else {
            "exhausted"
        };
        next.map(|(_, point)| point)
    }

    fn finish(&mut self, destination: Vec3, rejected: Option<&'static str>) {
        let Some((index, point)) = self.selected.take() else {
            return;
        };
        self.attempted |= 1 << index;
        if let Some(reason) = rejected {
            self.rejected.push((point, reason));
            self.status = "candidate_rejected";
        } else {
            self.visited.push(destination);
            self.status = "candidate_visited";
        }
    }

    fn snapshot(&self, key: SearchKey) -> Value {
        json!({
            "objective": search_objective(key),
            "origin": self.origin,
            "strategy": "bounded_local_exploration",
            "radius_yards": self.selected.map_or(if self.wide { OUTER_RADIUS } else { RADIUS }, |(index, _)| {
                if index < DIRECTIONS { RADIUS } else { OUTER_RADIUS }
            }),
            "visited_locations": self.visited,
            "remaining_candidates": self.candidates().map(|(_, point)| point).collect::<Vec<_>>(),
            "rejected_destinations": self.rejected.iter().map(|(point, reason)| json!({
                "point":point,"reason":reason,
            })).collect::<Vec<_>>(),
            "danger_assessment": {"hostile_clearance_yards":THREAT_CLEARANCE,"check":"planned_segments_and_current_step"},
            "last_confirmed_progress": self.progress,
            "exhausted":self.status == "exhausted",
            "resume_on":["authoritative_objective_progress","new_usable_objective_evidence","mission_replacement"],
            "status": self.status,
            "next_action": self.selected.map(|(_, point)| json!({"kind":"explore","point":point})),
        })
    }
}

fn search_objective((quest, slot, item): SearchKey) -> Value {
    if slot == usize::MAX && item == 0 {
        json!({"resource_entry":quest})
    } else if slot == usize::MAX {
        json!({"quest":quest,"item":item})
    } else {
        json!({"quest":quest,"slot":slot})
    }
}

fn diagnostic_waypoint((map, x, y, z): SearchWaypoint) -> WorldPosition {
    WorldPosition {
        map,
        point: Vec3::new(f32::from_bits(x), f32::from_bits(y), f32::from_bits(z)),
        orientation: 0.,
    }
}

pub(super) fn movement_key(movement: &PendingMovement) -> Option<SearchKey> {
    if movement.purpose != MovementPurpose::LocalExploration {
        return None;
    }
    resource_search_key(&movement.work.key).or_else(|| quest_search_key(&movement.work.key))
}

pub(super) fn within_area(origin: Vec3, points: &[Vec3]) -> bool {
    !points.is_empty()
        && points
            .iter()
            .all(|p| p.is_finite() && origin.distance(*p) <= OUTER_RADIUS + 1.0)
}

impl LaneEngine {
    pub(super) fn reset_local_searches(&mut self) {
        self.local_search.clear();
        self.exhausted_local_search.clear();
        self.local_search_focus = None;
    }

    pub(super) fn clear_local_quest_search(&mut self, quest: u32) {
        let is_quest =
            |&(id, slot, item): &SearchKey| id == quest && (slot != usize::MAX || item != 0);
        self.local_search.retain(|key, _| !is_quest(key));
        self.exhausted_local_search.retain(|key, _| !is_quest(key));
        if self.local_search_focus.is_some_and(|key| is_quest(&key)) {
            self.local_search_focus = None;
        }
    }

    pub(super) fn search_diagnostics(&self) -> Value {
        let trusted = self.pending_movement.as_ref().and_then(|movement| {
            if movement.purpose != MovementPurpose::SearchArea {
                return None;
            }
            let key = resource_search_key(&movement.work.key)
                .or_else(|| quest_search_key(&movement.work.key))?;
            Some((key, movement))
        });
        let Some(key) = trusted.map(|(key, _)| key).or(self.local_search_focus) else {
            return Value::Null;
        };
        let sweep = self.local_search.get(&key);
        let mut result = match (trusted, sweep) {
            (Some((_, movement)), _) => {
                let (quest, slot, item) = key;
                let progress = if item != 0 {
                    Some(self.quest_item_count(item))
                } else if slot != usize::MAX {
                    self.state
                        .authoritative
                        .quests
                        .active
                        .get(&quest)
                        .and_then(|active| active.objectives.get(slot))
                        .copied()
                } else {
                    None
                };
                let visited = self
                    .quest_search_visited
                    .get(&key)
                    .into_iter()
                    .flatten()
                    .take(16)
                    .map(|&point| diagnostic_waypoint(point))
                    .collect::<Vec<_>>();
                json!({
                    "objective":search_objective(key),"strategy":"trusted_hint",
                    "origin":sweep.map(|sweep| sweep.origin),
                    "radius_yards":null,"visited_locations":visited,
                    "remaining_candidates":movement.alternate_destinations.iter().take(16).collect::<Vec<_>>(),
                    "last_confirmed_progress":progress,"exhausted":false,
                    "status":"approaching_trusted_hint",
                    "next_action":{"kind":"approach_trusted_hint","destination":movement.destination},
                })
            }
            (_, Some(sweep)) => sweep.snapshot(key),
            _ => return Value::Null,
        };
        result["retained_route_failures"] = json!(
            self.quest_waypoint_retry_after
                .iter()
                .filter(|((other, _), _)| *other == key)
                .take(5)
                .map(|(&(_, point), failure)| json!({
                    "waypoint":diagnostic_waypoint(point),
                    "reason":failure.geometry.map(|geometry| geometry.reason),
                    "strikes":failure.geometry.map(|geometry| geometry.strikes)
                }))
                .collect::<Vec<_>>()
        );
        result
    }

    pub(super) fn search_blockers(search: &Value) -> Value {
        match search.get("status").and_then(Value::as_str) {
            Some("exhausted") => {
                json!([{"code":"local_search_exhausted","objective":search["objective"],"resume_on":search["resume_on"]}])
            }
            Some("navigation_unavailable") => {
                json!([{"code":"local_search_navigation_unavailable","objective":search["objective"]}])
            }
            Some("candidate_rejected") => {
                json!([{"code":"local_search_candidate_rejected","objective":search["objective"],"last_rejection":search["rejected_destinations"].as_array().and_then(|items| items.last())}])
            }
            _ => json!([]),
        }
    }

    fn emit_search_transition(&self) {
        self.diagnostic(
            DiagnosticStream::Transition,
            "bounded_search_changed",
            self.search_diagnostics(),
        );
    }

    pub(super) fn refresh_item_search_progress(&mut self, key: SearchKey, current: u32) {
        if self
            .local_search
            .get(&key)
            .or_else(|| self.exhausted_local_search.get(&key))
            .is_some_and(|sweep| sweep.progress != current)
        {
            self.local_search.remove(&key);
            self.exhausted_local_search.remove(&key);
            self.quest_search_visited.remove(&key);
            self.search_retry_after.remove(&key);
            self.quest_waypoint_retry_after
                .retain(|(other, _), _| *other != key);
        }
    }

    pub(super) fn remember_search_anchor(
        &mut self,
        key: SearchKey,
        reached: Option<WorldPosition>,
        hints: &[Vec3],
        progress: u32,
    ) {
        let player = self.active_mover_position();
        let reached = reached.filter(|p| {
            p.point.is_finite()
                && player.is_some_and(|mover| {
                    mover.map == p.map && (mover.point.z - p.point.z).abs() <= 3.0
                })
        });
        let wider_evidence = |origin: WorldPosition| {
            hints.iter().any(|p| {
                (ARRIVAL..=OUTER_RADIUS).contains(&p.distance(origin.point))
                    && (p.z - origin.point.z).abs() <= 6.0
            })
        };
        if !self.local_search.contains_key(&key) {
            let can_resume = self
                .exhausted_local_search
                .get(&key)
                .is_some_and(|sweep| !sweep.wide && wider_evidence(sweep.origin));
            if (can_resume
                || (reached.is_some() && !self.exhausted_local_search.contains_key(&key)))
                && self.make_room_for_local_search()
            {
                let sweep = self
                    .exhausted_local_search
                    .remove(&key)
                    .or_else(|| reached.map(|origin| LocalSweep::new(origin, progress)));
                if let Some(sweep) = sweep {
                    self.local_search.insert(key, sweep);
                }
            }
        }
        if let Some(sweep) = self.local_search.get_mut(&key) {
            let previous = sweep.wide;
            sweep.wide |= wider_evidence(sweep.origin);
            self.local_search_focus = Some(key);
            if previous != sweep.wide && sweep.status == "exhausted" {
                sweep.status = "ready";
            }
        }
    }

    fn make_room_for_local_search(&mut self) -> bool {
        if self.local_search.len() < MAX_SWEEPS {
            return true;
        }
        let candidate = self
            .local_search
            .iter()
            .find_map(|(&key, sweep)| (sweep.status == "exhausted").then_some(key));
        let Some(candidate) = candidate else {
            return false;
        };
        if let Some(mut sweep) = self.local_search.remove(&candidate) {
            sweep.visited = Vec::new();
            sweep.rejected = Vec::new();
            self.exhausted_local_search.insert(candidate, sweep);
        }
        true
    }

    pub(super) fn try_local_exploration(&mut self, key: SearchKey, work: QuestWorkRuntime) -> bool {
        let Some(player) = self.active_mover_position() else {
            return false;
        };
        let Some(sweep) = self.local_search.get_mut(&key) else {
            return false;
        };
        self.local_search_focus = Some(key);
        if player.map != sweep.origin.map
            || !within_area(sweep.origin.point, &[player.point])
            || self.state.authoritative.control.mover.is_some()
        {
            return false;
        }
        if self
            .movement_controller
            .as_ref()
            .is_none_or(|c| !c.has_navigation_data())
        {
            if sweep.status != "navigation_unavailable" {
                sweep.status = "navigation_unavailable";
                self.emit_search_transition();
            }
            return false;
        }
        let previous = sweep.status;
        let Some(point) = sweep.select() else {
            if previous != sweep.status {
                self.emit_search_transition();
            }
            return false;
        };
        let destination = WorldPosition {
            point,
            orientation: 0.0,
            ..sweep.origin
        };
        if let Some(controller) = &self.movement_controller {
            controller.clear_route();
        }
        self.queue_world_movement(
            destination,
            ARRIVAL,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::LocalExploration,
        );
        self.emit_search_transition();
        true
    }

    pub(super) fn complete_local_candidate(
        &mut self,
        movement: &PendingMovement,
        rejection: Option<&'static str>,
    ) {
        if let Some(key) = movement_key(movement)
            && let Some(sweep) = self.local_search.get_mut(&key)
        {
            sweep.finish(movement.destination.point, rejection);
            self.search_retry_after.remove(&key);
            self.emit_search_transition();
        }
    }

    pub(super) fn local_origin(&self, movement: &PendingMovement) -> Option<WorldPosition> {
        movement_key(movement)
            .and_then(|key| self.local_search.get(&key))
            .map(|sweep| sweep.origin)
    }

    pub(super) fn local_exploration_route_rejection(
        &self,
        origin: WorldPosition,
        mover: WorldPosition,
        points: &[Vec3],
    ) -> Option<&'static str> {
        if origin.map != mover.map || !within_area(origin.point, points) {
            return Some("outside_objective_area");
        }
        let danger = self
            .state
            .authoritative
            .entities
            .0
            .values()
            .filter(|e| {
                e.kind == wow_state::entities::EntityKind::Unit && e.hostile && !e.is_dead()
            })
            .filter_map(|e| {
                e.position
                    .filter(|p| p.map == mover.map && p.point.is_finite())
                    .map(|p| p.point)
            })
            .collect::<Vec<_>>();
        if !route_avoids_threats(mover.point, points, &danger, THREAT_CLEARANCE, 0.25) {
            return Some("observed_hostile_route_exposure");
        }
        None
    }

    pub(super) fn interrupt_local_exploration(
        &mut self,
        movement: &PendingMovement,
        player: WorldPosition,
    ) -> Option<&'static str> {
        let key = movement_key(movement)?;
        let Some(sweep) = self.local_search.get(&key) else {
            return Some("objective_evidence_changed");
        };
        let compatible = |target: EntityId| {
            self.state
                .authoritative
                .entities
                .0
                .get(&target)
                .and_then(|e| e.position)
                .is_some_and(|p| {
                    p.map == player.map
                        && (p.point.z - player.point.z).abs() <= 3.0
                        && p.point.distance(player.point) <= MAX_LIVE_PREEMPT_DISTANCE
                        && !self.los_blocked.contains(&target)
                })
        };
        let (quest, slot, item) = key;
        let reason = if slot == usize::MAX && item == 0 {
            self.state
                .authoritative
                .entities
                .0
                .values()
                .any(|e| {
                    e.entry == quest
                        && e.interactable
                        && e.kind == wow_state::entities::EntityKind::GameObject
                        && compatible(e.id)
                })
                .then_some("live_resource_observed")
        } else {
            if item != 0 && self.quest_item_count(item) != sweep.progress {
                self.refresh_item_search_progress(key, self.quest_item_count(item));
                return Some("objective_progress_changed");
            }
            let snapshot = Snapshot::from_state(&self.state.authoritative);
            let excluded = self.quest_objective_exclusions(quest, Instant::now());
            let target = match resolve_with_exclusions(&snapshot, quest, &excluded) {
                ObjectiveResolution::GroundedCreature { target, .. }
                | ObjectiveResolution::GroundedGameObject { target, .. }
                | ObjectiveResolution::GroundedControlledSpell { target, .. }
                | ObjectiveResolution::GroundedQuestSpell { target, .. }
                | ObjectiveResolution::GroundedScriptedItemUse { target, .. }
                | ObjectiveResolution::GroundedQuestTool { target, .. }
                | ObjectiveResolution::GroundedItemCreature { target, .. }
                | ObjectiveResolution::GroundedItemGameObject { target, .. } => Some(target),
                _ => None,
            };
            target
                .filter(|&id| compatible(id))
                .map(|_| "live_objective_observed")
        };
        if let Some(reason) = reason {
            self.search_retry_after.remove(&key);
            if let Some(sweep) = self.local_search.get_mut(&key) {
                sweep.selected = None;
                sweep.status = reason;
                self.emit_search_transition();
            }
            return Some(reason);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> WorldPosition {
        WorldPosition {
            map: 1,
            point: Vec3::new(100.0, 25.0, 10.0),
            orientation: 0.0,
        }
    }

    #[test]
    fn local_search_rings_never_repeat_and_keep_the_origin_after_failures() {
        let anchor = origin();
        let mut sweep = LocalSweep::new(anchor, 0);
        let mut seen = BTreeSet::new();
        for index in 0..8 {
            let point = sweep.select().expect("one candidate per direction");
            assert!((point.distance(anchor.point) - RADIUS).abs() < 0.001);
            assert!(seen.insert(search_point_key(point)));
            sweep.finish(point, (index % 2 == 0).then_some("no_route"));
        }
        assert!(sweep.select().is_none());
        assert_eq!(sweep.status, "exhausted");
        assert_eq!(sweep.origin, anchor);
        sweep.wide = true; // a second trusted hint supports a wider search
        for _ in 0..8 {
            let point = sweep.select().unwrap();
            assert!((point.distance(anchor.point) - OUTER_RADIUS).abs() < 0.001);
            assert!(seen.insert(search_point_key(point)));
            sweep.finish(point, None);
        }
        assert!(sweep.select().is_none());
        assert_eq!(sweep.visited.len(), 12);
        assert_eq!(sweep.rejected.len(), 4);
        assert_eq!(sweep.origin, anchor);
    }

    #[test]
    fn local_exploration_requires_finite_route_points_inside_the_objective_area() {
        assert!(within_area(origin().point, &[Vec3::new(101., 26., 10.)]));
        assert!(!within_area(origin().point, &[Vec3::new(151.1, 25., 10.)]));
        assert!(!within_area(origin().point, &[]));
        assert!(!within_area(
            origin().point,
            &[Vec3::new(100., 25., f32::NAN)]
        ));
    }
}

#[cfg(test)]
mod audit_round2 {
    use super::*;

    #[test]
    fn audit_exhausted_searches_do_not_block_new_valid_anchor() {
        let (mut engine, _output, origin, _) = super::super::tests::local_search_fixture();
        for entry in 1..=64 {
            let key = (entry, usize::MAX, 0);
            engine.remember_search_anchor(key, Some(origin), &[], 0);
            let sweep = engine.local_search.get_mut(&key).expect("valid anchor");
            while let Some(point) = sweep.select() {
                sweep.finish(point, None);
            }
            assert_eq!(sweep.status, "exhausted");
        }
        let new_key = (65, usize::MAX, 0);
        engine.remember_search_anchor(new_key, Some(origin), &[], 0);
        assert!(
            engine.local_search.contains_key(&new_key),
            "64 exhausted searches prevent admission of a fresh valid anchor"
        );
        let evicted = (1, usize::MAX, 0);
        assert!(engine.exhausted_local_search.contains_key(&evicted));
        engine.remember_search_anchor(evicted, Some(origin), &[], 0);
        assert!(!engine.local_search.contains_key(&evicted));
        assert_eq!(engine.local_search.len(), MAX_SWEEPS);
    }
}
