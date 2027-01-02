use std::f32::consts::{PI, TAU};

const MELEE_FACING_TOLERANCE: f32 = PI / 6.0;
const INTERACTION_FACING_TOLERANCE: f32 = PI / 4.0;
const CAST_FACING_TOLERANCE: f32 = PI / 9.0;
const INTERACTION_MAX_RANGE: f32 = 5.0;
const INTERACTION_APPROACH_RANGE: f32 = 4.0;
// True reward/turn-in stages use the smaller local arrival envelope.
pub const TURN_IN_INTERACTION_MAX_RANGE: f32 = 3.75;
const TURN_IN_INTERACTION_APPROACH_RANGE: f32 = 3.0;
pub(crate) const TURN_IN_NPC_FRONT_TOLERANCE: f32 = 0.6;
// Keep the corpse approach inside the server interaction limit.
const CORPSE_LOOT_SAFE_RANGE: f32 = 2.5;
pub const NPC_FRONT_STANDOFF: f32 = 2.0;
const NPC_FRONT_TOLERANCE: f32 = 0.8;
const MOB_REAR_STANDOFF: f32 = 3.0;
const MOB_REAR_TOLERANCE: f32 = 1.0;
const MOB_MELEE_MAX_RANGE: f32 = 5.0;
const MOB_MELEE_APPROACH_RANGE: f32 = 4.0;
const MOB_CAST_MAX_RANGE: f32 = 20.0;
const MOB_CAST_APPROACH_RANGE: f32 = 18.0;

use wow_domain::{
    EntityId, FacingRequirement, GameplayCommand, LineOfSightRequirement, MovementRequirement,
    Vec3, WorldPosition,
};
use wow_state::Snapshot;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CorpseLootCheck {
    Ready,
    MissingTarget,
    NotCreature,
    NotDead,
    MissingPosition,
    MissingMover,
    DifferentMap,
    OutOfRange,
}

/// Check the authoritative state that AzerothCore requires before it accepts
/// a corpse loot request. Use a conservative 3-D center distance so vertical
/// separation cannot pass a ground-only range check by mistake.
pub fn check_corpse_loot(snapshot: &Snapshot, target: EntityId) -> CorpseLootCheck {
    let Some(entity) = snapshot.state.entities.0.get(&target) else {
        return CorpseLootCheck::MissingTarget;
    };
    if entity.kind != wow_state::entities::EntityKind::Unit {
        return CorpseLootCheck::NotCreature;
    }
    if !entity.is_dead() {
        return CorpseLootCheck::NotDead;
    }
    let Some(position) = entity.position else {
        return CorpseLootCheck::MissingPosition;
    };
    let Some(mover) = active_mover(snapshot) else {
        return CorpseLootCheck::MissingMover;
    };
    if mover.map != position.map {
        return CorpseLootCheck::DifferentMap;
    }
    if wow_domain::distance::Yards::between(mover.point, position.point)
        .is_none_or(|distance| distance.0 > CORPSE_LOOT_SAFE_RANGE)
    {
        return CorpseLootCheck::OutOfRange;
    }
    CorpseLootCheck::Ready
}

/// Shared spatial contract for a targeted action. Mission code selects the
/// semantic action; this module owns reusable positioning prerequisites.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpatialProfile {
    pub target: EntityId,
    pub minimum_range: f32,
    pub maximum_range: f32,
    pub approach_range: f32,
    pub facing_tolerance: Option<f32>,
    pub requires_line_of_sight: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LineOfSightStatus {
    Unknown,
    Clear,
    Blocked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServerRangeCorrection {
    MoveCloser,
    MoveFarther,
}

fn quest_turn_in_giver(command: &GameplayCommand) -> Option<EntityId> {
    match command {
        GameplayCommand::TurnInQuest { giver, .. }
        | GameplayCommand::RequestQuestReward { giver, .. }
        | GameplayCommand::ChooseQuestReward { giver, .. } => Some(*giver),
        _ => None,
    }
}

pub fn profile(command: &GameplayCommand) -> Option<SpatialProfile> {
    if let Some(target) = quest_turn_in_giver(command) {
        return Some(SpatialProfile {
            target,
            minimum_range: 0.,
            maximum_range: TURN_IN_INTERACTION_MAX_RANGE,
            approach_range: TURN_IN_INTERACTION_APPROACH_RANGE,
            facing_tolerance: Some(INTERACTION_FACING_TOLERANCE),
            requires_line_of_sight: true,
        });
    }
    let (
        target,
        minimum_range,
        maximum_range,
        approach_range,
        facing_tolerance,
        requires_line_of_sight,
    ) = match command {
        GameplayCommand::Attack(target) => (
            *target,
            0.0,
            MOB_MELEE_MAX_RANGE,
            MOB_MELEE_APPROACH_RANGE,
            Some(MELEE_FACING_TOLERANCE),
            true,
        ),
        GameplayCommand::Loot(target)
        | GameplayCommand::UseGameObject(target)
        | GameplayCommand::CastGameObject { target, .. }
        | GameplayCommand::GatherResource { target, .. }
        | GameplayCommand::SkinCorpse { target, .. } => (
            *target,
            0.0,
            INTERACTION_MAX_RANGE,
            CORPSE_LOOT_SAFE_RANGE,
            None,
            false,
        ),
        GameplayCommand::Interact(target)
        | GameplayCommand::Gather(target)
        | GameplayCommand::EnterVehicle(target)
        | GameplayCommand::UseItem {
            target: Some(target),
            ..
        }
        | GameplayCommand::UseItemInstance {
            target: Some(target),
            ..
        }
        | GameplayCommand::AcceptQuest { giver: target, .. }
        | GameplayCommand::VendorBuy { vendor: target, .. }
        | GameplayCommand::VendorList { vendor: target }
        | GameplayCommand::VendorSell { vendor: target, .. } => (
            *target,
            0.0,
            INTERACTION_MAX_RANGE,
            INTERACTION_APPROACH_RANGE,
            Some(INTERACTION_FACING_TOLERANCE),
            true,
        ),
        GameplayCommand::BankActivate { banker } => (
            *banker,
            0.0,
            INTERACTION_MAX_RANGE,
            INTERACTION_APPROACH_RANGE,
            Some(INTERACTION_FACING_TOLERANCE),
            true,
        ),
        GameplayCommand::RepairEquipment { vendor } => (
            *vendor,
            0.0,
            INTERACTION_MAX_RANGE,
            INTERACTION_APPROACH_RANGE,
            None,
            true,
        ),
        GameplayCommand::Cast {
            target: Some(target),
            ..
        } => (
            *target,
            0.0,
            MOB_CAST_MAX_RANGE,
            MOB_CAST_APPROACH_RANGE,
            Some(CAST_FACING_TOLERANCE),
            true,
        ),
        GameplayCommand::MaintainBuff { target, .. }
        | GameplayCommand::VehicleCast {
            target: Some(target),
            ..
        } => (
            *target,
            0.0,
            MOB_CAST_MAX_RANGE,
            MOB_CAST_APPROACH_RANGE,
            Some(CAST_FACING_TOLERANCE),
            true,
        ),
        _ => return None,
    };
    Some(SpatialProfile {
        target,
        minimum_range,
        maximum_range,
        approach_range,
        facing_tolerance,
        requires_line_of_sight,
    })
}

// Use a single snapshot-aware range calculation for known targeted casts.
fn effective_profile(snapshot: &Snapshot, command: &GameplayCommand) -> Option<SpatialProfile> {
    let mut profile = profile(command)?;
    if let GameplayCommand::Cast {
        spell,
        target: Some(_),
    } = command
    {
        let hostile = snapshot.state.entities.0.get(&profile.target)?.hostile;
        let band = spell_range_band(*spell, hostile);
        profile.minimum_range = band.minimum;
        profile.maximum_range = band.maximum;
        profile.approach_range = band.preferred;
    }
    Some(profile)
}

pub fn active_mover(snapshot: &Snapshot) -> Option<WorldPosition> {
    snapshot
        .state
        .control
        .active_position(snapshot.state.position.player)
}

pub fn target_position(snapshot: &Snapshot, target: EntityId) -> Option<WorldPosition> {
    snapshot.state.entities.0.get(&target)?.position
}

/// Return a movement requirement that places the bot within melee reach.
pub fn mob_melee_approach_requirement(
    mover: WorldPosition,
    target: WorldPosition,
) -> Option<MovementRequirement> {
    range_band_requirement(
        mover,
        target,
        RangeBand {
            minimum: 0.0,
            maximum: MOB_MELEE_MAX_RANGE,
            preferred: MOB_MELEE_APPROACH_RANGE,
        },
    )
}

/// Return a movement requirement that places the bot inside its ranged cast envelope.
pub fn mob_cast_approach_requirement(
    mover: WorldPosition,
    target: WorldPosition,
) -> Option<MovementRequirement> {
    range_band_requirement(
        mover,
        target,
        RangeBand {
            minimum: 0.0,
            maximum: MOB_CAST_MAX_RANGE,
            preferred: MOB_CAST_APPROACH_RANGE,
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RangeBand {
    pub minimum: f32,
    pub maximum: f32,
    pub preferred: f32,
}

/// Return the configured range band for a known movement spell.
pub fn spell_range_band(spell: u32, hostile_target: bool) -> RangeBand {
    wow_policy::combat::spells::range_for(spell, hostile_target)
        .map(|(minimum, maximum)| RangeBand {
            minimum,
            maximum,
            preferred: preferred_approach_range(minimum, maximum),
        })
        .unwrap_or(RangeBand {
            minimum: 0.0,
            maximum: MOB_CAST_MAX_RANGE,
            preferred: MOB_CAST_APPROACH_RANGE,
        })
}

/// Return a movement requirement that places the bot inside a spell's range band.
pub fn targeted_spell_approach_requirement(
    mover: WorldPosition,
    target: WorldPosition,
    spell: u32,
    hostile_target: bool,
) -> Option<MovementRequirement> {
    range_band_requirement(mover, target, spell_range_band(spell, hostile_target))
}

/// Return a movement requirement that places the bot in the target's rear arc.
pub fn mob_behind_approach_requirement(
    mover: WorldPosition,
    target: WorldPosition,
) -> Option<MovementRequirement> {
    if mover.map != target.map {
        return None;
    }
    let destination = target_approach_point(target, PI, MOB_REAR_STANDOFF)?;
    (mover.point.distance(destination) > MOB_REAR_TOLERANCE).then_some(MovementRequirement {
        destination,
        acceptable_range: MOB_REAR_TOLERANCE,
    })
}

fn preferred_approach_range(minimum: f32, maximum: f32) -> f32 {
    (maximum - 2.0).max(minimum).min(maximum)
}

fn range_band_requirement(
    mover: WorldPosition,
    target: WorldPosition,
    band: RangeBand,
) -> Option<MovementRequirement> {
    range_band_requirement_with_metric(mover, target, band, true)
}

fn range_band_requirement_with_metric(
    mover: WorldPosition,
    target: WorldPosition,
    band: RangeBand,
    three_dimensional: bool,
) -> Option<MovementRequirement> {
    if mover.map != target.map
        || !mover.point.is_finite()
        || !target.point.is_finite()
        || !band.minimum.is_finite()
        || !band.maximum.is_finite()
        || !band.preferred.is_finite()
        || band.minimum < 0.0
        || band.maximum < band.minimum
        || band.preferred < band.minimum
        || band.preferred > band.maximum
    {
        return None;
    }
    let horizontal_distance =
        (target.point.x - mover.point.x).hypot(target.point.y - mover.point.y);
    let vertical_distance = if three_dimensional {
        mover.point.z - target.point.z
    } else {
        0.0
    };
    let distance = if three_dimensional {
        mover.point.distance(target.point)
    } else {
        horizontal_distance
    };
    if distance > band.maximum {
        Some(MovementRequirement {
            destination: target.point,
            acceptable_range: band.preferred,
        })
    } else if distance < band.minimum {
        let retreat_range = (band.minimum + 2.0).min((band.minimum + band.maximum) / 2.0);
        let horizontal_retreat = (retreat_range * retreat_range
            - vertical_distance * vertical_distance)
            .max(0.0)
            .sqrt();
        let (ux, uy) = if horizontal_distance < 0.001 {
            if !mover.orientation.is_finite() {
                return None;
            }
            (mover.orientation.cos(), mover.orientation.sin())
        } else {
            (
                (mover.point.x - target.point.x) / horizontal_distance,
                (mover.point.y - target.point.y) / horizontal_distance,
            )
        };
        Some(MovementRequirement {
            destination: Vec3::new(
                target.point.x + ux * horizontal_retreat,
                target.point.y + uy * horizontal_retreat,
                mover.point.z,
            ),
            acceptable_range: 0.75,
        })
    } else {
        None
    }
}

/// Return a safe interaction point in the direction an NPC faces.
pub fn npc_front_approach_point(target: WorldPosition, standoff: f32) -> Option<Vec3> {
    target_approach_point(target, 0.0, standoff)
}

/// Return the first NPC approach destination that passes the caller's safety
/// check. Try the NPC's front first, then nearby sides, then its rear.
pub fn first_safe_npc_approach_point(
    target: WorldPosition,
    standoff: f32,
    mut is_safe: impl FnMut(Vec3) -> Option<Vec3>,
) -> Option<Vec3> {
    npc_approach_points(target, standoff).find_map(&mut is_safe)
}

pub(crate) fn npc_approach_points(
    target: WorldPosition,
    standoff: f32,
) -> impl Iterator<Item = Vec3> {
    const APPROACH_ANGLE_OFFSETS: [f32; 8] = [
        0.0,
        PI / 4.0,
        -PI / 4.0,
        PI / 2.0,
        -PI / 2.0,
        3.0 * PI / 4.0,
        -3.0 * PI / 4.0,
        PI,
    ];

    APPROACH_ANGLE_OFFSETS
        .into_iter()
        .filter_map(move |offset| target_approach_point(target, offset, standoff))
}

fn target_approach_point(target: WorldPosition, angle_offset: f32, standoff: f32) -> Option<Vec3> {
    if !target.point.is_finite()
        || !target.orientation.is_finite()
        || !angle_offset.is_finite()
        || !standoff.is_finite()
    {
        return None;
    }
    let orientation = target.orientation + angle_offset;
    Some(Vec3::new(
        target.point.x + orientation.cos() * standoff,
        target.point.y + orientation.sin() * standoff,
        target.point.z,
    ))
}

fn requires_npc_front_approach(command: &GameplayCommand) -> bool {
    quest_turn_in_giver(command).is_some()
        || matches!(
            command,
            GameplayCommand::Interact(_)
                | GameplayCommand::AcceptQuest { .. }
                | GameplayCommand::VendorBuy { .. }
                | GameplayCommand::VendorList { .. }
                | GameplayCommand::VendorSell { .. }
        )
}

pub fn npc_front_approach_target(command: &GameplayCommand) -> Option<EntityId> {
    if requires_npc_front_approach(command) {
        profile(command).map(|profile| profile.target)
    } else {
        None
    }
}

/// Exact contact identity admitted by the lane's checked NPC approach, not an
/// arbitrary option available to callers of the ordinary validator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct QuestContact {
    pub quest: u32,
    pub giver: EntityId,
    pub target: WorldPosition,
    pub point: Vec3,
}

pub(crate) fn quest_contact_position_valid(player: WorldPosition, contact: &QuestContact) -> bool {
    player.map == contact.target.map
        && player.point.distance(contact.point) <= TURN_IN_NPC_FRONT_TOLERANCE
        && player.point.distance(contact.target.point) <= TURN_IN_INTERACTION_MAX_RANGE
}

pub(crate) fn arrived_quest_contact(
    snapshot: &Snapshot,
    command: &GameplayCommand,
    contact: &QuestContact,
) -> bool {
    let matches = match command {
        GameplayCommand::TurnInQuest { quest, giver }
        | GameplayCommand::RequestQuestReward { quest, giver }
        | GameplayCommand::ChooseQuestReward { quest, giver, .. } => {
            *quest == contact.quest && *giver == contact.giver
        }
        _ => false,
    };
    matches
        && snapshot.state.session.in_world
        && snapshot.state.control.mover.is_none()
        && !snapshot.state.position.moving
        && snapshot
            .state
            .quests
            .active
            .get(&contact.quest)
            .is_some_and(|q| q.complete)
        && snapshot
            .state
            .entities
            .0
            .get(&contact.giver)
            .is_some_and(|e| {
                e.kind == wow_state::entities::EntityKind::Unit
                    && e.interactable
                    && !e.hostile
                    && !e.is_dead()
                    && e.position == Some(contact.target)
            })
        && active_mover(snapshot)
            .is_some_and(|player| quest_contact_position_valid(player, contact))
}

fn is_self_targeted_command(snapshot: &Snapshot, command: &GameplayCommand) -> bool {
    let Some(player) = snapshot.state.session.character_guid.map(EntityId) else {
        return false;
    };
    match command {
        GameplayCommand::MaintainBuff { target, .. } => *target == player,
        GameplayCommand::UseItemInstance {
            target: Some(target),
            ..
        }
        | GameplayCommand::UseItem {
            target: Some(target),
            ..
        }
        | GameplayCommand::Cast {
            target: Some(target),
            ..
        } => *target == player,
        _ => false,
    }
}

pub fn movement_requirement(
    snapshot: &Snapshot,
    command: &GameplayCommand,
) -> Option<MovementRequirement> {
    if is_self_targeted_command(snapshot, command) {
        return None;
    }
    let profile = effective_profile(snapshot, command)?;
    let mover = active_mover(snapshot)?;
    let target = target_position(snapshot, profile.target)?;
    if mover.map != target.map {
        return None;
    }
    if requires_npc_front_approach(command) {
        let destination = npc_front_approach_point(target, NPC_FRONT_STANDOFF)?;
        let tolerance = if quest_turn_in_giver(command).is_some() {
            TURN_IN_NPC_FRONT_TOLERANCE
        } else {
            NPC_FRONT_TOLERANCE
        };
        (movement_distance(snapshot, mover.point, destination) > tolerance).then_some(
            MovementRequirement {
                destination,
                acceptable_range: tolerance,
            },
        )
    } else if matches!(command, GameplayCommand::Loot(_)) {
        loot_approach_requirement(mover, target, profile)
    } else {
        range_band_requirement_with_metric(
            mover,
            target,
            RangeBand {
                minimum: profile.minimum_range,
                maximum: profile.maximum_range,
                preferred: profile.approach_range,
            },
            movement_uses_3d_distance(snapshot),
        )
    }
}

/// The same immutable target and range band used by the ring generator.
pub(crate) fn combat_approach_context(
    snapshot: &Snapshot,
    command: &GameplayCommand,
) -> Option<(WorldPosition, WorldPosition, RangeBand)> {
    let profile = effective_profile(snapshot, command)?;
    if !matches!(
        command,
        GameplayCommand::Attack(_)
            | GameplayCommand::Cast {
                target: Some(_),
                ..
            }
    ) {
        return None;
    }
    let mover = active_mover(snapshot)?;
    let target = target_position(snapshot, profile.target)?;
    if mover.map != target.map {
        return None;
    }
    Some((
        mover,
        target,
        RangeBand {
            minimum: profile.minimum_range,
            maximum: profile.maximum_range,
            preferred: profile.approach_range,
        },
    ))
}

/// A physical candidate keeps the existing preferred planar ring and legal
/// command band. The full three-dimensional maximum is an additional
/// conservative screen; actual live command range and sight checks still run.
pub(crate) fn combat_ground_contact_in_range(
    target: WorldPosition,
    band: RangeBand,
    contact: WorldPosition,
) -> bool {
    let planar = (target.point.x - contact.point.x).hypot(target.point.y - contact.point.y);
    target.map == contact.map
        && planar.is_finite()
        && planar >= band.minimum
        && planar <= band.preferred
        && contact.point.distance(target.point) <= band.maximum
}

/// Return a bounded set of grounded approach points for a targeted combat
/// action. The first point faces the mover; the remaining points provide
/// nearby alternatives when that side of the target is behind terrain.
pub fn combat_approach_candidates(
    snapshot: &Snapshot,
    command: &GameplayCommand,
) -> Option<(Vec<Vec3>, f32)> {
    let (mover, target, band) = combat_approach_context(snapshot, command)?;
    let distance = movement_distance(snapshot, mover.point, target.point);
    if distance <= band.maximum {
        return None;
    }

    let desired = band.preferred.clamp(band.minimum, band.maximum);
    let dx = mover.point.x - target.point.x;
    let dy = mover.point.y - target.point.y;
    let angle = if dx.hypot(dy) > f32::EPSILON {
        dy.atan2(dx)
    } else {
        mover.orientation
    };
    let vertical = if movement_uses_3d_distance(snapshot) {
        mover.point.z - target.point.z
    } else {
        0.0
    };
    let horizontal_range = (desired * desired - vertical * vertical).max(0.0).sqrt();
    let offsets = [0.0_f32, 35.0, -35.0, 60.0, -60.0, 90.0, -90.0, 180.0];
    let mut candidates = Vec::with_capacity(offsets.len());
    for offset in offsets {
        let candidate_angle = angle + offset.to_radians();
        let point = Vec3::new(
            target.point.x + candidate_angle.cos() * horizontal_range,
            target.point.y + candidate_angle.sin() * horizontal_range,
            target.point.z,
        );
        if point.is_finite()
            && !candidates
                .iter()
                .any(|known: &Vec3| known.distance(point) < 0.1)
        {
            candidates.push(point);
        }
    }
    (!candidates.is_empty()).then_some((candidates, 0.75))
}

/// Report whether a targeted action is authoritatively in range. `None` means
/// the mover or target position is unavailable, or the action has no spatial profile.
pub fn is_in_range(snapshot: &Snapshot, command: &GameplayCommand) -> Option<bool> {
    if is_self_targeted_command(snapshot, command) {
        return active_mover(snapshot).map(|_| true);
    }
    let profile = effective_profile(snapshot, command)?;
    let mover = active_mover(snapshot)?;
    let target = target_position(snapshot, profile.target)?;
    if mover.map != target.map {
        return Some(false);
    }
    let distance = if matches!(command, GameplayCommand::Loot(_)) {
        mover.point.distance(target.point)
    } else {
        movement_distance(snapshot, mover.point, target.point)
    };
    let maximum_range = if matches!(command, GameplayCommand::Loot(_)) {
        profile.approach_range
    } else {
        profile.maximum_range
    };
    Some(distance >= profile.minimum_range && distance <= maximum_range)
}

fn loot_approach_requirement(
    mover: WorldPosition,
    target: WorldPosition,
    profile: SpatialProfile,
) -> Option<MovementRequirement> {
    if mover.map != target.map
        || !mover.point.is_finite()
        || !target.point.is_finite()
        || !profile.maximum_range.is_finite()
        || profile.maximum_range <= 0.0
    {
        return None;
    }

    let distance = mover.point.distance(target.point);
    if distance <= profile.approach_range {
        return None;
    }

    // Ground loot arrival already measures 3-D distance. Apply the
    // approach margin once, without projecting the radius onto the ground.
    Some(MovementRequirement {
        destination: target.point,
        acceptable_range: profile.approach_range - 0.25,
    })
}

/// Match the lane movement controller's arrival metric for a spatial
/// prerequisite. Ground movement ignores Z; flight movement uses 3-D distance.
fn movement_uses_3d_distance(snapshot: &Snapshot) -> bool {
    let controlled_mover = snapshot.state.control.mover.is_some();
    let flags = if controlled_mover {
        snapshot.state.control.movement_flags
    } else {
        snapshot.state.position.flags
    };
    wow_navigation::LocomotionMode::from_server_flags(controlled_mover, flags)
        == wow_navigation::LocomotionMode::Flight
}

fn movement_distance(snapshot: &Snapshot, from: Vec3, to: Vec3) -> f32 {
    if movement_uses_3d_distance(snapshot) {
        from.distance(to)
    } else {
        (to.x - from.x).hypot(to.y - from.y)
    }
}

pub fn facing_requirement(
    snapshot: &Snapshot,
    command: &GameplayCommand,
) -> Option<FacingRequirement> {
    if is_self_targeted_command(snapshot, command) {
        return None;
    }
    let profile = profile(command)?;
    let tolerance = profile.facing_tolerance?;
    let mover = active_mover(snapshot)?;
    let target = target_position(snapshot, profile.target)?;
    if mover.map != target.map {
        return None;
    }
    let desired = desired_orientation(mover.point, target.point)?;
    (angular_distance(mover.orientation, desired) > tolerance).then_some(FacingRequirement {
        orientation: desired,
        tolerance,
    })
}

pub fn line_of_sight_requirement(
    command: &GameplayCommand,
    status: impl FnOnce(EntityId) -> LineOfSightStatus,
) -> Option<LineOfSightRequirement> {
    let profile = profile(command)?;
    if !profile.requires_line_of_sight {
        return None;
    }
    (status(profile.target) == LineOfSightStatus::Blocked).then_some(LineOfSightRequirement {
        target: profile.target,
    })
}

pub fn desired_orientation(from: Vec3, to: Vec3) -> Option<f32> {
    if !from.is_finite() || !to.is_finite() {
        return None;
    }
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    if dx.abs() < f32::EPSILON && dy.abs() < f32::EPSILON {
        return None;
    }
    Some(dy.atan2(dx).rem_euclid(TAU))
}

pub fn angular_distance(a: f32, b: f32) -> f32 {
    if !a.is_finite() || !b.is_finite() {
        return f32::INFINITY;
    }
    let d = (a - b).rem_euclid(TAU);
    d.min(TAU - d)
}

fn horizontal_direction_and_distance(
    from: WorldPosition,
    to: WorldPosition,
) -> Option<(f32, f32, f32)> {
    if from.map != to.map || !from.point.is_finite() || !to.point.is_finite() {
        return None;
    }
    let dx = to.point.x - from.point.x;
    let dy = to.point.y - from.point.y;
    let length = dx.hypot(dy);
    if !length.is_finite() || length < 0.001 {
        return None;
    }
    Some((dx / length, dy / length, length))
}

pub fn server_range_reposition(
    mover: WorldPosition,
    target: WorldPosition,
    correction: ServerRangeCorrection,
    attempt: u8,
) -> Option<Vec3> {
    let (ux, uy, distance) = horizontal_direction_and_distance(mover, target)?;
    let step = 2.5 + f32::from(attempt.min(3));
    let step = match correction {
        ServerRangeCorrection::MoveCloser => step.min(distance),
        ServerRangeCorrection::MoveFarther => -step,
    };
    Some(Vec3::new(
        mover.point.x + ux * step,
        mover.point.y + uy * step,
        mover.point.z,
    ))
}

/// Deterministic lateral candidate used after an authoritative server LOS
/// failure. The caller still routes this point through the shared movement
/// controller, so terrain/flying rules remain centralized.
pub fn line_of_sight_reposition(
    mover: WorldPosition,
    target: WorldPosition,
    attempt: u8,
) -> Option<Vec3> {
    let (ux, uy, _) = horizontal_direction_and_distance(mover, target)?;
    let px = -uy;
    let py = ux;
    let side = if attempt.is_multiple_of(2) { 1.0 } else { -1.0 };
    let radius = 3.0 + f32::from(attempt.min(3));
    Some(Vec3::new(
        mover.point.x + px * radius * side,
        mover.point.y + py * radius * side,
        mover.point.z,
    ))
}

#[cfg(test)]
mod tests {

    #[test]
    fn facing_distance_uses_shortest_arc_across_angle_wrap() {
        let before = std::f32::consts::TAU - 0.02;
        let after = 0.02;
        assert!((super::angular_distance(before, after) - 0.04).abs() < 0.0001);
        assert!((super::angular_distance(after, before) - 0.04).abs() < 0.0001);
    }

    #[test]
    fn self_targeted_item_use_ignores_stale_player_entity_position() {
        let player = EntityId(3190);
        let live = WorldPosition {
            map: 0,
            point: Vec3::new(-5061.8, 443.3, 413.9),
            orientation: 0.0,
        };
        let stale = WorldPosition {
            map: 0,
            point: Vec3::new(-5636.4, -336.8, 385.8),
            orientation: 0.0,
        };
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(player.0);
        state.position.player = Some(live);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: Some(stale),
                ..Default::default()
            },
        );
        let snap = Snapshot::from_state(&state);
        let eat = GameplayCommand::UseItemInstance {
            item: 117,
            item_guid: EntityId(999),
            backpack_slot: 25,
            spell: 433,
            target: Some(player),
            cast_count: 0,
        };
        assert_eq!(movement_requirement(&snap, &eat), None);
        assert_eq!(facing_requirement(&snap, &eat), None);
        assert_eq!(is_in_range(&snap, &eat), Some(true));
    }

    use super::*;
    use wow_domain::{EntityId, GameplayCommand, Vec3, WorldPosition};
    use wow_state::{
        AuthoritativeState, Snapshot,
        entities::{EntityKind, EntityState},
    };

    fn snapshot(mover: WorldPosition, target: WorldPosition) -> Snapshot {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(mover);
        state.entities.0.insert(
            EntityId(7),
            EntityState {
                id: EntityId(7),
                entry: 1,
                kind: EntityKind::Unit,
                name: None,
                position: Some(target),
                health: None,
                hostile: true,
                interactable: true,
                ..Default::default()
            },
        );
        Snapshot::from_state(&state)
    }

    fn corpse_snapshot(target: WorldPosition) -> Snapshot {
        let mut snapshot = snapshot(
            WorldPosition {
                map: 1,
                point: Vec3::new(0.0, 0.0, 0.0),
                orientation: 0.0,
            },
            target,
        );
        snapshot
            .state
            .entities
            .0
            .get_mut(&EntityId(7))
            .unwrap()
            .health = Some((0, 100));
        snapshot
    }

    #[test]
    fn corpse_loot_checks_require_a_present_dead_unit_and_conservative_range() {
        let nearby = WorldPosition {
            map: 1,
            point: Vec3::new(2.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let mut snapshot = corpse_snapshot(nearby);
        assert_eq!(
            check_corpse_loot(&snapshot, EntityId(7)),
            CorpseLootCheck::Ready
        );

        let invalid_position = corpse_snapshot(WorldPosition {
            point: Vec3::new(f32::NAN, 0.0, 0.0),
            ..nearby
        });
        assert_eq!(
            check_corpse_loot(&invalid_position, EntityId(7)),
            CorpseLootCheck::OutOfRange
        );

        let outside_safe_range = corpse_snapshot(WorldPosition {
            point: Vec3::new(4.0, 0.0, 0.0),
            ..nearby
        });
        assert_eq!(
            check_corpse_loot(&outside_safe_range, EntityId(7)),
            CorpseLootCheck::OutOfRange
        );

        snapshot.state.entities.0.remove(&EntityId(7));
        assert_eq!(
            check_corpse_loot(&snapshot, EntityId(7)),
            CorpseLootCheck::MissingTarget
        );

        let mut snapshot = corpse_snapshot(nearby);
        snapshot
            .state
            .entities
            .0
            .get_mut(&EntityId(7))
            .unwrap()
            .health = Some((1, 100));
        assert_eq!(
            check_corpse_loot(&snapshot, EntityId(7)),
            CorpseLootCheck::NotDead
        );

        let mut snapshot = corpse_snapshot(nearby);
        snapshot
            .state
            .entities
            .0
            .get_mut(&EntityId(7))
            .unwrap()
            .kind = EntityKind::Player;
        assert_eq!(
            check_corpse_loot(&snapshot, EntityId(7)),
            CorpseLootCheck::NotCreature
        );

        let mut snapshot = corpse_snapshot(nearby);
        snapshot
            .state
            .entities
            .0
            .get_mut(&EntityId(7))
            .unwrap()
            .position = None;
        assert_eq!(
            check_corpse_loot(&snapshot, EntityId(7)),
            CorpseLootCheck::MissingPosition
        );

        let mut snapshot = corpse_snapshot(nearby);
        snapshot.state.position.player = None;
        assert_eq!(
            check_corpse_loot(&snapshot, EntityId(7)),
            CorpseLootCheck::MissingMover
        );

        let snapshot = corpse_snapshot(WorldPosition {
            point: Vec3::new(0.0, 0.0, 5.1),
            ..nearby
        });
        assert_eq!(
            check_corpse_loot(&snapshot, EntityId(7)),
            CorpseLootCheck::OutOfRange
        );

        let snapshot = corpse_snapshot(WorldPosition { map: 2, ..nearby });
        assert_eq!(
            check_corpse_loot(&snapshot, EntityId(7)),
            CorpseLootCheck::DifferentMap
        );
    }

    #[test]
    fn range_and_facing_are_shared_for_targeted_actions() {
        let s = snapshot(
            WorldPosition {
                map: 1,
                point: Vec3::new(0.0, 0.0, 0.0),
                orientation: PI,
            },
            WorldPosition {
                map: 1,
                point: Vec3::new(10.0, 0.0, 0.0),
                orientation: 0.0,
            },
        );
        let command = GameplayCommand::Attack(EntityId(7));
        assert!(movement_requirement(&s, &command).is_some());
        assert!(facing_requirement(&s, &command).is_some());

        let loot = GameplayCommand::Loot(EntityId(7));
        assert_eq!(facing_requirement(&s, &loot), None);
        assert_eq!(
            line_of_sight_requirement(&loot, |_| LineOfSightStatus::Blocked),
            None
        );
    }

    #[test]
    fn combat_approach_candidates_stay_in_action_range_and_offer_sides() {
        let snapshot = snapshot(
            WorldPosition {
                map: 1,
                point: Vec3::new(0.0, 0.0, 0.0),
                orientation: 0.0,
            },
            WorldPosition {
                map: 1,
                point: Vec3::new(20.0, 0.0, 0.0),
                orientation: 0.0,
            },
        );
        let (candidates, acceptable_range) =
            combat_approach_candidates(&snapshot, &GameplayCommand::Attack(EntityId(7))).unwrap();

        assert_eq!(candidates.len(), 8);
        assert_eq!(acceptable_range, 0.75);
        for candidate in candidates {
            assert!(
                (candidate.distance(Vec3::new(20.0, 0.0, 0.0)) - MOB_MELEE_APPROACH_RANGE).abs()
                    < 0.001
            );
        }
    }

    #[test]
    fn interaction_approach_keeps_margin_inside_server_range() {
        let s = snapshot(
            WorldPosition {
                map: 1,
                point: Vec3::new(0.0, 0.0, 0.0),
                orientation: 0.0,
            },
            WorldPosition {
                map: 1,
                point: Vec3::new(5.1, 0.0, 0.6),
                orientation: 0.0,
            },
        );
        let requirement = movement_requirement(&s, &GameplayCommand::Loot(EntityId(7))).unwrap();
        assert!(requirement.acceptable_range < CORPSE_LOOT_SAFE_RANGE);
        assert!(requirement.acceptable_range > 2.0);

        let near_server_limit = snapshot(
            WorldPosition {
                map: 1,
                point: Vec3::new(0.0, 0.0, 0.0),
                orientation: 0.0,
            },
            WorldPosition {
                map: 1,
                point: Vec3::new(4.0, 0.0, 0.0),
                orientation: 0.0,
            },
        );
        let command = GameplayCommand::Loot(EntityId(7));
        assert_eq!(is_in_range(&near_server_limit, &command), Some(false));
        assert!(movement_requirement(&near_server_limit, &command).is_some());
    }

    #[test]
    fn authoritative_range_status_distinguishes_arrival_from_missing_or_distant_state() {
        let mover = WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let command = GameplayCommand::Loot(EntityId(7));
        let nearby = snapshot(
            mover,
            WorldPosition {
                map: 1,
                point: Vec3::new(2.0, 0.0, 0.0),
                orientation: 0.0,
            },
        );
        assert_eq!(is_in_range(&nearby, &command), Some(true));
        let distant = snapshot(
            mover,
            WorldPosition {
                map: 1,
                point: Vec3::new(10.0, 0.0, 0.0),
                orientation: 0.0,
            },
        );
        assert_eq!(is_in_range(&distant, &command), Some(false));

        let mut missing = wow_state::AuthoritativeState::default();
        missing.entities.0.insert(
            EntityId(7),
            EntityState {
                id: EntityId(7),
                kind: EntityKind::Unit,
                ..Default::default()
            },
        );
        assert_eq!(is_in_range(&Snapshot::from_state(&missing), &command), None);
    }

    #[test]
    fn turn_in_radius_all_reward_stages_share_tighter_range_and_unchanged_standoff() {
        let giver = EntityId(7);
        for command in [
            GameplayCommand::TurnInQuest { quest: 170, giver },
            GameplayCommand::RequestQuestReward { quest: 170, giver },
            GameplayCommand::ChooseQuestReward {
                quest: 170,
                giver,
                reward: 0,
            },
        ] {
            let profile = profile(&command).unwrap();
            assert_eq!(profile.maximum_range, 3.75);
            assert_eq!(profile.approach_range, 3.);
            let (mover, target) = positions_at_x(3.75, 0.);
            assert_eq!(is_in_range(&snapshot(mover, target), &command), Some(true));
            let (mover, target) = positions_at_x(3.76, 0.);
            assert_eq!(is_in_range(&snapshot(mover, target), &command), Some(false));
            let requirement = movement_requirement(&snapshot(mover, target), &command).unwrap();
            assert_eq!(requirement.destination, Vec3::new(2., 0., 5.));
            assert_eq!(requirement.acceptable_range, 0.6);
            let (mover, target) = positions_at_x(2.59, 0.);
            assert!(movement_requirement(&snapshot(mover, target), &command).is_none());
            let (mover, target) = positions_at_x(2.61, 0.);
            assert!(movement_requirement(&snapshot(mover, target), &command).is_some());
        }
    }

    #[test]
    fn turn_in_radius_does_not_change_accept_interact_or_vendor_approaches() {
        let giver = EntityId(7);
        for command in [
            GameplayCommand::AcceptQuest { quest: 170, giver },
            GameplayCommand::Interact(giver),
            GameplayCommand::VendorList { vendor: giver },
        ] {
            let profile = profile(&command).unwrap();
            assert_eq!(profile.maximum_range, 5.);
            assert_eq!(profile.approach_range, 4.);
            let (mover, target) = positions_at_x(5., 0.);
            let snapshot = snapshot(mover, target);
            assert_eq!(is_in_range(&snapshot, &command), Some(true));
            let req = movement_requirement(&snapshot, &command).unwrap();
            assert_eq!(req.destination, Vec3::new(2., 0., 5.));
            assert_eq!(req.acceptable_range, 0.8);
        }
    }

    #[test]
    fn npc_turn_in_approach_targets_two_yards_with_six_tenths_tolerance() {
        let s = snapshot(
            WorldPosition {
                map: 1,
                point: Vec3::new(3.0, 0.0, 0.0),
                orientation: 0.0,
            },
            WorldPosition {
                map: 1,
                point: Vec3::new(0.0, 0.0, 0.0),
                orientation: 0.0,
            },
        );
        let requirement = movement_requirement(
            &s,
            &GameplayCommand::TurnInQuest {
                quest: 170,
                giver: EntityId(7),
            },
        )
        .expect("NPC front approach is required");

        assert_eq!(requirement.destination, Vec3::new(2.0, 0.0, 0.0));
        assert_eq!(requirement.acceptable_range, 0.6);
    }

    #[test]
    fn npc_approach_skips_unsafe_front_and_uses_a_safe_side() {
        let target = WorldPosition {
            map: 1,
            point: Vec3::new(5.0, 6.0, 7.0),
            orientation: 0.0,
        };
        let selected = first_safe_npc_approach_point(target, 3.0, |candidate| {
            // Model lava at the NPC's front point. A side point is safe.
            (candidate.x < 7.9).then_some(candidate)
        })
        .expect("a safe side point should be available");

        assert_ne!(selected, npc_front_approach_point(target, 3.0).unwrap());
        assert!((selected.distance(target.point) - 3.0).abs() < 0.001);
        assert_eq!(selected.z, target.point.z);
    }

    #[test]
    fn npc_approach_requires_an_authoritative_npc_target() {
        let command = GameplayCommand::TurnInQuest {
            quest: 170,
            giver: EntityId(7),
        };
        assert_eq!(npc_front_approach_target(&command), Some(EntityId(7)));
        assert_eq!(
            npc_front_approach_target(&GameplayCommand::Attack(EntityId(7))),
            None
        );
    }

    #[test]
    fn ground_npc_approach_uses_same_xy_arrival_envelope_as_movement() {
        let mut s = snapshot(
            WorldPosition {
                map: 1,
                point: Vec3::new(NPC_FRONT_STANDOFF, 0.599_881_76, 2.5),
                orientation: 0.0,
            },
            WorldPosition {
                map: 1,
                point: Vec3::new(0.0, 0.0, 0.0),
                orientation: 0.0,
            },
        );
        let command = GameplayCommand::TurnInQuest {
            quest: 170,
            giver: EntityId(7),
        };

        // Ground movement reports arrival at horizontal distance 0.599881756,
        // even though the active mover has a vertical offset from the NPC.
        assert!(movement_requirement(&s, &command).is_none());

        // Flight remains 3-D: the same offset is outside the interaction envelope.
        s.state.control.mover = Some(EntityId(9));
        s.state.control.mover_position = s.state.position.player;
        s.state.control.movement_flags = 0x0200_0000;
        assert!(movement_requirement(&s, &command).is_some());
    }

    #[test]
    fn fireball_range_check_and_approach_share_the_same_band() {
        let mover = WorldPosition {
            map: 1,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        let target = WorldPosition {
            map: 1,
            point: Vec3::new(34., 0., 0.),
            orientation: 0.,
        };
        let mut snapshot = snapshot(mover, target);
        snapshot
            .state
            .entities
            .0
            .get_mut(&EntityId(7))
            .unwrap()
            .hostile = true;
        let command = GameplayCommand::Cast {
            spell: 133,
            target: Some(EntityId(7)),
        };
        assert_eq!(is_in_range(&snapshot, &command), Some(true));
        assert!(movement_requirement(&snapshot, &command).is_none());
        assert!(combat_approach_candidates(&snapshot, &command).is_none());
        snapshot
            .state
            .entities
            .0
            .get_mut(&EntityId(7))
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 40.;
        assert_eq!(is_in_range(&snapshot, &command), Some(false));
        assert_eq!(
            movement_requirement(&snapshot, &command)
                .unwrap()
                .acceptable_range,
            33.
        );
        let (points, _) = combat_approach_candidates(&snapshot, &command).unwrap();
        assert!((points[0].distance(Vec3::new(40., 0., 0.)) - 33.).abs() < 0.001);
    }

    #[test]
    fn ground_spell_range_uses_horizontal_distance_like_movement_arrival() {
        let band = spell_range_band(686, true);
        let horizontal = band.maximum - 1.0;
        let vertical = band.maximum;
        let mover = WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let target = WorldPosition {
            map: 1,
            point: Vec3::new(horizontal, 0.0, vertical),
            orientation: 0.0,
        };
        let command = GameplayCommand::Cast {
            spell: 686,
            target: Some(EntityId(7)),
        };
        let mut s = snapshot(mover, target);

        assert!(horizontal <= band.maximum);
        assert!(mover.point.distance(target.point) > band.maximum);
        assert!(movement_requirement(&s, &command).is_none());

        s.state.control.mover = Some(EntityId(9));
        s.state.control.mover_position = s.state.position.player;
        s.state.control.movement_flags = 0x0200_0000;
        assert!(movement_requirement(&s, &command).is_some());
    }

    #[test]
    fn self_buff_does_not_move_or_turn_toward_stale_self_position() {
        let mover = WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let stale_self_position = WorldPosition {
            map: 1,
            point: Vec3::new(21.5, 0.0, 0.0),
            orientation: 0.0,
        };
        let mut s = snapshot(mover, stale_self_position);
        s.state.session.character_guid = Some(7);
        let command = GameplayCommand::MaintainBuff {
            spell: 687,
            target: EntityId(7),
        };

        assert!(movement_requirement(&s, &command).is_none());
        assert!(facing_requirement(&s, &command).is_none());
    }

    fn positions_at_x(from: f32, to: f32) -> (WorldPosition, WorldPosition) {
        let position = |x| WorldPosition {
            map: 1,
            point: Vec3::new(x, 0.0, 5.0),
            orientation: 0.0,
        };
        (position(from), position(to))
    }

    #[test]
    fn rear_arc_reposition_targets_observed_facing_and_same_map() {
        let (mover, target) = positions_at_x(12., 10.);
        let rear = mob_behind_approach_requirement(mover, target).unwrap();
        assert!(rear.destination.distance(Vec3::new(7., 0., target.point.z)) < 0.001);
        assert!(
            mob_behind_approach_requirement(
                WorldPosition {
                    point: rear.destination,
                    ..mover
                },
                target,
            )
            .is_none()
        );
        assert!(
            mob_behind_approach_requirement(
                mover,
                WorldPosition {
                    map: target.map + 1,
                    ..target
                }
            )
            .is_none()
        );
        assert!(
            mob_behind_approach_requirement(
                mover,
                WorldPosition {
                    orientation: f32::NAN,
                    ..target
                }
            )
            .is_none()
        );
    }

    #[test]
    fn reposition_does_not_cross_a_nearby_target() {
        let (mover, target) = positions_at_x(0.0, 1.0);
        let closer =
            server_range_reposition(mover, target, ServerRangeCorrection::MoveCloser, 3).unwrap();
        assert!(closer.x > mover.point.x && closer.x <= target.point.x);
    }

    #[test]
    fn reposition_rejects_overflowing_distance() {
        let (mover, target) = positions_at_x(-f32::MAX, f32::MAX);
        assert!(line_of_sight_reposition(mover, target, 0).is_none());
        assert!(
            server_range_reposition(mover, target, ServerRangeCorrection::MoveCloser, 0).is_none()
        );
    }

    #[test]
    fn authoritative_range_recovery_moves_in_the_requested_direction() {
        let (mover, target) = positions_at_x(0.0, 10.0);
        let closer =
            server_range_reposition(mover, target, ServerRangeCorrection::MoveCloser, 0).unwrap();
        let farther =
            server_range_reposition(mover, target, ServerRangeCorrection::MoveFarther, 0).unwrap();
        assert!(closer.x > mover.point.x);
        assert!(farther.x < mover.point.x);
    }

    #[test]
    fn los_reposition_is_deterministic_and_alternates_side() {
        let (mover, target) = positions_at_x(0.0, 10.0);
        let a = line_of_sight_reposition(mover, target, 0).unwrap();
        let b = line_of_sight_reposition(mover, target, 1).unwrap();
        assert!(a.y > 0.0 && b.y < 0.0);
        assert_eq!(a.z, mover.point.z);
    }
}
