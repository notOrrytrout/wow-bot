use serde::{Deserialize, Serialize};
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}
impl Vec3 {
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }
    pub fn distance(self, other: Self) -> f32 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        let dz = self.z - other.z;
        let squared = dx * dx + dy * dy + dz * dz;
        if squared.is_normal()
            || (dx == 0.0 && dy == 0.0 && dz == 0.0)
            || !self.is_finite()
            || !other.is_finite()
        {
            return squared.sqrt();
        }

        // Widen the differences before squaring if f32 lost range.
        let dx = f64::from(self.x) - f64::from(other.x);
        let dy = f64::from(self.y) - f64::from(other.y);
        let dz = f64::from(self.z) - f64::from(other.z);
        (dx * dx + dy * dy + dz * dz).sqrt() as f32
    }
    /// Limit the full displacement, including elevation changes on slopes.
    pub fn step_towards(self, target: Self, limit: f32) -> Self {
        let distance = self.distance(target);
        if distance <= limit || !distance.is_finite() {
            return target;
        }
        let scale = limit.max(0.0) / distance;
        Self::new(
            (target.x - self.x).mul_add(scale, self.x),
            (target.y - self.y).mul_add(scale, self.y),
            (target.z - self.z).mul_add(scale, self.z),
        )
    }
    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.z.is_finite()
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorldPosition {
    pub map: u32,
    pub point: Vec3,
    pub orientation: f32,
}

#[cfg(test)]
mod tests {
    use super::Vec3;

    #[test]
    fn distance_preserves_large_and_small_representable_values() {
        let origin = Vec3::default();
        assert_eq!(origin.distance(Vec3::new(3.0, 4.0, 12.0)), 13.0);
        assert_eq!(origin.distance(Vec3::new(1.0e20, 0.0, 0.0)), 1.0e20);
        assert_eq!(
            origin.distance(Vec3::new(0.0, 0.0, f32::MIN_POSITIVE)),
            f32::MIN_POSITIVE
        );
    }
}
