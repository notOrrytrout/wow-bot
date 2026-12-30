//! Adapted from ref-wow-bot-old's encounter power assessment and escape search.
use crate::risk::encounter_power::{
    STANDARD_ENEMY_LEVEL_ADVANTAGE, creature_rank_pressure_multiplier,
    equipment_pressure_multiplier, observed_class_pressure_multiplier, solo_ranged_profile,
    standard_enemy_level_allowed,
};
use serde::Serialize;
use wow_domain::{EntityId, GameplayCommand, Vec3, WorldPosition};
use wow_state::{Snapshot, entities::EntityKind};

#[derive(Debug, Serialize, Default)]
pub struct Encounter {
    pub attackers: Vec<Threat>,
    pub player: usize,
    pub companions: usize,
    pub health: Option<f32>,
    pub mana: Option<f32>,
    pub ratio: f32,
    pub band: &'static str,
    pub decision: &'static str,
    pub reason: &'static str,
    /// True when verified solo normal-enemy evidence overrides only the ratio cutoff.
    pub standard_level_allowance_applied: bool,
    pub escape_routes: Vec<Vec3>,
    #[serde(skip)]
    pub escape_danger: Vec<Vec3>,
}
#[derive(Debug, Serialize)]
pub struct Threat {
    pub id: EntityId,
    pub entry: u32,
    pub target: EntityId,
    pub victim: &'static str,
    pub distance: Option<f32>,
    pub position: Option<Vec3>,
}
/// Test an already planned route against the same nearby hostile observations
/// used to select escape destinations.
pub fn escape_route_is_safe(start: Vec3, points: &[Vec3], danger: &[Vec3]) -> bool {
    const CLEARANCE: f32 = 22.;
    const APPROACH_ALLOWANCE: f32 = 3.;
    if danger.is_empty() {
        return crate::risk::routing::route_avoids_threats(start, points, danger, CLEARANCE, 0.);
    }
    danger.iter().all(|threat| {
        // Leaving an already close hostile may need a small approach, but
        // the allowance must not turn its observed position into a safe crossing.
        let allowance = APPROACH_ALLOWANCE.min(start.distance(*threat) * 0.5);
        crate::risk::routing::route_avoids_threats(
            start,
            points,
            std::slice::from_ref(threat),
            CLEARANCE,
            allowance,
        )
    })
}

const CASTER_REPOSITION_DISTANCE: f32 = 6.;
const CASTER_THREAT_MAX_RANGE: f32 = 7.;
const TACTICAL_MAX_ROUTE: f32 = 12.;
const TACTICAL_MAX_ELEVATION: f32 = 2.;

/// A narrow reposition is optional. New pressure or an active cast always
/// returns control to the existing defense/retreat path.
pub fn caster_reposition_context<'a>(
    snapshot: &Snapshot,
    encounter: &'a Encounter,
) -> Option<(WorldPosition, &'a Threat)> {
    let state = &snapshot.state;
    let player = state.session.character_guid.map(EntityId)?;
    let position = state.position.player?;
    let [threat] = encounter.attackers.as_slice() else {
        return None;
    };
    // The raw threat remains survival pressure, but optional repositioning
    // is only justified for a currently eligible offensive target.
    if super::engagement::pve_target_explicitly_disqualified(state, threat.id) {
        return None;
    }
    let enemy = threat.position?;
    let directed_at_player =
        encounter.reason == "defend" && encounter.player == 1 && threat.target == player;
    let directed_at_owned_pet = encounter.reason == "defend_companion"
        && encounter.player == 0
        && encounter.companions == 1
        && super::pets::confirmed_same_floor_pet(snapshot, player, position, threat.target);
    if !(directed_at_player || directed_at_owned_pet)
        || !matches!(state.capabilities.class_id, Some(5 | 8 | 9))
        || encounter.health.is_none_or(|health| health < 0.55)
        || encounter.mana.is_none_or(|mana| mana < 0.35)
        || state.control.mover.is_some()
        || wow_navigation::LocomotionMode::Ground.blocks_ground_steps(state.position.flags)
        || state.transport.attached == Some(true)
        || !position.point.is_finite()
        || !position.orientation.is_finite()
        || (position.point.z - enemy.z).abs() > TACTICAL_MAX_ELEVATION
        || crate::group::state::online_members_except(snapshot, Some(player))
            .next()
            .is_some()
    {
        return None;
    }
    let now = wow_domain::time::Millis::wall_clock_now().0;
    if [player, threat.id].into_iter().any(|entity| {
        state
            .active_casts
            .get(&entity)
            .is_some_and(|cast| cast.ends_at_ms > now)
    }) {
        return None;
    }
    Some((position, threat))
}

/// Propose only a short move directly away from the one confirmed attacker,
/// retaining the selected spell's supported casting envelope.
pub fn caster_reposition_destination(
    snapshot: &Snapshot,
    encounter: &Encounter,
    command: &GameplayCommand,
) -> Option<WorldPosition> {
    let (position, threat) = caster_reposition_context(snapshot, encounter)?;
    let GameplayCommand::Cast {
        spell,
        target: Some(target),
    } = command
    else {
        return None;
    };
    if threat.id != *target || snapshot.state.position.moving {
        return None;
    }
    let metadata = crate::combat::spells::metadata(*spell)?;
    if !metadata.attack_spell
        || metadata.damage_over_time
        || !metadata.cast_time_ms.is_some_and(|time| time > 0)
    {
        return None;
    }
    let (minimum, maximum) = crate::combat::spells::range_for(*spell, true)?;
    let distance = threat.distance?;
    if distance < minimum.max(1.)
        || distance > CASTER_THREAT_MAX_RANGE
        || distance + CASTER_REPOSITION_DISTANCE + TACTICAL_MAX_ELEVATION > maximum
    {
        return None;
    }
    let enemy = threat.position?;
    let dx = position.point.x - enemy.x;
    let dy = position.point.y - enemy.y;
    let horizontal = dx.hypot(dy);
    if !horizontal.is_finite() || horizontal < 1. {
        return None;
    }
    let candidate = Vec3::new(
        position.point.x + dx / horizontal * CASTER_REPOSITION_DISTANCE,
        position.point.y + dy / horizontal * CASTER_REPOSITION_DISTANCE,
        position.point.z,
    );
    tactical_route_is_safe(position.point, &[candidate], &encounter.escape_danger).then_some(
        WorldPosition {
            point: candidate,
            ..position
        },
    )
}

/// Use the shared route clearance machinery, but do not permit an optional
/// maneuver to approach an existing threat or make a large detour.
pub fn tactical_route_is_safe(start: Vec3, points: &[Vec3], danger: &[Vec3]) -> bool {
    points
        .iter()
        .all(|p| (p.z - start.z).abs() <= TACTICAL_MAX_ELEVATION)
        && std::iter::once(start)
            .chain(points.iter().copied())
            .zip(points.iter().copied())
            .map(|(from, to)| from.distance(to))
            .sum::<f32>()
            <= TACTICAL_MAX_ROUTE
        && crate::risk::routing::route_avoids_threats(start, points, danger, 18., 0.1)
}

impl Encounter {
    /// A fresh continue decision may release an owned escape only when the
    /// values used to assess the remaining pressure were actually observed.
    pub fn can_end_escape_with_attackers(&self, snapshot: &Snapshot) -> bool {
        let state = &snapshot.state;
        let player = state
            .session
            .character_guid
            .map(EntityId)
            .and_then(|id| state.entities.0.get(&id));
        self.decision == "continue"
            && !self.attackers.is_empty()
            && self.health.is_some()
            && player.is_some_and(|player| {
                player.level.is_some_and(|level| level > 0)
                    && match player.power_type {
                        Some(0) => self.mana.is_some(),
                        Some(_) => true,
                        None => false,
                    }
            })
            && self.attackers.iter().all(|attacker| {
                attacker.position.is_some()
                    && state
                        .entities
                        .0
                        .get(&attacker.id)
                        .is_some_and(|enemy| enemy.level.is_some_and(|level| level > 0))
            })
    }

    /// Local bystanders use the proximity field. For an observed current
    /// attacker, retain a separation gradient over the entire candidate fan
    /// even if its starting position is outside that field. This measures
    /// distance from an observed attacker, not an inferred spell range.
    fn escape_pressure(&self, origin: Vec3, point: Vec3) -> f32 {
        const LOCAL_RADIUS: f32 = 40.;
        let local = self
            .escape_danger
            .iter()
            .map(|&p| (LOCAL_RADIUS - p.distance(point)).max(0.))
            .sum::<f32>();
        let extra = self
            .attackers
            .iter()
            .filter_map(|a| a.position)
            .map(|p| {
                let distance = p.distance(point);
                let reach = (origin.distance(p) + ESCAPE_RADII[0]).max(LOCAL_RADIUS);
                // The local part for the same attacker was already counted above.
                (reach - distance).max(0.) - (LOCAL_RADIUS - distance).max(0.)
            })
            .sum::<f32>();
        local + extra
    }

    /// Compare equal travel distances so a nearly finished escape does not
    /// continually restart just because the next endpoint is farther away.
    pub fn redirect(&self, from: Vec3, destination: Vec3) -> bool {
        let Some(&best) = self.escape_routes.first() else {
            return false;
        };
        let horizon = from.distance(destination).min(from.distance(best)).min(16.);
        if horizon < 4. {
            return false;
        }
        let risk = |end| self.escape_pressure(from, from.step_towards(end, horizon));
        crate::risk::routing::should_replace(risk(destination), risk(best), 8., false)
    }
}

fn fraction(pair: Option<(u32, u32)>) -> Option<f32> {
    pair.filter(|(_, max)| *max > 0)
        .map(|(n, max)| n.min(max) as f32 / max as f32)
}
const ESCAPE_RADII: [f32; 3] = [32., 16., 8.];

pub fn ring(center: Vec3, radius: f32) -> impl Iterator<Item = Vec3> {
    (0..16).map(move |i| {
        let (s, c) = (i as f32 * std::f32::consts::TAU / 16.).sin_cos();
        Vec3::new(center.x + c * radius, center.y + s * radius, center.z)
    })
}

/// First level gap that makes a healthy solo warrior retreat from one attacker.
pub const WARRIOR_LONE_ENEMY_FLEE_LEVEL_GAP: u32 = STANDARD_ENEMY_LEVEL_ADVANTAGE + 1;

/// Critical-health retreat threshold for a solo warrior facing one attacker.
const WARRIOR_LONE_ENEMY_CRITICAL_HEALTH: f32 = 0.10;

/// Evaluate voluntary PvP admission without claiming the candidate has
/// initiated combat. Existing observed encounter pressure is counted once.
pub fn battleground_target_survivable(snapshot: &Snapshot, target: EntityId) -> bool {
    let encounter = assess(snapshot, |_, _| false, false);
    if encounter.decision == "flee" || encounter.health.is_none_or(|hp| hp < 0.25) {
        return false;
    }
    if encounter.attackers.iter().any(|enemy| enemy.id == target) {
        return true;
    }
    let state = &snapshot.state;
    let Some(player) = state
        .session
        .character_guid
        .map(EntityId)
        .and_then(|id| state.entities.0.get(&id))
    else {
        return false;
    };
    let Some(enemy) = state.entities.0.get(&target) else {
        return false;
    };
    // Use only observed levels to decide a prospective mismatch. Missing
    // levels are not a reason to claim a healthy or weak enemy.
    let Some((level, enemy_level)) = player
        .level
        .zip(enemy.level)
        .filter(|(a, b)| *a > 0 && *b > 0)
    else {
        return encounter.attackers.is_empty() && encounter.health.is_some_and(|hp| hp >= 0.75);
    };
    let level = level as f32;
    let enemy_level = enemy_level as f32;
    let solo = crate::group::state::online_members_except(snapshot, Some(player.id))
        .next()
        .is_none();
    let power = enemy_level
        * (1. + (enemy_level - level) * 0.12).clamp(0.25, 3.)
        * (0.6 + 0.4 * fraction(enemy.health).unwrap_or(1.).max(0.1));
    let ratio = encounter.ratio
        + power
            * observed_class_pressure_multiplier(&state.capabilities, solo)
            * equipment_pressure_multiplier(state.inventory.equipment_condition)
            / (level
                * (0.6 + 0.4 * encounter.health.unwrap_or(0.5))
                * (0.75 + 0.25 * encounter.mana.unwrap_or(1.)))
            .max(1.);
    ratio < 1.7 && !(ratio >= 1.1 && encounter.health.is_some_and(|hp| hp < 0.45))
}

pub fn assess(
    s: &Snapshot,
    is_recent_enemy: impl Fn(u32, Option<WorldPosition>) -> bool,
    protected: bool,
) -> Encounter {
    assess_toward(s, is_recent_enemy, protected, None)
}

/// Preserve normal safety ranking except for a small preference among similarly
/// safe exits that continue toward the interrupted travel destination.
pub fn assess_toward(
    s: &Snapshot,
    is_recent_enemy: impl Fn(u32, Option<WorldPosition>) -> bool,
    protected: bool,
    travel_goal: Option<WorldPosition>,
) -> Encounter {
    let state = &s.state;
    let player = state.session.character_guid.map(EntityId);
    let me = player.and_then(|id| state.entities.0.get(&id));
    let health = fraction(me.and_then(|e| e.health));
    let mana = fraction(me.filter(|e| e.power_type == Some(0)).and_then(|e| e.power));
    let level = me.and_then(|e| e.level).unwrap_or(1).max(1) as f32;
    let solo = crate::group::state::online_members_except(s, player)
        .next()
        .is_none();
    let ranged = solo_ranged_profile(state.capabilities.class_id, solo);
    let equipment_pressure = equipment_pressure_multiplier(state.inventory.equipment_condition);
    let class_pressure = observed_class_pressure_multiplier(&state.capabilities, solo);
    let mut out = Encounter {
        health,
        mana,
        band: "low",
        decision: "continue",
        reason: "no_attackers",
        ..Default::default()
    };
    let position = state.control.active_position(state.position.player);
    let origin = position.map(|p| p.point);
    let mut power = 0.;
    let mut recent_death_risk = false;
    let mut ranked_threat = false;
    let mut danger = Vec::new();
    for id in super::engagement::pressure_attackers(s) {
        let e = &state.entities.0[&id];
        let Some(target) = super::engagement::pvp_pressure_victim(s, id).or(e.target) else {
            continue;
        };
        let victim = if Some(target) == player || Some(target) == state.control.mover {
            out.player += 1;
            "player"
        } else if Some(target) == state.pet.guid
            || player.is_some()
                && state
                    .entities
                    .0
                    .get(&target)
                    .is_some_and(|u| u.summoned_by == player)
        {
            out.companions += 1;
            "companion"
        } else {
            "group"
        };
        let position_on_map = position.zip(e.position).and_then(|(player, unit)| {
            (player.map == unit.map && unit.point.is_finite()).then_some(unit.point)
        });
        let distance = origin.zip(position_on_map).map(|(p, q)| p.distance(q));
        out.attackers.push(Threat {
            id,
            entry: e.entry,
            target,
            victim,
            distance,
            position: position_on_map,
        });
        if let Some(pos) = position_on_map {
            danger.push(pos);
        }
        let enemy = e.level.map_or(level, |n| n as f32);
        let pressure = (1. + (enemy - level) * 0.12).clamp(0.25, 3.);
        let recent = if is_recent_enemy(e.entry, e.position) {
            recent_death_risk = true;
            1.25
        } else {
            1.
        };
        let rank_pressure = creature_rank_pressure_multiplier(e.entry);
        ranked_threat |= rank_pressure > 1.0;
        power += enemy
            * pressure
            * recent
            * rank_pressure
            * (0.6 + 0.4 * fraction(e.health).unwrap_or(1.).max(0.1));
    }
    let count = out.attackers.len();
    let bystanders: Vec<_> = state
        .entities
        .0
        .values()
        .filter(|e| {
            (e.kind == EntityKind::Unit
                || e.kind == EntityKind::Player
                    && e.hostile
                    && e.faction_reaction != wow_state::entities::FactionReaction::Friendly)
                && !e.is_dead()
                && (e.hostile
                    || is_recent_enemy(e.entry, e.position)
                    || out
                        .attackers
                        .iter()
                        .any(|a| a.entry != 0 && a.entry == e.entry))
                && !out.attackers.iter().any(|a| a.id == e.id)
        })
        .filter_map(|e| {
            e.position
                .filter(|p| p.point.is_finite() && Some(p.map) == position.map(|q| q.map))
                .map(|p| p.point)
        })
        .collect();
    out.escape_danger = danger.iter().chain(&bystanders).copied().collect();
    // Even an environmental retreat with no attacker needs clearance from
    // observed bystanders. Keep the no-attacker decision and ratio unchanged.
    if count == 0 {
        return out;
    }
    let hp = health.unwrap_or(0.5);
    out.ratio = power * class_pressure * equipment_pressure
        / (level * (0.6 + 0.4 * hp) * (0.75 + 0.25 * mana.unwrap_or(1.))).max(1.);
    out.band = match out.ratio {
        r if r < 0.7 => "low",
        r if r < 1.1 => "moderate",
        r if r < 1.7 => "high",
        _ => "critical",
    };
    let Some(start) = origin else {
        out.decision = "hold";
        out.reason = "missing_position";
        return out;
    };
    let lone_warrior =
        solo && state.capabilities.class_id == Some(1) && out.player == 1 && count == 1;
    let critical_health = if lone_warrior {
        hp <= WARRIOR_LONE_ENEMY_CRITICAL_HEALTH
    } else {
        hp < 0.25
    };
    // Reuse observed lone-enemy evidence for both the existing warrior
    // cutoff and the standard pull-level allowance. No default level or health
    // estimate can establish eligibility.
    let healthy_lone_enemy = if solo
        && out.player == 1
        && let [enemy] = out.attackers.as_slice()
        && enemy.position.is_some()
        && health.is_some_and(|hp| hp >= 0.75)
        && !recent_death_risk
        && !ranked_threat
    {
        state
            .entities
            .0
            .get(&enemy.id)
            .filter(|unit| unit.kind == EntityKind::Unit)
            .and_then(|unit| {
                me.and_then(|player| player.level)
                    .zip(unit.level)
                    .filter(|(player, enemy)| *player > 0 && *enemy > 0)
                    .map(|(player, enemy)| (unit, player, enemy))
            })
    } else {
        None
    };
    // Preserve the legacy warrior rule, including its durability allowance
    // and its retreat at a gap of three even when the raw ratio is low.
    let lone_warrior_level_gap = healthy_lone_enemy
        .filter(|_| lone_warrior && equipment_pressure < 1.2)
        .map(|(_, player, enemy)| enemy.saturating_sub(player));

    // At early levels the absolute enemy/player level ratio can cross the
    // retreat cutoff for a normal enemy the standard pull policy permits.
    // Only narrowly confirmed solo, healthy, well-resourced defense can
    // override that cutoff. Keep the original ratio and all other safeguards.
    let standard_level_allowance = healthy_lone_enemy.is_some_and(|(unit, player, enemy)| {
        !lone_warrior
            && state.group.lifecycle == wow_state::group::GroupLifecycle::Solo
            && state.group.roster_identity.is_none()
            && state.group.members.is_empty()
            && state.control.mover.is_none()
            && state.transport.attached != Some(true)
            && start.is_finite()
            && state
                .capabilities
                .class_id
                .is_some_and(|class| matches!(class, 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 11))
            && wow_infra::world_knowledge::creature_rank(unit.entry)
                == Some(wow_infra::world_knowledge::CreatureRank::Normal)
            && fraction(unit.health).is_some_and(|hp| hp > 0.)
            && equipment_pressure == 1.
            && me.is_some_and(|player| match player.power_type {
                Some(0) => mana.is_some_and(|mana| mana >= 0.35),
                Some(1 | 3 | 6) => !ranged,
                _ => false,
            })
            && standard_enemy_level_allowed(player, enemy)
    });
    let reason = if protected {
        "post_resurrection"
    } else if count >= 5 {
        "outnumbered"
    } else if critical_health {
        "critical_health"
    } else if ranged && count >= 2 && out.ratio >= 0.7 {
        "solo_ranged_pack"
    } else if count == 1 && out.companions == 1 && hp >= 0.6 && out.ratio < 2.25 {
        out.reason = "defend_companion";
        return out;
    } else if lone_warrior_level_gap.map_or(out.ratio >= 1.7 && !standard_level_allowance, |gap| {
        gap >= WARRIOR_LONE_ENEMY_FLEE_LEVEL_GAP
    }) || out.ratio >= 1.1 && hp < 0.45
    {
        "encounter_power"
    } else if ranged && mana.is_some_and(|m| m < 0.1) && hp < 0.6 {
        "resource_pressure"
    } else {
        out.reason = "defend";
        out.standard_level_allowance_applied = standard_level_allowance && out.ratio >= 1.7;
        return out;
    };
    out.decision = "flee";
    out.reason = reason;
    let score = |p| out.escape_pressure(start, p);
    let mut routes = Vec::new();
    let initial = score(start);
    for radius in ESCAPE_RADII {
        // Keep the historical 15-yard improvement for the full 32-yard
        // search; require the same improvement per proposed yard for shorter exits.
        let required = 15. * (radius / ESCAPE_RADII[0]);
        for end in ring(start, radius) {
            let pressure = score(end);
            if !crate::risk::routing::should_replace(initial, pressure, required, false) {
                continue;
            }
            let exposed = out
                .escape_danger
                .iter()
                .filter(|&&q| !escape_route_is_safe(start, &[end], std::slice::from_ref(&q)))
                .count();
            // Direct exposure only ranks endpoints; an actual path can go
            // around the threat. Validate the planned segments before use.
            routes.push((exposed, pressure, end));
        }
    }
    routes.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    if let Some(goal) = travel_goal.filter(|goal| {
        position.is_some_and(|position| position.map == goal.map) && goal.point.is_finite()
    }) && let Some(&(exposure, pressure, _)) = routes.first()
    {
        // Never promote an extra exposed route or one with appreciably
        // greater endpoint pressure. Keep the usual ranking as the fallback.
        const NEAR_EQUAL_PRESSURE: f32 = 2.;
        let distance = |point: Vec3| (point.x - goal.point.x).hypot(point.y - goal.point.y);
        let initial_distance = distance(start);
        let rank = |end| {
            let remaining = distance(end);
            if remaining < initial_distance
                && escape_route_is_safe(start, &[end], &out.escape_danger)
            {
                remaining
            } else {
                f32::INFINITY
            }
        };
        let near_equal = routes
            .partition_point(|(e, p, _)| *e == exposure && *p <= pressure + NEAR_EQUAL_PRESSURE);
        let mut preferred = routes[..near_equal]
            .iter()
            .copied()
            .map(|route| (rank(route.2), route))
            .collect::<Vec<_>>();
        preferred.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (slot, (_, route)) in routes.iter_mut().zip(preferred) {
            *slot = route;
        }
    }
    out.escape_routes = routes.into_iter().map(|(_, _, p)| p).collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voluntary_battleground_target_checks_existing_encounter_power_before_approach() {
        let mut snapshot = pack(0, 10);
        let pos = snapshot.state.position.player.unwrap();
        snapshot.state.entities.0.insert(
            EntityId(99),
            EntityState {
                id: EntityId(99),
                kind: EntityKind::Player,
                hostile: true,
                level: Some(20),
                health: Some((100, 100)),
                position: Some(WorldPosition {
                    point: Vec3::new(4., 0., 0.),
                    ..pos
                }),
                ..Default::default()
            },
        );
        assert!(!battleground_target_survivable(&snapshot, EntityId(99)));
        let enemy = snapshot.state.entities.0.get_mut(&EntityId(99)).unwrap();
        enemy.level = Some(5);
        assert!(battleground_target_survivable(&snapshot, EntityId(99)));
        snapshot
            .state
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((12, 100));
        assert!(!battleground_target_survivable(&snapshot, EntityId(99)));
    }

    #[test]
    fn hostile_player_is_escape_danger_even_without_direct_engagement() {
        let mut snapshot = pack(0, 10);
        let position = WorldPosition {
            point: Vec3::new(8., 0., 0.),
            ..snapshot.state.position.player.unwrap()
        };
        snapshot.state.entities.0.insert(
            EntityId(99),
            EntityState {
                id: EntityId(99),
                kind: EntityKind::Player,
                hostile: true,
                position: Some(position),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        let out = assess(&snapshot, |_, _| false, false);
        assert!(out.attackers.is_empty());
        assert!(out.escape_danger.contains(&position.point));
        assert!(!escape_route_is_safe(
            Vec3::new(0., 0., 0.),
            &[Vec3::new(20., 0., 0.)],
            &out.escape_danger
        ));
    }

    #[test]
    fn escape_routes_to_the_same_endpoint_can_have_different_exposure() {
        let start = Vec3::new(0., 0., 0.);
        let end = Vec3::new(40., 0., 0.);
        let danger = [Vec3::new(20., 0., 0.)];
        assert!(!escape_route_is_safe(start, &[end], &danger));
        assert!(escape_route_is_safe(
            start,
            &[Vec3::new(0., 24., 0.), Vec3::new(40., 24., 0.), end],
            &danger
        ));
    }

    #[test]
    fn escape_does_not_reapproach_the_enemies_it_is_leaving() {
        let start = Vec3::new(0., 0., 0.);
        let end = Vec3::new(-20., 0., 0.);
        let danger = [Vec3::new(12., 0., 0.)];
        assert!(!escape_route_is_safe(
            start,
            &[Vec3::new(9., 0., 0.), end],
            &danger
        ));
        assert!(escape_route_is_safe(start, &[end], &danger));
    }

    use wow_state::{AuthoritativeState, entities::EntityState};
    fn pack(n: u64, level: u32) -> Snapshot {
        let mut s = AuthoritativeState::default();
        s.session.character_guid = Some(1);
        s.position.player = Some(Default::default());
        s.capabilities.class_id = Some(9);
        s.entities.0.insert(
            EntityId(1),
            EntityState {
                level: Some(level),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        for i in 2..n + 2 {
            let id = EntityId(i);
            s.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind: EntityKind::Unit,
                    target: Some(EntityId(1)),
                    level: Some(7),
                    position: Some(wow_domain::WorldPosition {
                        point: Vec3::new(3., 0., 0.),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
        Snapshot::from_state(&s)
    }
    #[test]
    fn bounded_escape_candidates_improve_separation_at_all_three_distances() {
        let start = Vec3::default();
        for range in [3., 30., 40., 48.] {
            let mut s = pack(1, 7);
            s.state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((5, 100));
            let enemy = s.state.entities.0.get_mut(&EntityId(2)).unwrap();
            let hostile = Vec3::new(range, 0., 0.);
            enemy.position.as_mut().unwrap().point = hostile;
            let encounter = assess(&s, |_, _| false, false);
            assert_eq!(encounter.decision, "flee");
            for radius in ESCAPE_RADII {
                assert!(
                    encounter.escape_routes.iter().any(|&end| {
                        (start.distance(end) - radius).abs() < 0.01
                            && end.distance(hostile) > start.distance(hostile)
                            && escape_route_is_safe(start, &[end], &encounter.escape_danger)
                    }),
                    "no clear separating {radius}-yard exit at {range}-yard threat"
                );
            }
            let best = encounter.escape_routes[0];
            assert!(escape_route_is_safe(
                start,
                &[best],
                &encounter.escape_danger
            ));
            assert!(best.distance(hostile) > start.distance(hostile));
        }
    }

    #[test]
    fn close_hostile_clearance_does_not_collapse_to_zero() {
        let start = Vec3::default();
        let danger = [Vec3::new(2., 0., 0.)];
        let exit = Vec3::new(32., 0., 0.);
        assert!(!escape_route_is_safe(start, &[exit], &danger));
        assert!(escape_route_is_safe(
            start,
            &[Vec3::new(0., 16., 0.), exit],
            &danger
        ));
    }

    #[test]
    fn possible_detour_does_not_make_an_exposed_chord_the_preferred_exit() {
        let mut s = pack(1, 7);
        s.state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((5, 100));
        let second = EntityId(3);
        s.state.entities.0.insert(
            second,
            EntityState {
                id: second,
                kind: EntityKind::Unit,
                hostile: true,
                position: Some(WorldPosition {
                    point: Vec3::new(-16., 0., 0.),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let encounter = assess(&s, |_, _| false, false);
        let start = Vec3::default();
        assert_eq!(encounter.reason, "critical_health");
        assert!(escape_route_is_safe(
            start,
            &encounter.escape_routes[..1],
            &encounter.escape_danger
        ));
        assert!(!escape_route_is_safe(
            start,
            &[Vec3::new(-32., 0., 0.)],
            &encounter.escape_danger
        ));
    }
    #[test]
    fn non_engaged_hostile_bystanders_are_clearance_evidence_without_an_attacker() {
        let mut snapshot = pack(0, 7);
        let hostile_position = Vec3::new(20., 0., 0.);
        for (id, hostile, health, map, point) in [
            (2, true, Some((100, 100)), 0, hostile_position),
            (3, false, Some((100, 100)), 0, Vec3::new(-20., 0., 0.)),
            (4, true, Some((0, 100)), 0, Vec3::new(0., 20., 0.)),
            (5, true, Some((100, 100)), 1, Vec3::new(0., -20., 0.)),
            (6, true, Some((100, 100)), 0, Vec3::new(f32::NAN, 0., 0.)),
        ] {
            snapshot.state.entities.0.insert(
                EntityId(id),
                EntityState {
                    id: EntityId(id),
                    kind: EntityKind::Unit,
                    hostile,
                    health,
                    position: Some(WorldPosition {
                        map,
                        point,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
        let encounter = assess(&snapshot, |_, _| false, false);
        assert!(encounter.attackers.is_empty());
        assert_eq!(encounter.decision, "continue");
        assert_eq!(encounter.reason, "no_attackers");
        assert_eq!(encounter.ratio, 0.0);
        assert_eq!(encounter.escape_danger, vec![hostile_position]);
        assert!(encounter.escape_routes.is_empty());
        assert!(!escape_route_is_safe(
            Vec3::default(),
            &[Vec3::new(40., 0., 0.)],
            &encounter.escape_danger
        ));
    }

    #[test]
    fn escape_prefers_progress_toward_goal_without_crossing_the_threat() {
        let snapshot = pack(5, 7);
        let baseline = assess(&snapshot, |_, _| false, false);
        let start = Vec3::default();
        let north = WorldPosition {
            point: Vec3::new(-80., 85., 0.),
            ..Default::default()
        };
        let south = WorldPosition {
            point: Vec3::new(-80., -85., 0.),
            ..Default::default()
        };
        let assess_goal = |goal| assess_toward(&snapshot, |_, _| false, false, Some(goal));
        let a = assess_goal(north);
        let b = assess_goal(south);
        assert_eq!(a.decision, "flee");
        assert!(a.escape_routes[0].y > 0.);
        assert!(b.escape_routes[0].y < 0.);
        assert!(escape_route_is_safe(
            start,
            &a.escape_routes[..1],
            &a.escape_danger
        ));
        let blocked = assess_goal(WorldPosition {
            point: Vec3::new(85., 0., 0.),
            ..Default::default()
        });
        assert!(blocked.escape_routes[0].x < 0.);
        assert_eq!(
            baseline.escape_routes,
            assess_goal(WorldPosition { map: 1, ..north }).escape_routes
        );
    }

    #[test]
    fn close_solo_caster_repositions_away_from_one_confirmed_attacker() {
        let mut snapshot = pack(1, 7);
        let player = snapshot.state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.power_type = Some(0);
        player.power = Some((90, 100));
        snapshot.state.capabilities.spells.insert(686);
        let cast = GameplayCommand::Cast {
            spell: 686,
            target: Some(EntityId(2)),
        };
        let evaluate = |snapshot: &Snapshot, command: &GameplayCommand| {
            caster_reposition_destination(snapshot, &assess(snapshot, |_, _| false, false), command)
        };
        let goal =
            evaluate(&snapshot, &cast).expect("a safe small move precedes the selected cast");
        assert_eq!(goal.point, Vec3::new(-6., 0., 0.));

        assert!(evaluate(&snapshot, &GameplayCommand::Attack(EntityId(2))).is_none());
        snapshot
            .state
            .entities
            .0
            .get_mut(&EntityId(2))
            .unwrap()
            .target = None;
        assert!(
            evaluate(&snapshot, &cast).is_none(),
            "no pre-pull reposition"
        );
    }

    #[test]
    fn caster_repositions_away_from_the_enemy_targeting_its_owned_pet() {
        let mut snapshot = pack(1, 7);
        let player = EntityId(1);
        let enemy = EntityId(2);
        let pet = EntityId(9);
        let me = snapshot.state.entities.0.get_mut(&player).unwrap();
        me.power_type = Some(0);
        me.power = Some((90, 100));
        snapshot.state.capabilities.spells.insert(686);
        snapshot.state.pet.guid = Some(pet);
        snapshot.state.pet.control_known = true;
        snapshot.state.entities.0.insert(
            pet,
            EntityState {
                id: pet,
                kind: EntityKind::Unit,
                summoned_by: Some(player),
                health: Some((100, 100)),
                position: Some(WorldPosition {
                    point: Vec3::new(7., 4., 0.),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let threat = snapshot.state.entities.0.get_mut(&enemy).unwrap();
        threat.hostile = true;
        threat.target = Some(pet);

        let cast = GameplayCommand::Cast {
            spell: 686,
            target: Some(enemy),
        };
        let evaluate =
            |s: &Snapshot| caster_reposition_destination(s, &assess(s, |_, _| false, false), &cast);
        assert_eq!(
            evaluate(&snapshot)
                .expect("confirmed pet target admits the small move")
                .point,
            Vec3::new(-6., 0., 0.),
            "the vector is away from the enemy, not its pet target",
        );

        let mut changed = snapshot.clone();
        changed.state.pet.control_known = false;
        assert!(evaluate(&changed).is_none());
        let mut changed = snapshot.clone();
        changed.state.entities.0.get_mut(&pet).unwrap().summoned_by = Some(EntityId(33));
        assert!(evaluate(&changed).is_none());
        let mut changed = snapshot.clone();
        changed.state.entities.0.get_mut(&pet).unwrap().health = Some((0, 100));
        assert!(evaluate(&changed).is_none());
        let mut changed = snapshot.clone();
        changed
            .state
            .entities
            .0
            .get_mut(&pet)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .map = 2;
        assert!(evaluate(&changed).is_none());
        let mut changed = snapshot.clone();
        let enemy_without_target = changed.state.entities.0.get_mut(&enemy).unwrap();
        enemy_without_target.target = None;
        // The enemy and pet are diagonally separated by (4, 4).
        enemy_without_target.position.as_mut().unwrap().orientation = std::f32::consts::FRAC_PI_4;
        assert!(
            evaluate(&changed).is_none(),
            "heading alone does not prove an attack"
        );
        let mut changed = snapshot.clone();
        changed
            .state
            .entities
            .0
            .get_mut(&enemy)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 35.;
        assert!(
            evaluate(&changed).is_none(),
            "do not move away outside the cast envelope"
        );
        let mut changed = snapshot;
        let mut second = changed.state.entities.0[&enemy].clone();
        second.id = EntityId(8);
        changed.state.entities.0.insert(second.id, second);
        assert!(evaluate(&changed).is_none());
    }

    #[test]
    fn tactical_routes_refuse_detours_floor_changes_and_new_hostiles() {
        let start = Vec3::default();
        let end = Vec3::new(-6., 0., 0.);
        let attacker = Vec3::new(3., 0., 0.);
        assert!(tactical_route_is_safe(start, &[end], &[attacker]));
        assert!(!tactical_route_is_safe(
            start,
            &[end],
            &[attacker, Vec3::new(-20., 0., 0.)]
        ));
        assert!(!tactical_route_is_safe(
            start,
            &[Vec3::new(-6., 0., 3.)],
            &[attacker]
        ));
        assert!(!tactical_route_is_safe(
            start,
            &[Vec3::new(0., 8., 0.), end],
            &[attacker]
        ));
    }

    #[test]
    fn solo_caster_and_level_pressure() {
        assert_eq!(
            assess(&pack(1, 7), |_, _| false, false).decision,
            "continue"
        );
        assert_eq!(assess(&pack(2, 7), |_, _| false, false).decision, "flee");
        assert_eq!(
            assess(&pack(2, 70), |_, _| false, false).decision,
            "continue"
        );
        let e = assess(&pack(5, 7), |_, _| false, false);
        assert_eq!(e.reason, "outnumbered");
        assert!(e.escape_routes[0].x < 0.);
        assert!(
            e.escape_routes
                .iter()
                .any(|p| p.distance(Vec3::new(0., 0., 0.)) < 17.)
        );
    }
    #[test]
    fn verified_rank_and_broken_equipment_increase_defensive_pressure() {
        let mut snapshot = pack(1, 7);
        snapshot.state.capabilities.class_id = Some(1);
        let target = EntityId(2);
        let normal = assess(&snapshot, |_, _| false, false);
        assert_eq!(normal.decision, "continue");
        // An unknown rank is neutral; a known elite can override the ordinary
        // healthy-warrior level gap without changing direct-defense authority.
        snapshot.state.entities.0.get_mut(&target).unwrap().entry = 193;
        let elite = assess(&snapshot, |_, _| false, false);
        assert_eq!(elite.ratio, normal.ratio * 2.5);
        assert_eq!(elite.reason, "encounter_power");
        assert_eq!(elite.decision, "flee");
        snapshot.state.entities.0.get_mut(&target).unwrap().entry = 19833;
        assert_eq!(assess(&snapshot, |_, _| false, false).ratio, normal.ratio);

        snapshot.state.inventory.equipment_condition = wow_state::inventory::EquipmentCondition {
            observed: true,
            lowest_durability_percent: Some(0),
            broken_items: 3,
        };
        let damaged = assess(&snapshot, |_, _| false, false);
        assert!(damaged.ratio > normal.ratio);
        snapshot.state.inventory.equipment_condition.observed = false;
        assert_eq!(assess(&snapshot, |_, _| false, false).ratio, normal.ratio);
    }

    #[test]
    fn observed_caster_hybrid_spec_adds_pressure_without_doubling_ranged_profile() {
        let mut snapshot = pack(1, 7);
        snapshot.state.capabilities.class_id = Some(7);
        let unknown_spec = assess(&snapshot, |_, _| false, false);
        snapshot.state.capabilities.specialization_tree = Some(0);
        let caster = assess(&snapshot, |_, _| false, false);
        assert!(caster.ratio > unknown_spec.ratio);
        snapshot.state.capabilities.specialization_tree = Some(1);
        assert_eq!(
            assess(&snapshot, |_, _| false, false).ratio,
            unknown_spec.ratio
        );
        snapshot.state.capabilities.class_id = Some(5);
        let ranged = assess(&snapshot, |_, _| false, false);
        snapshot.state.capabilities.specialization_tree = Some(2);
        assert_eq!(assess(&snapshot, |_, _| false, false).ratio, ranged.ratio);
    }

    fn normal_mage_encounter(level: u32, enemy_level: u32) -> Snapshot {
        let mut snapshot = pack(1, level);
        snapshot.state.capabilities.class_id = Some(8);
        let player = snapshot.state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.power_type = Some(0);
        player.power = Some((217, 225));
        let enemy = snapshot.state.entities.0.get_mut(&EntityId(2)).unwrap();
        enemy.entry = 6; // verified stock normal Kobold Vermin
        enemy.level = Some(enemy_level);
        enemy.health = Some((55, 55));
        snapshot
    }

    #[test]
    fn healthy_solo_normal_enemy_defense_matches_standard_pull_level_allowance() {
        for (level, enemy, expected) in [
            (1, 2, "continue"),
            (1, 3, "continue"),
            (1, 4, "flee"),
            (2, 4, "continue"),
            (2, 5, "flee"),
        ] {
            let snapshot = normal_mage_encounter(level, enemy);
            let assessment = assess(&snapshot, |_, _| false, false);
            assert!(assessment.ratio >= 1.7, "exercise the original flee cutoff");
            assert_eq!(assessment.decision, expected, "{level} vs {enemy}");
            assert_eq!(
                assessment.standard_level_allowance_applied,
                standard_enemy_level_allowed(level, enemy)
            );
            assert_eq!(
                assessment.reason,
                if expected == "continue" {
                    "defend"
                } else {
                    "encounter_power"
                }
            );
        }
        let even = normal_mage_encounter(10, 10);
        let assessment = assess(&even, |_, _| false, false);
        assert_eq!(assessment.decision, "continue");
        assert!(
            !assessment.standard_level_allowance_applied,
            "no override needed"
        );
    }

    #[test]
    fn standard_level_allowance_never_masks_protection_or_uncertain_or_excess_pressure() {
        use wow_state::group::GroupLifecycle;
        let healthy = normal_mage_encounter(1, 3);
        let protected = assess(&healthy, |_, _| false, true);
        assert_eq!(protected.reason, "post_resurrection");
        assert!(!protected.standard_level_allowance_applied);
        let recent = assess(&healthy, |_, _| true, false);
        assert_eq!(recent.reason, "encounter_power");
        assert!(!recent.standard_level_allowance_applied);
        for (case, expected_reason) in [
            ("health_drop", "encounter_power"),
            ("critical_health", "critical_health"),
            ("unknown_health", "encounter_power"),
            ("low_mana", "encounter_power"),
            ("unknown_mana", "encounter_power"),
            ("unknown_power_type", "encounter_power"),
            ("elite", "encounter_power"),
            ("unknown_rank", "encounter_power"),
            ("unknown_enemy_health", "encounter_power"),
            ("broken_equipment", "encounter_power"),
            ("unknown_group", "encounter_power"),
            ("active_group", "encounter_power"),
            ("pack", "solo_ranged_pack"),
        ] {
            let mut snapshot = normal_mage_encounter(1, 3);
            let state = &mut snapshot.state;
            match case {
                "health_drop" => {
                    state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((74, 100))
                }
                "critical_health" => {
                    state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((24, 100))
                }
                "unknown_health" => state.entities.0.get_mut(&EntityId(1)).unwrap().health = None,
                "low_mana" => {
                    state.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((34, 100))
                }
                "unknown_mana" => state.entities.0.get_mut(&EntityId(1)).unwrap().power = None,
                "unknown_power_type" => {
                    state.entities.0.get_mut(&EntityId(1)).unwrap().power_type = None
                }
                "elite" => state.entities.0.get_mut(&EntityId(2)).unwrap().entry = 193,
                "unknown_rank" => state.entities.0.get_mut(&EntityId(2)).unwrap().entry = 19833,
                "unknown_enemy_health" => {
                    state.entities.0.get_mut(&EntityId(2)).unwrap().health = None
                }
                "broken_equipment" => {
                    state.inventory.equipment_condition =
                        wow_state::inventory::EquipmentCondition {
                            observed: true,
                            lowest_durability_percent: Some(0),
                            broken_items: 1,
                        };
                }
                "unknown_group" => state.group.lifecycle = GroupLifecycle::Unknown,
                "active_group" => state.group.lifecycle = GroupLifecycle::Active,
                "pack" => {
                    let mut second = state.entities.0[&EntityId(2)].clone();
                    second.id = EntityId(3);
                    state.entities.0.insert(second.id, second);
                }
                _ => unreachable!(),
            }
            let assessment = assess(&snapshot, |_, _| false, false);
            assert_eq!(assessment.decision, "flee", "{case}");
            assert_eq!(assessment.reason, expected_reason, "{case}");
            assert!(!assessment.standard_level_allowance_applied, "{case}");
        }
        // Missing level never grants the exception, whether or not the
        // baseline estimate on its own is high enough to retreat.
        let mut missing = normal_mage_encounter(1, 3);
        missing
            .state
            .entities
            .0
            .get_mut(&EntityId(2))
            .unwrap()
            .level = None;
        assert!(!assess(&missing, |_, _| false, false).standard_level_allowance_applied);
        // Boundary: adequate observed resources at 75% health are eligible.
        let mut boundary = normal_mage_encounter(1, 3);
        let player = boundary.state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.health = Some((75, 100));
        player.power = Some((35, 100));
        assert!(assess(&boundary, |_, _| false, false).standard_level_allowance_applied);
    }

    #[test]
    fn healthy_solo_warrior_uses_three_level_gap_against_lone_attacker() {
        for (level, enemy_level, expected) in [
            (1, 1, "continue"),
            (1, 2, "continue"),
            (1, 3, "continue"),
            (1, 4, "flee"),
            (4, 6, "continue"),
            (4, 7, "flee"),
            (60, 62, "continue"),
            (60, 63, "flee"),
        ] {
            let mut snapshot = pack(1, level);
            snapshot.state.capabilities.class_id = Some(1);
            snapshot
                .state
                .entities
                .0
                .get_mut(&EntityId(2))
                .unwrap()
                .level = Some(enemy_level);
            assert_eq!(assess(&snapshot, |_, _| false, false).decision, expected);
        }
    }

    #[test]
    fn warrior_level_cutoff_does_not_override_health_protection_or_pack_risk() {
        let mut warrior = pack(1, 1);
        warrior.state.capabilities.class_id = Some(1);
        warrior
            .state
            .entities
            .0
            .get_mut(&EntityId(2))
            .unwrap()
            .level = Some(2);
        assert_eq!(
            assess(&warrior, |_, _| false, true).reason,
            "post_resurrection"
        );
        assert_eq!(
            assess(&warrior, |_, _| true, false).reason,
            "encounter_power"
        );
        warrior
            .state
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((10, 100));
        assert_eq!(
            assess(&warrior, |_, _| false, false).reason,
            "critical_health"
        );
        let mut pack = pack(2, 1);
        pack.state.capabilities.class_id = Some(1);
        for id in [2, 3] {
            pack.state.entities.0.get_mut(&EntityId(id)).unwrap().level = Some(1);
        }
        assert_eq!(assess(&pack, |_, _| false, false).reason, "encounter_power");
    }

    #[test]
    fn single_attacker_warrior_critical_health_boundary() {
        for (class, enemies, hp, critical) in [
            (1, 1, 9, true),
            (1, 1, 10, true),
            (1, 1, 11, false),
            (1, 1, 24, false),
            (1, 2, 24, true),
            (9, 1, 24, true),
            (9, 1, 25, false),
        ] {
            let mut snapshot = pack(enemies, 70);
            snapshot.state.capabilities.class_id = Some(class);
            snapshot
                .state
                .entities
                .0
                .get_mut(&EntityId(1))
                .unwrap()
                .health = Some((hp, 100));
            let encounter = assess(&snapshot, |_, _| false, false);
            assert_eq!(
                encounter.reason == "critical_health",
                critical,
                "class {class}, attackers {enemies}, health {hp}%"
            );
        }
    }

    #[test]
    fn moving_pack_invalidates_active_escape() {
        let mut s = pack(5, 7);
        let origin = Vec3::new(0., 0., 0.);
        let goal = assess(&s, |_, _| false, false).escape_routes[0];
        assert!(!assess(&s, |_, _| false, false).redirect(origin, goal));
        for e in s.state.entities.0.values_mut() {
            if let Some(p) = e.position.as_mut() {
                p.point = Vec3::new(-10., 0., 0.);
            }
        }
        let moved = assess(&s, |_, _| false, false);
        assert!(moved.redirect(origin, goal));
        assert!(!moved.redirect(origin, Vec3::new(-2., 0., 0.)));
    }
    #[test]
    fn surrounded_player_keeps_lower_risk_exits() {
        let mut s = pack(5, 7);
        for (i, point) in ring(Vec3::new(0., 0., 0.), 20.).enumerate() {
            let id = EntityId(100 + i as u64);
            s.state.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind: EntityKind::Unit,
                    hostile: true,
                    position: Some(wow_domain::WorldPosition {
                        point,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
        assert!(!assess(&s, |_, _| false, false).escape_routes.is_empty());
    }
    #[test]
    fn healthy_caster_assists_companion_against_one_stronger_enemy() {
        let mut s = pack(1, 7);
        s.state.pet.guid = Some(EntityId(99));
        s.state.pet.control_known = true;
        let enemy = s.state.entities.0.get_mut(&EntityId(2)).unwrap();
        enemy.target = s.state.pet.guid;
        enemy.level = Some(9);
        assert_eq!(assess(&s, |_, _| false, false).reason, "defend_companion");
        assert_eq!(assess(&s, |_, _| false, true).decision, "flee");
    }
    #[test]
    fn recently_resurrected_player_avoids_even_one_attacker() {
        let e = assess(&pack(1, 7), |_, _| false, true);
        assert_eq!(e.reason, "post_resurrection");
        assert!(!e.escape_routes.is_empty());
    }
    #[test]
    fn dead_and_unengaged_are_not_attackers() {
        let mut s = pack(2, 7);
        s.state
            .entities
            .0
            .get_mut(&EntityId(2))
            .unwrap()
            .mark_dead();
        s.state.entities.0.get_mut(&EntityId(3)).unwrap().target = None;
        assert!(assess(&s, |_, _| false, false).attackers.is_empty());
    }
}
