use tentacli::plugins::wow::wotlk::realm::object::types::movement::Point3D;
use wow_domain::{Vec3, WorldPosition};
use wow_state::ProtocolObservation;

pub fn point(point: Point3D, map: u32, orientation: f32) -> WorldPosition {
    WorldPosition {
        map,
        point: Vec3::new(point.x, point.y, point.z),
        orientation,
    }
}

pub fn player_position(
    position: WorldPosition,
    moving: bool,
    flags: u32,
    client_time: u32,
) -> ProtocolObservation {
    ProtocolObservation::PlayerPosition {
        position,
        moving,
        flags,
        client_time,
    }
}

/// Conditional WotLK MovementInfo fields, kept separate from the operational pose.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MovementWireFields {
    pub extra_flags: u16,
    pub transport: Option<TransportWireFields>,
    pub pitch: Option<f32>,
    pub fall_time: u32,
    pub jump: Option<[f32; 4]>,
    pub spline_elevation: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransportWireFields {
    pub guid: wow_domain::EntityId,
    pub point: [f32; 4],
    pub time: u32,
    pub seat: u8,
    pub time2: Option<u32>,
}
