//! Ground motion observations from the existing Tentacli object processor.
use std::time::Instant;
use tentacli::plugins::wow::wotlk::realm::object::{Object, types::movement::Point3D};
use wow_domain::{
    EntityId, Vec3, WorldPosition,
    binary::{array_at, read_packed_guid, u32_le_at},
};

const MAX_LINEAR_SEGMENTS: u32 = 128;
// Completed, falling, no-spline, parabolic, flying, Catmull-Rom, cyclic,
// animation, frozen or transport-relative motion is not a linear ground path.
const UNSUPPORTED_GEOMETRY: u32 = 0x100
    | 0x200
    | 0x400
    | 0x800
    | 0x2000
    | 0x40000
    | 0x80000
    | 0x100000
    | 0x200000
    | 0x400000
    | 0x800000
    | 0x1000000;

pub(super) struct Motion {
    start: Vec3,
    path: Path,
    received: Instant,
    baseline: Option<(Option<WorldPosition>, MovementEvidence)>,
    frozen_for_death: bool,
}

enum Path {
    Stationary,
    Direct {
        end: Vec3,
        duration_ms: u32,
    },
    AwaitDecoded {
        end: Vec3,
        duration_ms: u32,
        segments: u32,
    },
    Polyline {
        points: Vec<(Vec3, f32)>,
        length: f32,
        duration_ms: u32,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct MovementEvidence {
    raw_position: Option<Vec3>,
    movement_time: Option<u32>,
    spline_id: Option<u32>,
}

impl From<&Object> for MovementEvidence {
    fn from(object: &Object) -> Self {
        let movement = object.movement.as_ref();
        Self {
            raw_position: object
                .position()
                .map(|p| Vec3::new(p.x, p.y, p.z))
                .filter(|p| p.is_finite()),
            movement_time: movement
                .and_then(|m| m.movement_info.as_ref())
                .map(|m| m.time),
            spline_id: movement
                .and_then(|m| m.spline_info.as_ref())
                .map(|s| s.spline_id),
        }
    }
}

fn point(bytes: &[u8], offset: usize) -> Option<Vec3> {
    let coord = |i| Some(f32::from_le_bytes(array_at(bytes, i)?));
    let p = Vec3::new(coord(offset)?, coord(offset + 4)?, coord(offset + 8)?);
    p.is_finite().then_some(p)
}

pub(super) fn parse(bytes: &[u8]) -> Option<(EntityId, Motion)> {
    let mut cursor = 0;
    let id = EntityId(read_packed_guid(bytes, &mut cursor)?);
    let start = point(bytes, cursor + 1)?;
    let kind = *bytes.get(cursor + 17)?;
    cursor += 18;
    let mut path = Path::Stationary;
    if kind != 1 {
        cursor += match kind {
            0 => 0,
            2 => 12,
            3 => 8,
            4 => 4,
            _ => return None,
        };
        let flags = u32_le_at(bytes, cursor)?;
        if flags & UNSUPPORTED_GEOMETRY == 0 {
            let duration_ms = u32_le_at(bytes, cursor + 4)?;
            let segments = u32_le_at(bytes, cursor + 8)?;
            if duration_ms > 0 && (1..=MAX_LINEAR_SEGMENTS).contains(&segments) {
                let end = point(bytes, cursor + 12)?;
                if !start.distance(end).is_finite() {
                    return None;
                }
                path = if segments == 1 {
                    Path::Direct { end, duration_ms }
                } else {
                    // The existing processor owns intermediate coordinate
                    // decoding; only match its same-event output below.
                    Path::AwaitDecoded {
                        end,
                        duration_ms,
                        segments,
                    }
                };
            }
        }
    }
    Some((
        id,
        Motion {
            start,
            path,
            received: Instant::now(),
            baseline: None,
            frozen_for_death: false,
        },
    ))
}

impl Motion {
    /// Only call for the matching unit after the processor handles this same
    /// incoming motion event. The pinned processor updates the path but does
    /// not copy the frame spline ID into the object: that ID can still describe
    /// an earlier object update and cannot corroborate this frame.
    pub(super) fn use_decoded_path(&mut self, object: &Object) {
        let Path::AwaitDecoded {
            end,
            duration_ms,
            segments,
        } = self.path
        else {
            return;
        };
        self.path = Path::Stationary;
        let Some(path) = object
            .movement
            .as_ref()
            .and_then(|m| m.spline_info.as_ref())
            .map(|spline| &spline.path)
        else {
            return;
        };
        let as_vec = |p: &Point3D| Vec3::new(p.x, p.y, p.z);
        if path.len() != (segments as usize) + 1
            || path.first().map(as_vec) != Some(self.start)
            || path.last().map(as_vec) != Some(end)
        {
            return;
        }
        let mut length = 0.;
        let mut previous = self.start;
        let mut points = Vec::with_capacity(path.len());
        points.push((self.start, length));
        for point in path.iter().skip(1).map(as_vec) {
            if !point.is_finite() {
                return;
            }
            length += previous.distance(point);
            if !length.is_finite() {
                return;
            }
            previous = point;
            points.push((point, length));
        }
        self.path = Path::Polyline {
            points,
            length,
            duration_ms,
        };
    }

    fn sample(&self, elapsed_ms: u128) -> Vec3 {
        match &self.path {
            Path::Stationary | Path::AwaitDecoded { .. } => self.start,
            Path::Direct { end, duration_ms } => {
                if elapsed_ms >= u128::from(*duration_ms) {
                    *end
                } else {
                    self.start.step_towards(
                        *end,
                        self.start.distance(*end) * (elapsed_ms as f32 / *duration_ms as f32),
                    )
                }
            }
            Path::Polyline {
                points,
                length,
                duration_ms,
            } => {
                if elapsed_ms >= u128::from(*duration_ms) || *length == 0. {
                    return points.last().map_or(self.start, |(point, _)| *point);
                }
                let distance = *length * (elapsed_ms as f32 / *duration_ms as f32);
                let next = points.partition_point(|(_, cumulative)| *cumulative <= distance);
                if let (Some(&(from, previous)), Some(&(to, _))) =
                    (points.get(next.saturating_sub(1)), points.get(next))
                {
                    from.step_towards(to, distance - previous)
                } else {
                    points.last().map_or(self.start, |(point, _)| *point)
                }
            }
        }
    }

    pub(super) fn apply_to_unit(
        &mut self,
        pos: &mut Option<WorldPosition>,
        map: u32,
        evidence: MovementEvidence,
        dead: bool,
    ) -> bool {
        if !dead && self.frozen_for_death {
            // A reused unit GUID is not still at the previous corpse's pose.
            return false;
        }
        // Object updates can repeat the old spawn position on health changes.
        // A fresh object pose/timestamp or new spline identity takes precedence.
        if pos.is_some_and(|position| position.map != map)
            || *self.baseline.get_or_insert((*pos, evidence)) != (*pos, evidence)
        {
            return false;
        }
        let point = self.sample(self.received.elapsed().as_millis());
        if !point.is_finite() {
            return false;
        }
        if dead && !self.frozen_for_death {
            // A health-only death update can still carry the old spawn pose.
            // Keep the projected death-site without advancing a dead unit
            // along the rest of its previous spline.
            self.start = point;
            self.path = Path::Stationary;
            self.frozen_for_death = true;
        }
        *pos = Some(WorldPosition {
            point,
            map,
            orientation: pos.map_or(0., |p| p.orientation),
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn parsed_linear_turn_advances_by_server_duration_and_stop_supersedes_it() {
        use std::collections::BTreeMap;
        use tentacli::plugins::wow::wotlk::realm::object::{
            Object, ObjectMap, ObjectTypeId,
            types::{
                packed_guid::PackedGuid,
                update_data::ObjectTypeMask,
                update_fields::{FieldValue, UnitField},
            },
        };
        use wow_state::entities::{EntityKind, EntityState};

        let mut runtime = super::super::ObjectObservationRuntime::new().unwrap();
        let guid = PackedGuid(42);
        let entity = EntityId(42);
        let unit = Object {
            guid,
            object_type_id: ObjectTypeId::Unit,
            object_type_mask: ObjectTypeMask::OBJECT | ObjectTypeMask::UNIT,
            movement: None,
            object_fields: BTreeMap::new(),
            unit_fields: BTreeMap::new(),
            player_fields: BTreeMap::new(),
            item_fields: BTreeMap::new(),
            container_fields: BTreeMap::new(),
            game_object_fields: BTreeMap::new(),
            dynamic_object_fields: BTreeMap::new(),
            corpse_fields: BTreeMap::new(),
        };
        runtime
            .context
            .write()
            .await
            .get_mut::<ObjectMap>()
            .unwrap()
            .insert(guid, unit);
        runtime.known.insert(
            entity,
            EntityState {
                id: entity,
                kind: EntityKind::Unit,
                ..Default::default()
            },
        );

        let mut fixture = vec![1, 42, 0];
        fixture.extend([0; 17]);
        fixture[15..19].copy_from_slice(&51_u32.to_le_bytes());
        fixture.extend(0_u32.to_le_bytes());
        fixture.extend(1000_u32.to_le_bytes());
        fixture.extend(2_u32.to_le_bytes());
        for coordinate in [10_f32, 20., 0.] {
            fixture.extend(coordinate.to_le_bytes());
        }
        // Existing Tentacli decoder's captured-fixture format: one point at
        // (10, 0, 0) between the origin and the final position (10, 20, 0).
        fixture.extend(((-20_i32 as u32 & 0x7ff) | (40_u32 << 11)).to_le_bytes());
        runtime.observe(0x00dd, &fixture).await.unwrap();
        let motion = &runtime.motion[&entity];
        assert_eq!(motion.sample(250), Vec3::new(7.5, 0., 0.));
        assert_eq!(motion.sample(500), Vec3::new(10., 5., 0.));
        assert_eq!(motion.sample(750), Vec3::new(10., 12.5, 0.));
        assert_eq!(motion.sample(1500), Vec3::new(10., 20., 0.));

        // Processor failure must not retime an older spline with the same
        // start/end and count, even when the new header parses successfully.
        let mut incomplete = fixture[..44].to_vec();
        incomplete[15..19].copy_from_slice(&52_u32.to_le_bytes());
        incomplete[24..28].copy_from_slice(&2000_u32.to_le_bytes());
        assert!(runtime.observe(0x00dd, &incomplete).await.is_err());
        assert_eq!(runtime.motion[&entity].sample(500), Vec3::new(10., 5., 0.));

        // A complete new frame with those same endpoints but another turn
        // must replace the old geometry, not rely on the retained object ID.
        fixture[15..19].copy_from_slice(&53_u32.to_le_bytes());
        fixture[44..48].copy_from_slice(&(20_u32 | ((-40_i32 as u32 & 0x7ff) << 11)).to_le_bytes());
        runtime.observe(0x00dd, &fixture).await.unwrap();
        assert_eq!(runtime.motion[&entity].sample(500), Vec3::new(0., 15., 0.));

        // A health-only object update has no fresh pose. The dead mob should
        // stay at the end of its observed route, not return to the old spawn.
        runtime.motion.get_mut(&entity).unwrap().received =
            Instant::now() - std::time::Duration::from_secs(2);
        {
            let mut guard = runtime.context.write().await;
            let object = guard
                .get_mut::<ObjectMap>()
                .unwrap()
                .get_mut(&guid)
                .unwrap();
            object
                .unit_fields
                .insert(UnitField::Health, FieldValue::Integer(0));
            object
                .unit_fields
                .insert(UnitField::MaxHealth, FieldValue::Integer(100));
        }
        runtime.observe(0x0001, &[]).await.unwrap();
        assert!(runtime.known[&entity].is_dead());
        let corpse = runtime.known[&entity].position.unwrap();
        assert_eq!(corpse.point, Vec3::new(10., 20., 0.));
        assert!(runtime.motion[&entity].frozen_for_death);
        runtime.observe(0x0001, &[]).await.unwrap();
        assert_eq!(runtime.known[&entity].position, Some(corpse));
        {
            let mut guard = runtime.context.write().await;
            let object = guard
                .get_mut::<ObjectMap>()
                .unwrap()
                .get_mut(&guid)
                .unwrap();
            object
                .unit_fields
                .insert(UnitField::Health, FieldValue::Integer(100));
        }

        fixture.truncate(20);
        fixture[3..7].copy_from_slice(&10_f32.to_le_bytes());
        fixture[7..11].copy_from_slice(&6_f32.to_le_bytes());
        fixture[19] = 1;
        runtime.observe(0x00dd, &fixture).await.unwrap();
        assert_eq!(runtime.motion[&entity].sample(1500), Vec3::new(10., 6., 0.));
        assert_eq!(
            runtime.known[&entity].position.unwrap().point,
            Vec3::new(10., 6., 0.)
        );
    }

    #[tokio::test]
    async fn corpse_location_credited_death_freezes_existing_victim_model_until_fresh_pose() {
        use std::collections::BTreeMap;
        use tentacli::plugins::wow::wotlk::realm::object::{
            Object, ObjectMap, ObjectTypeId,
            types::{
                movement::{
                    Movement, MovementExtraFlags, MovementFlags, MovementInfo, OrientedPoint3D,
                    Point3D,
                },
                packed_guid::PackedGuid,
                update_data::ObjectTypeMask,
                update_fields::{FieldValue, UnitField},
            },
        };
        let mut runtime = super::super::ObjectObservationRuntime::new().unwrap();
        runtime
            .set_world(WorldPosition::default(), Some(EntityId(1)))
            .unwrap();
        let guid = PackedGuid(42);
        let entity = EntityId(42);
        let unit = Object {
            guid,
            object_type_id: ObjectTypeId::Unit,
            object_type_mask: ObjectTypeMask::OBJECT | ObjectTypeMask::UNIT,
            movement: None,
            object_fields: BTreeMap::new(),
            unit_fields: [
                (UnitField::Health, FieldValue::Integer(1)),
                (UnitField::MaxHealth, FieldValue::Integer(100)),
            ]
            .into_iter()
            .collect(),
            player_fields: BTreeMap::new(),
            item_fields: BTreeMap::new(),
            container_fields: BTreeMap::new(),
            game_object_fields: BTreeMap::new(),
            dynamic_object_fields: BTreeMap::new(),
            corpse_fields: BTreeMap::new(),
        };
        runtime
            .context
            .write()
            .await
            .get_mut::<ObjectMap>()
            .unwrap()
            .insert(guid, unit);
        runtime.observe(0, &[]).await.unwrap();
        // Existing local decoded linear-turn packet fixture, no game action.
        let mut fixture = vec![1, 42, 0];
        fixture.extend([0; 17]);
        fixture[15..19].copy_from_slice(&51_u32.to_le_bytes());
        fixture.extend(0_u32.to_le_bytes());
        fixture.extend(1000_u32.to_le_bytes());
        fixture.extend(2_u32.to_le_bytes());
        for coordinate in [10_f32, 20., 0.] {
            fixture.extend(coordinate.to_le_bytes());
        }
        fixture.extend(((-20_i32 as u32 & 0x7ff) | (40_u32 << 11)).to_le_bytes());
        runtime.observe(0x00dd, &fixture).await.unwrap();
        runtime.motion.get_mut(&entity).unwrap().received =
            Instant::now() - std::time::Duration::from_secs(2);
        runtime.observe(0, &[]).await.unwrap();
        let modeled = runtime.known[&entity].position.unwrap();
        assert_eq!(modeled.point, Vec3::new(10., 20., 0.));
        runtime
            .apply_server_observation(&wow_state::ProtocolObservation::CreatureKilled {
                killer: EntityId(1),
                victim: entity,
            })
            .await;
        runtime.observe(0, &[]).await.unwrap();
        assert!(runtime.known[&entity].is_dead());
        assert_eq!(
            runtime.known[&entity].position,
            Some(modeled),
            "retain the existing validated victim model, not stale raw spawn or no position"
        );
        assert!(runtime.motion[&entity].frozen_for_death);
        runtime.observe(0, &[]).await.unwrap();
        assert_eq!(runtime.known[&entity].position, Some(modeled));
        // A newer actual object position and movement timestamp must win.
        let corrected = Point3D {
            x: 12.,
            y: 25.,
            z: 1.,
        };
        {
            let mut guard = runtime.context.write().await;
            let object = guard
                .get_mut::<ObjectMap>()
                .unwrap()
                .get_mut(&guid)
                .unwrap();
            object.movement = Some(Movement {
                movement_info: Some(MovementInfo {
                    movement_flags: MovementFlags::default(),
                    movement_extra_flags: MovementExtraFlags::default(),
                    time: 987,
                    location: OrientedPoint3D {
                        point: corrected,
                        direction: 0.,
                    },
                    taxi_info: None,
                    pitch: None,
                    fall_time: 0,
                    jump_info: None,
                    spline_elevation: None,
                }),
                ..Default::default()
            });
        }
        runtime.observe(0, &[]).await.unwrap();
        assert_eq!(
            runtime.known[&entity].position.unwrap().point,
            Vec3::new(12., 25., 1.)
        );
        assert!(!runtime.motion.contains_key(&entity));
        {
            let mut guard = runtime.context.write().await;
            guard
                .get_mut::<ObjectMap>()
                .unwrap()
                .get_mut(&guid)
                .unwrap()
                .unit_fields
                .insert(UnitField::Health, FieldValue::Integer(1));
        }
        runtime.observe(0, &[]).await.unwrap();
        assert!(!runtime.known[&entity].is_dead());
        assert!(!runtime.motion.contains_key(&entity));
    }

    #[test]
    fn unchanged_projection_with_new_movement_time_invalidates_the_overlay() {
        let mut body = vec![1, 42, 0];
        body.extend([0; 17]);
        body.extend(0_u32.to_le_bytes());
        body.extend(1000_u32.to_le_bytes());
        body.extend(1_u32.to_le_bytes());
        body.extend(10_f32.to_le_bytes());
        body.extend([0; 8]);
        let (_, mut motion) = parse(&body).unwrap();
        let base = Some(WorldPosition::default());
        let evidence = MovementEvidence {
            movement_time: Some(41),
            ..Default::default()
        };
        let mut first = base;
        assert!(motion.apply_to_unit(&mut first, 0, evidence, false));
        let mut fresh = base;
        assert!(!motion.apply_to_unit(
            &mut fresh,
            0,
            MovementEvidence {
                movement_time: Some(42),
                ..evidence
            },
            false,
        ));
        assert_eq!(fresh, base);
    }

    #[test]
    fn non_linear_or_unbounded_paths_do_not_start_a_ground_projection() {
        let mut body = vec![1, 42, 0];
        body.extend([0; 17]);
        body.extend(0x80000_u32.to_le_bytes()); // cyclic geometry
        body.extend(1000_u32.to_le_bytes());
        body.extend(1_u32.to_le_bytes());
        body.extend(10_f32.to_le_bytes());
        body.extend([0; 8]);
        let (_, cyclic) = parse(&body).unwrap();
        assert_eq!(cyclic.sample(1500), Vec3::default());
        body[20..24].copy_from_slice(&0_u32.to_le_bytes());
        body[28..32].copy_from_slice(&(MAX_LINEAR_SEGMENTS + 1).to_le_bytes());
        let (_, oversized) = parse(&body).unwrap();
        assert_eq!(oversized.sample(1500), Vec3::default());
    }

    #[test]
    fn tracks_motion_stop_and_new_object_position() {
        let mut body = vec![1, 42, 0];
        body.extend([0; 17]);
        body.extend(0u32.to_le_bytes());
        body.extend(1000u32.to_le_bytes());
        body.extend(1u32.to_le_bytes());
        body.extend(10f32.to_le_bytes());
        body.extend([0; 8]);
        for n in 0..body.len() {
            assert!(parse(&body[..n]).is_none());
        }
        let (id, m) = parse(&body).unwrap();
        assert_eq!(id, EntityId(42));
        assert_eq!(m.sample(500).x, 5.);
        assert_eq!(m.sample(1500).x, 10.);
        body[19] = 1;
        let (_, mut stop) = parse(&body[..20]).unwrap();
        let mut pos = None;
        assert!(stop.apply_to_unit(&mut pos, 0, MovementEvidence::default(), false));
        assert_eq!(pos.unwrap().point.x, 0.);
        pos.as_mut().unwrap().point.x = 6.;
        assert!(!stop.apply_to_unit(&mut pos, 0, MovementEvidence::default(), false));
    }
}
