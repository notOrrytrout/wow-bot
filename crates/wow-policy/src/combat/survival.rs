//! Adapted from ref-wow-bot-old's encounter power assessment and escape search.
use serde::Serialize;
use wow_domain::{EntityId, Vec3, WorldPosition};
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
    crate::risk::routing::route_avoids_threats(start, points, danger, 18., 3.)
}

impl Encounter {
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
        let risk = |end| {
            let next = from.step_towards(end, horizon);
            self.attackers
                .iter()
                .filter_map(|a| a.position)
                .map(|p| (40. - p.distance(next)).max(0.))
                .sum::<f32>()
        };
        crate::risk::routing::should_replace(risk(destination), risk(best), 8., false)
    }
}

fn fraction(pair: Option<(u32, u32)>) -> Option<f32> {
    pair.filter(|(_, max)| *max > 0)
        .map(|(n, max)| n.min(max) as f32 / max as f32)
}
pub fn ring(center: Vec3, radius: f32) -> impl Iterator<Item = Vec3> {
    (0..16).map(move |i| {
        let (s, c) = (i as f32 * std::f32::consts::TAU / 16.).sin_cos();
        Vec3::new(center.x + c * radius, center.y + s * radius, center.z)
    })
}

pub fn assess(
    s: &Snapshot,
    is_recent_enemy: impl Fn(u32, Option<WorldPosition>) -> bool,
    protected: bool,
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
    let ranged = solo && matches!(state.capabilities.class_id, Some(3 | 5 | 8 | 9));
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
    let mut danger = Vec::new();
    for id in super::engagement::attackers(s) {
        let e = &state.entities.0[&id];
        let Some(target) = e.target else { continue };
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
            1.25
        } else {
            1.
        };
        power +=
            enemy * pressure * recent * (0.6 + 0.4 * fraction(e.health).unwrap_or(1.).max(0.1));
    }
    let count = out.attackers.len();
    if count == 0 {
        return out;
    }
    let bystanders: Vec<_> = state
        .entities
        .0
        .values()
        .filter(|e| {
            e.kind == EntityKind::Unit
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
    let hp = health.unwrap_or(0.5);
    out.ratio = power * (if ranged { 1.15 } else { 1. })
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
    let reason = if protected {
        "post_resurrection"
    } else if count >= 5 {
        "outnumbered"
    } else if hp < 0.25 {
        "critical_health"
    } else if ranged && count >= 2 && out.ratio >= 0.7 {
        "solo_ranged_pack"
    } else if count == 1 && out.companions == 1 && hp >= 0.6 && out.ratio < 2.25 {
        out.reason = "defend_companion";
        return out;
    } else if out.ratio >= 1.7 || out.ratio >= 1.1 && hp < 0.45 {
        "encounter_power"
    } else if ranged && mana.is_some_and(|m| m < 0.1) && hp < 0.6 {
        "resource_pressure"
    } else {
        out.reason = "defend";
        return out;
    };
    out.decision = "flee";
    out.reason = reason;
    let score = |p: Vec3| {
        danger
            .iter()
            .chain(&bystanders)
            .map(|q| (40. - q.distance(p)).max(0.))
            .sum::<f32>()
    };
    let mut routes = Vec::new();
    let initial = score(start);
    for radius in [32., 16., 8.] {
        for end in ring(start, radius) {
            if !crate::risk::routing::should_replace(initial, score(end), 15., false) {
                continue;
            }
            let exposed = bystanders
                .iter()
                .copied()
                .filter(|q| {
                    q.distance(start) > 18.
                        && crate::risk::routing::segment_distance(*q, start, end)
                            .is_some_and(|d| d < 18.)
                })
                .count();
            // Direct exposure only ranks endpoints; an actual path can go
            // around the threat. Validate the planned segments before use.
            routes.push((exposed, score(end), end));
        }
    }
    routes.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    out.escape_routes = routes.into_iter().map(|(_, _, p)| p).collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
