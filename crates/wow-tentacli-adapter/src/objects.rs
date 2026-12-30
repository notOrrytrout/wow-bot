use tentacli::plugins::wow::wotlk::realm::object::{
    Object, ObjectNameRegistry, ObjectTypeId,
    types::movement::{MovementFlags, ObjectUpdateFlags, Point3D},
    types::update_data::ObjectTypeMask,
    types::update_fields::{
        DynamicObjectField, FieldValue, GameObjectField, ObjectField, UnitField,
    },
};
use wow_domain::{EntityId, Vec3, WorldPosition, time::Millis};
use wow_state::{
    ProtocolObservation,
    entities::{EntityKind, EntityState, FactionReaction},
    ground_effects::GroundEffectObservation,
    transport::{TransportKind, TransportSource},
};

pub fn object_to_entity(
    object: &Object,
    names: Option<&ObjectNameRegistry>,
    map_id: u32,
) -> EntityState {
    object_to_entity_for_player(object, names, map_id, None, false)
}

pub(crate) fn object_to_entity_for_player(
    object: &Object,
    names: Option<&ObjectNameRegistry>,
    map_id: u32,
    player_faction: Option<u32>,
    complete_create_observed: bool,
) -> EntityState {
    let id = EntityId(object.guid().0);
    let entry = object.entry_id().unwrap_or_default();
    let position = current_world_position(object, map_id);
    let health = object
        .as_unit()
        .and_then(|unit| unit.health().zip(unit.max_health()));
    let power = object
        .as_unit()
        .and_then(|unit| unit.power().zip(unit.max_power()));
    let power_type = object
        .as_unit()
        .and_then(|unit| unit.power_type())
        .map(u8::from);
    let level = object.as_unit().and_then(|unit| unit.level());
    let base_health =
        unit_integer(object, UnitField::BaseHealth).and_then(|value| u32::try_from(value).ok());
    let base_mana =
        unit_integer(object, UnitField::BaseMana).and_then(|value| u32::try_from(value).ok());
    // WoW update fields omit values that remain at their protocol default. The
    // object processor also keeps partial arrays, so unset slots mean zero.
    let (power_cost_modifiers, power_cost_multipliers) =
        if object.object_type_id() == ObjectTypeId::Player {
            (
                Some(unit_integer_array_or_default(
                    object,
                    UnitField::PowerCostModifier,
                )),
                Some(unit_float_array_or_default(
                    object,
                    UnitField::PowerCostMultiplier,
                )),
            )
        } else {
            (
                unit_integer_array(object, UnitField::PowerCostModifier),
                unit_float_array(object, UnitField::PowerCostMultiplier),
            )
        };
    let base_attack_time_ms = unit_unsigned_array::<2>(object, UnitField::BaseAttackTime);
    let shapeshift_form = match object.unit_fields.get(&UnitField::Bytes2) {
        Some(FieldValue::Bytes(value)) => Some((value >> 24) as u8),
        None if object.object_type_id() == ObjectTypeId::Player => Some(0),
        _ => None,
    };
    let aura_state =
        unit_integer(object, UnitField::AuraState).and_then(|value| u32::try_from(value).ok());
    // Stock public UNIT_FIELD_FLAGS omits zero on complete CREATE, while
    // subsequent VALUES updates merge explicit changes (including zero).
    // Only a lifecycle-backed, coherent Unit establishes that omitted zero.
    let unit_flags = match object.unit_fields.get(&UnitField::Flags) {
        Some(FieldValue::Integer(value)) => Some(*value as u32),
        None if object.object_type_id() == ObjectTypeId::Player => Some(0),
        None if complete_create_observed
            && object.object_type_id() == ObjectTypeId::Unit
            && object.object_type_mask == (ObjectTypeMask::OBJECT | ObjectTypeMask::UNIT)
            && id.0 != 0
            && matches!(object.object_fields.get(&ObjectField::Guid), Some(FieldValue::Long(guid)) if *guid == id.0) =>
        {
            Some(0)
        }
        _ => None,
    };
    let mount_display_id = unit_integer(object, UnitField::MountDisplayId)
        .and_then(|value| u32::try_from(value).ok())
        .or_else(|| (object.object_type_id() == ObjectTypeId::Player).then_some(0));
    let npc_flags = object.as_unit().and_then(|unit| unit.npc_flags());
    let movement_flags = object
        .movement
        .as_ref()
        .and_then(|movement| movement.movement_info.as_ref())
        .map(|info| info.movement_flags.bits());
    let unit_guid = |field| match object.unit_fields.get(&field) {
        Some(FieldValue::Long(value)) if *value != 0 => Some(EntityId(*value)),
        _ => None,
    };
    let bobber = object.object_type_id() == ObjectTypeId::GameObject
        && entry == wow_domain::fishing::BOBBER_ENTRY;
    let bobber_owner = if bobber {
        match object.game_object_fields.get(&GameObjectField::CreatedBy) {
            Some(FieldValue::Long(owner)) if *owner != 0 => Some(EntityId(*owner)),
            _ => None,
        }
    } else {
        None
    };
    let interactable = match object.object_type_id() {
        ObjectTypeId::GameObject if bobber => object.as_game_object().is_some_and(|game_object| {
            // Stock Use requires the ready/splash transition and owner. Bytes1
            // projects GO state/type, and the server sets NODESPAWN on readiness.
            const FISHING_NODE: u8 = 17;
            const GO_STATE_ACTIVE: u8 = 0;
            const GO_FLAG_NODESPAWN: u32 = 0x20;
            const GO_FLAG_NOT_SELECTABLE: u32 = 0x10;
            bobber_owner.is_some()
                && game_object.game_object_type() == Some(FISHING_NODE)
                && game_object.state() == Some(GO_STATE_ACTIVE)
                && game_object.flags().is_some_and(|flags| {
                    flags & (GO_FLAG_NODESPAWN | GO_FLAG_NOT_SELECTABLE) == GO_FLAG_NODESPAWN
                })
        }),
        ObjectTypeId::GameObject => true,
        ObjectTypeId::Unit | ObjectTypeId::Player => {
            object
                .as_unit()
                .and_then(|unit| unit.npc_flags())
                .unwrap_or_default()
                != 0
        }
        _ => false,
    };
    let resource_node_ready = object.as_game_object().is_some_and(|go| {
        // Chest type 3, GO_STATE_READY 1, not IN_USE or NOT_SELECTABLE.
        // GO_FLAG_LOCKED is allowed: normal profession spells open the lock.
        go.game_object_type() == Some(3)
            && go.state() == Some(1)
            && go.flags().is_some_and(|flags| flags & 0x11 == 0)
    });
    let kind = match object.object_type_id() {
        ObjectTypeId::GameObject => EntityKind::GameObject,
        ObjectTypeId::Unit => EntityKind::Unit,
        ObjectTypeId::Player => EntityKind::Player,
        _ => EntityKind::Unknown,
    };
    // Do not infer any PvP permission or a hostile reaction for charmed,
    // player-controlled, non-attackable, immune, or non-selectable units.
    const NO_PROVEN_PVE_TARGET: u32 =
        0x0000_0002 | 0x0000_0008 | 0x0000_0100 | 0x0001_0000 | 0x0200_0000;
    let faction_reaction = if kind == EntityKind::Unit
        && unit_guid(UnitField::CharmedBy).is_none()
        && unit_flags.is_none_or(|flags| flags & NO_PROVEN_PVE_TARGET == 0)
    {
        crate::faction::creature_reaction(
            object.as_unit().and_then(|unit| unit.faction_template()),
            player_faction,
        )
    } else {
        FactionReaction::Unknown
    };
    EntityState {
        id,
        entry,
        kind,
        name: names
            .and_then(|registry| registry.name_for(object))
            .map(str::to_owned),
        position,
        health,
        combat_reach_yards: match object.unit_fields.get(&UnitField::CombatReach) {
            Some(FieldValue::Float(reach)) if reach.is_finite() && *reach >= 0. => Some(*reach),
            _ => None,
        },
        power,
        power_type,
        level,
        base_health,
        base_mana,
        power_cost_modifiers,
        power_cost_multipliers,
        base_attack_time_ms,
        shapeshift_form,
        aura_state,
        unit_flags,
        mount_display_id,
        self_resurrection_spell: None,
        npc_flags,
        movement_flags,
        target: unit_guid(UnitField::Target),
        summoned_by: if bobber {
            bobber_owner
        } else {
            unit_guid(UnitField::SummonedBy)
        },
        hostile: faction_reaction == FactionReaction::Hostile,
        faction_reaction,
        interactable,
        resource_node_ready,
        game_object_display_id: object.as_game_object().and_then(|go| go.display_id()),
        game_object_type: object.as_game_object().and_then(|go| go.game_object_type()),
        transport_source: transport_source(object),
        ground_effect: ground_effect_of(object, map_id).map(Box::new),
    }
}

/// Project only explicit stock AreaSpell dynamic objects. Farsight/portal
/// objects and attached/relative poses are not ground-hazard observations.
/// DynamicObject update fields carry no duration or hostile bit.
fn ground_effect_of(object: &Object, map_id: u32) -> Option<GroundEffectObservation> {
    if object.object_type_id() != ObjectTypeId::DynamicObject || object.guid().0 == 0 {
        return None;
    }
    let fields = &object.dynamic_object_fields;
    let Some(FieldValue::Bytes(bytes)) = fields.get(&DynamicObjectField::Bytes) else {
        return None;
    };
    if bytes & 0xff != 1 {
        return None;
    }
    let Some(FieldValue::Long(caster)) = fields.get(&DynamicObjectField::Caster) else {
        return None;
    };
    let Some(FieldValue::Integer(spell_id)) = fields.get(&DynamicObjectField::SpellId) else {
        return None;
    };
    let Some(FieldValue::Float(radius_yards)) = fields.get(&DynamicObjectField::Radius) else {
        return None;
    };
    let movement = object.movement.as_ref()?;
    if movement
        .object_update_flags
        .intersects(ObjectUpdateFlags::LIVING | ObjectUpdateFlags::TRANSPORT)
    {
        return None;
    }
    let (point, orientation) = if let Some(info) = movement.position_info.as_ref() {
        if info.transport_guid.0 != 0 {
            return None;
        }
        (info.world_object_point, info.location.direction)
    } else {
        let position = movement.world_object_position.as_ref()?;
        (position.point, position.direction)
    };
    let effect = GroundEffectObservation {
        caster: EntityId(*caster),
        spell_id: u32::try_from(*spell_id).ok()?,
        position: WorldPosition {
            map: map_id,
            point: Vec3::new(point.x, point.y, point.z),
            orientation,
        },
        radius_yards: *radius_yards,
        // This is an unsigned wrapping server tick, encoded as an Integer by
        // Tentacli. Preserve all bits; never convert to a local deadline.
        damage: None,
        ticks: None,
        server_cast_time_ms: match fields.get(&DynamicObjectField::CastTime) {
            Some(FieldValue::Integer(time)) => Some(u32::from_le_bytes(time.to_le_bytes())),
            _ => None,
        },
        observed_at_ms: Millis::wall_clock_now().0,
        expires_at_ms: None,
    };
    effect.is_valid().then_some(effect)
}

/// Preserve stock game-object type, state and path-progress fields as raw
/// observations. The timer is not a timestamp or evidence of a stopped deck.
fn transport_source(object: &Object) -> Option<TransportSource> {
    let game_object = object.as_game_object()?;
    let kind = match game_object.game_object_type()? {
        11 => TransportKind::Static,
        15 => TransportKind::Mobile,
        _ => return None,
    };
    let path_progress_ms = object.movement.as_ref().and_then(|movement| {
        if movement
            .object_update_flags
            .contains(ObjectUpdateFlags::TRANSPORT)
        {
            movement.transport_timer
        } else {
            None
        }
    });
    Some(TransportSource {
        kind,
        game_object_state: game_object.state(),
        path_progress_ms,
    })
}

fn current_world_position(object: &Object, map_id: u32) -> Option<WorldPosition> {
    let point = active_spline_position(object).or_else(|| object.position())?;
    let position = WorldPosition {
        map: map_id,
        point: Vec3::new(point.x, point.y, point.z),
        orientation: object.facing().unwrap_or_default(),
    };
    (position.point.is_finite() && position.orientation.is_finite()).then_some(position)
}

/// Tentacli stores creature spline paths separately from the last position in
/// MovementInfo. Use the interpolated spline point while the server marks the
/// creature as moving, so combat facing and LOS recovery use current geometry.
fn active_spline_position(object: &Object) -> Option<Point3D> {
    let movement = object.movement.as_ref()?;
    let movement_info = movement.movement_info.as_ref()?;
    if !movement_info
        .movement_flags
        .contains(MovementFlags::SPLINE_ENABLED)
    {
        return None;
    }
    let spline = movement.spline_info.as_ref()?;
    let mut path = spline.path.clone();
    if path.is_empty() {
        path.push(movement_info.location.point);
    }
    let destination = spline.final_destination;
    if spline.nodes_count > 0
        && destination.x.is_finite()
        && destination.y.is_finite()
        && destination.z.is_finite()
        && path.last().is_none_or(|last| {
            (last.x - destination.x).abs() > f32::EPSILON
                || (last.y - destination.y).abs() > f32::EPSILON
                || (last.z - destination.z).abs() > f32::EPSILON
        })
    {
        path.push(destination);
    }
    path.retain(|point| point.x.is_finite() && point.y.is_finite() && point.z.is_finite());
    if path.is_empty() {
        return None;
    }
    if spline.duration == 0 {
        return path.last().copied();
    }

    let mut segment_lengths = Vec::with_capacity(path.len().saturating_sub(1));
    let mut total_length = 0.0;
    for pair in path.windows(2) {
        let from = Vec3::new(pair[0].x, pair[0].y, pair[0].z);
        let to = Vec3::new(pair[1].x, pair[1].y, pair[1].z);
        let length = from.distance(to);
        segment_lengths.push(length);
        total_length += length;
    }
    if total_length <= f32::EPSILON {
        return path.last().copied();
    }

    let mut remaining =
        total_length * (spline.time_passed as f32 / spline.duration as f32).clamp(0.0, 1.0);
    for (index, length) in segment_lengths.into_iter().enumerate() {
        if remaining <= length || index + 1 == path.len() - 1 {
            let fraction = if length <= f32::EPSILON {
                0.0
            } else {
                (remaining / length).clamp(0.0, 1.0)
            };
            return Some(Point3D {
                x: path[index].x + (path[index + 1].x - path[index].x) * fraction,
                y: path[index].y + (path[index + 1].y - path[index].y) * fraction,
                z: path[index].z + (path[index + 1].z - path[index].z) * fraction,
            });
        }
        remaining -= length;
    }
    path.last().copied()
}

fn unit_integer(object: &Object, field: UnitField) -> Option<i32> {
    match object.unit_fields.get(&field) {
        Some(FieldValue::Integer(value)) => Some(*value),
        _ => None,
    }
}

fn unit_integer_array(object: &Object, field: UnitField) -> Option<[i32; 7]> {
    let Some(FieldValue::IntegerArray(values)) = object.unit_fields.get(&field) else {
        return None;
    };
    complete_array::<7, _, _>(values, Some)
}

fn unit_float_array(object: &Object, field: UnitField) -> Option<[f32; 7]> {
    let Some(FieldValue::FloatArray(values)) = object.unit_fields.get(&field) else {
        return None;
    };
    complete_array::<7, _, _>(values, Some)
}

fn unit_integer_array_or_default(object: &Object, field: UnitField) -> [i32; 7] {
    let Some(FieldValue::IntegerArray(values)) = object.unit_fields.get(&field) else {
        return [0; 7];
    };
    std::array::from_fn(|index| values.get(index).copied().flatten().unwrap_or_default())
}

fn unit_float_array_or_default(object: &Object, field: UnitField) -> [f32; 7] {
    let Some(FieldValue::FloatArray(values)) = object.unit_fields.get(&field) else {
        return [0.0; 7];
    };
    std::array::from_fn(|index| values.get(index).copied().flatten().unwrap_or_default())
}

fn unit_unsigned_array<const N: usize>(object: &Object, field: UnitField) -> Option<[u32; N]> {
    let Some(FieldValue::IntegerArray(values)) = object.unit_fields.get(&field) else {
        return None;
    };
    complete_array::<N, _, _>(values, |value| u32::try_from(value).ok())
}

fn complete_array<const N: usize, T: Copy, U>(
    values: &[Option<T>],
    convert: impl Fn(T) -> Option<U>,
) -> Option<[U; N]> {
    values
        .iter()
        .copied()
        .map(|value| value.and_then(&convert))
        .collect::<Option<Vec<_>>>()?
        .try_into()
        .ok()
}

pub fn upsert_object(
    object: &Object,
    names: Option<&ObjectNameRegistry>,
    map_id: u32,
) -> ProtocolObservation {
    ProtocolObservation::EntityUpsert {
        entity: object_to_entity(object, names, map_id),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tentacli::plugins::wow::wotlk::realm::object::{
        Object, ObjectTypeId, PackedGuid,
        types::{
            movement::{
                Movement, MovementExtraFlags, MovementFlags, MovementInfo, OrientedPoint3D,
                Point3D, SplineInfo,
            },
            update_data::ObjectTypeMask,
            update_fields::{FieldValue, UnitField},
        },
    };
    use wow_domain::Vec3;

    use super::{complete_array, object_to_entity};

    #[test]
    fn unit_flags_require_complete_create_or_explicit_integer() {
        let mut npc = object(ObjectTypeId::Unit, None);
        npc.object_type_mask = ObjectTypeMask::OBJECT | ObjectTypeMask::UNIT;
        npc.object_fields
            .insert(super::ObjectField::Guid, FieldValue::Long(npc.guid.0));
        let flags = |object: &Object, complete| {
            super::object_to_entity_for_player(object, None, 0, None, complete).unit_flags
        };
        assert_eq!(object_to_entity(&npc, None, 0).unit_flags, None);
        assert_eq!(flags(&npc, false), None);
        assert_eq!(flags(&npc, true), Some(0));
        npc.object_fields
            .insert(super::ObjectField::Guid, FieldValue::Long(123));
        assert_eq!(flags(&npc, true), None);
        npc.object_fields
            .insert(super::ObjectField::Guid, FieldValue::Long(npc.guid.0));
        npc.object_type_mask = ObjectTypeMask::default();
        assert_eq!(flags(&npc, true), None);
        npc.object_type_mask = ObjectTypeMask::OBJECT | ObjectTypeMask::UNIT;
        for explicit in [0, 2, 0x8000_0002_u32] {
            npc.unit_fields
                .insert(UnitField::Flags, FieldValue::Integer(explicit as i32));
            assert_eq!(flags(&npc, false), Some(explicit));
            assert_eq!(flags(&npc, true), Some(explicit));
        }
        npc.unit_fields
            .insert(UnitField::Flags, FieldValue::Float(0.0));
        assert_eq!(flags(&npc, true), None);
        assert_eq!(flags(&object(ObjectTypeId::Player, None), false), Some(0));
        assert_eq!(flags(&object(ObjectTypeId::GameObject, None), true), None);
    }

    #[test]
    fn unit_combat_reach_is_projected_only_from_valid_server_values() {
        let mut npc = object(ObjectTypeId::Unit, None);
        assert_eq!(object_to_entity(&npc, None, 0).combat_reach_yards, None);
        npc.unit_fields
            .insert(UnitField::CombatReach, FieldValue::Float(7.5));
        assert_eq!(
            object_to_entity(&npc, None, 0).combat_reach_yards,
            Some(7.5)
        );
        npc.unit_fields
            .insert(UnitField::CombatReach, FieldValue::Float(f32::NAN));
        assert_eq!(object_to_entity(&npc, None, 0).combat_reach_yards, None);
    }

    fn object(object_type_id: ObjectTypeId, bytes2: Option<u8>) -> Object {
        let mut unit_fields = BTreeMap::new();
        if let Some(form) = bytes2 {
            unit_fields.insert(UnitField::Bytes2, FieldValue::Bytes(u32::from(form) << 24));
        }
        Object {
            guid: PackedGuid(1),
            object_type_id,
            object_type_mask: ObjectTypeMask::default(),
            movement: None,
            object_fields: BTreeMap::new(),
            unit_fields,
            player_fields: BTreeMap::new(),
            item_fields: BTreeMap::new(),
            container_fields: BTreeMap::new(),
            game_object_fields: BTreeMap::new(),
            dynamic_object_fields: BTreeMap::new(),
            corpse_fields: BTreeMap::new(),
        }
    }

    #[test]
    fn stock_faction_projection_reaches_combat_policy_without_loosening_authority() {
        use wow_domain::{EntityId, WorldPosition};
        use wow_policy::{
            combat::engagement::is_attacking_player_or_group,
            group::encounter::observed_group_enemy,
        };
        use wow_state::entities::{EntityKind, EntityState, FactionReaction};
        use wow_state::group::{GroupLifecycle, GroupMember};
        use wow_state::{AuthoritativeState, ProtocolObservation, Snapshot, reduce};

        let player = EntityId(1);
        let member = EntityId(2);
        let hostile = EntityId(3);
        let friendly = EntityId(4);
        let unknown = EntityId(5);
        let neutral = EntityId(6);
        let pet = EntityId(7);
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(player.0);
        let at = WorldPosition {
            map: 1,
            point: Vec3::new(1., 0., 0.),
            orientation: 0.,
        };
        state.position.player = Some(at);
        state.group.lifecycle = GroupLifecycle::Active;
        state.group.roster_identity = Some((EntityId(70), 1));
        state.group.members.push(GroupMember {
            entity: member,
            online: true,
            ..Default::default()
        });
        state.entities.0.insert(
            member,
            EntityState {
                id: member,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                position: Some(at),
                ..Default::default()
            },
        );
        let mut player_object = object(ObjectTypeId::Player, None);
        player_object
            .unit_fields
            .insert(UnitField::FactionTemplate, FieldValue::Integer(1));
        let player_faction = player_object.as_unit().and_then(|p| p.faction_template());
        for (id, template, flags, reaction) in [
            (hostile, 14, 0x0008_0000, FactionReaction::Hostile),
            (friendly, 10, 0x0008_0000, FactionReaction::Friendly),
            (unknown, 99_999, 0, FactionReaction::Unknown),
            (neutral, 7, 0x0008_0000, FactionReaction::Neutral),
            (pet, 14, 0x0000_0008, FactionReaction::Unknown),
            (EntityId(8), 11, 0, FactionReaction::Unknown),
        ] {
            let mut object = object(ObjectTypeId::Unit, None);
            object.guid = PackedGuid(id.0);
            object
                .unit_fields
                .insert(UnitField::FactionTemplate, FieldValue::Integer(template));
            object
                .unit_fields
                .insert(UnitField::Flags, FieldValue::Integer(flags));
            object
                .unit_fields
                .insert(UnitField::Target, FieldValue::Long(member.0));
            let mut entity =
                super::object_to_entity_for_player(&object, None, at.map, player_faction, false);
            assert_eq!(entity.faction_reaction, reaction);
            assert_eq!(entity.hostile, reaction == FactionReaction::Hostile);
            entity.position = Some(at);
            entity.health = Some((100, 100));
            reduce(&mut state, ProtocolObservation::EntityUpsert { entity });
        }
        let snapshot = Snapshot::from_state(&state);
        assert!(observed_group_enemy(&snapshot, hostile));
        assert!(is_attacking_player_or_group(&snapshot, hostile));
        assert!(
            is_attacking_player_or_group(&snapshot, neutral),
            "engaged neutral may require direct defense"
        );
        for entity in [friendly, unknown, pet] {
            assert!(!observed_group_enemy(&snapshot, entity));
            assert!(!is_attacking_player_or_group(&snapshot, entity));
        }
        assert!(
            !observed_group_enemy(&snapshot, neutral),
            "neutral fallback never authorizes a group pull"
        );
    }

    #[test]
    fn gameobject_display_and_type_require_actual_update_fields() {
        use tentacli::plugins::wow::wotlk::realm::object::types::update_fields::GameObjectField;
        let mut mailbox = object(ObjectTypeId::GameObject, None);
        let unknown = object_to_entity(&mailbox, None, 0);
        assert_eq!(unknown.game_object_display_id, None);
        assert_eq!(unknown.game_object_type, None);
        mailbox
            .game_object_fields
            .insert(GameObjectField::DisplayId, FieldValue::Integer(7610));
        mailbox
            .game_object_fields
            .insert(GameObjectField::Bytes1, FieldValue::Bytes(19 << 8 | 1));
        let observed = object_to_entity(&mailbox, None, 0);
        assert_eq!(observed.game_object_display_id, Some(7610));
        assert_eq!(observed.game_object_type, Some(19));
    }

    #[test]
    fn transport_source_requires_declared_type_and_does_not_infer_progress() {
        use tentacli::plugins::wow::wotlk::realm::object::types::{
            movement::{Movement, ObjectUpdateFlags},
            update_fields::GameObjectField,
        };
        use wow_state::transport::{TransportKind, TransportSource};

        let mut transport = object(ObjectTypeId::GameObject, None);
        transport.movement = Some(Movement {
            object_update_flags: ObjectUpdateFlags::TRANSPORT,
            transport_timer: Some(5),
            ..Default::default()
        });
        // A timer alone does not classify a generic object as a transport.
        assert_eq!(object_to_entity(&transport, None, 0).transport_source, None);
        for (go_type, kind) in [(11, TransportKind::Static), (15, TransportKind::Mobile)] {
            transport
                .game_object_fields
                .insert(GameObjectField::Bytes1, FieldValue::Bytes(go_type << 8 | 1));
            assert_eq!(
                object_to_entity(&transport, None, 0).transport_source,
                Some(TransportSource {
                    kind,
                    game_object_state: Some(1),
                    path_progress_ms: Some(5),
                }),
            );
        }
        transport.movement.as_mut().unwrap().object_update_flags = ObjectUpdateFlags::HAS_POSITION;
        assert_eq!(
            object_to_entity(&transport, None, 0)
                .transport_source
                .unwrap()
                .path_progress_ms,
            None,
        );
        transport
            .game_object_fields
            .insert(GameObjectField::Bytes1, FieldValue::Bytes(3 << 8 | 1));
        assert_eq!(object_to_entity(&transport, None, 0).transport_source, None);
    }

    #[test]
    fn transported_entity_uses_world_coordinates_not_local_offset() {
        use tentacli::plugins::wow::wotlk::realm::object::types::movement::{
            ObjectUpdateFlags, PositionInfo,
        };
        let mut passenger = object(ObjectTypeId::GameObject, None);
        let world = Point3D {
            x: -101.0,
            y: 202.0,
            z: 303.0,
        };
        let offset = Point3D {
            x: 1.0,
            y: -2.0,
            z: 3.0,
        };
        for (world, expected) in [
            (world, Some(Vec3::new(world.x, world.y, world.z))),
            (
                Point3D {
                    x: f32::NAN,
                    ..world
                },
                None,
            ),
        ] {
            passenger.movement = Some(Movement {
                object_update_flags: ObjectUpdateFlags::POSITION,
                position_info: Some(PositionInfo {
                    transport_guid: PackedGuid(500),
                    world_object_point: world,
                    location: OrientedPoint3D {
                        point: offset,
                        direction: 1.5,
                    },
                    corpse_direction: 0.0,
                }),
                ..Default::default()
            });
            let position = object_to_entity(&passenger, None, 1).position;
            assert_eq!(
                position.map(|p| (p.map, p.point, p.orientation)),
                expected.map(|v| (1, v, 1.5))
            );
        }
    }

    #[test]
    fn ground_effect_requires_exact_area_spell_and_unattached_server_envelope() {
        use tentacli::plugins::wow::wotlk::realm::object::types::{
            movement::{Movement, ObjectUpdateFlags, OrientedPoint3D, Point3D, PositionInfo},
            update_fields::DynamicObjectField,
        };
        use wow_domain::EntityId;
        let mut object = object(ObjectTypeId::DynamicObject, None);
        object.movement = Some(Movement {
            object_update_flags: ObjectUpdateFlags::POSITION,
            position_info: Some(PositionInfo {
                transport_guid: PackedGuid(0),
                world_object_point: Point3D {
                    x: 1.,
                    y: 2.,
                    z: 3.,
                },
                location: OrientedPoint3D {
                    point: Point3D {
                        x: 1.,
                        y: 2.,
                        z: 3.,
                    },
                    direction: 0.5,
                },
                corpse_direction: 0.,
            }),
            ..Default::default()
        });
        object
            .dynamic_object_fields
            .insert(DynamicObjectField::Caster, FieldValue::Long(7));
        object
            .dynamic_object_fields
            .insert(DynamicObjectField::SpellId, FieldValue::Integer(123));
        object
            .dynamic_object_fields
            .insert(DynamicObjectField::Radius, FieldValue::Float(8.));
        object
            .dynamic_object_fields
            .insert(DynamicObjectField::CastTime, FieldValue::Integer(-1));
        assert!(object_to_entity(&object, None, 1).ground_effect.is_none());
        object
            .dynamic_object_fields
            .insert(DynamicObjectField::Bytes, FieldValue::Bytes(2));
        assert!(
            object_to_entity(&object, None, 1).ground_effect.is_none(),
            "farsight is not an area spell"
        );
        object
            .dynamic_object_fields
            .insert(DynamicObjectField::Bytes, FieldValue::Bytes(1));
        let entity = object_to_entity(&object, None, 1);
        let effect = entity.ground_effect.unwrap();
        assert_eq!(effect.caster, EntityId(7));
        assert_eq!(effect.spell_id, 123);
        assert_eq!(effect.position.map, 1);
        assert_eq!(effect.position.point, Vec3::new(1., 2., 3.));
        assert_eq!(effect.radius_yards, 8.);
        assert_eq!(effect.server_cast_time_ms, Some(u32::MAX));
        assert_eq!(effect.expires_at_ms, None);
        assert!(
            !entity.hostile,
            "raw area object itself has no hostile reaction"
        );
        object
            .movement
            .as_mut()
            .unwrap()
            .position_info
            .as_mut()
            .unwrap()
            .transport_guid = PackedGuid(99);
        assert!(object_to_entity(&object, None, 1).ground_effect.is_none());
        object
            .movement
            .as_mut()
            .unwrap()
            .position_info
            .as_mut()
            .unwrap()
            .transport_guid = PackedGuid(0);
        object
            .dynamic_object_fields
            .insert(DynamicObjectField::Radius, FieldValue::Float(f32::NAN));
        assert!(object_to_entity(&object, None, 1).ground_effect.is_none());
        object
            .dynamic_object_fields
            .insert(DynamicObjectField::Radius, FieldValue::Float(8.));
        object
            .dynamic_object_fields
            .remove(&DynamicObjectField::Caster);
        assert!(object_to_entity(&object, None, 1).ground_effect.is_none());
    }

    #[test]
    fn resource_node_requires_observed_ready_chest_and_selectable_flags() {
        use tentacli::plugins::wow::wotlk::realm::object::types::update_fields::GameObjectField;
        let mut chest = object(ObjectTypeId::GameObject, None);
        assert!(!object_to_entity(&chest, None, 0).resource_node_ready);
        chest
            .game_object_fields
            .insert(GameObjectField::Bytes1, FieldValue::Bytes(3 << 8 | 1));
        assert!(!object_to_entity(&chest, None, 0).resource_node_ready);
        chest
            .game_object_fields
            .insert(GameObjectField::Flags, FieldValue::Integer(2));
        assert!(
            object_to_entity(&chest, None, 0).resource_node_ready,
            "locked may open normally"
        );
        for flags in [1, 0x10] {
            chest
                .game_object_fields
                .insert(GameObjectField::Flags, FieldValue::Integer(flags));
            assert!(!object_to_entity(&chest, None, 0).resource_node_ready);
        }
    }

    #[test]
    fn fishing_bobber_decodes_owner_and_waits_for_the_stock_ready_update() {
        use tentacli::plugins::wow::wotlk::realm::object::types::update_fields::{
            GameObjectField, ObjectField,
        };
        let mut bobber = object(ObjectTypeId::GameObject, None);
        bobber
            .object_fields
            .insert(ObjectField::Entry, FieldValue::Integer(35_591));
        bobber
            .game_object_fields
            .insert(GameObjectField::CreatedBy, FieldValue::Long(77));
        bobber
            .game_object_fields
            .insert(GameObjectField::Bytes1, FieldValue::Bytes(17 << 8 | 1));
        let spawned = object_to_entity(&bobber, None, 0);
        assert_eq!(spawned.entry, 35_591);
        assert_eq!(spawned.summoned_by, Some(wow_domain::EntityId(77)));
        assert!(!spawned.interactable);

        bobber
            .game_object_fields
            .insert(GameObjectField::Bytes1, FieldValue::Bytes(17 << 8));
        assert!(!object_to_entity(&bobber, None, 0).interactable);
        bobber
            .game_object_fields
            .insert(GameObjectField::Flags, FieldValue::Integer(0x20));
        assert!(object_to_entity(&bobber, None, 0).interactable);
        bobber
            .game_object_fields
            .insert(GameObjectField::Flags, FieldValue::Integer(0x30));
        assert!(!object_to_entity(&bobber, None, 0).interactable);
    }

    #[test]
    fn complete_array_checks_presence_length_and_conversion() {
        assert_eq!(
            complete_array::<3, _, _>(&[Some(1), Some(2), Some(3)], Some),
            Some([1, 2, 3])
        );
        assert!(complete_array::<3, _, _>(&[Some(1), None, Some(3)], Some).is_none());
        assert!(complete_array::<2, _, _>(&[Some(1), Some(2), Some(3)], Some).is_none());
        assert_eq!(
            complete_array::<2, _, _>(&[Some(1_i32), Some(-1)], |value| {
                u32::try_from(value).ok()
            }),
            None
        );
    }

    #[test]
    fn player_with_omitted_bytes2_uses_unshifted_default_form() {
        let entity = object_to_entity(&object(ObjectTypeId::Player, None), None, 0);

        assert_eq!(entity.shapeshift_form, Some(0));
    }

    #[test]
    fn player_with_observed_travel_form_keeps_that_form() {
        // Form 3 is the travel form used by the test server. Keep it for any
        // player class when the server sends it in Bytes2.
        let entity = object_to_entity(&object(ObjectTypeId::Player, Some(3)), None, 0);

        assert_eq!(entity.shapeshift_form, Some(3));
    }

    #[test]
    fn unit_with_omitted_bytes2_remains_unknown() {
        let entity = object_to_entity(&object(ObjectTypeId::Unit, None), None, 0);

        assert_eq!(entity.shapeshift_form, None);
    }

    #[test]
    fn observed_npc_flags_are_preserved_for_service_validation() {
        let mut unit = object(ObjectTypeId::Unit, None);
        unit.unit_fields
            .insert(UnitField::NpcFlags, FieldValue::Integer(0x30));

        let entity = object_to_entity(&unit, None, 0);

        assert_eq!(entity.npc_flags, Some(0x30));
        assert!(entity.interactable);
    }

    #[test]
    fn moving_unit_position_uses_current_spline_point() {
        let mut unit = object(ObjectTypeId::Unit, None);
        unit.movement = Some(Movement {
            movement_info: Some(MovementInfo {
                movement_flags: MovementFlags::SPLINE_ENABLED,
                movement_extra_flags: MovementExtraFlags::default(),
                time: 10,
                location: OrientedPoint3D {
                    point: Point3D {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                    },
                    direction: 0.0,
                },
                taxi_info: None,
                pitch: None,
                fall_time: 0,
                jump_info: None,
                spline_elevation: None,
            }),
            spline_info: Some(SplineInfo {
                time_passed: 500,
                duration: 1_000,
                path: vec![
                    Point3D {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                    },
                    Point3D {
                        x: 10.0,
                        y: 10.0,
                        z: 0.0,
                    },
                ],
                final_destination: Point3D::default(),
                ..Default::default()
            }),
            ..Default::default()
        });

        let entity = object_to_entity(&unit, None, 1);
        let position = entity.position.expect("the moving unit has a position");

        assert_eq!(position.map, 1);
        assert_eq!(position.point, Vec3::new(5.0, 5.0, 0.0));
    }
}
