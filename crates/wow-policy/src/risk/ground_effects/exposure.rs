//! Risk estimates only. Callers retain all physical and ownership checks.
use super::*;
use wow_state::ground_effects::PeriodicDamage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Exposure {
    pub damage: u64,
    pub inside_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Budget {
    speed: Option<f32>,
    health: Option<(u32, u32)>,
    damage: Vec<(GroundEffectSource, PeriodicDamage)>,
    protection: Option<(u64, u32)>,
}

impl Budget {
    pub(super) fn capture(state: &AuthoritativeState, now: u64) -> Self {
        let mut budget = Self::default();
        let Some(id) = state
            .session
            .character_guid
            .filter(|id| *id != 0)
            .map(EntityId)
        else {
            return budget;
        };
        let Some(player) = state.entities.0.get(&id) else {
            return budget;
        };
        budget.health = player.health.filter(|&(hp, max)| hp > 0 && hp <= max);
        budget.speed = state
            .position
            .run_speed_yards_per_second
            .filter(|s| s.is_finite() && *s > 0. && *s <= 100.);
        if let Some(p) = state.auras.confirmed_protection.as_ref()
            && p.owner == id
            && p.revision == state.revision
            && let Some(aura) = state.auras.by_entity.get(&id).and_then(|a| a.get(&p.slot))
            && aura.positive == Some(true)
            && aura.spell == p.spell
            && aura.observed_at_ms.is_some_and(|t| t <= now)
            && let Some(ms) = aura.remaining_at(now)
            && (p.mana_required == 0
                || (player.power_type == Some(0)
                    && player
                        .power
                        .is_some_and(|(mana, _)| mana >= p.mana_required)))
        {
            budget.protection = Some((ms.into(), p.remaining_absorb));
        }
        budget
    }

    pub(super) fn record(&mut self, source: GroundEffectSource, damage: Option<PeriodicDamage>) {
        if let Some(d) = damage.filter(|d| d.min_interval_ms > 0 && d.max_per_tick > 0) {
            self.damage.push((source, d));
        }
    }
}

// Closed sphere intersection in segment coordinates. Count a tangent as contact.
fn interval(a: Vec3, b: Vec3, c: Vec3, r: f32) -> Option<(f64, f64)> {
    let delta = |p: Vec3, q: Vec3| {
        [
            f64::from(p.x) - f64::from(q.x),
            f64::from(p.y) - f64::from(q.y),
            f64::from(p.z) - f64::from(q.z),
        ]
    };
    let dot = |p: [f64; 3], q: [f64; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
    let v = delta(b, a);
    let w = delta(c, a);
    let vv = dot(v, v);
    if vv == 0. {
        return Some((0., 1.));
    }
    // Test each endpoint directly. At a closed boundary, cancellation
    // in mid +/- half can put a root just outside the segment.
    let rr = f64::from(r).powi(2);
    let inside = |d| dot(d, d) <= rr;
    let start_inside = inside(w);
    let end_offset = delta(c, b);
    let end_inside = inside(end_offset);
    if start_inside && end_inside {
        return Some((0., 1.));
    }
    if dot(v, end_offset) >= 0. && dot(end_offset, end_offset) == rr {
        return Some((1., 1.));
    }
    if dot(v, w) <= 0. && dot(w, w) == rr {
        return Some((0., 0.));
    }
    let mid = dot(v, w) / vv;
    let half = ((rr - dot(w, w)) / vv + mid * mid).sqrt();
    let lo = if start_inside {
        0.
    } else {
        (mid - half).max(0.)
    };
    let hi = if end_inside { 1. } else { (mid + half).min(1.) };
    (half.is_finite() && lo <= hi).then_some((lo, hi))
}

impl GroundEffects {
    /// One entry and one possible exit tick per continuous visit. Do not
    /// renew the entry cost at every waypoint or share ticks across sources.
    pub fn exposure(&self, start: WorldPosition, points: &[Vec3]) -> Option<Exposure> {
        if !valid_route(start, points)
            || self.uncertain.iter().any(|area| {
                segments(start, points)
                    .any(|(a, b)| area.segment_risk(a, b) != GroundEffectRisk::ClearOfObserved)
            })
        {
            return None;
        }
        let mut result = Exposure {
            damage: 0,
            inside_ms: 0,
        };
        for area in &self.areas {
            let mut continuous = false;
            let mut visit = 0.;
            let mut billed = 0;
            for (a, b) in segments(start, points) {
                match area.segment_risk(a, b) {
                    GroundEffectRisk::Unknown => return None,
                    GroundEffectRisk::ClearOfObserved => {
                        continuous = false;
                        continue;
                    }
                    GroundEffectRisk::Intersects => {}
                }
                let d = self
                    .budget
                    .damage
                    .iter()
                    .find(|(source, _)| *source == area.source())?
                    .1;
                let (lo, hi) = interval(a.point, b, area.center.point, area.radius_yards)?;
                if !continuous || lo > 0. {
                    visit = 0.;
                    billed = 0;
                }
                let time = (hi - lo) * f64::from(a.point.distance(b)) * 1000.
                    / f64::from(self.budget.speed?);
                visit += time;
                result.inside_ms = result.inside_ms.checked_add(time.ceil() as u64)?;
                let ticks =
                    ((visit / f64::from(d.min_interval_ms)).ceil() as u64).checked_add(2)?;
                result.damage = result
                    .damage
                    .checked_add((ticks - billed).checked_mul(d.max_per_tick.into())?)?;
                billed = ticks;
                continuous = hi >= 1.;
            }
        }
        Some(result)
    }

    /// Reserve one fifth of maximum health. Count a server-confirmed
    /// absorb once, only if it lasts through the entire checked route.
    pub fn survivable(&self, start: WorldPosition, points: &[Vec3]) -> Option<Exposure> {
        let e = self.exposure(start, points)?;
        if e.damage == 0 {
            return Some(e);
        }
        let (hp, max) = self.budget.health?;
        let ms = segments(start, points)
            .map(|(a, b)| f64::from(a.point.distance(b)))
            .sum::<f64>()
            * 1000.
            / f64::from(self.budget.speed?);
        let absorb = self
            .budget
            .protection
            .filter(|(duration, _)| (*duration as f64) > ms.ceil())
            .map_or(0, |(_, amount)| u64::from(amount));
        (u64::from(hp)
            > e.damage
                .saturating_sub(absorb)
                .checked_add(u64::from(max.div_ceil(5)))?)
        .then_some(e)
    }

    /// Only compare complete, independently checked exits. No partial
    /// segment can authorize entry or supply a safe endpoint.
    pub fn safest_checked_exit<'a>(
        &self,
        start: WorldPosition,
        routes: impl IntoIterator<Item = &'a [Vec3]>,
    ) -> Option<&'a [Vec3]> {
        routes
            .into_iter()
            .filter_map(|route| {
                let end = WorldPosition {
                    point: *route.last()?,
                    ..start
                };
                if self.position_risk(end) != GroundEffectRisk::ClearOfObserved {
                    return None;
                }
                Some((self.survivable(start, route)?, route))
            })
            .min_by_key(|(risk, _)| *risk)
            .map(|(_, route)| route)
    }
}
