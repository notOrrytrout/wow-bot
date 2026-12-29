//! Raw ground-effect observations tied to visible server dynamic objects.
//! This module deliberately does not classify spells or caster hostility.
use serde::{Deserialize, Serialize};
use wow_domain::{EntityId, WorldPosition};

/// A conservative bound for environmental observations. Outlier radii are
/// left unknown, never silently enlarged or clamped into a hazard.
pub const MAX_GROUND_EFFECT_RADIUS_YARDS: f32 = 100.0;

/// Conservative observed envelope for this dynamic object and cast. A single mitigated
/// health change cannot establish a maximum or a minimum tick interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeriodicDamage {
    pub max_per_tick: u32,
    pub min_interval_ms: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroundEffectObservation {
    pub caster: EntityId,
    pub spell_id: u32,
    pub position: WorldPosition,
    pub radius_yards: f32,
    #[serde(default)]
    pub damage: Option<PeriodicDamage>,
    #[serde(default)]
    pub ticks: Option<DamageTicks>,
    /// Server's wrapping game-clock cast time, not a Unix timestamp.
    pub server_cast_time_ms: Option<u32>,
    /// Wall time at which this exact projection was first observed. Re-reading
    /// the adapter's accumulated object cache does not renew freshness.
    pub observed_at_ms: u64,
    /// An explicit wall-clock deadline, if independently reported. Stock
    /// DynamicObject update fields do not supply a duration or deadline.
    pub expires_at_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DamageTicks {
    pub last_ms: u64,
    pub peak: u32,
    pub shortest_ms: Option<u32>,
}

impl GroundEffectObservation {
    /// Receive times estimate cadence. Require two measured intervals.
    /// A burst in the same millisecond cannot establish a usable interval.
    pub fn observe_tick(&mut self, now: u64, gross: u32) {
        let previous = self.ticks;
        let peak = gross
            .max(previous.map_or(0, |t| t.peak))
            .max(self.damage.map_or(0, |d| d.max_per_tick));
        let interval = previous.and_then(|t| u32::try_from(now.checked_sub(t.last_ms)?).ok());
        let shortest =
            interval.map(|ms| ms.min(previous.and_then(|t| t.shortest_ms).unwrap_or(ms)));
        self.ticks = Some(DamageTicks {
            last_ms: now,
            peak,
            shortest_ms: shortest,
        });
        if let Some(ms) = shortest
            && previous.is_some_and(|t| t.shortest_ms.is_some() || self.damage.is_some())
        {
            self.damage = (ms > 0).then_some(PeriodicDamage {
                max_per_tick: peak,
                min_interval_ms: ms.min(self.damage.map_or(ms, |d| d.min_interval_ms)),
            });
        } else if let Some(d) = self.damage.as_mut() {
            d.max_per_tick = peak;
        }
    }

    pub fn is_valid(&self) -> bool {
        self.caster.0 != 0
            && self.spell_id != 0
            && self.position.point.is_finite()
            && self.position.orientation.is_finite()
            && self.radius_yards.is_finite()
            && self.radius_yards > 0.0
            && self.radius_yards <= MAX_GROUND_EFFECT_RADIUS_YARDS
            && self
                .expires_at_ms
                .is_none_or(|end| end > self.observed_at_ms)
    }

    /// Preserve the original timestamp when projecting an unchanged cached
    /// object. A changed source envelope is a new observation; no synthetic
    /// duration is created from the server's wrapping cast-time field.
    pub fn retain_observation_time(&mut self, previous: &Self) {
        if self.caster == previous.caster
            && self.spell_id == previous.spell_id
            && self.position == previous.position
            && self.radius_yards == previous.radius_yards
            && self.server_cast_time_ms == previous.server_cast_time_ms
            && self.expires_at_ms == previous.expires_at_ms
        {
            self.observed_at_ms = previous.observed_at_ms;
            if self.damage.is_none() && self.server_cast_time_ms.is_some() {
                self.damage = previous.damage;
                self.ticks = previous.ticks;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::Vec3;

    fn effect() -> GroundEffectObservation {
        GroundEffectObservation {
            caster: EntityId(7),
            spell_id: 12,
            position: WorldPosition {
                map: 1,
                point: Vec3::new(1., 2., 3.),
                orientation: 0.,
            },
            radius_yards: 8.,
            damage: None,
            ticks: None,
            server_cast_time_ms: Some(0xffff_ffff),
            observed_at_ms: 500,
            expires_at_ms: None,
        }
    }

    #[test]
    fn invalid_envelopes_never_count_as_ground_effects() {
        let mut probe = effect();
        assert!(probe.is_valid());
        for radius in [
            f32::NAN,
            f32::INFINITY,
            0.,
            -1.,
            MAX_GROUND_EFFECT_RADIUS_YARDS + 1.,
        ] {
            probe.radius_yards = radius;
            assert!(!probe.is_valid());
        }
        probe.radius_yards = 8.;
        probe.expires_at_ms = Some(400);
        assert!(!probe.is_valid());
    }

    #[test]
    fn repeated_projection_does_not_renew_observation_or_invent_expiry() {
        let previous = effect();
        let mut current = previous.clone();
        current.observed_at_ms = 800;
        current.retain_observation_time(&previous);
        assert_eq!(current, previous);
        current.observed_at_ms = 1000;
        current.server_cast_time_ms = Some(5);
        current.retain_observation_time(&previous);
        assert_eq!(current.observed_at_ms, 1000);
        assert_eq!(current.expires_at_ms, None);
    }

    #[test]
    fn visible_ground_effect_is_replaced_removed_and_cleared_on_world_change() {
        use crate::{AuthoritativeState, ProtocolObservation, entities::EntityState, reduce};
        let mut state = AuthoritativeState::default();
        let effect = effect();
        let id = EntityId(22);
        let entity = EntityState {
            id,
            position: Some(effect.position),
            ground_effect: Some(Box::new(effect.clone())),
            ..Default::default()
        };
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 1,
                position: Some(effect.position),
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::EntityUpsert {
                entity: entity.clone(),
            },
        );
        assert_eq!(
            state.entities.0[&id].ground_effect.as_deref(),
            Some(&effect)
        );
        // A new server projection no longer providing a valid effect revokes it.
        reduce(
            &mut state,
            ProtocolObservation::EntityUpsert {
                entity: EntityState {
                    ground_effect: None,
                    ..entity.clone()
                },
            },
        );
        assert!(state.entities.0[&id].ground_effect.is_none());
        reduce(
            &mut state,
            ProtocolObservation::EntityUpsert {
                entity: entity.clone(),
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::EntityRemoved { entity: id },
        );
        assert!(!state.entities.0.contains_key(&id));
        reduce(&mut state, ProtocolObservation::EntityUpsert { entity });
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: 1,
                position: WorldPosition {
                    map: 2,
                    ..effect.position
                },
            },
        );
        assert!(!state.entities.0.contains_key(&id));
    }
}
