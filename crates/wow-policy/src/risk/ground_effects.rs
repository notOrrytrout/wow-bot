//! Shared advisory hazard evidence for ordinary ground routes and escapes.
//! Dynamic object packets supply an envelope, not positivity or collision
//! proof. A confirmed harmful spell and observed hostile caster are both
//! required before an area can interrupt movement.
mod exposure;
use super::routing::segment_distance;
pub use exposure::Exposure;
use serde::Deserialize;
use std::sync::OnceLock;
use wow_domain::{EntityId, Vec3, WorldPosition};
use wow_state::{
    AuthoritativeState, Snapshot,
    entities::FactionReaction,
    ground_effects::{GroundEffectObservation, MAX_GROUND_EFFECT_RADIUS_YARDS},
};

/// Decision freshness for a dynamic observation, not the lifetime of a spell.
pub const GROUND_EFFECT_MAX_AGE_MS: u64 = 30_000;
const SAME_FLOOR_YARDS: f32 = 3.0;
const OUTWARD_TOLERANCE_YARDS: f32 = 0.01;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroundEffectRisk {
    ClearOfObserved,
    Intersects,
    Unknown,
}

impl GroundEffectRisk {
    fn merge(self, other: Self) -> Self {
        if self == Self::Intersects || other == Self::Intersects {
            Self::Intersects
        } else if self == Self::Unknown || other == Self::Unknown {
            Self::Unknown
        } else {
            Self::ClearOfObserved
        }
    }
}

/// Identity retained by an escape episode, even when that same visible
/// object later has only uncertain hostility or freshness evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroundEffectSource {
    pub id: EntityId,
    pub caster: EntityId,
    pub spell_id: u32,
    pub map: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HostileGroundEffect {
    pub id: EntityId,
    pub caster: EntityId,
    pub spell_id: u32,
    pub center: WorldPosition,
    pub radius_yards: f32,
}

#[derive(Clone, Debug, Default)]
pub struct GroundEffects {
    budget: exposure::Budget,
    pub areas: Vec<HostileGroundEffect>,
    uncertain: Vec<PotentialGroundEffect>,
}

#[derive(Clone, Copy, Debug)]
struct PotentialGroundEffect {
    needs_fresh_observation: bool,
    source: GroundEffectSource,
    center: WorldPosition,
    radius_yards: Option<f32>,
}

#[derive(Deserialize, Default)]
struct GroundEffectSpellCatalog {
    schema_version: u32,
    harmful_spell_ids: Vec<u32>,
    ally_only_spell_ids: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpellDisposition {
    Harmful,
    AllyOnly,
    Unknown,
}

fn spell_disposition(spell_id: u32) -> SpellDisposition {
    static CATALOG: OnceLock<GroundEffectSpellCatalog> = OnceLock::new();
    let catalog = CATALOG.get_or_init(|| {
        serde_json::from_str::<GroundEffectSpellCatalog>(include_str!(
            "../../data/ground-effect-spells.json"
        ))
        .ok()
        .filter(|catalog| {
            catalog.schema_version == 1
                && catalog
                    .harmful_spell_ids
                    .windows(2)
                    .all(|pair| pair[0] < pair[1])
                && catalog
                    .ally_only_spell_ids
                    .windows(2)
                    .all(|pair| pair[0] < pair[1])
        })
        .unwrap_or_default()
    });
    let harmful = catalog.harmful_spell_ids.binary_search(&spell_id).is_ok();
    let ally_only = catalog.ally_only_spell_ids.binary_search(&spell_id).is_ok();
    match (harmful, ally_only) {
        (true, false) => SpellDisposition::Harmful,
        (false, true) => SpellDisposition::AllyOnly,
        _ => SpellDisposition::Unknown,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CasterDisposition {
    Hostile,
    Friendly,
    Unknown,
}

fn caster_disposition(state: &AuthoritativeState, caster: EntityId) -> CasterDisposition {
    if state.session.character_guid == Some(caster.0) {
        return CasterDisposition::Friendly;
    }
    let Some(entity) = state.entities.0.get(&caster) else {
        return CasterDisposition::Unknown;
    };
    match (entity.faction_reaction, entity.hostile) {
        (FactionReaction::Friendly, false) => CasterDisposition::Friendly,
        (FactionReaction::Friendly, true) => CasterDisposition::Unknown,
        (FactionReaction::Hostile, _) | (_, true) => CasterDisposition::Hostile,
        _ => CasterDisposition::Unknown,
    }
}

/// Capture only the currently visible server dynamic-object store. No list
/// lookup grants permission to invent a radius, cast duration, or hostile
/// disposition. An uncertain object retains only its observed envelope.
pub fn observed_hostile_ground_effects(snapshot: &Snapshot, now_ms: u64) -> GroundEffects {
    observed_hostile_ground_effects_from_state(&snapshot.state, now_ms)
}

/// Borrowed-state form for movement ticks that do not otherwise need a full
/// snapshot clone.
pub fn observed_hostile_ground_effects_from_state(
    state: &AuthoritativeState,
    now_ms: u64,
) -> GroundEffects {
    let mut result = GroundEffects::default();
    if !state.session.in_world {
        return result;
    }
    result.budget = exposure::Budget::capture(state, now_ms);
    for (id, entity) in &state.entities.0 {
        let Some(effect) = entity.ground_effect.as_deref() else {
            continue;
        };
        let caster = caster_disposition(state, effect.caster);
        let spell = spell_disposition(effect.spell_id);
        if caster == CasterDisposition::Friendly || spell == SpellDisposition::AllyOnly {
            continue;
        }
        let classified_harmful = id.0 != 0
            && effect.is_valid()
            && caster == CasterDisposition::Hostile
            && spell == SpellDisposition::Harmful;
        if classified_harmful && effect_is_current(effect, now_ms) {
            let area = HostileGroundEffect {
                id: *id,
                caster: effect.caster,
                spell_id: effect.spell_id,
                center: effect.position,
                radius_yards: effect.radius_yards,
            };
            result.budget.record(area.source(), effect.damage);
            result.areas.push(area);
        } else {
            result.uncertain.push(PotentialGroundEffect {
                needs_fresh_observation: classified_harmful,
                source: GroundEffectSource {
                    id: *id,
                    caster: effect.caster,
                    spell_id: effect.spell_id,
                    map: effect.position.map,
                },
                center: effect.position,
                radius_yards: valid_radius(effect.radius_yards).then_some(effect.radius_yards),
            });
        }
    }
    result
}

fn effect_is_current(effect: &GroundEffectObservation, now_ms: u64) -> bool {
    // Old or future evidence is unknown, not absence of the retained source.
    now_ms.checked_sub(effect.observed_at_ms).is_some_and(|age| age <= GROUND_EFFECT_MAX_AGE_MS)
        // A contradictory still-visible object at its explicit expiry is
        // uncertainty, not actionable positive evidence.
        && effect.expires_at_ms.is_none_or(|expiry| now_ms < expiry)
}

fn valid_radius(radius: f32) -> bool {
    radius.is_finite() && radius > 0. && radius <= MAX_GROUND_EFFECT_RADIUS_YARDS
}

impl GroundEffects {
    /// Risk at this exact observed world position. ClearOfObserved never
    /// claims the world is hazard-free; it means no examined envelope overlaps.
    pub fn position_risk(&self, position: WorldPosition) -> GroundEffectRisk {
        self.segment_risk(position, position.point)
    }

    /// True when a classified hostile envelope at this position requires a
    /// fresh observation. This is not proof of active damage.
    pub fn needs_fresh_observation_at(&self, position: WorldPosition) -> bool {
        self.needs_fresh_observation_on(position, &[position.point])
    }

    fn needs_fresh_observation_on(&self, start: WorldPosition, points: &[Vec3]) -> bool {
        self.uncertain
            .iter()
            .filter(|area| area.needs_fresh_observation)
            .any(|area| {
                segments(start, points).any(|(from, to)| {
                    area.segment_risk(from, to) != GroundEffectRisk::ClearOfObserved
                })
            })
    }

    /// Exact sources of confirmed exposure at this position. This shares the
    /// same map, floor and radius predicate as movement risk; uncertainty
    /// cannot establish a new confirmed hazard source.
    pub fn confirmed_exposures(
        &self,
        position: WorldPosition,
    ) -> impl Iterator<Item = &HostileGroundEffect> + '_ {
        self.areas.iter().filter(move |area| {
            area.segment_risk(position, position.point) == GroundEffectRisk::Intersects
        })
    }

    /// Source identity without a position query. Useful when the current
    /// player pose is missing but source removal is still observable.
    pub fn contains_source(&self, source: GroundEffectSource) -> bool {
        self.areas.iter().any(|area| area.source() == source)
            || self.uncertain.iter().any(|area| area.source == source)
    }

    /// Check a previously confirmed source only. Removal, replacement, or
    /// unrelated uncertain effects must not extend that source's episode.
    pub fn source_position_risk(
        &self,
        source: GroundEffectSource,
        position: WorldPosition,
    ) -> GroundEffectRisk {
        // Source identity is tested before geometry: a missing player
        // position cannot keep an already removed object alive.
        if !position.point.is_finite() {
            return if self.contains_source(source) {
                GroundEffectRisk::Unknown
            } else {
                GroundEffectRisk::ClearOfObserved
            };
        }
        let mut risk = GroundEffectRisk::ClearOfObserved;
        for area in self.areas.iter().filter(|area| area.source() == source) {
            risk = risk.merge(area.segment_risk(position, position.point));
        }
        for area in self.uncertain.iter().filter(|area| area.source == source) {
            risk = risk.merge(area.segment_risk(position, position.point));
        }

        risk
    }

    /// Evaluate each actual closed 3D route segment, rather than just its
    /// endpoints. A large radius on a different map/floor is not a confirmed
    /// hazard. Malformed coordinates remain unknown.
    pub fn route_risk(&self, start: WorldPosition, points: &[Vec3]) -> GroundEffectRisk {
        if !start.point.is_finite() || points.iter().any(|point| !point.is_finite()) {
            return GroundEffectRisk::Unknown;
        }
        let mut from = start;
        let mut risk = self.position_risk(start);
        for &to in points {
            risk = risk.merge(self.segment_risk(from, to));
            from.point = to;
        }
        risk
    }

    fn segment_risk(&self, from: WorldPosition, to: Vec3) -> GroundEffectRisk {
        if !from.point.is_finite() || !to.is_finite() {
            return GroundEffectRisk::Unknown;
        }
        let mut result = GroundEffectRisk::ClearOfObserved;
        for area in &self.areas {
            result = result.merge(area.segment_risk(from, to));
        }
        for area in &self.uncertain {
            result = result.merge(area.segment_risk(from, to));
        }
        result
    }

    /// Ordinary movement rejects known hostile-area intersection. Unknown
    /// alone neither establishes harm nor authorizes otherwise unsafe travel;
    /// callers must still run all existing grounded navigation checks.
    /// Existing threat escape may use an outward route through the starting
    /// hazard only, not use escape as permission to enter another hazard.
    pub fn allows_ground_route(
        &self,
        start: WorldPosition,
        points: &[Vec3],
        escaping: bool,
    ) -> bool {
        if !valid_route(start, points) || self.needs_fresh_observation_on(start, points) {
            return false;
        }
        if escaping && self.position_risk(start) == GroundEffectRisk::Intersects {
            self.route_exits_danger(start, points)
        } else {
            self.route_risk(start, points) != GroundEffectRisk::Intersects
        }
    }

    /// Validate an incremental step toward an already authorized escape.
    /// It need not exit a large area in one movement tick, but must make
    /// outward progress inside each starting hazard without entering another.
    pub fn allows_ground_step(&self, start: WorldPosition, next: Vec3, escaping: bool) -> bool {
        if !valid_route(start, &[next]) || self.needs_fresh_observation_on(start, &[next]) {
            return false;
        }
        if escaping && self.position_risk(start) == GroundEffectRisk::Intersects {
            self.escape_path_safe(start, &[next], false)
        } else {
            self.route_risk(start, &[next]) != GroundEffectRisk::Intersects
        }
    }

    /// A previously occupied unknown field still permits a verified outward
    /// retreat. New exposure always requires complete damage evidence.
    pub fn environmental_exit(&self, start: WorldPosition, points: &[Vec3]) -> bool {
        if self.route_exits_danger(start, points) {
            return self.exposure(start, points).is_none()
                || self.survivable(start, points).is_some();
        }
        self.position_risk(start) == GroundEffectRisk::Intersects
            && self
                .confirmed_exposures(start)
                .all(|area| area.escape_path_safe(start, points, true))
            && self.safest_checked_exit(start, [points]).is_some()
    }

    pub fn environmental_step(&self, start: WorldPosition, next: Vec3) -> bool {
        if self.allows_ground_step(start, next, true) {
            return self.exposure(start, &[next]).is_none()
                || self.survivable(start, &[next]).is_some();
        }
        self.position_risk(start) == GroundEffectRisk::Intersects
            && self
                .confirmed_exposures(start)
                .all(|area| area.escape_path_safe(start, &[next], false))
            && self.survivable(start, &[next]).is_some()
    }

    /// A full escape candidate must start in a positively observed area,
    /// leave every such area without a re-entry, and finish clear of observed
    /// uncertainty. An ordinary retreat that starts outside uses the separate
    /// allows_ground_route method above.
    pub fn route_exits_danger(&self, start: WorldPosition, points: &[Vec3]) -> bool {
        self.position_risk(start) == GroundEffectRisk::Intersects
            && self.escape_path_safe(start, points, true)
    }

    fn escape_path_safe(&self, start: WorldPosition, points: &[Vec3], require_exit: bool) -> bool {
        if !valid_route(start, points) {
            return false;
        }
        // An escape may not be chosen on the strength of a guessed safe
        // exit through an unknown, relevant effect.
        if self.uncertain.iter().any(|area| {
            segments(start, points)
                .any(|(from, to)| area.segment_risk(from, to) == GroundEffectRisk::Unknown)
        }) {
            return false;
        }
        self.areas
            .iter()
            .all(|area| area.escape_path_safe(start, points, require_exit))
    }
}

fn valid_route(start: WorldPosition, points: &[Vec3]) -> bool {
    start.point.is_finite() && !points.is_empty() && points.iter().all(|point| point.is_finite())
}

fn segments(
    start: WorldPosition,
    points: &[Vec3],
) -> impl Iterator<Item = (WorldPosition, Vec3)> + '_ {
    std::iter::once(start.point)
        .chain(points.iter().copied())
        .zip(points.iter().copied())
        .map(move |(point, to)| (WorldPosition { point, ..start }, to))
}

impl PotentialGroundEffect {
    fn segment_risk(self, from: WorldPosition, to: Vec3) -> GroundEffectRisk {
        if self.center.map != from.map {
            return GroundEffectRisk::ClearOfObserved;
        }
        if let Some(radius) = self.radius_yards
            && segment_distance(self.center.point, from.point, to).is_some_and(|d| d > radius)
        {
            return GroundEffectRisk::ClearOfObserved;
        }
        GroundEffectRisk::Unknown
    }
}

impl HostileGroundEffect {
    pub fn source(&self) -> GroundEffectSource {
        GroundEffectSource {
            id: self.id,
            caster: self.caster,
            spell_id: self.spell_id,
            map: self.center.map,
        }
    }

    fn segment_risk(self, from: WorldPosition, to: Vec3) -> GroundEffectRisk {
        use GroundEffectRisk::*;
        if self.center.map != from.map {
            return ClearOfObserved;
        }
        if !valid_radius(self.radius_yards) {
            return Unknown;
        }
        let Some(distance) = segment_distance(self.center.point, from.point, to) else {
            return Unknown;
        };
        if distance > self.radius_yards {
            return ClearOfObserved;
        }
        // Server area spells have 3D range; a floor-height slab provides
        // conservative known same-floor exposure. A sphere overlapping an
        // unrelated floor is uncertain, because radius alone cannot prove LOS
        // or floor connectivity (and some spells ignore LOS).
        if let Some((a, b)) = within_floor_band(self.center.point.z, from.point, to)
            && segment_distance(self.center.point, a, b).is_some_and(|d| d <= self.radius_yards)
        {
            Intersects
        } else {
            Unknown
        }
    }

    fn escape_path_safe(self, start: WorldPosition, points: &[Vec3], require_exit: bool) -> bool {
        use GroundEffectRisk::*;
        let mut inside = match self.segment_risk(start, start.point) {
            Intersects => true,
            ClearOfObserved => false,
            Unknown => return false,
        };
        let mut progressed = false;
        for (from, to) in segments(start, points) {
            if !inside {
                if self.segment_risk(from, to) != ClearOfObserved {
                    return false;
                }
                continue;
            }
            // Route polylines may include their starting position twice.
            if to == from.point {
                continue;
            }
            let before = self.center.point.distance(from.point);
            let after = self.center.point.distance(to);
            let Some(closest) = segment_distance(self.center.point, from.point, to) else {
                return false;
            };
            if !before.is_finite()
                || !after.is_finite()
                || closest + OUTWARD_TOLERANCE_YARDS < before
                || after <= before
            {
                return false;
            }
            progressed = true;
            match self.segment_risk(WorldPosition { point: to, ..from }, to) {
                ClearOfObserved => inside = false,
                Intersects => {}
                Unknown => return false,
            }
        }
        (!require_exit || !inside) && (!inside || progressed)
    }
}

/// Clip a segment to a local vertical floor band before testing radius. The
/// 3D distance helper is shared with threat routing; no duplicate route search.
fn within_floor_band(center_z: f32, a: Vec3, b: Vec3) -> Option<(Vec3, Vec3)> {
    let low = f64::from(center_z) - f64::from(SAME_FLOOR_YARDS);
    let high = f64::from(center_z) + f64::from(SAME_FLOOR_YARDS);
    let az = f64::from(a.z);
    let dz = f64::from(b.z) - az;
    if !low.is_finite() || !high.is_finite() || !az.is_finite() || !dz.is_finite() {
        return None;
    }
    if dz == 0. {
        return (low..=high).contains(&az).then_some((a, b));
    }
    let t1 = (low - az) / dz;
    let t2 = (high - az) / dz;
    let from = t1.min(t2).max(0.);
    let to = t1.max(t2).min(1.);
    if from > to {
        return None;
    }
    let interpolate = |t: f64| {
        let lerp = |x: f32, y: f32| (f64::from(x) + t * (f64::from(y) - f64::from(x))) as f32;
        Vec3::new(lerp(a.x, b.x), lerp(a.y, b.y), lerp(a.z, b.z))
    };
    Some((interpolate(from), interpolate(to)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::entities::EntityState;

    const CASTER: EntityId = EntityId(12);
    const AREA: EntityId = EntityId(13);
    const HARMFUL: u32 = 5740;
    const ALLY_ONLY: u32 = 23467;
    const NOW: u64 = 100_000;

    fn pos(map: u32, x: f32, y: f32, z: f32) -> WorldPosition {
        WorldPosition {
            map,
            point: Vec3::new(x, y, z),
            orientation: 0.,
        }
    }

    fn state() -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.entities.0.insert(
            CASTER,
            EntityState {
                id: CASTER,
                hostile: true,
                ..EntityState::default()
            },
        );
        state.entities.0.insert(
            AREA,
            EntityState {
                id: AREA,
                ground_effect: Some(Box::new(GroundEffectObservation {
                    caster: CASTER,
                    spell_id: HARMFUL,
                    position: pos(1, 0., 0., 5.),
                    radius_yards: 5.,
                    damage: None,
                    ticks: None,
                    server_cast_time_ms: Some(u32::MAX),
                    observed_at_ms: NOW - 1_000,
                    expires_at_ms: None,
                })),
                ..EntityState::default()
            },
        );
        state
    }

    fn effect(state: &mut AuthoritativeState) -> &mut GroundEffectObservation {
        state
            .entities
            .0
            .get_mut(&AREA)
            .unwrap()
            .ground_effect
            .as_deref_mut()
            .unwrap()
    }

    fn damage_state() -> AuthoritativeState {
        let mut s = state();
        s.position.run_speed_yards_per_second = Some(5.);
        s.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        effect(&mut s).damage = Some(wow_state::ground_effects::PeriodicDamage {
            max_per_tick: 10,
            min_interval_ms: 1000,
        });
        s
    }

    #[test]
    fn exact_boundary_waypoints_keep_one_continuous_visit() {
        let mut state = damage_state();
        let area = effect(&mut state);
        area.position = pos(1, 24., 0., 5.);
        area.radius_yards = 1.5;
        let risk = observed(&state);
        let point = |x| pos(1, x, 0., 5.).point;
        for x in [18.66533, 18.625, 19.1, 20.75] {
            let from = pos(1, x, 0., 5.);
            let end = point(28.);
            let split = [point(22.5), point(24.), point(25.5), end];
            let whole = risk.exposure(from, &[end]).unwrap();
            let segmented = risk.exposure(from, &split).unwrap();
            assert_eq!(segmented.damage, 30);
            assert_eq!(segmented.damage, whole.damage);
            // Exposure rounds partial milliseconds up for each segment.
            assert!((600..=601).contains(&segmented.inside_ms));
            assert!((600..=601).contains(&whole.inside_ms));
        }
    }

    #[test]
    fn checked_exit_prefers_clear_then_least_damage_and_rechecks_overlap() {
        let mut s = damage_state();
        let a = pos(1, -10., 0., 5.);
        let end = pos(1, 10., 0., 5.).point;
        let direct = [end];
        let split = [pos(1, 0., 0., 5.).point, end];
        let safe = [pos(1, -10., 10., 5.).point, pos(1, 10., 10., 5.).point, end];
        let choices = [direct.as_slice(), safe.as_slice()];
        let e = observed(&s);
        assert_eq!(e.safest_checked_exit(a, choices), Some(safe.as_slice()));
        assert_eq!(
            e.safest_checked_exit(a, [direct.as_slice()]),
            Some(direct.as_slice())
        );
        assert_eq!(e.exposure(a, &direct), e.exposure(a, &split));
        assert_eq!(
            e.exposure(a, &direct),
            Some(Exposure {
                damage: 40,
                inside_ms: 2000
            })
        );
        let mut second = s.entities.0[&AREA].clone();
        second.id = EntityId(999);
        s.entities.0.insert(second.id, second);
        assert_eq!(observed(&s).exposure(a, &direct).unwrap().damage, 80);
        assert!(observed(&s).survivable(a, &direct).is_none());
        s.entities.0.remove(&EntityId(999));
        s.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((40, 100));
        assert!(observed(&s).survivable(a, &direct).is_none());
        effect(&mut s).damage = None;
        assert!(observed(&s).exposure(a, &direct).is_none());
        s.entities.0.remove(&AREA);
        assert_eq!(observed(&s).survivable(a, &direct).unwrap().damage, 0);
    }

    #[test]
    fn only_current_confirmed_mana_backed_absorb_counts() {
        use wow_state::auras::{AuraInstance, ConfirmedProtection};
        let mut s = damage_state();
        let a = pos(1, -10., 0., 5.);
        let path = [pos(1, 10., 0., 5.).point];
        let me = EntityId(1);
        let player = s.entities.0.get_mut(&me).unwrap();
        player.health = Some((40, 100));
        player.power_type = Some(0);
        player.power = Some((50, 100));
        s.position.moving = true;
        s.auras.by_entity.entry(me).or_default().insert(
            1,
            AuraInstance {
                slot: 1,
                spell: 1463,
                positive: Some(true),
                caster: Some(me),
                max_duration_ms: Some(6000),
                remaining_ms: Some(5000),
                observed_at_ms: Some(NOW),
            },
        );
        let ok = |s: &AuthoritativeState, now| {
            observed_hostile_ground_effects_from_state(s, now)
                .survivable(a, &path)
                .is_some()
        };
        assert!(!ok(&s, NOW));
        s.auras.confirmed_protection = Some(ConfirmedProtection {
            owner: me,
            revision: s.revision,
            slot: 1,
            spell: 1463,
            remaining_absorb: 30,
            mana_required: 50,
        });
        assert!(ok(&s, NOW));
        assert!(!ok(&s, NOW + 1000));
        assert!(!ok(&s, NOW + 5001));
        s.entities.0.get_mut(&me).unwrap().power = Some((49, 100));
        assert!(!ok(&s, NOW));
    }

    fn observed(state: &AuthoritativeState) -> GroundEffects {
        observed_hostile_ground_effects_from_state(state, NOW)
    }

    #[test]
    fn known_harmful_hostile_area_requires_exact_near_same_floor_geometry() {
        use GroundEffectRisk::*;
        let state = state();
        let effects = observed_hostile_ground_effects(&Snapshot::from_state(&state), NOW);
        assert_eq!(effects.areas.len(), 1);
        assert_eq!(effects.position_risk(pos(1, 3., 0., 5.)), Intersects);
        assert_eq!(effects.position_risk(pos(1, 5.1, 0., 5.)), ClearOfObserved);
        assert_eq!(effects.position_risk(pos(2, 0., 0., 5.)), ClearOfObserved);
        assert_eq!(effects.position_risk(pos(1, 0., 0., 9.)), Unknown);
        assert_eq!(effects.position_risk(pos(1, 0., 0., 11.)), ClearOfObserved);
        assert_eq!(
            effects
                .confirmed_exposures(pos(1, 3., 0., 5.))
                .map(|area| area.id)
                .collect::<Vec<_>>(),
            [AREA]
        );
        for location in [pos(1, 0., 0., 9.), pos(2, 0., 0., 5.), pos(1, 5.1, 0., 5.)] {
            assert_eq!(effects.confirmed_exposures(location).count(), 0);
        }

        assert_eq!(
            effects.route_risk(pos(1, -7., 0., 5.), &[Vec3::new(7., 0., 5.)]),
            Intersects,
        );
        assert_eq!(
            effects.route_risk(pos(1, -7., 0., 9.), &[Vec3::new(7., 0., 9.)]),
            Unknown,
        );
        // Both endpoints are outside the area, but the segment crosses the
        // floor band and hazard. Discrete waypoint tests would miss it.
        assert_eq!(
            effects.route_risk(pos(1, -7., 0., 0.), &[Vec3::new(7., 0., 10.)]),
            Intersects,
        );
    }

    #[test]
    fn stale_hostile_observation_is_unknown_and_never_clears_the_affected_route() {
        use GroundEffectRisk::*;
        let mut state = state();
        let local = pos(1, 0., 0., 5.);
        let far = pos(1, 30., 0., 5.);
        effect(&mut state).observed_at_ms = NOW - GROUND_EFFECT_MAX_AGE_MS;
        assert_eq!(observed(&state).position_risk(local), Intersects);
        effect(&mut state).observed_at_ms -= 1;
        let retained = observed(&state);
        assert!(retained.areas.is_empty());
        assert_eq!(retained.position_risk(local), Unknown);
        assert!(retained.needs_fresh_observation_at(local));
        assert!(!retained.needs_fresh_observation_at(far));
        assert!(!retained.allows_ground_step(far, local.point, false));
        assert!(!retained.allows_ground_route(far, &[local.point], false));
        let clear = Vec3::new(35., 0., 5.);
        assert!(retained.allows_ground_route(far, &[clear], false));
        assert_eq!(retained.position_risk(far), ClearOfObserved);
        effect(&mut state).observed_at_ms = NOW + 1;
        let future = observed(&state);
        assert!(future.areas.is_empty());
        assert_eq!(future.position_risk(local), Unknown);
        assert_eq!(future.position_risk(far), ClearOfObserved);
        effect(&mut state).observed_at_ms = NOW - 1000;
        effect(&mut state).expires_at_ms = Some(NOW);
        assert_eq!(observed(&state).position_risk(local), Unknown);
        effect(&mut state).expires_at_ms = None;
        assert_eq!(observed(&state).position_risk(local), Intersects);
        effect(&mut state).spell_id = u32::MAX;
        assert_eq!(observed(&state).position_risk(local), Unknown);
        effect(&mut state).spell_id = HARMFUL;
        state.entities.0.remove(&CASTER);
        assert_eq!(observed(&state).position_risk(local), Unknown);
        // Removal is actual absence evidence; no stale fabricated hazard.
        state.entities.0.remove(&AREA);
        assert_eq!(observed(&state).position_risk(local), ClearOfObserved);
    }

    #[test]
    fn own_friendly_and_verified_ally_only_ground_effects_are_ignored() {
        let mut state = state();
        let local = pos(1, 0., 0., 5.);
        effect(&mut state).caster = EntityId(1);
        assert_eq!(
            observed(&state).position_risk(local),
            GroundEffectRisk::ClearOfObserved
        );
        effect(&mut state).caster = CASTER;
        effect(&mut state).spell_id = ALLY_ONLY;
        assert_eq!(
            observed(&state).position_risk(local),
            GroundEffectRisk::ClearOfObserved
        );
        effect(&mut state).spell_id = HARMFUL;
        let caster = state.entities.0.get_mut(&CASTER).unwrap();
        caster.hostile = false;
        caster.faction_reaction = FactionReaction::Friendly;
        assert_eq!(
            observed(&state).position_risk(local),
            GroundEffectRisk::ClearOfObserved
        );
        state.entities.0.get_mut(&CASTER).unwrap().hostile = true;
        assert_eq!(
            observed(&state).position_risk(local),
            GroundEffectRisk::Unknown
        );
    }

    #[test]
    fn ordinary_routes_and_steps_refuse_entering_hazard_even_when_retreating() {
        let effects = observed(&state());
        let outside = pos(1, -7., 0., 5.);
        let safe_end = Vec3::new(7., 0., 5.);
        for escaping in [false, true] {
            assert!(!effects.allows_ground_route(outside, &[safe_end], escaping));
            assert!(!effects.allows_ground_step(outside, Vec3::new(-4., 0., 5.), escaping));
            assert!(effects.allows_ground_route(
                outside,
                &[Vec3::new(-7., 6., 5.), Vec3::new(7., 6., 5.)],
                escaping,
            ));
            // An unknown floor is not a fabricated positive hazard.
            assert!(effects.allows_ground_route(
                pos(1, -7., 0., 9.),
                &[Vec3::new(7., 0., 9.)],
                escaping
            ));
            assert!(!effects.allows_ground_route(
                outside,
                &[Vec3::new(f32::NAN, 0., 0.)],
                escaping
            ));
        }
    }

    #[test]
    fn escape_requires_outward_steps_final_clear_and_no_reentry() {
        let effects = observed(&state());
        let inside = pos(1, 2., 0., 5.);
        let outward = Vec3::new(3., 0., 5.);
        let inward = Vec3::new(1., 0., 5.);
        let outside = Vec3::new(6., 0., 5.);
        assert!(!effects.allows_ground_step(inside, outward, false));
        assert!(effects.allows_ground_step(inside, outward, true));
        assert!(!effects.allows_ground_step(inside, inward, true));
        assert!(!effects.allows_ground_step(inside, inside.point, true));
        assert!(!effects.allows_ground_route(inside, &[outward], true));
        assert!(effects.route_exits_danger(inside, &[inside.point, outward, outside]));
        assert!(!effects.route_exits_danger(inside, &[inward, outside]));
        assert!(!effects.route_exits_danger(inside, &[Vec3::new(-6., 0., 5.)]));
        assert!(!effects.route_exits_danger(inside, &[outside, inward, outside]));
        assert!(!effects.route_exits_danger(inside, &[Vec3::new(2., 0., 9.), outside]));
        assert!(!effects.route_exits_danger(pos(1, 7., 0., 5.), &[outside]));
    }

    #[test]
    fn escape_never_enters_another_area_or_depends_on_nearby_uncertain_effect() {
        let mut state = state();
        let other = EntityId(14);
        let mut second = effect(&mut state).clone();
        second.position.point.x = 10.;
        state.entities.0.insert(
            other,
            EntityState {
                id: other,
                ground_effect: Some(Box::new(second)),
                ..EntityState::default()
            },
        );
        let inside = pos(1, 2., 0., 5.);
        let exit = Vec3::new(6., 0., 5.);
        let effects = observed(&state);
        assert!(!effects.route_exits_danger(inside, &[exit]));
        assert!(!effects.allows_ground_step(inside, exit, true));
        state
            .entities
            .0
            .get_mut(&other)
            .unwrap()
            .ground_effect
            .as_deref_mut()
            .unwrap()
            .spell_id = u32::MAX;
        let effects = observed(&state);
        assert!(!effects.route_exits_danger(inside, &[exit]));
        assert!(effects.route_exits_danger(inside, &[Vec3::new(2., 6., 5.)]));
    }

    #[test]
    fn retained_source_identity_distinguishes_uncertainty_from_removal_or_replacement() {
        use GroundEffectRisk::*;
        let mut state = state();
        let local = pos(1, 0., 0., 5.);
        let other_map = pos(2, 0., 0., 5.);
        let missing_pose = pos(1, f32::NAN, 0., 5.);
        let effects = observed(&state);
        let source = effects.confirmed_exposures(local).next().unwrap().source();
        assert_eq!(effects.source_position_risk(source, local), Intersects);
        assert_eq!(effects.source_position_risk(source, missing_pose), Unknown);
        assert!(effects.contains_source(source));

        effect(&mut state).observed_at_ms = NOW - GROUND_EFFECT_MAX_AGE_MS - 1;
        let effects = observed(&state);
        assert_eq!(effects.source_position_risk(source, local), Unknown);
        assert_eq!(effects.source_position_risk(source, missing_pose), Unknown);
        assert!(effects.contains_source(source));
        assert_eq!(
            effects.source_position_risk(source, other_map),
            ClearOfObserved
        );

        // Same GUID but different spell is a replacement, not old source.
        effect(&mut state).spell_id = u32::MAX;
        let effects = observed(&state);
        assert_eq!(effects.position_risk(local), Unknown);
        assert_eq!(effects.source_position_risk(source, local), ClearOfObserved);
        assert_eq!(
            effects.source_position_risk(source, missing_pose),
            ClearOfObserved
        );

        assert!(!effects.contains_source(source));

        // Another unknown source at the same location cannot inherit a hold.
        let other = state.entities.0.remove(&AREA).unwrap();
        state.entities.0.insert(EntityId(14), other);
        let effects = observed(&state);
        assert_eq!(effects.position_risk(local), Unknown);
        assert_eq!(effects.source_position_risk(source, local), ClearOfObserved);
    }

    #[test]
    fn generated_ground_disposition_matches_reviewed_spell_examples() {
        for spell in [10, 1510, 5740, 2120, 13810] {
            assert_eq!(
                spell_disposition(spell),
                SpellDisposition::Harmful,
                "{spell}"
            );
        }
        assert_eq!(spell_disposition(ALLY_ONLY), SpellDisposition::AllyOnly);
        assert_eq!(
            spell_disposition(133),
            SpellDisposition::Unknown,
            "direct damage alone"
        );
    }
}
