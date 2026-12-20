//! WotLK SMSG_MONSTER_MOVE, as written by MovementPacketBuilder.
use std::time::Instant;
use wow_domain::{
    EntityId, Vec3, WorldPosition,
    binary::{array_at, read_packed_guid, u32_le_at},
};

pub(super) struct Motion {
    start: Vec3,
    segment: Option<(Vec3, u32)>,
    received: Instant,
    baseline: Option<Option<WorldPosition>>,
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
    let mut segment = None;
    if kind != 1 {
        cursor += match kind {
            0 => 0,
            2 => 12,
            3 => 8,
            4 => 4,
            _ => return None,
        };
        let flags = u32_le_at(bytes, cursor)?;
        // Only interpolate a single linear ground segment. For curves and jumps
        // use the reported origin until a fresh movement or stop arrives.
        if flags & (0x200 | 0x800 | 0x2000 | 0x40000 | 0x200000) == 0 {
            let ms = u32_le_at(bytes, cursor + 4)?;
            if u32_le_at(bytes, cursor + 8)? == 1 && ms > 0 {
                segment = Some((point(bytes, cursor + 12)?, ms));
            }
        }
    }
    Some((
        id,
        Motion {
            start,
            segment,
            received: Instant::now(),
            baseline: None,
        },
    ))
}

impl Motion {
    fn sample(&self, elapsed_ms: u128) -> Vec3 {
        let Some((end, ms)) = self.segment else {
            return self.start;
        };
        if elapsed_ms >= u128::from(ms) {
            return end;
        }
        self.start.step_towards(
            end,
            self.start.distance(end) * (elapsed_ms as f32 / ms as f32),
        )
    }
    pub(super) fn apply(&mut self, pos: &mut Option<WorldPosition>, map: u32) -> bool {
        // Object updates can repeat the old spawn position on health changes.
        if *self.baseline.get_or_insert(*pos) != *pos {
            return false;
        }
        let point = self.sample(self.received.elapsed().as_millis());
        if !point.is_finite() {
            return false;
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
        assert!(stop.apply(&mut pos, 0));
        assert_eq!(pos.unwrap().point.x, 0.);
        pos.as_mut().unwrap().point.x = 6.;
        assert!(!stop.apply(&mut pos, 0));
    }
}
