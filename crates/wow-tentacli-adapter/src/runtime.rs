use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use tentacli::{
    client::prelude::{
        CtxMap, HandlerOutput, Packet, PacketOpcode, PacketType, Processor, Request,
    },
    plugins::wow::wotlk::realm::object::{
        Object, ObjectMap, ObjectProcessor, ObjectTypeId, object_lifecycle, object_names, objects,
        types::{
            movement::{MovementFlags, MovementInfo, ObjectUpdateFlags, UnitMoveType},
            packed_guid::PackedGuid,
            update_data::ObjectTypeMask,
            update_fields::{
                ContainerField, FieldValue, ItemField, ObjectField, PlayerField, UnitField,
            },
        },
    },
};
use tokio::sync::RwLock;
use wow_domain::binary::{array_at, read_packed_guid, u16_le, u32_le};
use wow_domain::time::Millis;
use wow_domain::{EntityId, WorldPosition};
use wow_state::{
    ProtocolObservation,
    capabilities::TalentRank,
    environmental_damage::{EnvironmentalDamage, EnvironmentalDamageKind},
    inventory::InventoryItemInstance,
};

use crate::objects::{object_to_entity, object_to_entity_for_player};
mod motion;

fn backpack_capacity_observation(
    previous: Option<u16>,
    current: Option<u16>,
) -> Option<ProtocolObservation> {
    (previous != current).then_some(match current {
        Some(count) => ProtocolObservation::InventoryFreeSlots { count },
        None => ProtocolObservation::InventoryFreeSlotsUnavailable,
    })
}

#[test]
fn backpack_capacity_preserves_known_unknown_and_full_distinction() {
    assert!(backpack_capacity_observation(None, None).is_none());
    assert!(matches!(
        backpack_capacity_observation(Some(4), None),
        Some(ProtocolObservation::InventoryFreeSlotsUnavailable)
    ));
    assert!(matches!(
        backpack_capacity_observation(None, Some(0)),
        Some(ProtocolObservation::InventoryFreeSlots { count: 0 })
    ));
    assert!(matches!(
        backpack_capacity_observation(Some(0), Some(3)),
        Some(ProtocolObservation::InventoryFreeSlots { count: 3 })
    ));
}

const SMSG_TALENTS_INFO: u16 = 0x04c0;
const SMSG_TOTEM_CREATED: u16 = 0x0413;
const SMSG_CANCEL_AUTO_REPEAT: u16 = 0x029c;

fn parse_environmental_damage(
    body: &[u8],
    owner: EntityId,
    map: u32,
    observed_at: Millis,
) -> Option<EnvironmentalDamage> {
    // AzerothCore EnvironmentalDamageLog uses a full GUID, not a packed GUID.
    // Amount is already calculated by the server; retain the other fields separately.
    if body.len() != 21 || owner.0 == 0 {
        return None;
    }
    let victim = EntityId(u64::from_le_bytes(array_at(body, 0)?));
    if victim != owner {
        return None;
    }
    Some(EnvironmentalDamage {
        victim,
        kind: EnvironmentalDamageKind::from_wire(body[8])?,
        amount: u32_le(&body[9..13])?,
        absorbed: u32_le(&body[13..17])?,
        resisted: u32_le(&body[17..21])?,
        map,
        observed_at_ms: observed_at.0,
    })
}

fn parse_totem_created(body: &[u8], observed_at: Millis) -> Option<wow_state::totems::OwnedTotem> {
    // Stock TotemCreated: elemental slot, full GUID, duration (ms), creating spell ID.
    if body.len() != 17 {
        return None;
    }
    let slot = wow_state::totems::TotemSlot::from_wire(body[0])?;
    let guid = EntityId(u64::from_le_bytes(body[1..9].try_into().ok()?));
    let duration = u32_le(&body[9..13])?;
    let spell = u32_le(&body[13..17])?;
    if guid.0 == 0 || spell == 0 || duration == 0 {
        return None;
    }
    Some(wow_state::totems::OwnedTotem {
        slot,
        guid,
        spell,
        observed_at,
        expires_at: observed_at.saturating_add(u64::from(duration)),
    })
}

fn parse_cancel_auto_repeat(body: &[u8]) -> Option<EntityId> {
    let mut cursor = 0;
    let guid = read_packed_guid(body, &mut cursor)?;
    (guid != 0 && cursor == body.len()).then_some(EntityId(guid))
}
const SMSG_PET_SPELLS: u16 = 0x0179;
// The pinned Tentacli exposes this WotLK opcode, but no typed status accessor.
const SMSG_BATTLEFIELD_STATUS: u16 = 724;

fn parse_battleground_status(
    body: &[u8],
) -> Option<wow_state::battleground::BattlegroundQueueState> {
    if body.len() < 12 {
        return None;
    }
    let queue_slot = u32::from_le_bytes(body[0..4].try_into().ok()?);
    if !wow_state::battleground::valid_queue_slot(queue_slot) {
        return None;
    }
    if body.len() == 12 && body[4..12].iter().all(|byte| *byte == 0) {
        return Some(wow_state::battleground::BattlegroundQueueState {
            queue_slot,
            battleground_type_id: None,
            status: wow_state::battleground::BattlegroundQueueStatus::None,
            map_id: None,
            invite_timeout_ms: None,
            invite_expires_at_ms: None,
            elapsed_time_ms: None,
            auto_leave_time_ms: None,
            team_alliance: None,
        });
    }
    if body.len() < 23 {
        return None;
    }

    let battleground_type_id = u32::from_le_bytes(body[6..10].try_into().ok()?);
    let status_raw = u32_le(body.get(19..23)?)?;
    let min_len = match status_raw {
        0 => return None, // the only empty-slot form is the 12-byte record above
        1 => 31,
        2 => 39,
        3 => 44,
        _ => 23,
    };
    if body.len() < min_len {
        return None;
    }
    let map_id = if matches!(status_raw, 2 | 3) {
        Some(u32::from_le_bytes(body[23..27].try_into().ok()?))
    } else {
        None
    };
    let invite_timeout_ms = if status_raw == 2 {
        Some(u32::from_le_bytes(body[35..39].try_into().ok()?))
    } else {
        None
    };
    let (auto_leave_time_ms, elapsed_time_ms, team_alliance) = if status_raw == 3 {
        (
            Some(u32::from_le_bytes(body[35..39].try_into().ok()?)),
            Some(u32::from_le_bytes(body[39..43].try_into().ok()?)),
            Some(body[43] != 0),
        )
    } else {
        (None, None, None)
    };

    Some(wow_state::battleground::BattlegroundQueueState {
        queue_slot,
        battleground_type_id: Some(battleground_type_id),
        status: wow_state::battleground::BattlegroundQueueStatus::from_raw(status_raw),
        map_id,
        invite_timeout_ms,
        invite_expires_at_ms: None,
        elapsed_time_ms,
        auto_leave_time_ms,
        team_alliance,
    })
}

fn new_processor_context() -> Result<(ObjectProcessor, Arc<RwLock<CtxMap>>)> {
    let mut processor = ObjectProcessor;
    let mut context = CtxMap::default();
    processor.init(&mut context)?;
    Ok((processor, Arc::new(RwLock::new(context))))
}

type ProfessionSkills = (BTreeMap<u32, (u16, u16)>, BTreeMap<usize, u32>);
type QuestSlots = BTreeMap<usize, (u32, bool, Vec<u32>)>;

fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

struct ProjectionMeter {
    report: wow_state::diagnostic_performance::ProjectionPerformance,
    published_at: Instant,
    recent_started: Instant,
    motion_at: Option<Instant>,
}

impl Default for ProjectionMeter {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            report: Default::default(),
            published_at: now,
            recent_started: now,
            motion_at: None,
        }
    }
}

impl ProjectionMeter {
    fn record(
        &mut self,
        unchanged: bool,
        objects: Option<u64>,
        started: Instant,
        inventory_us: Option<u64>,
        refreshed: u64,
    ) -> Option<wow_state::diagnostic_performance::ProjectionPerformance> {
        let elapsed = elapsed_us(started);
        let now = Instant::now();
        if now.duration_since(self.recent_started) >= Duration::from_secs(60) {
            self.report.recent_projection_us = Default::default();
            self.recent_started = now;
        }
        self.report.frames_received += 1;
        self.report.frames_without_observation_changes += u64::from(unchanged);
        if let Some(objects) = objects {
            self.report.world_projection_count += 1;
            self.report.world_projection_objects += objects;
            self.report.world_projection_us.record(elapsed);
            self.report.recent_projection_us.record(elapsed);
            if let Some(us) = inventory_us {
                self.report.inventory_projection_us.record(us);
            }
        }
        if refreshed > 0 {
            self.motion_at = Some(now);
            self.report.motion_refresh_count += refreshed;
        }
        if now.duration_since(self.published_at) < Duration::from_secs(1) {
            return None;
        }
        self.published_at = now;
        self.report.motion_refresh_age_ms = self
            .motion_at
            .map(|t| u64::try_from(now.duration_since(t).as_millis()).unwrap_or(u64::MAX));
        Some(self.report.clone())
    }
}

// The pinned processor serializes its decoded, ordered update blocks before
// applying them to its canonical object map. Lifetime timestamps alone cannot
// distinguish a missing max at CREATE from a later sparse max update.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OmittedCreateHealth {
    Unit,
    OwnPlayer,
}

impl OmittedCreateHealth {
    fn from_create(
        block: &serde_json::Value,
        guid: EntityId,
        player: Option<EntityId>,
    ) -> Option<Self> {
        let data = block.get("update_data")?;
        let fields = data.get("object_fields")?.as_object()?;
        let unit = data.get("unit_fields")?.as_object()?;
        if guid.0 == 0
            || fields.get("Guid")?.as_u64()? != guid.0
            || unit.contains_key("Health")
            || !(1..=i64::from(i32::MAX)).contains(&unit.get("MaxHealth")?.as_i64()?)
        {
            return None;
        }
        match (
            block.get("object_type_id")?.as_str()?,
            fields.get("Type")?.as_i64()?,
        ) {
            ("Unit", 9) => Some(Self::Unit),
            ("Player", 25)
                if player == Some(guid)
                    && block
                        .get("movement")?
                        .get("object_update_flags")?
                        .as_str()?
                        .split('|')
                        .any(|flag| flag.trim() == "SELF") =>
            {
                Some(Self::OwnPlayer)
            }
            _ => None,
        }
    }

    fn current_max(self, object: &Object, player: Option<EntityId>) -> Option<u32> {
        let (kind, mask, raw_type) = match self {
            Self::Unit => (
                ObjectTypeId::Unit,
                ObjectTypeMask::OBJECT | ObjectTypeMask::UNIT,
                9,
            ),
            Self::OwnPlayer
                if player == Some(EntityId(object.guid().0))
                    && object.movement.as_ref().is_some_and(|movement| {
                        movement
                            .object_update_flags
                            .contains(ObjectUpdateFlags::SELF)
                    }) =>
            {
                (
                    ObjectTypeId::Player,
                    ObjectTypeMask::OBJECT | ObjectTypeMask::UNIT | ObjectTypeMask::PLAYER,
                    25,
                )
            }
            Self::OwnPlayer => return None,
        };
        if object.guid().0 == 0
            || object.object_type_id() != kind
            || object.object_type_mask != mask
            || object.object_fields.get(&ObjectField::Guid)
                != Some(&FieldValue::Long(object.guid().0))
            || object.object_fields.get(&ObjectField::Type) != Some(&FieldValue::Integer(raw_type))
            || object.unit_fields.contains_key(&UnitField::Health)
        {
            return None;
        }
        match object.unit_fields.get(&UnitField::MaxHealth) {
            Some(FieldValue::Integer(max)) if *max > 0 => Some(*max as u32),
            _ => None,
        }
    }
}

// Only the parser-owned structured metadata is consulted here. No duplicate
// packet decoder or mutation of Tentacli's raw field cache.
fn update_object_provenance(
    evidence: &mut BTreeMap<EntityId, OmittedCreateHealth>,
    json: &str,
    player: Option<EntityId>,
) -> Option<BTreeSet<EntityId>> {
    let packet: serde_json::Value = serde_json::from_str(json).ok()?;
    let blocks = packet.get("blocks")?.as_array()?;
    if packet.get("blocks_amount")?.as_u64()? != u64::try_from(blocks.len()).ok()? {
        return None;
    }
    // A final-map projection cannot see an actual removal followed by
    // recreation of the same GUID in this packet. Keep only the latest
    // coherent candidate; apply it to previously represented units below.
    let mut removed = BTreeSet::new();
    let mut recreated_units = BTreeSet::new();
    for block in blocks {
        match block.get("block_type")?.as_str()? {
            "CreateObject" | "CreateObject2" => {
                let guid = EntityId(block.get("guid")?.as_u64()?);
                evidence.remove(&guid);
                recreated_units.remove(&guid);
                if removed.contains(&guid) && coherent_unit_create(block, guid) {
                    recreated_units.insert(guid);
                }
                if let Some(proof) = OmittedCreateHealth::from_create(block, guid, player) {
                    evidence.insert(guid, proof);
                }
            }
            "Values" => {
                let guid = EntityId(block.get("guid")?.as_u64()?);
                let data = block.get("update_data")?.as_object()?;
                let health_written = match data.get("unit_fields") {
                    Some(fields) => fields.as_object()?.contains_key("Health"),
                    None => false,
                };
                let identity_written = match data.get("object_fields") {
                    Some(fields) => {
                        let fields = fields.as_object()?;
                        fields.contains_key("Guid") || fields.contains_key("Type")
                    }
                    None => false,
                };
                if health_written || identity_written {
                    evidence.remove(&guid);
                }
                if identity_written {
                    recreated_units.remove(&guid);
                }
            }
            "OutOfRangeObjects" | "NearObjects" => {
                let count = block.get("guid_count")?.as_u64()?;
                let guids = match block.get("guids") {
                    Some(value) => value.as_array()?.as_slice(),
                    None if count == 0 => &[],
                    None => return None,
                };
                if count != u64::try_from(guids.len()).ok()? {
                    return None;
                }
                for guid in guids {
                    let guid = EntityId(guid.as_u64()?);
                    if block["block_type"] == "OutOfRangeObjects" {
                        evidence.remove(&guid);
                        recreated_units.remove(&guid);
                        removed.insert(guid);
                    }
                }
            }
            "Movement" => {
                block.get("guid")?.as_u64()?;
                block.get("movement")?.as_object()?;
            }
            _ => return None,
        }
    }
    Some(recreated_units)
}

fn coherent_unit_create(block: &serde_json::Value, guid: EntityId) -> bool {
    let Some(fields) = block
        .get("update_data")
        .and_then(|data| data.get("object_fields"))
        .and_then(serde_json::Value::as_object)
    else {
        return false;
    };
    guid.0 != 0
        && block
            .get("object_type_id")
            .and_then(serde_json::Value::as_str)
            == Some("Unit")
        && fields.get("Guid").and_then(serde_json::Value::as_u64) == Some(guid.0)
        && fields.get("Type").and_then(serde_json::Value::as_i64) == Some(9)
}

fn coherent_current_unit(object: &Object, guid: EntityId) -> bool {
    object.guid().0 == guid.0
        && object.object_type_id() == ObjectTypeId::Unit
        && object.object_type_mask == (ObjectTypeMask::OBJECT | ObjectTypeMask::UNIT)
        && object.object_fields.get(&ObjectField::Guid) == Some(&FieldValue::Long(guid.0))
        && object.object_fields.get(&ObjectField::Type) == Some(&FieldValue::Integer(9))
}

/// Stateful bridge around Tentacli's WotLK ObjectProcessor.
///
/// The proxy owns this adapter per configured WorldSession. Tentacli maintains
/// packet-derived object state; wow-bot then projects that state into typed
/// ProtocolObservation values. The Tentacli context itself never becomes the
/// bot's authoritative state.
pub struct ObjectObservationRuntime {
    performance: Option<ProjectionMeter>,
    processor: ObjectProcessor,
    context: Arc<RwLock<CtxMap>>,
    motion: BTreeMap<EntityId, motion::Motion>,
    known: BTreeMap<EntityId, wow_state::entities::EntityState>,
    omitted_create_health: BTreeMap<EntityId, OmittedCreateHealth>,
    known_quest_slots: QuestSlots,
    quest_journal_observed: bool,
    known_inventory: Option<BTreeMap<u32, u32>>,
    known_inventory_instances: Option<Vec<InventoryItemInstance>>,
    known_bank_items: Option<Vec<wow_state::inventory::BankItemInstance>>,
    known_auction_owned: Vec<wow_state::inventory::AuctionOwnedEvidence>,
    known_backpack_free_slots: Option<u16>,
    known_controlled_mover: Option<EntityId>,
    last_controlled_position: Option<WorldPosition>,
    last_controlled_flags: u32,
    last_money: Option<u64>,
    known_equipped_ranged_item: Option<u32>,
    equipment_observed: bool,
    known_equipped_items: Option<BTreeMap<u8, u32>>,
    known_equipped_item_instances: Option<BTreeMap<u8, wow_state::inventory::EquippedItemInstance>>,
    equipment_slots_observed: bool,
    known_permanent_enchants: BTreeMap<EntityId, u32>,
    known_equipment_condition: Option<wow_state::inventory::EquipmentCondition>,
    profession_skill_info_observed: bool,
    known_profession_skills: Option<ProfessionSkills>,
    pet_control_observed: bool,
    last_class_id: Option<u8>,
    last_player_position: Option<WorldPosition>,
    last_player_movement: Option<(bool, u32, u32)>,
    last_run_speed: Option<f32>,
    map_id: u32,
    player_guid: Option<EntityId>,
    world_initialized: bool,
    last_transport: Option<wow_state::transport::TransportState>,
    transport_observed: bool,
}

/// AzerothCore Unit::SendPeriodicAuraLog. Only the single, flat periodic
/// damage shape has an amount that can be compared across player ticks.
fn periodic_damage(body: &[u8]) -> Option<(EntityId, EntityId, u32, u32)> {
    use wow_domain::binary::u32_le_at;
    let mut cursor = 0;
    let target = EntityId(read_packed_guid(body, &mut cursor)?);
    let caster = EntityId(read_packed_guid(body, &mut cursor)?);
    let fields = body.get(cursor..)?;
    if fields.len() != 33
        || u32_le_at(fields, 4)? != 1
        || u32_le_at(fields, 8)? != 3
        || fields[32] > 1
    {
        return None;
    }
    let gross = u32_le_at(fields, 12)?
        .checked_add(u32_le_at(fields, 24)?)?
        .checked_add(u32_le_at(fields, 28)?)?;
    Some((target, caster, u32_le_at(fields, 0)?, gross))
}

impl ObjectObservationRuntime {
    pub async fn auction_source_matches(&self, work: &wow_domain::AuctionSurplusWork) -> bool {
        let guard = self.context.read().await;
        let Some(player) = self.player_guid else {
            return false;
        };
        let Some(map) = objects(&guard) else {
            return false;
        };
        let Some(owner) = map.get(&PackedGuid(player.0)) else {
            return false;
        };
        let Some(npc) = map.get(&PackedGuid(work.auctioneer.0)) else {
            return false;
        };
        let player_at = object_to_entity(owner, object_names(&guard), self.map_id).position;
        let observed_npc = object_to_entity(npc, object_names(&guard), self.map_id);
        if !observed_npc
            .npc_flags
            .is_some_and(|flags| flags & 0x0020_0000 != 0)
            || !observed_npc.interactable
            || !player_at
                .zip(observed_npc.position)
                .is_some_and(|(from, to)| {
                    from.map == to.map && from.point.distance(to.point) <= 5.0
                })
        {
            return false;
        }
        let Some(backpack) =
            observed_backpack_slots(owner).and_then(|slots| backpack_instances(slots, map, player))
        else {
            return false;
        };
        let Some(source) = backpack.iter().find(|item| {
            item.guid == work.item_guid
                && item.item == work.item
                && item.count == work.count
                && item.backpack_slot == work.slot
        }) else {
            return false;
        };
        let Some(object) = map.get(&PackedGuid(source.guid.0)) else {
            return false;
        };
        let Some(life) =
            object_lifecycle(&guard).and_then(|registry| registry.get(&PackedGuid(source.guid.0)))
        else {
            return false;
        };
        if life.is_removed() || life.created_at() != work.created_at {
            return false;
        }
        let Some(proof) = auction_owned_evidence(object, source, player, life.created_at()) else {
            return false;
        };
        player_money(owner) == Some(work.wallet)
            && proof.flags == 0
            && proof.duration == 0
            && proof.random_property == 0
            && !proof.has_enchant
            && carried_counts(owner, &backpack, map, player)
                .and_then(|items| items.get(&work.item).copied())
                == Some(work.carried_before)
    }

    /// Current carried stock, money and exact former GUID absence after listing.
    pub async fn auction_settlement(
        &self,
        work: &wow_domain::AuctionSurplusWork,
    ) -> Option<(bool, u32, u64)> {
        let guard = self.context.read().await;
        let player = self.player_guid?;
        let map = objects(&guard)?;
        let owner = map.get(&PackedGuid(player.0))?;
        let backpack = backpack_instances(observed_backpack_slots(owner)?, map, player)?;
        let count = carried_counts(owner, &backpack, map, player)?
            .get(&work.item)
            .copied()
            .unwrap_or_default();
        let money = player_money(owner)?;
        let absent = !map.contains_key(&PackedGuid(work.item_guid.0));
        Some((absent, count, money))
    }

    pub fn new() -> Result<Self> {
        let (processor, context) = new_processor_context()?;
        Ok(Self {
            performance: std::env::var_os("WOW_BOT_DISABLE_PROJECTION_METRICS")
                .is_none()
                .then(ProjectionMeter::default),
            processor,
            context,
            motion: BTreeMap::new(),
            known: BTreeMap::new(),
            omitted_create_health: BTreeMap::new(),
            known_quest_slots: BTreeMap::new(),
            quest_journal_observed: false,
            known_inventory: None,
            known_inventory_instances: None,
            known_bank_items: None,
            known_auction_owned: Vec::new(),
            known_backpack_free_slots: None,
            known_controlled_mover: None,
            last_controlled_position: None,
            last_controlled_flags: 0,
            last_money: None,
            known_equipped_ranged_item: None,
            equipment_observed: false,
            known_equipped_items: None,
            known_equipped_item_instances: None,
            equipment_slots_observed: false,
            known_permanent_enchants: BTreeMap::new(),
            known_equipment_condition: None,
            profession_skill_info_observed: false,
            known_profession_skills: None,
            pet_control_observed: false,
            last_class_id: None,
            last_player_position: None,
            last_player_movement: None,
            last_run_speed: None,
            map_id: 0,
            player_guid: None,
            world_initialized: false,
            last_transport: None,
            transport_observed: false,
        })
    }

    /// Return conditional fields only from the matching server-observed object pose.
    /// Projected movement cannot supply the missing fields.
    pub async fn movement_wire_fields(
        &self,
        mover: EntityId,
        position: WorldPosition,
        flags: u32,
    ) -> Option<crate::movement::MovementWireFields> {
        use crate::movement::{MovementWireFields, TransportWireFields};
        if self.map_id != position.map {
            return None;
        }
        let guard = self.context.read().await;
        let object = objects(&guard)?.get(&PackedGuid(mover.0))?;
        let info = object.movement.as_ref()?.movement_info.as_ref()?;
        let p = info.location.point;
        if info.movement_flags.bits() != flags
            || position.point != wow_domain::Vec3::new(p.x, p.y, p.z)
            || position.orientation != info.location.direction
        {
            return None;
        }
        Some(MovementWireFields {
            extra_flags: info.movement_extra_flags.bits(),
            transport: info.taxi_info.as_ref().map(|t| TransportWireFields {
                guid: EntityId(t.guid.0),
                point: [
                    t.location.point.x,
                    t.location.point.y,
                    t.location.point.z,
                    t.location.direction,
                ],
                time: t.time,
                seat: t.seat,
                time2: t.time2,
            }),
            pitch: info.pitch,
            fall_time: info.fall_time,
            jump: info.jump_info.as_ref().map(|j| {
                [
                    j.vertical_speed,
                    j.sin_angle,
                    j.cos_angle,
                    j.horizontal_speed,
                ]
            }),
            spline_elevation: info.spline_elevation,
        })
    }

    pub fn set_world(
        &mut self,
        position: WorldPosition,
        player_guid: Option<EntityId>,
    ) -> Result<()> {
        // Login already set the GUID. The worker clears its observations on every
        // new world entry, even for the same class at the same location.
        let repeat_login = self.world_initialized && player_guid.is_some();
        let area_changed = self.world_initialized
            && (self.map_id != position.map
                || self.last_player_position.is_some_and(|previous| {
                    previous.map != position.map || previous.point.distance(position.point) > 100.0
                }));
        if repeat_login || area_changed {
            return self.change_world(position, player_guid);
        }
        self.apply_world_position(position, player_guid);
        Ok(())
    }

    pub fn change_world(
        &mut self,
        position: WorldPosition,
        player_guid: Option<EntityId>,
    ) -> Result<()> {
        self.reset_world_objects()?;
        self.apply_world_position(position, player_guid);
        Ok(())
    }

    fn reset_world_objects(&mut self) -> Result<()> {
        (self.processor, self.context) = new_processor_context()?;
        self.motion.clear();
        self.known.clear();
        self.omitted_create_health.clear();
        self.known_inventory = None;
        self.known_inventory_instances = None;
        self.known_bank_items = None;
        self.known_auction_owned.clear();
        self.known_backpack_free_slots = None;
        self.known_controlled_mover = None;
        self.last_controlled_position = None;
        self.last_controlled_flags = 0;
        self.last_money = None;
        self.known_equipped_ranged_item = None;
        self.equipment_observed = false;
        self.known_equipped_items = None;
        self.known_equipped_item_instances = None;
        self.equipment_slots_observed = false;
        self.known_permanent_enchants.clear();
        self.known_equipment_condition = None;
        self.profession_skill_info_observed = false;
        self.known_profession_skills = None;
        self.pet_control_observed = false;
        self.last_class_id = None;
        self.last_player_movement = None;
        self.last_run_speed = None;
        self.last_transport = None;
        self.transport_observed = false;
        Ok(())
    }

    fn apply_world_position(&mut self, position: WorldPosition, player_guid: Option<EntityId>) {
        if player_guid.is_some() {
            self.quest_journal_observed = false;
            self.profession_skill_info_observed = false;
            self.known_profession_skills = None;
            self.last_transport = None;
            self.transport_observed = false;
        }
        self.map_id = position.map;
        self.last_player_position = Some(position);
        self.world_initialized = true;
        if let Some(guid) = player_guid {
            self.set_player_guid(guid);
        }
    }

    pub fn set_player_guid(&mut self, player_guid: EntityId) {
        if self.player_guid != Some(player_guid) {
            self.omitted_create_health
                .retain(|_, proof| *proof == OmittedCreateHealth::Unit);
            self.known_quest_slots.clear();
            self.quest_journal_observed = false;
        }
        self.player_guid = Some(player_guid);
    }

    /// Apply independent server death evidence to the same canonical unit
    /// object that receives subsequent partial VALUES updates. Without this,
    /// projecting a non-health update replays pre-credit cached alive health.
    /// The next ordinary projection emits the change; explicit later health,
    /// CREATE, removal and world reset retain their existing meanings.
    pub async fn apply_server_observation(&mut self, observation: &ProtocolObservation) {
        let ProtocolObservation::CreatureKilled { victim, .. } = observation else {
            return;
        };
        if !self.world_initialized || victim.0 == 0 {
            return;
        }
        {
            let mut guard = self.context.write().await;
            let Some(object) =
                tentacli::plugins::wow::wotlk::realm::object::objects_mut(&mut guard)
                    .and_then(|objects| objects.get_mut(&PackedGuid(victim.0)))
            else {
                return;
            };
            if object.guid().0 != victim.0 || object.object_type_id() != ObjectTypeId::Unit {
                return;
            }
            object
                .unit_fields
                .insert(UnitField::Health, FieldValue::Integer(0));
        }
        // Ordinary projection freezes an existing matching victim model on death.
        // A newer raw pose or reused live object still invalidates that model.
    }

    fn observe_ground_tick(
        &mut self,
        owner: EntityId,
        body: &[u8],
        now: u64,
    ) -> Option<ProtocolObservation> {
        let (target, caster, spell, amount) = periodic_damage(body)?;
        if target != owner || amount == 0 {
            return None;
        }
        // The wire packet has no dynamic-object GUID. Never assign an
        // ambiguous event to a particular field, even if one is nearer.
        let mut matches = self.known.values_mut().filter(|entity| {
            entity.ground_effect.as_ref().is_some_and(|e| {
                e.caster == caster && e.spell_id == spell && e.position.map == self.map_id
            })
        });
        let entity = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let effect = entity.ground_effect.as_mut()?;
        effect.server_cast_time_ms?;
        if !effect.is_valid()
            || now < effect.observed_at_ms
            || effect.expires_at_ms.is_some_and(|end| end <= now)
        {
            return None;
        }
        effect.observe_tick(now, amount);
        Some(ProtocolObservation::EntityUpsert {
            entity: entity.clone(),
        })
    }

    pub async fn observe(&mut self, opcode: u16, body: &[u8]) -> Result<Vec<ProtocolObservation>> {
        let measure = self.performance.is_some();
        let mut refreshed = 0u64;
        let mut object_count = None;
        let mut inventory_us = None;
        let mut observations = Vec::new();
        let mut incoming_motion = (opcode == 0x00dd)
            .then(|| motion::parse(body))
            .flatten()
            .filter(|(id, _)| {
                self.known
                    .get(id)
                    .is_some_and(|e| e.kind == wow_state::entities::EntityKind::Unit)
                    && Some(*id) != self.known_controlled_mover
            });
        if self.world_initialized
            && let Some(owner) = self.player_guid
        {
            if opcode == tentacli::plugins::wow::wotlk::opcodes::Opcode::SMSG_ENVIRONMENTALDAMAGELOG
                && let Some(damage) =
                    parse_environmental_damage(body, owner, self.map_id, Millis::wall_clock_now())
            {
                observations.push(ProtocolObservation::EnvironmentalDamage(damage));
            }
            if opcode == tentacli::plugins::wow::wotlk::opcodes::Opcode::SMSG_PERIODICAURALOG
                && let Some(update) =
                    self.observe_ground_tick(owner, body, Millis::wall_clock_now().0)
            {
                observations.push(update);
            }
            if opcode == SMSG_TOTEM_CREATED
                && let Some(totem) = parse_totem_created(body, Millis::wall_clock_now())
            {
                // AzerothCore sends this packet directly to the summon owner.
                observations.push(ProtocolObservation::OwnedTotemCreated { owner, totem });
            } else if opcode == SMSG_CANCEL_AUTO_REPEAT
                && let Some(unit) = parse_cancel_auto_repeat(body)
            {
                observations.push(ProtocolObservation::AutoRepeatCancelled { owner, unit });
            }
        }
        if opcode == SMSG_BATTLEFIELD_STATUS
            && let Some(mut queue) = parse_battleground_status(body)
        {
            queue.invite_expires_at_ms = queue.invite_timeout_ms.map(|duration| {
                Millis::wall_clock_now()
                    .0
                    .saturating_add(u64::from(duration))
            });
            observations.push(ProtocolObservation::BattlegroundQueue(queue));
        }
        if opcode == SMSG_PET_SPELLS
            && let Some(packet) = wow_state::pets::parse_controlled_unit_spell_bar(body)
        {
            observations.push(ProtocolObservation::PetControl {
                pet: packet.mover,
                reaction: packet.reaction,
                abilities: packet.abilities,
            });
            self.pet_control_observed = true;
        } else if opcode == SMSG_TALENTS_INFO
            && body.first().copied() == Some(0)
            && !self.pet_control_observed
        {
            // AzerothCore sends the player talent packet after pet initialization.
            // If no pet-spell packet arrived first, this confirms no active pet.
            observations.push(ProtocolObservation::PetControl {
                pet: None,
                reaction: None,
                abilities: Vec::new(),
            });
            self.pet_control_observed = true;
        }
        let mut packet = Packet::default();
        packet.set_type(PacketType::Incoming);
        packet.set_opcode(PacketOpcode::U16(opcode));
        packet.set_packet_size(body.len());
        packet.set_body(body.to_vec());

        use tentacli::plugins::wow::wotlk::opcodes::Opcode;
        let object_update = matches!(
            opcode,
            Opcode::SMSG_UPDATE_OBJECT | Opcode::SMSG_COMPRESSED_UPDATE_OBJECT
        );
        let processed = self
            .processor
            .process(&mut packet, self.context.clone())
            .await;
        if object_update && processed.as_ref().is_err() {
            self.omitted_create_health.clear();
        }
        let mut recreated_units = BTreeSet::new();
        if let Some(outputs) = processed? {
            self.apply_outputs(outputs).await;
            if object_update {
                match update_object_provenance(
                    &mut self.omitted_create_health,
                    &packet.content.json,
                    self.player_guid,
                ) {
                    Some(units) => recreated_units = units,
                    None => self.omitted_create_health.clear(),
                }
            }
        } else {
            if object_update {
                self.omitted_create_health.clear();
            }
            // Without a completed processor handler, do not associate the
            // frame header with a path retained from an older object update.
            incoming_motion = None;
        }

        if opcode == SMSG_TALENTS_INFO
            && let Some((
                group_count,
                active_group,
                talents,
                glyph_properties,
                unspent_points,
                groups,
            )) = parse_player_talents_info(body)
        {
            observations.push(ProtocolObservation::PlayerTalents {
                group_count,
                active_group,
                talents,
                glyph_properties,
                unspent_points,
                groups,
            });
        }
        let mut current = BTreeMap::new();
        let project_started = measure.then(Instant::now);
        {
            let guard = self.context.read().await;
            let mut inventory = None;
            let mut inventory_instances = None;
            let mut bank_items = None;
            let mut auction_owned = Vec::new();
            let mut permanent_enchants = BTreeMap::new();
            let map = objects(&guard);
            let inventory_started = measure.then(Instant::now);
            observe_own_inventory_evidence(
                map,
                self.player_guid,
                &mut self.known_backpack_free_slots,
                &mut self.last_money,
                &mut self.known_equipment_condition,
                &mut observations,
            );
            if let Some(map) = map {
                object_count = Some(map.len() as u64);
                let names = object_names(&guard);
                let lifecycle = object_lifecycle(&guard);
                self.omitted_create_health.retain(|id, proof| {
                    let guid = PackedGuid(id.0);
                    lifecycle
                        .and_then(|registry| registry.get(&guid))
                        .is_some_and(|entry| !entry.is_removed())
                        && map.get(&guid).is_some_and(|object| {
                            proof.current_max(object, self.player_guid).is_some()
                        })
                });
                let player_faction = self
                    .player_guid
                    .and_then(|player| map.get(&PackedGuid(player.0)))
                    .and_then(|player| player.as_unit())
                    .and_then(|player| player.faction_template());
                if let Some(player) = self.player_guid
                    && let Some(owner) = map.get(&PackedGuid(player.0))
                {
                    permanent_enchants = owned_item_permanent_enchants(owner, map, player);
                }

                let controlled_mover = self.player_guid.and_then(|player| {
                    map.values()
                        .find(|object| object.guid().0 == player.0)
                        .and_then(controlled_mover_of)
                });
                for id in recreated_units {
                    let guid = PackedGuid(id.0);
                    if Some(id) != self.player_guid
                        && Some(id) != self.known_controlled_mover
                        && Some(id) != controlled_mover
                        && self.known.get(&id).is_some_and(|entity| {
                            entity.kind == wow_state::entities::EntityKind::Unit
                        })
                        && lifecycle
                            .and_then(|registry| registry.get(&guid))
                            .is_some_and(|entry| !entry.is_removed())
                        && map
                            .get(&guid)
                            .is_some_and(|object| coherent_current_unit(object, id))
                    {
                        // Retire only the old represented NPC. The canonical
                        // replacement remains and must produce a fresh upsert,
                        // even if its public fields are identical.
                        self.known.remove(&id);
                        self.motion.remove(&id);
                        observations.push(ProtocolObservation::EntityRemoved { entity: id });
                    }
                }
                let controlled_object = controlled_mover
                    .and_then(|mover| map.values().find(|object| object.guid().0 == mover.0));
                let controlled_position = controlled_object
                    .and_then(|object| object_to_entity(object, names, self.map_id).position);
                let controlled_flags = controlled_object
                    .and_then(|object| object.movement.as_ref())
                    .and_then(|movement| movement.movement_info.as_ref())
                    .map(|info| info.movement_flags.bits())
                    .unwrap_or_default();
                if controlled_mover != self.known_controlled_mover
                    || controlled_position != self.last_controlled_position
                    || controlled_flags != self.last_controlled_flags
                {
                    observations.push(ProtocolObservation::ControlledMover {
                        mover: controlled_mover,
                        position: controlled_position,
                        flags: controlled_flags,
                    });
                    self.known_controlled_mover = controlled_mover;
                    self.last_controlled_position = controlled_position;
                    self.last_controlled_flags = controlled_flags;
                }
                if let Some(player) = self.player_guid
                    && let Some(owner) = map.get(&PackedGuid(player.0))
                    && let Some(slots) = observed_backpack_slots(owner)
                {
                    inventory_instances = backpack_instances(slots, map, player);
                    bank_items = observed_base_bank_items(owner, map, player);
                    if let Some(backpack) = &inventory_instances {
                        auction_owned = backpack
                            .iter()
                            .filter_map(|instance| {
                                let entry = lifecycle?.get(&PackedGuid(instance.guid.0))?;
                                if entry.is_removed() {
                                    return None;
                                }
                                let object = map.get(&PackedGuid(instance.guid.0))?;
                                auction_owned_evidence(object, instance, player, entry.created_at())
                            })
                            .collect();
                        inventory = carried_counts(owner, backpack, map, player);
                    }
                }
                let ranged = self
                    .player_guid
                    .and_then(|player| map.get(&PackedGuid(player.0)))
                    .and_then(|player| equipped_ranged_item_of(player, map));
                if ranged
                    != self
                        .equipment_observed
                        .then_some(self.known_equipped_ranged_item)
                {
                    observations.push(match ranged {
                        Some(item) => ProtocolObservation::EquippedRangedItem { item },
                        None => ProtocolObservation::EquippedRangedItemUnavailable,
                    });
                    self.known_equipped_ranged_item = ranged.flatten();
                    self.equipment_observed = ranged.is_some();
                }
                inventory_us = inventory_started.map(elapsed_us);
                for object in map.values() {
                    let complete_create_observed = lifecycle
                        .and_then(|registry| registry.get(&object.guid()))
                        .is_some_and(|entry| !entry.is_removed());
                    let mut entity = object_to_entity_for_player(
                        object,
                        names,
                        self.map_id,
                        player_faction,
                        complete_create_observed,
                    );
                    if entity.health.is_none()
                        && let Some(max) = self
                            .omitted_create_health
                            .get(&entity.id)
                            .and_then(|proof| proof.current_max(object, self.player_guid))
                    {
                        entity.health = Some((0, max));
                    }
                    if incoming_motion
                        .as_ref()
                        .is_some_and(|(id, _)| *id == entity.id)
                        && let Some((id, mut movement)) = incoming_motion.take()
                        && !entity.is_dead()
                        && Some(id) != controlled_mover
                    {
                        movement.use_decoded_path(object);
                        self.motion.insert(id, movement);
                    }
                    if let Some(movement) = self.motion.get_mut(&entity.id) {
                        let dead = entity.is_dead();
                        if Some(entity.id) == controlled_mover
                            || !movement.apply_to_unit(
                                &mut entity.position,
                                self.map_id,
                                object.into(),
                                dead,
                            )
                        {
                            self.motion.remove(&entity.id);
                        } else if measure {
                            refreshed += 1;
                        }
                    }
                    if self.player_guid == Some(entity.id)
                        && self.known.get(&entity.id).is_none_or(|previous| {
                            previous.power_type != entity.power_type
                                || previous.power != entity.power
                                || previous.shapeshift_form != entity.shapeshift_form
                        })
                    {
                        tracing::info!(
                            player=?entity.id,
                            power_type=?entity.power_type,
                            power=?entity.power,
                            shapeshift_form=?entity.shapeshift_form,
                            raw_bytes0=?object.unit_fields.get(&UnitField::Bytes0),
                            raw_bytes2=?object.unit_fields.get(&UnitField::Bytes2),
                            raw_powers=?object.unit_fields.get(&UnitField::Powers),
                            raw_max_powers=?object.unit_fields.get(&UnitField::MaxPowers),
                            "player combat state observation updated"
                        );
                    }
                    if self.player_guid == Some(entity.id) {
                        entity.self_resurrection_spell = observed_self_resurrection_field(
                            entity.is_dead(),
                            object.player_fields.get(&PlayerField::SelfResSpell),
                        );
                        if let Some(snapshot) = object
                            .player_fields
                            .get(&PlayerField::SkillInfo)
                            .and_then(profession_skills_from_field)
                            && (!self.profession_skill_info_observed
                                || self.known_profession_skills.as_ref() != Some(&snapshot))
                        {
                            observations.push(ProtocolObservation::ProfessionSnapshot {
                                skills: snapshot.0.clone(),
                                slots: snapshot.1.clone(),
                            });
                            self.known_profession_skills = Some(snapshot);
                            self.profession_skill_info_observed = true;
                        }
                        let equipped_item_instances = equipped_item_instances_of(object, map);
                        let equipped_items = equipped_item_instances.as_ref().map(|instances| {
                            instances
                                .iter()
                                .map(|(slot, instance)| (*slot, instance.item))
                                .collect()
                        });
                        if !self.equipment_slots_observed
                            || equipped_items != self.known_equipped_items
                            || equipped_item_instances != self.known_equipped_item_instances
                        {
                            observations.push(ProtocolObservation::EquippedItems {
                                items: equipped_items.clone(),
                                instances: equipped_item_instances.clone(),
                            });
                            self.known_equipped_items = equipped_items;
                            self.known_equipped_item_instances = equipped_item_instances;
                            self.equipment_slots_observed = true;
                        }
                        if let Some(class_id) = object
                            .as_player()
                            .and_then(|player| player.class())
                            .map(|class| class as u8)
                            && self.last_class_id != Some(class_id)
                        {
                            observations.push(ProtocolObservation::PlayerClass { class_id });
                            self.last_class_id = Some(class_id);
                        }
                        if let Some(movement) = object.movement.as_ref() {
                            if let Some(info) = movement.movement_info.as_ref()
                                && let Some(position) = entity.position
                            {
                                let sample = player_movement(info);
                                if self.last_player_position != Some(position)
                                    || self.last_player_movement != Some(sample)
                                {
                                    let (moving, flags, client_time) = sample;
                                    observations.push(ProtocolObservation::PlayerPosition {
                                        position,
                                        moving,
                                        flags,
                                        client_time,
                                    });
                                    self.last_player_position = Some(position);
                                    self.last_player_movement = Some(sample);
                                }
                            }
                            if let Some(speed) = movement
                                .movement_speed
                                .as_ref()
                                .and_then(|speeds| speeds.0.get(&UnitMoveType::Run))
                                .copied()
                                .filter(|speed| speed.is_finite() && (0.1..=100.0).contains(speed))
                                && self.last_run_speed != Some(speed)
                            {
                                observations.push(ProtocolObservation::RunSpeedChanged {
                                    yards_per_second: speed,
                                });
                                self.last_run_speed = Some(speed);
                            }
                        }
                        if let Some(transport) = transport_state(object)
                            && (!self.transport_observed
                                || self.last_transport.as_ref() != Some(&transport))
                        {
                            observations.push(ProtocolObservation::Transport {
                                state: transport.clone(),
                            });
                            self.last_transport = Some(transport);
                            self.transport_observed = true;
                        }
                        let full_journal =
                            !self.quest_journal_observed && full_own_player_object(object);
                        match object.player_fields.get(&PlayerField::QuestLog) {
                            Some(FieldValue::CustomArray(rows)) => {
                                if full_journal {
                                    // On CREATE, absent slot IDs are stock zero fields, not delta omissions.
                                    let mut full_rows = rows.clone();
                                    full_rows.resize(25, Vec::new());
                                    for row in &mut full_rows {
                                        if row.first().is_none_or(Option::is_none) {
                                            if row.is_empty() {
                                                row.push(None);
                                            }
                                            row[0] = Some(FieldValue::Integer(0));
                                        }
                                    }
                                    update_quest_journal(
                                        &full_rows,
                                        &mut self.known_quest_slots,
                                        &mut observations,
                                    );
                                } else {
                                    update_quest_journal(
                                        rows,
                                        &mut self.known_quest_slots,
                                        &mut observations,
                                    );
                                }
                            }
                            None if full_journal => {
                                for (quest, _, _) in self.known_quest_slots.values() {
                                    observations
                                        .push(ProtocolObservation::QuestRemoved { quest: *quest });
                                }
                                self.known_quest_slots.clear();
                            }
                            _ => {}
                        }
                        if full_journal
                            && matches!(
                                object.player_fields.get(&PlayerField::QuestLog),
                                None | Some(FieldValue::CustomArray(_))
                            )
                        {
                            observations.push(ProtocolObservation::QuestJournalObserved);
                            self.quest_journal_observed = true;
                        }
                    }
                    if let Some(effect) = entity.ground_effect.as_mut()
                        && let Some(previous) = self
                            .known
                            .get(&entity.id)
                            .and_then(|previous| previous.ground_effect.as_ref())
                    {
                        effect.retain_observation_time(previous);
                    }
                    if self.known.get(&entity.id) != Some(&entity) {
                        observations.push(ProtocolObservation::EntityUpsert {
                            entity: entity.clone(),
                        });
                    }
                    current.insert(entity.id, entity);
                }
            }
            if inventory != self.known_inventory {
                observations.push(match &inventory {
                    Some(items) => ProtocolObservation::InventoryTotals {
                        items: items.clone(),
                    },
                    None => ProtocolObservation::InventoryTotalsUnavailable,
                });
                self.known_inventory = inventory;
            }
            if permanent_enchants != self.known_permanent_enchants {
                observations.push(ProtocolObservation::OwnedItemPermanentEnchants {
                    slots: permanent_enchants.clone(),
                });
                self.known_permanent_enchants = permanent_enchants;
            }
            if self.known_bank_items != bank_items {
                observations.push(ProtocolObservation::BankItemsObserved {
                    items: bank_items.clone(),
                });
                self.known_bank_items = bank_items;
            }
            observe_backpack_instances(
                &mut self.known_inventory_instances,
                inventory_instances,
                &mut observations,
            );
            if self.known_auction_owned != auction_owned {
                observations.push(ProtocolObservation::AuctionOwnedObserved {
                    items: auction_owned.clone(),
                });
                self.known_auction_owned = auction_owned;
            }
        }
        for removed in self
            .known
            .keys()
            .filter(|id| !current.contains_key(id))
            .copied()
        {
            observations.push(ProtocolObservation::EntityRemoved { entity: removed });
        }
        self.motion.retain(|id, _| current.contains_key(id));
        self.known = current;
        if let (Some(sample), Some(started)) = (&mut self.performance, project_started)
            && let Some(report) = sample.record(
                observations.is_empty(),
                object_count,
                started,
                inventory_us,
                refreshed,
            )
        {
            observations.push(ProtocolObservation::ProjectionPerformance(Box::new(report)));
        }
        Ok(observations)
    }

    async fn apply_outputs(&self, outputs: Vec<HandlerOutput>) {
        for output in outputs {
            if let HandlerOutput::Requests(requests) = output {
                for request in requests {
                    if let Request::SetContext(Some(callback)) = request {
                        let mut guard = self.context.write().await;
                        callback(&mut guard);
                    }
                }
            }
        }
    }
}

/// Read passenger attachment from the server's object movement block. The
/// movement bit is named TAXI by Tentacli, but WotLK uses it for ON_TRANSPORT.
fn transport_state(
    object: &tentacli::plugins::wow::wotlk::realm::object::Object,
) -> Option<wow_state::transport::TransportState> {
    use tentacli::plugins::wow::wotlk::realm::object::types::movement::MovementFlags;

    let info = object.movement.as_ref()?.movement_info.as_ref()?;
    let attached = info.movement_flags.contains(MovementFlags::TAXI);
    if !attached {
        return Some(wow_state::transport::TransportState {
            attached: Some(false),
            ..Default::default()
        });
    }
    let passenger = info.taxi_info.as_ref();
    Some(wow_state::transport::TransportState {
        attached: Some(true),
        transport: passenger
            .map(|value| EntityId(value.guid.0))
            .filter(|guid| guid.0 != 0),
        relative_position: passenger.map(|value| {
            wow_domain::Vec3::new(
                value.location.point.x,
                value.location.point.y,
                value.location.point.z,
            )
        }),
        relative_orientation: passenger.map(|value| value.location.direction),
        transport_time: passenger.map(|value| value.time),
    })
}

fn controlled_mover_of(
    object: &tentacli::plugins::wow::wotlk::realm::object::Object,
) -> Option<EntityId> {
    match object.unit_fields.get(&UnitField::Charm) {
        Some(FieldValue::Long(value)) if *value != 0 => Some(EntityId(*value)),
        _ => None,
    }
}

/// Project the canonical WotLK SkillInfo update field into skill-line ranks.
/// Each skill uses three TwoShorts entries: skill/step, current/maximum, bonuses.
fn profession_skills_from_field(field: &FieldValue) -> Option<ProfessionSkills> {
    let FieldValue::TwoShortsArray(entries) = field else {
        return None;
    };
    let mut skills = BTreeMap::new();
    let mut slots = BTreeMap::new();
    for (slot, chunk) in entries.chunks(3).enumerate() {
        let Some((skill, _step)) = chunk.first().and_then(|value| *value) else {
            continue;
        };
        let skill = skill as u16;
        if skill == 0 {
            continue;
        }
        slots.insert(slot, u32::from(skill));
        let Some((current, maximum)) = chunk.get(1).and_then(|value| *value) else {
            continue;
        };
        skills.insert(skill as u32, (current as u16, maximum as u16));
    }
    Some((skills, slots))
}

// Outer None means the inventory slot or its referenced item is still unknown;
// inner None means the observed ranged slot is empty.
fn equipped_ranged_item_of(player: &Object, objects: &ObjectMap) -> Option<Option<u32>> {
    let guid = inventory_slot_guids(player)?
        .get(17)?
        .filter(|guid| *guid != 0);
    match guid {
        Some(guid) => objects.get(&PackedGuid(guid))?.entry_id().map(Some),
        None => Some(None),
    }
}

fn equipped_item_instances_of(
    player: &Object,
    objects: &ObjectMap,
) -> Option<BTreeMap<u8, wow_state::inventory::EquippedItemInstance>> {
    let slots = inventory_slot_guids(player)?;
    let mut equipped = BTreeMap::new();
    for (slot, guid) in slots.iter().take(19).enumerate() {
        let Some(guid) = guid.filter(|guid| *guid != 0) else {
            continue;
        };
        let object = objects.values().find(|object| object.guid().0 == guid)?;
        let item = object.entry_id()?;
        equipped.insert(
            u8::try_from(slot).ok()?,
            wow_state::inventory::EquippedItemInstance {
                item,
                guid: EntityId(guid),
                temporary_enchanted: temporary_enchant_id(object).map(|id| id != 0),
            },
        );
    }
    Some(equipped)
}

fn owned_item_permanent_enchants(
    owner: &Object,
    map: &ObjectMap,
    player: EntityId,
) -> BTreeMap<EntityId, u32> {
    // Equipment and backpack slots are different stock player fields.
    // Do not infer a backpack item's enchant state from equipment slots.
    inventory_slot_guids(owner)
        .into_iter()
        .flatten()
        .take(19)
        .chain(observed_backpack_slots(owner).into_iter().flatten())
        .filter_map(|guid| guid.filter(|guid| *guid != 0))
        .filter_map(|guid| {
            let item = map.get(&PackedGuid(guid)).filter(|item| {
                item.object_type_id() == ObjectTypeId::Item && item_owned_by(item, player)
            })?;
            let enchant = permanent_enchant_id(item.item_fields.get(&ItemField::Enchantment))?;
            Some((EntityId(guid), enchant))
        })
        .collect()
}

fn permanent_enchant_id(field: Option<&FieldValue>) -> Option<u32> {
    // ObjectMap items are created from the complete stock object-create
    // block. The permanent ID is public; create omits zero values, and
    // later sparse updates are merged into the live object before this read.
    match field {
        None => Some(0),
        Some(FieldValue::CustomArray(fields)) => match fields.first()?.first()? {
            None => Some(0),
            Some(FieldValue::Integer(id)) => u32::try_from(*id).ok(),
            _ => None,
        },
        _ => None,
    }
}

fn temporary_enchant_id(object: &Object) -> Option<u32> {
    temporary_enchant_id_from_field(object.item_fields.get(&ItemField::Enchantment))
}

fn temporary_enchant_id_from_field(field: Option<&FieldValue>) -> Option<u32> {
    let Some(FieldValue::CustomArray(enchantments)) = field else {
        return None;
    };
    let FieldValue::Integer(enchant) = enchantments.get(1)?.first()?.as_ref()? else {
        return None;
    };
    u32::try_from(*enchant).ok()
}

fn inventory_slot_guids(object: &Object) -> Option<&[Option<u64>]> {
    match object.player_fields.get(&PlayerField::InvSlot) {
        Some(FieldValue::LongArray(values)) => Some(values),
        _ => None,
    }
}

fn equipment_condition_of(
    player: &Object,
    objects: &ObjectMap,
) -> Option<wow_state::inventory::EquipmentCondition> {
    let slots = inventory_slot_guids(player)?;
    let mut durabilities = Vec::new();
    for guid in slots
        .iter()
        .take(19)
        .flatten()
        .copied()
        .filter(|guid| *guid != 0)
    {
        let item = objects.values().find(|object| object.guid().0 == guid)?;
        if let Some(durability) = item_durability(&item.item_fields)? {
            durabilities.push(durability);
        }
    }
    Some(equipment_condition_from_durabilities(&durabilities))
}

/// Capacity, wallet and repair evidence are scoped to the observed local
/// player. Loss of the map or owner is not an observed full backpack, empty
/// wallet, or proof of healthy gear. Retire cached samples so unchanged
/// values are emitted when the actual player becomes observable again.
fn observe_own_inventory_evidence(
    objects: Option<&ObjectMap>,
    player: Option<EntityId>,
    previous_capacity: &mut Option<u16>,
    previous_money: &mut Option<u64>,
    previous_condition: &mut Option<wow_state::inventory::EquipmentCondition>,
    output: &mut Vec<ProtocolObservation>,
) {
    let owner = objects.zip(player).and_then(|(map, player)| {
        map.get(&PackedGuid(player.0))
            .filter(|object| object.object_type_id() == ObjectTypeId::Player)
    });
    let capacity = owner.and_then(observed_backpack_slots).map(|slots| {
        slots
            .iter()
            .filter(|slot| slot.is_none_or(|guid| guid == 0))
            .count() as u16
    });
    if let Some(observation) = backpack_capacity_observation(*previous_capacity, capacity) {
        output.push(observation);
        *previous_capacity = capacity;
    }
    let money = owner.and_then(player_money);
    if money != *previous_money {
        output.push(match money {
            Some(copper) => ProtocolObservation::Money { copper },
            None => ProtocolObservation::MoneyUnavailable,
        });
        *previous_money = money;
    }
    let condition = owner
        .zip(objects)
        .and_then(|(owner, map)| equipment_condition_of(owner, map));
    if condition != *previous_condition {
        output.push(ProtocolObservation::EquipmentCondition(
            condition.unwrap_or_default(),
        ));
        *previous_condition = condition;
    }
}

// The object processor merges sparse updates; omitted zero fields are the
// protocol default for a known item. In particular, jewelry has no durability,
// while a broken durable item may omit its current (zero) durability.
fn item_durability(fields: &BTreeMap<ItemField, FieldValue>) -> Option<Option<(u32, u32)>> {
    let maximum = match fields.get(&ItemField::MaxDurability) {
        Some(value) => field_u32(value)?,
        None => 0,
    };
    if maximum == 0 {
        return Some(None);
    }
    let current = match fields.get(&ItemField::Durability) {
        Some(value) => field_u32(value)?,
        None => 0,
    };
    Some(Some((current.min(maximum), maximum)))
}

fn equipment_condition_from_durabilities(
    durabilities: &[(u32, u32)],
) -> wow_state::inventory::EquipmentCondition {
    let mut result = wow_state::inventory::EquipmentCondition {
        observed: true,
        ..Default::default()
    };
    for &(current, maximum) in durabilities {
        if maximum == 0 {
            continue;
        }
        let percent = (u64::from(current.min(maximum)) * 100 / u64::from(maximum)) as u8;
        result.lowest_durability_percent = Some(
            result
                .lowest_durability_percent
                .map_or(percent, |lowest| lowest.min(percent)),
        );
        if current == 0 {
            result.broken_items = result.broken_items.saturating_add(1);
        }
    }
    result
}

const EMPTY_BACKPACK: [Option<u64>; 16] = [None; 16];
const EMPTY_EQUIPPED: [Option<u64>; 23] = [None; 23];

fn full_own_player_object(object: &Object) -> bool {
    object.object_type_id() == ObjectTypeId::Player
        && object.movement.as_ref().is_some_and(|movement| {
            movement
                .object_update_flags
                .contains(ObjectUpdateFlags::SELF)
        })
}

fn observed_backpack_slots(object: &Object) -> Option<&[Option<u64>]> {
    match object.player_fields.get(&PlayerField::PackSlot) {
        Some(FieldValue::LongArray(slots)) if slots.len() == EMPTY_BACKPACK.len() => Some(slots),
        // Sparse stock create blocks omit zero fields. Only a full local-player
        // creation attests that every absent backpack slot starts empty.
        None if full_own_player_object(object) => Some(&EMPTY_BACKPACK),
        _ => None,
    }
}

fn owned_stack(map: &ObjectMap, player: EntityId, guid: u64) -> Option<(u32, u32)> {
    let item = map.get(&PackedGuid(guid))?;
    (matches!(
        item.object_type_id(),
        ObjectTypeId::Item | ObjectTypeId::Container
    ) && item_owned_by(item, player))
    .then_some(())?;
    Some((
        item.entry_id().filter(|id| *id != 0)?,
        item_stack_count(item)?,
    ))
}

fn observed_base_bank_items(
    owner: &Object,
    map: &ObjectMap,
    player: EntityId,
) -> Option<Vec<wow_state::inventory::BankItemInstance>> {
    let slots = match owner.player_fields.get(&PlayerField::BankSlot) {
        Some(FieldValue::LongArray(slots)) if slots.len() == 28 => slots,
        None if full_own_player_object(owner) => return Some(Vec::new()),
        _ => return None,
    };
    let mut seen = BTreeSet::new();
    slots
        .iter()
        .enumerate()
        .filter_map(|(offset, guid)| guid.filter(|guid| *guid != 0).map(|guid| (offset, guid)))
        .map(|(offset, guid)| {
            if !seen.insert(guid) {
                return None;
            }
            let (item, count) = owned_stack(map, player, guid)?;
            Some(wow_state::inventory::BankItemInstance {
                bank_slot: 39 + u8::try_from(offset).ok()?,
                guid: EntityId(guid),
                item,
                count,
            })
        })
        .collect()
}

fn auction_owned_evidence(
    object: &Object,
    instance: &InventoryItemInstance,
    player: EntityId,
    created_at: u64,
) -> Option<wow_state::inventory::AuctionOwnedEvidence> {
    if object.object_type_id() != ObjectTypeId::Item
        || !item_owned_by(object, player)
        || object.guid().0 != instance.guid.0
    {
        return None;
    }
    // Caller supplies a real lifecycle creation; stock owner-visible zero fields can be absent only on such an object.
    let number = |field| match object.item_fields.get(&field) {
        None => Some(0),
        Some(value) => field_u32(value),
    };
    // Explicit enchantments remain fail-closed until a complete stock array parser is wired. Only omitted array on full owner create is proven empty.
    let has_enchant = object.item_fields.contains_key(&ItemField::Enchantment);
    Some(wow_state::inventory::AuctionOwnedEvidence {
        guid: instance.guid,
        item: instance.item,
        count: instance.count,
        backpack_slot: instance.backpack_slot,
        created_at,
        flags: number(ItemField::Flags)?,
        duration: number(ItemField::Duration)?,
        random_property: number(ItemField::RandomPropertiesId)? as i32,
        has_enchant,
    })
}

fn backpack_instances(
    slots: &[Option<u64>],
    map: &ObjectMap,
    player: EntityId,
) -> Option<Vec<InventoryItemInstance>> {
    slots
        .iter()
        .enumerate()
        .filter_map(|(position, guid)| guid.filter(|guid| *guid != 0).map(|guid| (position, guid)))
        .map(|(position, guid)| {
            let (item, count) = owned_stack(map, player, guid)?;
            Some(InventoryItemInstance {
                item,
                guid: EntityId(guid),
                backpack_slot: 23 + u8::try_from(position).ok()?,
                count,
            })
        })
        .collect()
}

fn observe_backpack_instances(
    previous: &mut Option<Vec<InventoryItemInstance>>,
    current: Option<Vec<InventoryItemInstance>>,
    output: &mut Vec<ProtocolObservation>,
) {
    if current != *previous {
        output.push(match &current {
            Some(items) => ProtocolObservation::InventoryInstances {
                items: items.clone(),
            },
            None => ProtocolObservation::InventoryInstancesUnavailable,
        });
        *previous = current;
    }
}

fn carried_counts(
    player_object: &Object,
    backpack: &[InventoryItemInstance],
    map: &ObjectMap,
    player: EntityId,
) -> Option<BTreeMap<u32, u32>> {
    let gear = match inventory_slot_guids(player_object) {
        Some(slots) if slots.len() == EMPTY_EQUIPPED.len() => slots,
        None if full_own_player_object(player_object) => &EMPTY_EQUIPPED,
        _ => return None,
    };
    let mut counts = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut add = |guid, item, count| {
        if !seen.insert(guid) {
            return None;
        }
        let total = counts.entry(item).or_insert(0_u32);
        *total = total.saturating_add(count);
        Some(())
    };
    for instance in backpack {
        add(instance.guid.0, instance.item, instance.count)?;
    }
    // Only containers in the four equipped bag slots contribute carried
    // contents. Player-owned bank/buyback objects never qualify.
    for guid in gear[19..23]
        .iter()
        .flatten()
        .copied()
        .filter(|guid| *guid != 0)
    {
        let bag = map.get(&PackedGuid(guid)).filter(|bag| {
            bag.object_type_id() == ObjectTypeId::Container && item_owned_by(bag, player)
        })?;
        let slots = bag
            .container_fields
            .get(&ContainerField::NumSlots)
            .and_then(field_u32)?;
        if !(1..=36).contains(&slots) {
            return None;
        }
        if let Some(field) = bag.container_fields.get(&ContainerField::Slot) {
            let FieldValue::LongArray(contents) = field else {
                return None;
            };
            for guid in contents
                .get(..slots as usize)?
                .iter()
                .flatten()
                .copied()
                .filter(|guid| *guid != 0)
            {
                let (item, count) = owned_stack(map, player, guid)?;
                add(guid, item, count)?;
            }
        }
    }
    Some(counts)
}

fn item_owned_by(
    object: &tentacli::plugins::wow::wotlk::realm::object::Object,
    player: EntityId,
) -> bool {
    let Some(FieldValue::Long(owner)) = object.item_fields.get(&ItemField::Owner) else {
        return false;
    };
    *owner == player.0
}

fn item_stack_count(object: &tentacli::plugins::wow::wotlk::realm::object::Object) -> Option<u32> {
    object
        .item_fields
        .get(&ItemField::StackCount)
        .and_then(field_u32)
        .filter(|count| *count > 0)
}

fn field_u32(value: &FieldValue) -> Option<u32> {
    match value {
        FieldValue::Integer(value) => u32::try_from(*value).ok(),
        _ => None,
    }
}

fn observed_self_resurrection_field(dead: bool, field: Option<&FieldValue>) -> Option<u32> {
    if !dead {
        return None;
    }
    field.and_then(field_u32).filter(|spell| *spell != 0)
}

fn player_money(object: &tentacli::plugins::wow::wotlk::realm::object::Object) -> Option<u64> {
    match object.player_fields.get(&PlayerField::Coinage) {
        Some(FieldValue::Integer(value)) => Some(u64::from(*value as u32)),
        None if full_own_player_object(object) => Some(0),
        _ => None,
    }
}

fn player_movement(info: &MovementInfo) -> (bool, u32, u32) {
    let translational_flags = MovementFlags::FORWARD
        | MovementFlags::BACKWARD
        | MovementFlags::STRAFE_LEFT
        | MovementFlags::STRAFE_RIGHT
        | MovementFlags::JUMPING
        | MovementFlags::FALLING_FAR
        | MovementFlags::ASCENDING
        | MovementFlags::DESCENDING
        | MovementFlags::SPLINE_ENABLED;
    (
        info.movement_flags.intersects(translational_flags),
        info.movement_flags.bits(),
        info.time,
    )
}

fn update_quest_journal(
    rows: &[Vec<Option<FieldValue>>],
    known: &mut QuestSlots,
    observations: &mut Vec<ProtocolObservation>,
) {
    let previous: BTreeMap<_, _> = known
        .values()
        .map(|(id, complete, counts)| (*id, (*complete, counts.clone())))
        .collect();
    for (index, row) in rows.iter().take(25).enumerate() {
        let previous_slot = known.get(&index);
        let quest = row.first().and_then(Option::as_ref).and_then(field_u32);
        let Some(quest) = quest.or_else(|| previous_slot.map(|slot| slot.0)) else {
            continue;
        };
        if quest == 0 {
            known.remove(&index);
            continue;
        }
        let previous_slot = previous_slot.filter(|slot| slot.0 == quest);
        let complete = row
            .get(1)
            .and_then(Option::as_ref)
            .and_then(field_u32)
            .map_or_else(
                || previous_slot.is_some_and(|slot| slot.1),
                |state| state & 1 != 0,
            );
        let mut objectives = previous_slot.map_or_else(|| vec![0; 4], |slot| slot.2.clone());
        for (pair_index, target) in objectives.chunks_exact_mut(2).enumerate() {
            if let Some(Some(FieldValue::TwoShorts((a, b)))) = row.get(2 + pair_index) {
                target.copy_from_slice(&[u32::from(*a as u16), u32::from(*b as u16)]);
            }
        }
        known.insert(index, (quest, complete, objectives));
    }
    let current: BTreeMap<_, _> = known
        .values()
        .map(|(id, complete, counts)| (*id, (*complete, counts)))
        .collect();
    for (&quest, &(complete, objectives)) in &current {
        if previous
            .get(&quest)
            .is_none_or(|(old_complete, old_counts)| {
                *old_complete != complete || old_counts != objectives
            })
        {
            observations.push(ProtocolObservation::QuestProgress {
                quest,
                objectives: objectives.clone(),
                complete,
            });
        }
    }
    for &quest in previous.keys().filter(|id| !current.contains_key(id)) {
        observations.push(ProtocolObservation::QuestRemoved { quest });
    }
}

pub fn login_verify_world(body: &[u8], character_guid: u64) -> Option<ProtocolObservation> {
    let position = parse_world_position(body)?;
    Some(ProtocolObservation::EnteredWorld {
        character_guid,
        position: Some(position),
    })
}

pub fn new_world(body: &[u8], character_guid: u64) -> Option<ProtocolObservation> {
    Some(ProtocolObservation::WorldChanged {
        character_guid,
        position: parse_world_position(body)?,
    })
}

fn parse_world_position(body: &[u8]) -> Option<WorldPosition> {
    let map = u32::from_le_bytes(body.get(0..4)?.try_into().ok()?);
    let x = f32::from_le_bytes(body.get(4..8)?.try_into().ok()?);
    let y = f32::from_le_bytes(body.get(8..12)?.try_into().ok()?);
    let z = f32::from_le_bytes(body.get(12..16)?.try_into().ok()?);
    let orientation = f32::from_le_bytes(body.get(16..20)?.try_into().ok()?);
    let position = WorldPosition {
        map,
        point: wow_domain::Vec3::new(x, y, z),
        orientation,
    };
    (position.point.is_finite() && position.orientation.is_finite()).then_some(position)
}

type PlayerTalentInfo = (
    Option<u8>,
    Option<u8>,
    Vec<TalentRank>,
    Option<Vec<u16>>,
    Option<u32>,
    Option<Vec<wow_state::capabilities::TalentGroupSnapshot>>,
);

/// Parse AzerothCore's player SMSG_TALENTS_INFO payload. Pet packets use marker 1
/// and are ignored. A malformed player packet emits unknown talent data so stale
/// specialization state cannot remain active.
fn parse_player_talents_info(body: &[u8]) -> Option<PlayerTalentInfo> {
    if body.first().copied()? != 0 {
        return None;
    }
    let invalid = || Some((None, None, Vec::new(), None, None, None));
    let mut reader = TalentPacketReader::new(&body[1..]);
    let Some(unspent_points) = reader.u32() else {
        return invalid();
    };
    let Some(group_count) = reader.u8() else {
        return invalid();
    };
    let Some(active_group) = reader.u8() else {
        return invalid();
    };
    if !(1..=2).contains(&group_count) || active_group >= group_count {
        return invalid();
    }

    let mut groups = Vec::with_capacity(usize::from(group_count));
    for _ in 0..group_count {
        let Some(count) = reader.u8().map(usize::from) else {
            return invalid();
        };
        if count > 150 {
            return invalid();
        }
        let mut talents = Vec::with_capacity(count);
        let mut talent_ids = BTreeSet::new();
        for _ in 0..count {
            let (Some(talent_id), Some(rank)) = (reader.u32(), reader.u8()) else {
                return invalid();
            };
            if talent_id == 0 || rank >= 5 || !talent_ids.insert(talent_id) {
                return invalid();
            }
            talents.push(TalentRank { talent_id, rank });
        }
        let Some(glyph_count) = reader.u8().map(usize::from) else {
            return invalid();
        };
        if glyph_count > 6 {
            return invalid();
        }
        let mut glyphs = Vec::with_capacity(glyph_count);
        for _ in 0..glyph_count {
            let Some(glyph) = reader.u16() else {
                return invalid();
            };
            glyphs.push(glyph);
        }
        groups.push(wow_state::capabilities::TalentGroupSnapshot {
            talents,
            glyph_properties: glyphs,
        });
    }
    if !reader.is_empty() {
        return invalid();
    }
    let active = &groups[usize::from(active_group)];
    Some((
        Some(group_count),
        Some(active_group),
        active.talents.clone(),
        Some(active.glyph_properties.clone()),
        Some(unspent_points),
        Some(groups),
    ))
}

struct TalentPacketReader<'a> {
    body: &'a [u8],
    offset: usize,
}

impl<'a> TalentPacketReader<'a> {
    fn new(body: &'a [u8]) -> Self {
        Self { body, offset: 0 }
    }

    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let bytes = array_at(self.body, self.offset)?;
        let end = self.offset.checked_add(N)?;
        self.offset = end;
        Some(bytes)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take::<1>()?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        u16_le(&self.take::<2>()?)
    }

    fn u32(&mut self) -> Option<u32> {
        u32_le(&self.take::<4>()?)
    }

    fn is_empty(&self) -> bool {
        self.offset == self.body.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stock_environmental_fire_packet_is_observed() {
        let mut runtime = ObjectObservationRuntime::new().expect("object observer");
        let owner = EntityId(42);
        runtime.apply_world_position(WorldPosition::default(), Some(owner));
        let mut body = owner.0.to_le_bytes().to_vec();
        body.push(5);
        for value in [12_u32, 2, 3] {
            body.extend(value.to_le_bytes());
        }
        let observations = runtime.observe(0x01fc, &body).await.unwrap();
        assert!(
            observations.iter().any(|observation| matches!(
                observation,
                ProtocolObservation::EnvironmentalDamage(damage)
                    if damage.victim == owner && damage.map == 0
                        && damage.kind == EnvironmentalDamageKind::Fire
                        && damage.amount == 12 && damage.absorbed == 2 && damage.resisted == 3
            )),
            "server fire damage must be observable"
        );
    }

    #[tokio::test]
    async fn environmental_damage_requires_exact_frame_type_owner_and_world() {
        let owner = EntityId(42);
        let mut runtime = ObjectObservationRuntime::new().unwrap();
        let mut body = owner.0.to_le_bytes().to_vec();
        body.push(5);
        for value in [u32::MAX, 4, 5] {
            body.extend(value.to_le_bytes());
        }
        assert!(runtime.observe(0x01fc, &body).await.unwrap().is_empty());
        runtime.apply_world_position(
            WorldPosition {
                map: 7,
                ..Default::default()
            },
            Some(owner),
        );
        for len in 0..body.len() {
            assert!(
                runtime
                    .observe(0x01fc, &body[..len])
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        let mut malformed = body.clone();
        malformed.push(0);
        assert!(
            runtime
                .observe(0x01fc, &malformed)
                .await
                .unwrap()
                .is_empty()
        );
        malformed.pop();
        for kind in [6, 255] {
            malformed[8] = kind;
            assert!(
                runtime
                    .observe(0x01fc, &malformed)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        malformed[8] = 5;
        malformed[..8].copy_from_slice(&43_u64.to_le_bytes());
        assert!(
            runtime
                .observe(0x01fc, &malformed)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(parse_environmental_damage(&[0; 21], EntityId(0), 7, Millis(0)).is_none());
        for (wire, kind) in [
            (0, EnvironmentalDamageKind::Exhausted),
            (1, EnvironmentalDamageKind::Drowning),
            (2, EnvironmentalDamageKind::Fall),
            (3, EnvironmentalDamageKind::Lava),
            (4, EnvironmentalDamageKind::Slime),
            (5, EnvironmentalDamageKind::Fire),
        ] {
            body[8] = wire;
            assert!(matches!(
                runtime.observe(0x01fc, &body).await.unwrap().as_slice(),
                [ProtocolObservation::EnvironmentalDamage(damage)]
                    if damage.kind == kind && damage.map == 7 && damage.amount == u32::MAX
            ));
        }
    }

    #[test]
    fn periodic_damage_needs_a_unique_current_player_source() {
        let mut runtime = ObjectObservationRuntime::new().unwrap();
        let me = EntityId(42);
        let area = EntityId(10);
        runtime.apply_world_position(WorldPosition::default(), Some(me));
        let mut body = vec![1, 42, 1, 12];
        for v in [5740u32, 1, 3, 15, 0, 1, 4, 1] {
            body.extend(v.to_le_bytes())
        }
        body.push(0);
        let effect = wow_state::ground_effects::GroundEffectObservation {
            caster: EntityId(12),
            spell_id: 5740,
            position: WorldPosition::default(),
            radius_yards: 2.,
            server_cast_time_ms: Some(5),
            observed_at_ms: 10,
            expires_at_ms: Some(5000),
            damage: None,
            ticks: None,
        };
        let mut entity = wow_state::entities::EntityState {
            id: area,
            ground_effect: Some(Box::new(effect)),
            ..Default::default()
        };
        runtime.known.insert(area, entity.clone());
        assert!(
            runtime
                .observe_ground_tick(me, &body[..body.len() - 1], 500)
                .is_none()
        );
        assert!(
            runtime
                .observe_ground_tick(EntityId(7), &body, 500)
                .is_none()
        );
        entity.id = EntityId(11);
        runtime.known.insert(entity.id, entity);
        assert!(runtime.observe_ground_tick(me, &body, 500).is_none());
        runtime.known.remove(&EntityId(11));
        for now in [1000, 2000, 3000] {
            let Some(ProtocolObservation::EntityUpsert { entity }) =
                runtime.observe_ground_tick(me, &body, now)
            else {
                panic!("expected source update")
            };
            let damage = entity.ground_effect.unwrap().damage;
            assert_eq!(damage.is_some(), now == 3000);
            if let Some(d) = damage {
                assert_eq!((d.max_per_tick, d.min_interval_ms), (20, 1000));
            }
        }
        assert!(runtime.observe_ground_tick(me, &body, 5000).is_none());
    }

    #[tokio::test]
    async fn stock_totem_packets_project_only_for_an_initialized_player() {
        let mut runtime = ObjectObservationRuntime::new().expect("object observer");
        let owner = EntityId(42);
        let guid = EntityId(0xaa00_0000_0000_0012);
        let mut created = vec![0];
        created.extend(guid.0.to_le_bytes());
        created.extend(60_000u32.to_le_bytes());
        created.extend(3599u32.to_le_bytes());
        let observations = runtime.observe(SMSG_TOTEM_CREATED, &created).await.unwrap();
        assert!(!observations.iter().any(|observation| matches!(
            observation,
            ProtocolObservation::OwnedTotemCreated { .. }
        )));
        runtime.apply_world_position(WorldPosition::default(), Some(owner));
        let observations = runtime.observe(SMSG_TOTEM_CREATED, &created).await.unwrap();
        assert!(observations.iter().any(|observation| matches!(
            observation,
            ProtocolObservation::OwnedTotemCreated { owner: observed_owner, totem }
                if *observed_owner == owner && totem.guid == guid &&
                    totem.slot == wow_state::totems::TotemSlot::Fire &&
                    totem.spell == 3599 && totem.expires_at.0 - totem.observed_at.0 == 60_000
        )));
        let cancelled = [0x81, 0x12, 0xaa];
        let observations = runtime
            .observe(SMSG_CANCEL_AUTO_REPEAT, &cancelled)
            .await
            .unwrap();
        assert!(observations.iter().any(|observation| matches!(
            observation,
            ProtocolObservation::AutoRepeatCancelled { owner: observed_owner, unit }
                if *observed_owner == owner && *unit == guid
        )));
    }

    #[test]
    fn malformed_totem_packets_never_update_a_slot() {
        let mut created = vec![3];
        created.extend(1u64.to_le_bytes());
        created.extend(20u32.to_le_bytes());
        created.extend(5u32.to_le_bytes());
        assert_eq!(
            parse_totem_created(&created, Millis(100)).unwrap().slot,
            wow_state::totems::TotemSlot::Air,
        );
        for n in 0..17 {
            assert!(parse_totem_created(&created[..n], Millis(100)).is_none());
        }
        let mut trailing = created.clone();
        trailing.push(0);
        assert!(parse_totem_created(&trailing, Millis(100)).is_none());
        created[0] = 4;
        assert!(parse_totem_created(&created, Millis(100)).is_none());
        assert_eq!(parse_cancel_auto_repeat(&[1]), None);
        assert_eq!(parse_cancel_auto_repeat(&[0]), None);
        assert_eq!(parse_cancel_auto_repeat(&[1, 3, 4]), None);
    }

    #[tokio::test]
    async fn battlefield_status_packets_project_known_and_unknown_states() {
        let mut runtime = ObjectObservationRuntime::new().expect("object observer");
        let mut in_progress = vec![0; 44];
        in_progress[0..4].copy_from_slice(&1_u32.to_le_bytes());
        in_progress[6..10].copy_from_slice(&32_u32.to_le_bytes());
        in_progress[19..23].copy_from_slice(&3_u32.to_le_bytes());
        in_progress[23..27].copy_from_slice(&489_u32.to_le_bytes());
        in_progress[35..39].copy_from_slice(&90_000_u32.to_le_bytes());
        in_progress[39..43].copy_from_slice(&12_000_u32.to_le_bytes());
        in_progress[43] = 1;
        let observations = runtime
            .observe(SMSG_BATTLEFIELD_STATUS, &in_progress)
            .await
            .expect("status packet");
        assert!(matches!(
            observations.first(),
            Some(ProtocolObservation::BattlegroundQueue(queue))
                if queue.queue_slot == 1
                    && queue.battleground_type_id == Some(32)
                    && queue.status == wow_state::battleground::BattlegroundQueueStatus::InProgress
                    && queue.map_id == Some(489)
                    && queue.auto_leave_time_ms == Some(90_000)
                    && queue.elapsed_time_ms == Some(12_000)
                    && queue.team_alliance == Some(true)
        ));

        let mut invited = vec![0; 39];
        invited[0..4].copy_from_slice(&0_u32.to_le_bytes());
        invited[6..10].copy_from_slice(&32_u32.to_le_bytes());
        invited[19..23].copy_from_slice(&2_u32.to_le_bytes());
        invited[23..27].copy_from_slice(&489_u32.to_le_bytes());
        invited[35..39].copy_from_slice(&60_000_u32.to_le_bytes());
        let observations = runtime
            .observe(SMSG_BATTLEFIELD_STATUS, &invited)
            .await
            .expect("invitation status packet");
        assert!(matches!(
            observations.first(),
            Some(ProtocolObservation::BattlegroundQueue(queue))
                if queue.queue_slot == 0
                    && queue.status == wow_state::battleground::BattlegroundQueueStatus::WaitJoin
                    && queue.map_id == Some(489)
                    && queue.invite_timeout_ms == Some(60_000)
                    && queue.invitation_is_live(Millis::wall_clock_now().0)
        ));

        let mut unknown = vec![0; 23];
        unknown[0..4].copy_from_slice(&0_u32.to_le_bytes());
        unknown[19..23].copy_from_slice(&99_u32.to_le_bytes());
        let observations = runtime
            .observe(SMSG_BATTLEFIELD_STATUS, &unknown)
            .await
            .expect("unknown status packet");
        assert!(matches!(
            observations.first(),
            Some(ProtocolObservation::BattlegroundQueue(queue))
                if queue.status == wow_state::battleground::BattlegroundQueueStatus::Unknown(99)
        ));

        let mut empty_slot = vec![0; 12];
        empty_slot[0..4].copy_from_slice(&0_u32.to_le_bytes());
        let observations = runtime
            .observe(SMSG_BATTLEFIELD_STATUS, &empty_slot)
            .await
            .expect("empty slot packet");
        assert!(matches!(
            observations.first(),
            Some(ProtocolObservation::BattlegroundQueue(queue))
                if queue.status == wow_state::battleground::BattlegroundQueueStatus::None
        ));
    }

    #[tokio::test]
    async fn malformed_battlefield_status_packets_do_not_emit_queue_state() {
        let mut runtime = ObjectObservationRuntime::new().expect("object observer");
        for body in [&[0; 11][..], &[0; 22][..]] {
            let observations = runtime
                .observe(SMSG_BATTLEFIELD_STATUS, body)
                .await
                .expect("short malformed packets are ignored");
            assert!(!observations.iter().any(|observation| matches!(
                observation,
                ProtocolObservation::BattlegroundQueue(_)
            )));
        }
    }

    #[test]
    fn truncated_known_battlefield_status_cannot_replace_queue_state() {
        for (status, length) in [(1u32, 31), (2, 39), (3, 44)] {
            let mut body = vec![0; length];
            body[19..23].copy_from_slice(&status.to_le_bytes());
            assert!(parse_battleground_status(&body).is_some());
            assert!(parse_battleground_status(&body[..length - 1]).is_none());
        }
        assert!(parse_battleground_status(&[0; 23]).is_none());
        for slot in [2_u32, 99, u32::MAX] {
            let mut invalid = [0; 12];
            invalid[..4].copy_from_slice(&slot.to_le_bytes());
            assert!(parse_battleground_status(&invalid).is_none());
        }
    }

    #[test]
    fn sparse_quest_journal_removes_only_an_explicitly_cleared_or_replaced_slot() {
        let mut slots = QuestSlots::from([
            (0, (287, true, vec![1, 2, 3, 4])),
            (1, (400, false, vec![4, 3, 2, 1])),
        ]);
        let mut observations = Vec::new();
        update_quest_journal(
            &[vec![None, None, Some(FieldValue::TwoShorts((5, 6)))]],
            &mut slots,
            &mut observations,
        );
        assert!(matches!(&observations[..], [
            ProtocolObservation::QuestProgress { quest: 287, complete: true, objectives },
        ] if objectives == &[5, 6, 3, 4]));
        assert!(slots.contains_key(&1));

        observations.clear();
        update_quest_journal(
            &[
                vec![Some(FieldValue::Integer(0))],
                vec![Some(FieldValue::Integer(412))],
            ],
            &mut slots,
            &mut observations,
        );
        assert!(matches!(&observations[..], [
            ProtocolObservation::QuestProgress { quest: 412, complete: false, objectives },
            ProtocolObservation::QuestRemoved { quest: 287 },
            ProtocolObservation::QuestRemoved { quest: 400 },
        ] if objectives == &[0, 0, 0, 0]));
    }

    #[test]
    fn movement_observations_keep_server_flags_and_clock_at_the_same_position() {
        use tentacli::plugins::wow::wotlk::realm::object::types::movement::{
            MovementExtraFlags, OrientedPoint3D, Point3D,
        };
        let mut info = MovementInfo {
            movement_flags: MovementFlags::FORWARD | MovementFlags::WALKING,
            movement_extra_flags: MovementExtraFlags::default(),
            time: 1234,
            location: OrientedPoint3D {
                point: Point3D {
                    x: 1.0,
                    y: 2.0,
                    z: 3.0,
                },
                direction: 0.0,
            },
            taxi_info: None,
            pitch: None,
            fall_time: 0,
            jump_info: None,
            spline_elevation: None,
        };
        assert_eq!(player_movement(&info), (true, 0x101, 1234));
        info.movement_flags = MovementFlags::LEFT;
        info.time = 2345;
        assert_eq!(player_movement(&info), (false, 0x10, 2345));
    }

    #[tokio::test]
    async fn pet_control_uses_pet_bar_and_initial_talents_as_authority() {
        let mut runtime = ObjectObservationRuntime::new().expect("object observer");
        let mut pet_packet = vec![0; 58];
        pet_packet[..8].copy_from_slice(&55_u64.to_le_bytes());
        pet_packet[14] = 2;
        pet_packet[18..22].copy_from_slice(&(0xc100_0085_u32).to_le_bytes());
        pet_packet[22..26].copy_from_slice(&(0x8100_0085_u32).to_le_bytes());
        let observations = runtime
            .observe(SMSG_PET_SPELLS, &pet_packet)
            .await
            .expect("pet packet");
        assert!(matches!(
            observations.first(),
            Some(ProtocolObservation::PetControl {
                pet: Some(EntityId(55)),
                ..
            })
        ));
        assert!(
            matches!(observations.first(), Some(ProtocolObservation::PetControl { reaction: Some(2), abilities, .. }) if abilities == &vec![wow_state::pets::PetAbilityState { spell: 133, autocast: Some(true) }])
        );

        let mut absent_runtime = ObjectObservationRuntime::new().expect("object observer");
        let absent = absent_runtime
            .observe(SMSG_PET_SPELLS, &0_u64.to_le_bytes())
            .await
            .expect("empty pet packet");
        assert!(matches!(
            absent.first(),
            Some(ProtocolObservation::PetControl { pet: None, .. })
        ));

        let talents = player_talents_packet(0, &[talent_group(&[], &[])]);
        let observations = runtime
            .observe(SMSG_TALENTS_INFO, &talents)
            .await
            .expect("talents packet");
        assert!(
            !observations
                .iter()
                .any(|observation| matches!(observation, ProtocolObservation::PetControl { .. }))
        );
        assert!(observations.iter().any(|observation| matches!(
            observation,
            ProtocolObservation::PlayerTalents {
                glyph_properties: Some(glyphs),
                ..
            } if glyphs.is_empty()
        )));

        let mut no_pet_runtime = ObjectObservationRuntime::new().expect("object observer");
        let observations = no_pet_runtime
            .observe(SMSG_TALENTS_INFO, &talents)
            .await
            .expect("talents packet");
        assert!(matches!(
            observations.first(),
            Some(ProtocolObservation::PetControl { pet: None, .. })
        ));
    }

    #[tokio::test]
    async fn server_kill_cache_sync_only_changes_existing_current_exact_unit() {
        use tentacli::plugins::wow::wotlk::realm::object::objects_mut;
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        adapter
            .set_world(WorldPosition::default(), Some(EntityId(1)))
            .unwrap();
        {
            let mut context = adapter.context.write().await;
            let map = objects_mut(&mut context).unwrap();
            for (guid, kind) in [
                (42, ObjectTypeId::Unit),
                (43, ObjectTypeId::Player),
                (44, ObjectTypeId::GameObject),
                (45, ObjectTypeId::Unit),
            ] {
                let mut object = inventory_object(guid, kind);
                object
                    .unit_fields
                    .insert(UnitField::Health, FieldValue::Integer(7));
                object
                    .unit_fields
                    .insert(UnitField::MaxHealth, FieldValue::Integer(100));
                map.insert(object.guid, object);
            }
        }
        for victim in [EntityId(42), EntityId(43), EntityId(44), EntityId(46)] {
            adapter
                .apply_server_observation(&ProtocolObservation::CreatureKilled {
                    killer: EntityId(1),
                    victim,
                })
                .await;
        }
        let context = adapter.context.read().await;
        let map = objects(&context).unwrap();
        for (guid, expected) in [(42, 0), (43, 7), (44, 7), (45, 7)] {
            let object = &map[&PackedGuid(guid)];
            assert_eq!(
                object.unit_fields.get(&UnitField::Health),
                Some(&FieldValue::Integer(expected))
            );
            assert_eq!(
                object.unit_fields.get(&UnitField::MaxHealth),
                Some(&FieldValue::Integer(100))
            );
        }
        assert!(
            !map.contains_key(&PackedGuid(46)),
            "no absent object synthesized"
        );
    }

    #[tokio::test]
    async fn complete_unit_create_establishes_zero_flags_and_partial_updates_preserve_them() {
        use tentacli::plugins::wow::wotlk::{
            opcodes::Opcode,
            realm::object::{
                objects_mut,
                types::{update_data::ObjectTypeMask, update_fields::ObjectField},
            },
        };
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        // A manually inserted object has no CREATE lifecycle evidence, even
        // when it otherwise looks like a valid Unit.
        {
            let mut context = adapter.context.write().await;
            let mut npc = inventory_object(43, ObjectTypeId::Unit);
            npc.object_type_mask = ObjectTypeMask::OBJECT | ObjectTypeMask::UNIT;
            npc.object_fields
                .insert(ObjectField::Guid, FieldValue::Long(npc.guid.0));
            objects_mut(&mut context).unwrap().insert(npc.guid, npc);
        }
        let flags = |observations: &[ProtocolObservation], id| {
            observations.iter().find_map(|row| match row {
                ProtocolObservation::EntityUpsert { entity } if entity.id == EntityId(id) => {
                    Some(entity.unit_flags)
                }
                _ => None,
            })
        };
        assert_eq!(
            flags(&adapter.observe(0, &[]).await.unwrap(), 43),
            Some(None)
        );

        // Local parser fixture only: the CREATE has public unit type and its
        // default-zero flags field omitted. No network or server is involved.
        let mut create = 1_u32.to_le_bytes().to_vec();
        create.extend([2, 1, 42, 3]); // CREATE, packed guid, Unit
        create.extend(0_u16.to_le_bytes()); // movement flags
        create.push(2); // update mask blocks
        create.extend(0x0d_u32.to_le_bytes()); // guid, type, entry
        create.extend(0_u32.to_le_bytes());
        create.extend(42_u32.to_le_bytes());
        create.extend(9_u32.to_le_bytes()); // Object | Unit
        create.extend(113_u32.to_le_bytes());
        let opcode = Opcode::SMSG_UPDATE_OBJECT;
        assert_eq!(
            flags(&adapter.observe(opcode, &create).await.unwrap(), 42),
            Some(Some(0))
        );
        let update = |value: u32| {
            let mut values = 1_u32.to_le_bytes().to_vec();
            values.extend([0, 1, 42, 2]); // VALUES, packed guid, two mask blocks
            values.extend(0_u32.to_le_bytes());
            values.extend((1_u32 << (59 - 32)).to_le_bytes()); // UNIT_FIELD_FLAGS
            values.extend(value.to_le_bytes());
            values
        };
        assert_eq!(
            flags(
                &adapter.observe(opcode, &update(0x8000_0002)).await.unwrap(),
                42
            ),
            Some(Some(0x8000_0002))
        );
        assert_eq!(
            flags(&adapter.observe(opcode, &update(0)).await.unwrap(), 42),
            Some(Some(0))
        );
    }

    // Stock UPDATE_OBJECT fixtures; the adapter's actual pinned processor
    // decodes and applies these blocks before projecting the reducer state.
    fn health_fixture_fields(block: &mut Vec<u8>, fields: &[(usize, u32)]) {
        let mut fields = fields.to_vec();
        fields.sort_unstable_by_key(|(index, _)| *index);
        let mut masks = vec![0_u32; fields.last().unwrap().0 / 32 + 1];
        for &(index, _) in &fields {
            masks[index / 32] |= 1 << (index % 32);
        }
        block.push(u8::try_from(masks.len()).unwrap());
        for mask in masks {
            block.extend(mask.to_le_bytes());
        }
        for (_, value) in fields {
            block.extend(value.to_le_bytes());
        }
    }

    fn health_fixture_create(guid: u8, kind: u8, own: bool, fields: &[(usize, u32)]) -> Vec<u8> {
        let mut block = vec![if own { 3 } else { 2 }, 1, guid, kind];
        if own {
            block.extend(0x21_u16.to_le_bytes()); // SELF | LIVING
            block.extend(0_u32.to_le_bytes()); // movement flags
            block.extend(0_u16.to_le_bytes());
            block.extend(1_u32.to_le_bytes()); // movement time
            for value in [10_f32, 20., 30., 0.] {
                block.extend(value.to_le_bytes());
            }
            block.extend(0_u32.to_le_bytes()); // fall time
            for _ in 0..9 {
                block.extend(7_f32.to_le_bytes());
            }
        } else {
            block.extend(0_u16.to_le_bytes());
        }
        health_fixture_fields(&mut block, fields);
        block
    }

    fn health_fixture_values(guid: u8, fields: &[(usize, u32)]) -> Vec<u8> {
        let mut block = vec![0, 1, guid];
        health_fixture_fields(&mut block, fields);
        block
    }

    async fn object_fixture_observations(
        adapter: &mut ObjectObservationRuntime,
        blocks: Vec<Vec<u8>>,
    ) -> Vec<ProtocolObservation> {
        use tentacli::plugins::wow::wotlk::opcodes::Opcode;
        let mut body = u32::try_from(blocks.len()).unwrap().to_le_bytes().to_vec();
        for block in blocks {
            body.extend(block);
        }
        adapter
            .observe(Opcode::SMSG_UPDATE_OBJECT, &body)
            .await
            .unwrap()
    }

    async fn health_fixture_observe(
        adapter: &mut ObjectObservationRuntime,
        state: &mut wow_state::AuthoritativeState,
        blocks: Vec<Vec<u8>>,
    ) {
        for observation in object_fixture_observations(adapter, blocks).await {
            wow_state::reduce(state, observation);
        }
    }

    fn npc_lifecycle_create(guid: u8, raw_guid: u8, health: u32) -> Vec<u8> {
        health_fixture_create(
            guid,
            3,
            false,
            &[
                (0, u32::from(raw_guid)),
                (2, 9),
                (3, 113),
                (24, health),
                (32, 100),
            ],
        )
    }

    fn npc_lifecycle_remove(guid: u8) -> Vec<u8> {
        vec![4, 1, 0, 0, 0, 1, guid]
    }

    fn lifecycle_events(rows: &[ProtocolObservation], id: EntityId) -> Vec<&'static str> {
        rows.iter()
            .filter_map(|row| match row {
                ProtocolObservation::EntityRemoved { entity } if *entity == id => Some("remove"),
                ProtocolObservation::EntityUpsert { entity } if entity.id == id => Some("upsert"),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn ordered_npc_recreation_emits_old_removal_before_identical_upsert() {
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        let npc = EntityId(42);
        let other = EntityId(43);
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![
                npc_lifecycle_create(42, 42, 70),
                npc_lifecycle_create(43, 43, 70),
            ],
        )
        .await;
        let old = state.entities.0[&npc].clone();
        for id in [npc, other] {
            wow_state::reduce(
                &mut state,
                ProtocolObservation::QuestGiverStatus {
                    giver: id,
                    status: 8,
                },
            );
            wow_state::reduce(
                &mut state,
                ProtocolObservation::CastStarted {
                    caster: id,
                    spell: 133,
                    started_at_ms: 1,
                    ends_at_ms: 1000,
                },
            );
            state.auras.by_entity.entry(id).or_default().insert(
                0,
                wow_state::auras::AuraInstance {
                    slot: 0,
                    spell: 168,
                    positive: Some(true),
                    caster: None,
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: None,
                },
            );
        }
        wow_state::reduce(
            &mut state,
            ProtocolObservation::VendorOpened { vendor: npc },
        );
        // Model only old reducer semantic ownership, not an upstream physical
        // window or a server completion.
        state.inventory.current_loot = Some(npc);
        let rows = object_fixture_observations(
            &mut adapter,
            vec![npc_lifecycle_remove(42), npc_lifecycle_create(42, 42, 70)],
        )
        .await;
        let events = lifecycle_events(&rows, npc);
        assert!(lifecycle_events(&rows, other).is_empty());
        for row in rows {
            wow_state::reduce(&mut state, row);
        }
        assert_eq!(events, ["remove", "upsert"]);
        assert_eq!(state.entities.0[&npc], old);
        assert!(!state.quests.giver_status.contains_key(&npc));
        assert!(!state.active_casts.contains_key(&npc));
        assert!(!state.auras.by_entity.contains_key(&npc));
        assert_eq!(state.inventory.vendor, None);
        assert_eq!(state.inventory.current_loot, None);
        assert!(state.quests.giver_status.contains_key(&other));
        assert!(state.active_casts.contains_key(&other));
        assert!(state.auras.by_entity.contains_key(&other));
    }

    #[tokio::test]
    async fn ordered_npc_recreation_retires_old_motion_and_projects_changed_replacement() {
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        let npc = EntityId(42);
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![npc_lifecycle_create(42, 42, 70)],
        )
        .await;
        // Model the old exact motion cache from a parsed stationary spline
        // sample; the new raw CREATE has no movement position.
        let mut bytes = vec![1, 42, 0];
        for point in [10_f32, 20., 30.] {
            bytes.extend(point.to_le_bytes());
        }
        bytes.extend(1_u32.to_le_bytes());
        bytes.push(1);
        let (id, movement) = motion::parse(&bytes).unwrap();
        assert_eq!(id, npc);
        adapter.motion.insert(id, movement);
        for row in adapter.observe(0, &[]).await.unwrap() {
            wow_state::reduce(&mut state, row);
        }
        assert!(state.entities.0[&npc].position.is_some());
        let rows = object_fixture_observations(
            &mut adapter,
            vec![npc_lifecycle_remove(42), npc_lifecycle_create(42, 42, 90)],
        )
        .await;
        assert_eq!(lifecycle_events(&rows, npc), ["remove", "upsert"]);
        for row in rows {
            wow_state::reduce(&mut state, row);
        }
        assert!(!adapter.motion.contains_key(&npc));
        assert_eq!(state.entities.0[&npc].position, None);
        assert_eq!(state.entities.0[&npc].health, Some((90, 100)));
    }

    #[tokio::test]
    async fn npc_lifecycle_replacement_does_not_invent_removal_without_exact_order_and_identity() {
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut other_lane = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        let mut other_state = wow_state::AuthoritativeState::default();
        let npc = EntityId(42);
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![
                npc_lifecycle_create(42, 42, 70),
                npc_lifecycle_create(43, 43, 70),
                npc_lifecycle_create(44, 44, 70),
                npc_lifecycle_create(45, 45, 70),
            ],
        )
        .await;
        health_fixture_observe(
            &mut other_lane,
            &mut other_state,
            vec![npc_lifecycle_create(42, 42, 70)],
        )
        .await;
        let rows = object_fixture_observations(
            &mut adapter,
            vec![
                npc_lifecycle_create(42, 42, 70), // duplicate CREATE without removal
                npc_lifecycle_remove(43),         // exact final absence
                npc_lifecycle_remove(44),
                npc_lifecycle_create(44, 99, 70), // incoherent latest identity
                npc_lifecycle_remove(45),
                health_fixture_values(45, &[(24, 90)]), // sparse cannot recreate
                npc_lifecycle_remove(46),
                npc_lifecycle_create(46, 46, 70), // no old represented entity
            ],
        )
        .await;
        assert!(lifecycle_events(&rows, npc).is_empty());
        assert_eq!(lifecycle_events(&rows, EntityId(43)), ["remove"]);
        assert!(!lifecycle_events(&rows, EntityId(44)).contains(&"remove"));
        assert_eq!(lifecycle_events(&rows, EntityId(45)), ["remove"]);
        assert_eq!(lifecycle_events(&rows, EntityId(46)), ["upsert"]);
        let separate =
            object_fixture_observations(&mut adapter, vec![npc_lifecycle_create(43, 43, 80)]).await;
        assert_eq!(lifecycle_events(&separate, EntityId(43)), ["upsert"]);
        let mut invalid = 1_u32.to_le_bytes().to_vec();
        invalid.extend([4, 1]); // truncated removal block
        use tentacli::plugins::wow::wotlk::opcodes::Opcode;
        assert!(
            adapter
                .observe(Opcode::SMSG_UPDATE_OBJECT, &invalid)
                .await
                .is_err()
        );
        assert!(lifecycle_events(&adapter.observe(0, &[]).await.unwrap(), npc).is_empty());
        assert!(lifecycle_events(&other_lane.observe(0, &[]).await.unwrap(), npc).is_empty());
        assert_eq!(other_state.entities.0[&npc].health, Some((70, 100)));
    }

    // Stock configured-server BuildMovementPacket order, with distinguishable
    // values so a conditional-field cursor shift cannot pass as valid data.
    fn conditional_movement_fixture(flags: u32, extra: u16) -> Vec<u8> {
        let mut movement = flags.to_le_bytes().to_vec();
        movement.extend(extra.to_le_bytes());
        movement.extend(0x0102_0304_u32.to_le_bytes());
        for value in [10_f32, 20., 30., 1.25] {
            movement.extend(value.to_le_bytes());
        }
        if flags & 0x200 != 0 {
            movement.extend([1, 99]); // transport packed GUID
            for value in [1_f32, 2., 3., 0.5] {
                movement.extend(value.to_le_bytes());
            }
            movement.extend(123_u32.to_le_bytes());
            movement.push(2);
            if extra & 0x400 != 0 {
                movement.extend(456_u32.to_le_bytes());
            }
        }
        if flags & 0x0220_0000 != 0 || extra & 0x20 != 0 {
            movement.extend(0.625_f32.to_le_bytes());
        }
        movement.extend(0x1122_3344_u32.to_le_bytes());
        if flags & 0x1000 != 0 {
            for value in [4_f32, 0.5, 0.75, 6.] {
                movement.extend(value.to_le_bytes());
            }
        }
        if flags & 0x0400_0000 != 0 {
            movement.extend(2.75_f32.to_le_bytes());
        }
        movement
    }

    fn conditional_create_fixture(flags: u32, extra: u16) -> Vec<u8> {
        let mut block = vec![3, 1, 42, 4]; // CREATE2 exact own Player
        block.extend(0x21_u16.to_le_bytes());
        block.extend(conditional_movement_fixture(flags, extra));
        for value in [2_f32, 7.25, 4., 4.5, 3.5, 10., 6., 3., 1.5] {
            block.extend(value.to_le_bytes());
        }
        health_fixture_fields(&mut block, &[(0, 42), (2, 25), (24, 65), (32, 100)]);
        block
    }

    fn object_fixture_body(blocks: Vec<Vec<u8>>) -> Vec<u8> {
        let mut body = u32::try_from(blocks.len()).unwrap().to_le_bytes().to_vec();
        for block in blocks {
            body.extend(block);
        }
        body
    }

    // Valid zlib stream with one final uncompressed DEFLATE block. No added
    // fixture dependency, and no compressed malformed-input claim here.
    fn compressed_object_fixture(body: &[u8]) -> Vec<u8> {
        let len = u16::try_from(body.len()).unwrap();
        let mut compressed = u32::from(len).to_le_bytes().to_vec();
        compressed.extend([0x78, 0x01, 0x01]);
        compressed.extend(len.to_le_bytes());
        compressed.extend((!len).to_le_bytes());
        compressed.extend(body);
        let (a, b) = body.iter().fold((1_u32, 0_u32), |(a, b), byte| {
            let a = (a + u32::from(*byte)) % 65521;
            (a, (b + a) % 65521)
        });
        compressed.extend(((b << 16) | a).to_be_bytes());
        compressed
    }

    async fn assert_conditional_create_fixture(flags: u32, extra: u16, compressed: bool) {
        use tentacli::plugins::wow::wotlk::opcodes::Opcode;
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        let own = EntityId(42);
        let sentinel = EntityId(43);
        adapter
            .set_world(WorldPosition::default(), Some(own))
            .unwrap();
        state.session.in_world = true;
        state.session.character_guid = Some(own.0);
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![npc_lifecycle_create(43, 43, 70)],
        )
        .await;
        let payload = object_fixture_body(vec![
            conditional_create_fixture(flags, extra),
            health_fixture_values(43, &[(24, 81)]),
        ]);
        let (opcode, body) = if compressed {
            (
                Opcode::SMSG_COMPRESSED_UPDATE_OBJECT,
                compressed_object_fixture(&payload),
            )
        } else {
            (Opcode::SMSG_UPDATE_OBJECT, payload)
        };
        let observations = adapter
            .observe(opcode, &body)
            .await
            .expect("valid conditional movement update and following VALUES");
        assert!(observations.iter().any(|row| matches!(row,ProtocolObservation::RunSpeedChanged{yards_per_second} if *yards_per_second == 7.25)));
        for row in observations {
            wow_state::reduce(&mut state, row);
        }
        let entity = &state.entities.0[&own];
        assert_eq!(entity.health, Some((65, 100)));
        assert_eq!(entity.movement_flags, Some(flags));
        assert_eq!(
            entity.position.unwrap().point,
            wow_domain::Vec3::new(10., 20., 30.)
        );
        assert_eq!(state.entities.0[&sentinel].health, Some((81, 100)));
        let guard = adapter.context.read().await;
        let map = objects(&guard).unwrap();
        let movement = map[&PackedGuid(42)].movement.as_ref().unwrap();
        let info = movement.movement_info.as_ref().unwrap();
        assert_eq!(info.fall_time, 0x1122_3344);
        assert_eq!(info.time, 0x0102_0304);
        assert_eq!(
            info.pitch,
            (flags & 0x0220_0000 != 0 || extra & 0x20 != 0).then_some(0.625)
        );
        assert_eq!(
            info.spline_elevation,
            (flags & 0x0400_0000 != 0).then_some(2.75)
        );
        assert_eq!(
            movement.movement_speed.as_ref().unwrap().0[&UnitMoveType::PitchRate],
            1.5
        );
        if flags & 0x200 != 0 {
            let transport = info.taxi_info.as_ref().unwrap();
            assert_eq!(transport.guid.0, 99);
            assert_eq!(transport.time2, Some(456));
        }
        if flags & 0x1000 != 0 {
            assert_eq!(info.jump_info.as_ref().unwrap().vertical_speed, 4.);
        }
    }

    #[tokio::test]
    async fn movement_create_swim_pitch_keeps_following_values_aligned() {
        assert_conditional_create_fixture(0x0020_0000, 0, false).await;
    }

    #[tokio::test]
    async fn movement_create_fly_pitch_keeps_following_values_aligned() {
        assert_conditional_create_fixture(0x0200_0000, 0, false).await;
    }

    #[tokio::test]
    async fn movement_create_extra_pitch_keeps_following_values_aligned() {
        assert_conditional_create_fixture(0, 0x20, false).await;
    }

    #[tokio::test]
    async fn movement_create_spline_elevation_keeps_following_values_aligned() {
        assert_conditional_create_fixture(0x0400_0000, 0, false).await;
    }

    #[tokio::test]
    async fn movement_create_combined_transport_pitch_fall_elevation_compressed() {
        assert_conditional_create_fixture(0x0620_1200, 0x420, true).await;
    }

    #[tokio::test]
    async fn movement_create_plain_walk_control_keeps_following_values_aligned() {
        assert_conditional_create_fixture(0x101, 0, false).await;
        assert_conditional_create_fixture(0x101, 0, true).await;
    }

    #[tokio::test]
    async fn conditional_movement_truncation_does_not_apply_earlier_block() {
        use tentacli::plugins::wow::wotlk::opcodes::Opcode;
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![npc_lifecycle_create(43, 43, 70)],
        )
        .await;
        let mut truncated = vec![3, 1, 42, 4];
        truncated.extend(0x21_u16.to_le_bytes());
        // The announced swimming pitch is incomplete. Earlier valid VALUES
        // must not commit when decoding the later block fails.
        let movement = conditional_movement_fixture(0x0020_0000, 0);
        truncated.extend(&movement[..28]);
        let body = object_fixture_body(vec![health_fixture_values(43, &[(24, 81)]), truncated]);
        assert!(
            adapter
                .observe(Opcode::SMSG_UPDATE_OBJECT, &body)
                .await
                .is_err()
        );
        let guard = adapter.context.read().await;
        let map = objects(&guard).unwrap();
        assert!(!map.contains_key(&PackedGuid(42)));
        assert_eq!(
            map[&PackedGuid(43)].unit_fields.get(&UnitField::Health),
            Some(&FieldValue::Integer(70))
        );
    }

    #[tokio::test]
    async fn conditional_movement_update_trailing_bytes_do_not_apply_earlier_block() {
        use tentacli::plugins::wow::wotlk::opcodes::Opcode;
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![npc_lifecycle_create(43, 43, 70)],
        )
        .await;
        let mut body = object_fixture_body(vec![
            health_fixture_values(43, &[(24, 81)]),
            conditional_create_fixture(0x101, 0),
        ]);
        body.extend([0xaa, 0xbb]); // unexplained data beyond declared blocks
        let result = adapter.observe(Opcode::SMSG_UPDATE_OBJECT, &body).await;
        let guard = adapter.context.read().await;
        let map = objects(&guard).unwrap();
        assert!(
            result.is_err(),
            "unconsumed bytes are not a complete update packet"
        );
        assert!(!map.contains_key(&PackedGuid(42)));
        assert_eq!(
            map[&PackedGuid(43)].unit_fields.get(&UnitField::Health),
            Some(&FieldValue::Integer(70))
        );
    }

    fn compressed_integrity_payload() -> Vec<u8> {
        object_fixture_body(vec![
            health_fixture_values(43, &[(24, 81)]),
            conditional_create_fixture(0x0020_0000, 0),
        ])
    }

    async fn assert_compressed_integrity_rejected(body: Vec<u8>) {
        use tentacli::plugins::wow::wotlk::opcodes::Opcode;
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        adapter
            .set_world(WorldPosition::default(), Some(EntityId(42)))
            .unwrap();
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![npc_lifecycle_create(43, 43, 70)],
        )
        .await;
        let before_lifecycle = {
            let guard = adapter.context.read().await;
            *object_lifecycle(&guard)
                .unwrap()
                .get(&PackedGuid(43))
                .unwrap()
        };
        let result = adapter
            .observe(Opcode::SMSG_COMPRESSED_UPDATE_OBJECT, &body)
            .await;
        let rejected = result.is_err();
        if let Ok(rows) = result {
            for row in rows {
                wow_state::reduce(&mut state, row);
            }
        }
        let (prior_health, no_new_object, same_lifecycle) = {
            let guard = adapter.context.read().await;
            let map = objects(&guard).unwrap();
            let lifecycle = object_lifecycle(&guard).unwrap();
            (
                map[&PackedGuid(43)]
                    .unit_fields
                    .get(&UnitField::Health)
                    .cloned(),
                !map.contains_key(&PackedGuid(42)) && lifecycle.get(&PackedGuid(42)).is_none(),
                lifecycle.get(&PackedGuid(43)) == Some(&before_lifecycle),
            )
        };
        let prior_reducer_health = state.entities.0[&EntityId(43)].health;
        let no_new_reducer_entity = !state.entities.0.contains_key(&EntityId(42));
        // A valid following packet is still usable, even after an invalid one.
        let valid = compressed_object_fixture(&compressed_integrity_payload());
        for row in adapter
            .observe(Opcode::SMSG_COMPRESSED_UPDATE_OBJECT, &valid)
            .await
            .unwrap()
        {
            wow_state::reduce(&mut state, row);
        }
        assert_eq!(state.entities.0[&EntityId(43)].health, Some((81, 100)));
        assert_eq!(state.entities.0[&EntityId(42)].health, Some((65, 100)));
        assert!(rejected, "invalid compressed frame was not rejected");
        assert_eq!(prior_health, Some(FieldValue::Integer(70)));
        assert!(no_new_object && same_lifecycle);
        assert_eq!(prior_reducer_health, Some((70, 100)));
        assert!(no_new_reducer_entity);
    }

    async fn assert_compressed_integrity_mutation(mutate: impl FnOnce(&mut Vec<u8>, usize)) {
        let payload = compressed_integrity_payload();
        let mut body = compressed_object_fixture(&payload);
        mutate(&mut body, payload.len());
        assert_compressed_integrity_rejected(body).await;
    }

    #[tokio::test]
    async fn compressed_update_declared_length_too_small_rejected_atomically() {
        assert_compressed_integrity_mutation(|body, len| {
            body[..4].copy_from_slice(&u32::try_from(len - 1).unwrap().to_le_bytes())
        })
        .await;
    }

    #[tokio::test]
    async fn compressed_update_declared_length_too_large_rejected_atomically() {
        assert_compressed_integrity_mutation(|body, len| {
            body[..4].copy_from_slice(&u32::try_from(len + 1).unwrap().to_le_bytes())
        })
        .await;
    }

    #[tokio::test]
    async fn compressed_update_declared_length_below_block_count_rejected_atomically() {
        assert_compressed_integrity_mutation(|body, _| {
            body[..4].copy_from_slice(&3_u32.to_le_bytes())
        })
        .await;
    }

    #[tokio::test]
    async fn compressed_update_declared_length_over_supported_bound_rejected_atomically() {
        // Local supported decoded size bound follows configured uncompressed
        // WorldSocket queued-packet limit minus its four-byte accounting.
        assert_compressed_integrity_mutation(|body, _| {
            body[..4].copy_from_slice(&(16_u32 * 1024 * 1024 - 3).to_le_bytes())
        })
        .await;
    }

    #[tokio::test]
    async fn compressed_update_declared_u32_max_rejected_without_reserving_it() {
        assert_compressed_integrity_mutation(|body, _| {
            body[..4].copy_from_slice(&u32::MAX.to_le_bytes())
        })
        .await;
    }

    #[tokio::test]
    async fn compressed_update_invalid_zlib_header_rejected_atomically() {
        assert_compressed_integrity_mutation(|body, _| body[4] = 0).await;
    }

    #[tokio::test]
    async fn compressed_update_corrupt_adler_rejected_atomically() {
        assert_compressed_integrity_mutation(|body, _| *body.last_mut().unwrap() ^= 1).await;
    }

    #[tokio::test]
    async fn compressed_update_truncated_trailer_rejected_atomically() {
        assert_compressed_integrity_mutation(|body, _| {
            body.pop();
        })
        .await;
    }

    #[tokio::test]
    async fn compressed_update_truncated_deflate_rejected_atomically() {
        assert_compressed_integrity_mutation(|body, _| body.truncate(body.len() - 6)).await;
    }

    #[tokio::test]
    async fn compressed_update_trailing_bytes_rejected_atomically() {
        assert_compressed_integrity_mutation(|body, _| body.extend([0xaa, 0xbb])).await;
    }

    #[tokio::test]
    async fn compressed_update_concatenated_member_rejected_atomically() {
        assert_compressed_integrity_mutation(|body, _| {
            let second =
                compressed_object_fixture(&object_fixture_body(vec![health_fixture_values(
                    43,
                    &[(24, 99)],
                )]));
            body.extend(&second[4..]);
        })
        .await;
    }

    #[tokio::test]
    async fn compressed_update_short_prefix_rejected_without_panic() {
        let mut failed = Vec::new();
        for len in 0..6 {
            let result = tokio::spawn(async move {
                assert_compressed_integrity_rejected(vec![0; len]).await;
            })
            .await;
            if let Err(error) = result {
                failed.push((len, error.is_panic()));
            }
        }
        assert!(
            failed.is_empty(),
            "short compressed prefix task failures: {failed:?}"
        );
    }

    #[tokio::test]
    async fn compressed_update_valid_stream_and_uncompressed_control_preserve_alignment() {
        assert_conditional_create_fixture(0x0020_0000, 0, true).await;
        assert_conditional_create_fixture(0x0020_0000, 0, false).await;
    }

    #[tokio::test]
    async fn compressed_update_valid_stream_with_later_malformed_block_is_atomic() {
        let mut malformed = vec![3, 1, 42, 4];
        malformed.extend(0x21_u16.to_le_bytes());
        malformed.extend(&conditional_movement_fixture(0x0020_0000, 0)[..28]);
        let payload = object_fixture_body(vec![health_fixture_values(43, &[(24, 81)]), malformed]);
        assert_compressed_integrity_rejected(compressed_object_fixture(&payload)).await;
    }

    #[tokio::test]
    async fn standalone_conditional_player_move_preserves_fall_and_transport_fields() {
        use tentacli::plugins::wow::wotlk::opcodes::Opcode;
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        adapter
            .set_world(WorldPosition::default(), Some(EntityId(42)))
            .unwrap();
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![conditional_create_fixture(0x101, 0)],
        )
        .await;
        let mut body = vec![1, 42];
        body.extend(conditional_movement_fixture(0x0620_1200, 0x420));
        adapter
            .observe(Opcode::MSG_MOVE_HEARTBEAT, &body)
            .await
            .unwrap();
        let guard = adapter.context.read().await;
        let map = objects(&guard).unwrap();
        let info = map[&PackedGuid(42)]
            .movement
            .as_ref()
            .unwrap()
            .movement_info
            .as_ref()
            .unwrap();
        assert_eq!(info.fall_time, 0x1122_3344);
        assert_eq!(info.pitch, Some(0.625));
        assert_eq!(info.spline_elevation, Some(2.75));
        assert_eq!(info.taxi_info.as_ref().unwrap().time2, Some(456));
        assert_eq!(info.jump_info.as_ref().unwrap().vertical_speed, 4.);
        let p = info.location.point;
        let position = WorldPosition {
            map: 0,
            point: wow_domain::Vec3::new(p.x, p.y, p.z),
            orientation: info.location.direction,
        };
        drop(guard);
        let fields = adapter
            .movement_wire_fields(EntityId(42), position, 0x0620_1200)
            .await
            .unwrap();
        assert_eq!(fields.extra_flags, 0x420);
        assert_eq!(fields.pitch, Some(0.625));
        assert_eq!(fields.fall_time, 0x1122_3344);
        assert_eq!(fields.spline_elevation, Some(2.75));
        assert_eq!(fields.transport.unwrap().time2, Some(456));
        assert_eq!(fields.jump.unwrap()[0], 4.);
        assert!(
            adapter
                .movement_wire_fields(EntityId(43), position, 0x0620_1200)
                .await
                .is_none()
        );
        assert!(
            adapter
                .movement_wire_fields(
                    EntityId(42),
                    WorldPosition { map: 1, ..position },
                    0x0620_1200
                )
                .await
                .is_none()
        );
        assert!(
            adapter
                .movement_wire_fields(EntityId(42), position, 0)
                .await
                .is_none()
        );
        assert!(
            adapter
                .movement_wire_fields(
                    EntityId(42),
                    WorldPosition {
                        orientation: position.orientation + 0.1,
                        ..position
                    },
                    0x0620_1200
                )
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn complete_create_omitted_health_preserves_actual_zero_across_sparse_values() {
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        let npc = EntityId(42);
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![health_fixture_create(
                42,
                3,
                false,
                &[(0, 42), (2, 9), (3, 113), (32, 100)],
            )],
        )
        .await;
        assert_eq!(state.entities.0[&npc].health, Some((0, 100)));
        assert!(state.entities.0[&npc].is_dead());
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![health_fixture_values(42, &[(54, 7)])],
        )
        .await;
        assert_eq!(state.entities.0[&npc].health, Some((0, 100)));
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![health_fixture_values(42, &[(24, 7)])],
        )
        .await;
        assert_eq!(state.entities.0[&npc].health, Some((7, 100)));
        assert!(!state.entities.0[&npc].is_dead());
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![health_fixture_values(42, &[(24, 0)])],
        )
        .await;
        assert_eq!(state.entities.0[&npc].health, Some((0, 100)));
    }

    #[tokio::test]
    async fn complete_self_create_omitted_health_exposes_explicit_resurrection_then_respawn() {
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let player = EntityId(42);
        adapter
            .set_world(WorldPosition::default(), Some(player))
            .unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(WorldPosition::default());
        state.transport.attached = Some(false);
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![health_fixture_create(
                42,
                4,
                true,
                &[(0, 42), (2, 25), (24, 50), (32, 100)],
            )],
        )
        .await;
        assert_eq!(state.entities.0[&player].health, Some((50, 100)));
        let generation = state.life.recovery_generation;
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![health_fixture_create(
                42,
                4,
                true,
                &[(0, 42), (2, 25), (32, 100), (1199, 20707)],
            )],
        )
        .await;
        assert_eq!(state.entities.0[&player].health, Some((0, 100)));
        assert_eq!(state.life.recovery_generation, generation + 1);
        assert_eq!(
            wow_state::life::observed_self_resurrection(&state, player),
            Some(20707)
        );
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![health_fixture_values(42, &[(24, 25)])],
        )
        .await;
        assert_eq!(state.entities.0[&player].health, Some((25, 100)));
        assert_eq!(
            wow_state::life::observed_self_resurrection(&state, player),
            None
        );
    }

    #[tokio::test]
    async fn ordered_create_health_provenance_is_not_inferred_from_later_max_or_replacement() {
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![
                health_fixture_create(42, 3, false, &[(0, 42), (2, 9), (3, 113), (32, 100)]),
                health_fixture_create(43, 3, false, &[(0, 43), (2, 9), (3, 113)]),
                health_fixture_values(43, &[(32, 100)]),
                health_fixture_create(44, 3, false, &[(0, 44), (2, 9), (3, 113), (32, 100)]),
                health_fixture_values(44, &[(24, 9)]),
                health_fixture_create(45, 3, false, &[(0, 45), (2, 9), (3, 113), (32, 100)]),
                health_fixture_create(45, 3, false, &[(0, 45), (2, 9), (3, 113)]),
                health_fixture_values(45, &[(32, 100)]),
                health_fixture_create(46, 3, false, &[(0, 46), (2, 9), (3, 113), (32, 100)]),
                vec![4, 1, 0, 0, 0, 1, 46], // OUT_OF_RANGE_OBJECTS, one packed GUID
                health_fixture_create(
                    46,
                    3,
                    false,
                    &[(0, 46), (2, 9), (3, 113), (24, 11), (32, 100)],
                ),
            ],
        )
        .await;
        assert_eq!(state.entities.0[&EntityId(43)].health, None);
        assert_eq!(state.entities.0[&EntityId(44)].health, Some((9, 100)));
        assert_eq!(state.entities.0[&EntityId(45)].health, None);
        assert_eq!(state.entities.0[&EntityId(46)].health, Some((11, 100)));
        assert_eq!(state.entities.0[&EntityId(42)].health, Some((0, 100)));
    }

    #[tokio::test]
    async fn omitted_health_without_coherent_create_identity_or_max_is_unknown() {
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        adapter
            .set_world(WorldPosition::default(), Some(EntityId(1)))
            .unwrap();
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![
                health_fixture_values(41, &[(32, 100)]),
                health_fixture_create(42, 3, false, &[(0, 42), (2, 9), (3, 113)]),
                health_fixture_create(43, 3, false, &[(0, 43), (2, 9), (3, 113), (32, 0)]),
                health_fixture_create(44, 3, false, &[(0, 99), (2, 9), (3, 113), (32, 100)]),
                health_fixture_create(45, 3, false, &[(0, 45), (2, 25), (3, 113), (32, 100)]),
                health_fixture_create(46, 4, false, &[(0, 46), (2, 25), (32, 100)]),
                health_fixture_create(1, 4, false, &[(0, 1), (2, 25), (32, 100)]),
            ],
        )
        .await;
        health_fixture_observe(
            &mut adapter,
            &mut state,
            vec![health_fixture_values(42, &[(32, 100)])],
        )
        .await;
        assert!(!state.entities.0.contains_key(&EntityId(41)));
        for guid in [42, 43, 44, 45, 46, 1] {
            assert!(
                state
                    .entities
                    .0
                    .get(&EntityId(guid))
                    .is_none_or(|entity| entity.health.is_none()),
                "no inferred health for {guid}"
            );
        }
    }

    #[tokio::test]
    async fn empty_quest_journal_is_observed_only_from_full_self_object() {
        use tentacli::plugins::wow::wotlk::realm::object::{
            objects_mut, types::movement::Movement,
        };
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let player = EntityId(42);
        adapter.set_player_guid(player);
        {
            let mut context = adapter.context.write().await;
            let map = objects_mut(&mut context).unwrap();
            let owner = inventory_object(player.0, ObjectTypeId::Player);
            map.insert(owner.guid, owner);
        }
        assert!(
            !adapter
                .observe(0, &[])
                .await
                .unwrap()
                .iter()
                .any(|row| matches!(row, ProtocolObservation::QuestJournalObserved))
        );
        {
            let mut context = adapter.context.write().await;
            let map = objects_mut(&mut context).unwrap();
            map.get_mut(&PackedGuid(player.0)).unwrap().movement = Some(Movement {
                object_update_flags: ObjectUpdateFlags::SELF,
                ..Default::default()
            });
        }
        assert!(
            adapter
                .observe(0, &[])
                .await
                .unwrap()
                .iter()
                .any(|row| matches!(row, ProtocolObservation::QuestJournalObserved))
        );
        assert!(
            !adapter
                .observe(0, &[])
                .await
                .unwrap()
                .iter()
                .any(|row| matches!(row, ProtocolObservation::QuestJournalObserved))
        );
    }

    #[tokio::test]
    async fn player_orientation_projection_and_reducer_preserve_observation_boundaries() {
        use tentacli::plugins::wow::wotlk::realm::object::{
            objects_mut,
            types::movement::{Movement, MovementExtraFlags, OrientedPoint3D, Point3D},
        };
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let player = EntityId(42);
        adapter.set_player_guid(player);
        let mut state = wow_state::AuthoritativeState::default();
        let mut prior = state.revision;
        for (x, orientation, projected) in [
            (3.0, 0.0, true),
            (3.0, std::f32::consts::TAU - 0.02, true),
            (4.0, std::f32::consts::TAU - 0.02, true),
            (4.0, std::f32::consts::TAU - 0.02, false),
            (4.0, f32::NAN, false),
            (4.0, 0.02, true),
        ] {
            {
                let mut context = adapter.context.write().await;
                let objects = objects_mut(&mut context).unwrap();
                let owner = objects
                    .entry(PackedGuid(player.0))
                    .or_insert_with(|| inventory_object(player.0, ObjectTypeId::Player));
                owner.movement = Some(Movement {
                    object_update_flags: ObjectUpdateFlags::SELF,
                    movement_info: Some(MovementInfo {
                        movement_flags: MovementFlags::empty(),
                        movement_extra_flags: MovementExtraFlags::default(),
                        time: 10,
                        location: OrientedPoint3D {
                            point: Point3D { x, y: 2.0, z: 1.0 },
                            direction: orientation,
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
            let observations = adapter.observe(0, &[]).await.unwrap();
            let mut movement = observations
                .into_iter()
                .filter(|o| matches!(o, ProtocolObservation::PlayerPosition { .. }));
            if projected {
                let observation = movement.next().expect("expected distinct position sample");
                let delta = wow_state::reduce(&mut state, observation);
                let position = state.position.player.unwrap();
                assert_eq!(position.point.x, x);
                assert_eq!(position.orientation, orientation);
                assert_eq!(delta.revision, prior.next());
                prior = state.revision;
            }
            assert!(
                movement.next().is_none(),
                "unchanged and nonfinite samples must not publish player position"
            );
            assert_eq!(state.revision, prior);
        }
    }

    /// Offline deterministic release replay through the actual adapter.
    /// Measures total observation cost and checks observed signals. No sockets.
    #[tokio::test]
    #[ignore = "opt-in optimized projection replay"]
    async fn optimized_projection_replay() {
        use tentacli::plugins::wow::wotlk::realm::object::{
            objects_mut,
            types::movement::{Movement, MovementExtraFlags, OrientedPoint3D, Point3D},
        };
        for enabled in [false, true] {
            for size in [100u64, 1000, 4000, 10_000] {
                for scenario in [
                    "unchanged",
                    "one_moving",
                    "many_moving",
                    "inventory",
                    "entity_churn",
                    "mixed",
                    "map_transition",
                ] {
                    let mut adapter = ObjectObservationRuntime::new().unwrap();
                    adapter.performance = enabled.then(ProjectionMeter::default);
                    {
                        let mut context = adapter.context.write().await;
                        let map = objects_mut(&mut context).unwrap();
                        for guid in 1..=size {
                            map.insert(
                                PackedGuid(guid),
                                inventory_object(guid, ObjectTypeId::Unit),
                            );
                        }
                        let mut owner = inventory_object(size + 1, ObjectTypeId::Player);
                        owner.movement = Some(Movement {
                            object_update_flags: ObjectUpdateFlags::SELF,
                            ..Default::default()
                        });
                        owner.player_fields.insert(
                            PlayerField::PackSlot,
                            FieldValue::LongArray(EMPTY_BACKPACK.to_vec()),
                        );
                        map.insert(owner.guid, owner);
                    }
                    adapter.set_player_guid(EntityId(size + 1));
                    for _ in 0..8 {
                        std::hint::black_box(adapter.observe(0, &[]).await.unwrap());
                    }
                    let mut samples = Vec::new();
                    let mut observations = 0usize;
                    for pass in 0..3 {
                        for frame in 1..=40 {
                            let i = pass * 40 + frame;
                            if scenario == "map_transition" && i % 15 == 0 {
                                let point = WorldPosition {
                                    map: (i / 15) as u32,
                                    ..Default::default()
                                };
                                adapter.apply_world_position(point, None);
                            }
                            if scenario != "unchanged" {
                                let mut context = adapter.context.write().await;
                                let map = objects_mut(&mut context).unwrap();
                                let movers = match scenario {
                                    "one_moving" => 1,
                                    "many_moving" => size.min(30),
                                    "mixed" => size.min(8),
                                    _ => 0,
                                };
                                for guid in 1..=movers {
                                    map.get_mut(&PackedGuid(guid)).unwrap().movement =
                                        Some(Movement {
                                            movement_info: Some(MovementInfo {
                                                movement_flags: MovementFlags::FORWARD,
                                                movement_extra_flags: MovementExtraFlags::default(),
                                                time: i as u32 * 100,
                                                location: OrientedPoint3D {
                                                    point: Point3D {
                                                        x: i as f32,
                                                        y: guid as f32,
                                                        z: 0.,
                                                    },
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
                                if matches!(scenario, "entity_churn" | "mixed") {
                                    if i % 2 == 0 {
                                        map.remove(&PackedGuid(size));
                                    } else {
                                        map.insert(
                                            PackedGuid(size),
                                            inventory_object(size, ObjectTypeId::Unit),
                                        );
                                    }
                                }
                                if matches!(scenario, "inventory" | "mixed") {
                                    let item = size + 2;
                                    let owner = size + 1;
                                    let mut slots = EMPTY_BACKPACK.to_vec();
                                    if i % 2 == 0 {
                                        let mut entry = inventory_object(item, ObjectTypeId::Item);
                                        entry.object_fields.insert(tentacli::plugins::wow::wotlk::realm::object::types::update_fields::ObjectField::Entry, FieldValue::Integer(2589));
                                        entry
                                            .item_fields
                                            .insert(ItemField::Owner, FieldValue::Long(owner));
                                        entry
                                            .item_fields
                                            .insert(ItemField::StackCount, FieldValue::Integer(2));
                                        map.insert(PackedGuid(item), entry);
                                        slots[0] = Some(item);
                                    } else {
                                        map.remove(&PackedGuid(item));
                                    }
                                    map.get_mut(&PackedGuid(owner))
                                        .unwrap()
                                        .player_fields
                                        .insert(
                                            PlayerField::PackSlot,
                                            FieldValue::LongArray(slots),
                                        );
                                }
                            }
                            let start = Instant::now();
                            let rows = adapter.observe(0, &[]).await.unwrap();
                            samples.push(elapsed_us(start));
                            observations += rows
                                .iter()
                                .filter(|r| {
                                    !matches!(r, ProtocolObservation::ProjectionPerformance(_))
                                })
                                .count();
                            std::hint::black_box(rows);
                        }
                    }
                    samples.sort_unstable();
                    let (p50, p95) = (
                        samples[samples.len() / 2],
                        samples[(samples.len() * 95).div_ceil(100) - 1],
                    );
                    if scenario == "unchanged" {
                        assert_eq!(observations, 0);
                    }
                    if matches!(scenario, "entity_churn" | "mixed") {
                        assert!(observations > 0);
                    }
                    println!(
                        "size={size} metrics={enabled} scenario={scenario} p50_us={p50} p95_us={p95} observations={observations}"
                    );
                }
            }
        }
    }

    fn inventory_object(guid: u64, kind: ObjectTypeId) -> Object {
        Object {
            guid: PackedGuid(guid),
            object_type_id: kind,
            object_type_mask: Default::default(),
            movement: None,
            object_fields: Default::default(),
            unit_fields: Default::default(),
            player_fields: Default::default(),
            item_fields: Default::default(),
            container_fields: Default::default(),
            game_object_fields: Default::default(),
            dynamic_object_fields: Default::default(),
            corpse_fields: Default::default(),
        }
    }

    #[test]
    fn own_inventory_evidence_retires_missing_map_and_reemits_unchanged_values() {
        let owner = EntityId(1);
        let mut player = inventory_object(owner.0, ObjectTypeId::Player);
        player
            .player_fields
            .insert(PlayerField::Coinage, FieldValue::Integer(37));
        let mut slots = EMPTY_EQUIPPED.to_vec();
        slots[0] = Some(10);
        player
            .player_fields
            .insert(PlayerField::InvSlot, FieldValue::LongArray(slots));
        let mut backpack = EMPTY_BACKPACK.to_vec();
        backpack[0] = Some(11);
        player
            .player_fields
            .insert(PlayerField::PackSlot, FieldValue::LongArray(backpack));
        let mut item = inventory_object(10, ObjectTypeId::Item);
        item.item_fields
            .insert(ItemField::Owner, FieldValue::Long(owner.0));
        item.item_fields
            .insert(ItemField::MaxDurability, FieldValue::Integer(100));
        item.item_fields
            .insert(ItemField::Durability, FieldValue::Integer(15));
        let mut other = inventory_object(2, ObjectTypeId::Player);
        other
            .player_fields
            .insert(PlayerField::Coinage, FieldValue::Integer(999));
        other.player_fields.insert(
            PlayerField::InvSlot,
            FieldValue::LongArray(EMPTY_EQUIPPED.to_vec()),
        );
        let mut map = ObjectMap::default();
        map.insert(PackedGuid(owner.0), player);
        map.insert(PackedGuid(10), item);
        map.insert(PackedGuid(2), other);
        let known_condition = wow_state::inventory::EquipmentCondition {
            observed: true,
            lowest_durability_percent: Some(15),
            broken_items: 0,
        };
        let mut capacity = None;
        let mut money = None;
        let mut condition = None;
        let mut project = |map: Option<&ObjectMap>| {
            let mut output = Vec::new();
            observe_own_inventory_evidence(
                map,
                Some(owner),
                &mut capacity,
                &mut money,
                &mut condition,
                &mut output,
            );
            output
        };
        let initially_known = project(Some(&map));
        assert!(matches!(
            initially_known.as_slice(),
            [ProtocolObservation::InventoryFreeSlots { count: 15 }, ProtocolObservation::Money { copper: 37 }, ProtocolObservation::EquipmentCondition(value)]
                if *value == known_condition
        ));
        assert!(project(Some(&map)).is_empty());

        // A missing field on a partial player object is unknown, not empty.
        let player = map.get_mut(&PackedGuid(owner.0)).unwrap();
        let coinage = player.player_fields.remove(&PlayerField::Coinage).unwrap();
        assert!(matches!(
            project(Some(&map)).as_slice(),
            [ProtocolObservation::MoneyUnavailable]
        ));
        map.get_mut(&PackedGuid(owner.0))
            .unwrap()
            .player_fields
            .insert(PlayerField::Coinage, coinage);
        assert!(matches!(
            project(Some(&map)).as_slice(),
            [ProtocolObservation::Money { copper: 37 }]
        ));

        // A temporarily missing equipped item must retire durability even while
        // the wallet remains observed.
        let item = map.remove(&PackedGuid(10)).unwrap();
        assert!(matches!(
            project(Some(&map)).as_slice(),
            [ProtocolObservation::EquipmentCondition(value)] if !value.observed
        ));
        map.insert(PackedGuid(10), item);
        assert!(matches!(
            project(Some(&map)).as_slice(),
            [ProtocolObservation::EquipmentCondition(value)] if *value == known_condition
        ));

        // Other player objects must not stand in for the local player or
        // authorize wallet/repair actions while the owner is absent.
        let player = map.remove(&PackedGuid(owner.0)).unwrap();
        assert!(matches!(
            project(Some(&map)).as_slice(),
            [ProtocolObservation::InventoryFreeSlotsUnavailable, ProtocolObservation::MoneyUnavailable, ProtocolObservation::EquipmentCondition(value)]
                if !value.observed
        ));
        assert!(project(Some(&map)).is_empty());
        map.insert(PackedGuid(owner.0), player);
        assert!(matches!(
            project(Some(&map)).as_slice(),
            [ProtocolObservation::InventoryFreeSlots { count: 15 }, ProtocolObservation::Money { copper: 37 }, ProtocolObservation::EquipmentCondition(value)]
                if *value == known_condition
        ));
        assert!(matches!(
            project(None).as_slice(),
            [ProtocolObservation::InventoryFreeSlotsUnavailable, ProtocolObservation::MoneyUnavailable, ProtocolObservation::EquipmentCondition(value)]
                if !value.observed
        ));
        assert!(project(None).is_empty());
    }

    #[test]
    fn backpack_publication_distinguishes_empty_complete_and_missing_objects() {
        let owner = EntityId(1);
        let mut player = inventory_object(owner.0, ObjectTypeId::Player);
        let map = ObjectMap::default();
        assert!(
            observed_backpack_slots(&player).is_none(),
            "no self create evidence"
        );
        player.movement = Some(
            tentacli::plugins::wow::wotlk::realm::object::types::movement::Movement {
                object_update_flags: ObjectUpdateFlags::SELF,
                ..Default::default()
            },
        );
        let mut output = Vec::new();
        let mut previous = None;
        let slots = observed_backpack_slots(&player).unwrap();
        observe_backpack_instances(
            &mut previous,
            backpack_instances(slots, &map, owner),
            &mut output,
        );
        assert!(
            matches!(output.pop(), Some(ProtocolObservation::InventoryInstances { items }) if items.is_empty())
        );

        let mut slots = EMPTY_BACKPACK.to_vec();
        slots[0] = Some(77);
        player
            .player_fields
            .insert(PlayerField::PackSlot, FieldValue::LongArray(slots));
        let current = backpack_instances(observed_backpack_slots(&player).unwrap(), &map, owner);
        assert!(
            current.is_none(),
            "stock slot referenced an item not yet received"
        );
        observe_backpack_instances(&mut previous, current, &mut output);
        assert!(matches!(
            output.pop(),
            Some(ProtocolObservation::InventoryInstancesUnavailable)
        ));
    }

    #[test]
    fn auction_owned_evidence_preserves_bound_flags_and_rejects_wrong_owner() {
        use tentacli::plugins::wow::wotlk::realm::object::types::update_fields::ObjectField;
        let owner = EntityId(1);
        let source = InventoryItemInstance {
            item: 2589,
            guid: EntityId(7),
            count: 5,
            backpack_slot: 23,
        };
        let mut object = inventory_object(source.guid.0, ObjectTypeId::Item);
        object
            .item_fields
            .insert(ItemField::Owner, FieldValue::Long(2));
        object
            .item_fields
            .insert(ItemField::StackCount, FieldValue::Integer(5));
        object
            .object_fields
            .insert(ObjectField::Entry, FieldValue::Integer(2589));
        assert!(auction_owned_evidence(&object, &source, owner, 1).is_none());
        object
            .item_fields
            .insert(ItemField::Owner, FieldValue::Long(owner.0));
        object
            .item_fields
            .insert(ItemField::Flags, FieldValue::Integer(1));
        let proof = auction_owned_evidence(&object, &source, owner, 1).unwrap();
        assert_eq!(proof.flags, 1);
        assert_eq!(proof.created_at, 1);
        assert_eq!(proof.guid, source.guid);
        assert_eq!(proof.count, 5);
    }

    #[test]
    fn base_bank_projection_requires_exact_owned_slot_objects() {
        use tentacli::plugins::wow::wotlk::realm::object::types::update_fields::ObjectField;
        let owner = EntityId(1);
        let mut player = inventory_object(owner.0, ObjectTypeId::Player);
        let mut map = ObjectMap::default();
        let mut slots = vec![None; 28];
        slots[27] = Some(77);
        player
            .player_fields
            .insert(PlayerField::BankSlot, FieldValue::LongArray(slots));
        assert!(observed_base_bank_items(&player, &map, owner).is_none());
        let mut item = inventory_object(77, ObjectTypeId::Item);
        item.item_fields
            .insert(ItemField::Owner, FieldValue::Long(2));
        item.item_fields
            .insert(ItemField::StackCount, FieldValue::Integer(3));
        item.object_fields
            .insert(ObjectField::Entry, FieldValue::Integer(42));
        map.insert(PackedGuid(77), item);
        assert!(observed_base_bank_items(&player, &map, owner).is_none());
        map.get_mut(&PackedGuid(77))
            .unwrap()
            .item_fields
            .insert(ItemField::Owner, FieldValue::Long(owner.0));
        assert_eq!(
            observed_base_bank_items(&player, &map, owner).unwrap(),
            [wow_state::inventory::BankItemInstance {
                bank_slot: 66,
                guid: EntityId(77),
                item: 42,
                count: 3,
            }]
        );
    }

    #[test]
    fn carried_inventory_excludes_buyback_and_counts_known_equipped_bag_contents() {
        use tentacli::plugins::wow::wotlk::realm::object::types::update_fields::ObjectField;
        let owner = EntityId(1);
        let mut player = inventory_object(owner.0, ObjectTypeId::Player);
        let mut slots = EMPTY_EQUIPPED.to_vec();
        slots[19] = Some(10);
        player
            .player_fields
            .insert(PlayerField::InvSlot, FieldValue::LongArray(slots));
        let mut bag = inventory_object(10, ObjectTypeId::Container);
        bag.item_fields
            .insert(ItemField::Owner, FieldValue::Long(owner.0));
        bag.container_fields
            .insert(ContainerField::NumSlots, FieldValue::Integer(4));
        bag.container_fields.insert(
            ContainerField::Slot,
            FieldValue::LongArray(vec![Some(11), None, None, None]),
        );
        let item = |guid, count| {
            let mut item = inventory_object(guid, ObjectTypeId::Item);
            item.item_fields
                .insert(ItemField::Owner, FieldValue::Long(owner.0));
            item.item_fields
                .insert(ItemField::StackCount, FieldValue::Integer(count));
            item.object_fields
                .insert(ObjectField::Entry, FieldValue::Integer(42));
            item
        };
        let mut map = ObjectMap::default();
        map.insert(PackedGuid(10), bag);
        map.insert(PackedGuid(11), item(11, 2));
        map.insert(PackedGuid(77), item(77, 3)); // same owner, not carried (e.g. buyback)
        assert_eq!(
            carried_counts(&player, &[], &map, owner),
            Some(BTreeMap::from([(42, 2)]))
        );
        map.remove(&PackedGuid(11));
        assert!(carried_counts(&player, &[], &map, owner).is_none());
    }

    #[test]
    fn skill_info_projects_rank_and_maximum_by_skill_line() {
        let mut entries = vec![None; 384];
        entries[0] = Some((164, 0));
        entries[1] = Some((75, 150));
        entries[3] = Some((185, 0));
        entries[4] = Some((40, 75));
        let (skills, slots) = profession_skills_from_field(&FieldValue::TwoShortsArray(entries))
            .expect("canonical skill info");
        assert_eq!(skills.get(&164), Some(&(75, 150)));
        assert_eq!(skills.get(&185), Some(&(40, 75)));
        assert_eq!(slots.get(&0), Some(&164));
        assert_eq!(slots.get(&1), Some(&185));
    }

    fn talent_group(talents: &[(u32, u8)], glyphs: &[u16]) -> Vec<u8> {
        let mut body = vec![talents.len() as u8];
        for (talent_id, rank) in talents {
            body.extend_from_slice(&talent_id.to_le_bytes());
            body.push(*rank);
        }
        body.push(glyphs.len() as u8);
        for glyph in glyphs {
            body.extend_from_slice(&glyph.to_le_bytes());
        }
        body
    }

    fn player_talents_packet(active: u8, groups: &[Vec<u8>]) -> Vec<u8> {
        let mut body = vec![0];
        body.extend_from_slice(&0u32.to_le_bytes());
        body.push(groups.len() as u8);
        body.push(active);
        for group in groups {
            body.extend_from_slice(group);
        }
        body
    }

    #[test]
    fn parses_azerothcore_login_verify_world_layout() {
        let mut body = Vec::new();
        body.extend_from_slice(&1_u32.to_le_bytes());
        body.extend_from_slice(&1.0_f32.to_le_bytes());
        body.extend_from_slice(&2.0_f32.to_le_bytes());
        body.extend_from_slice(&3.0_f32.to_le_bytes());
        body.extend_from_slice(&4.0_f32.to_le_bytes());
        let observation = login_verify_world(&body, 77).expect("valid verify-world packet");
        assert!(matches!(
            observation,
            ProtocolObservation::EnteredWorld {
                character_guid: 77,
                ..
            }
        ));
        assert!(matches!(
            new_world(&body, 77),
            Some(ProtocolObservation::WorldChanged {
                character_guid: 77,
                position: WorldPosition { map: 1, .. },
            })
        ));
    }

    #[test]
    fn world_position_rejects_nonfinite_facing() {
        let mut body = [0u8; 20];
        body[16..].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(parse_world_position(&body).is_none());
    }

    #[tokio::test]
    async fn same_map_relogin_republishes_class_only_from_fresh_self_fields() {
        let mut adapter = ObjectObservationRuntime::new().unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        let position = WorldPosition::default();
        for guid in [42_u8, 43, 43] {
            // CMSG_PLAYER_LOGIN precedes SMSG_LOGIN_VERIFY_WORLD on the same connection.
            let player = EntityId(u64::from(guid));
            adapter.set_player_guid(player);
            adapter.set_world(position, Some(player)).unwrap();
            wow_state::reduce(
                &mut state,
                ProtocolObservation::EnteredWorld {
                    character_guid: player.0,
                    position: Some(position),
                },
            );
            assert_eq!(state.capabilities.class_id, None);
            let fields = [(0, u32::from(guid)), (2, 25), (24, 52), (32, 52)];
            health_fixture_observe(
                &mut adapter,
                &mut state,
                vec![health_fixture_create(guid, 4, true, &fields)],
            )
            .await;
            assert_eq!(state.capabilities.class_id, None);
            let class = health_fixture_values(guid, &[(23, 1 | (8 << 8))]);
            health_fixture_observe(&mut adapter, &mut state, vec![class.clone()]).await;
            assert_eq!(state.capabilities.class_id, Some(8));
            assert!(
                !object_fixture_observations(&mut adapter, vec![class])
                    .await
                    .iter()
                    .any(|o| matches!(o, ProtocolObservation::PlayerClass { .. }))
            );
        }
    }

    #[test]
    fn world_change_resets_observer_objects_and_old_map_entities() {
        let mut runtime = ObjectObservationRuntime::new().expect("object observer");
        let position = WorldPosition {
            map: 1,
            point: wow_domain::Vec3::new(10.0, 10.0, 10.0),
            orientation: 0.0,
        };
        runtime
            .set_world(position, Some(EntityId(7)))
            .expect("initial world");
        runtime.known.insert(
            EntityId(99),
            wow_state::entities::EntityState {
                id: EntityId(99),
                ..Default::default()
            },
        );
        runtime.known_inventory = Some(BTreeMap::from([(123, 2)]));

        runtime
            .set_world(WorldPosition { map: 2, ..position }, Some(EntityId(7)))
            .expect("new world");

        assert_eq!(runtime.map_id, 2);
        assert!(!runtime.known.contains_key(&EntityId(99)));
        assert!(runtime.known_inventory.is_none());
        assert!(runtime.last_player_position.is_some_and(|pos| pos.map == 2));
    }

    #[test]
    fn self_resurrection_option_requires_death_and_explicit_nonzero_server_field() {
        let offered = FieldValue::Integer(20707);
        let cleared = FieldValue::Integer(0);
        assert_eq!(
            observed_self_resurrection_field(true, Some(&offered)),
            Some(20707)
        );
        assert_eq!(
            observed_self_resurrection_field(false, Some(&offered)),
            None
        );
        assert_eq!(observed_self_resurrection_field(true, Some(&cleared)), None);
        assert_eq!(observed_self_resurrection_field(true, None), None);
    }

    #[test]
    fn field_u32_shares_checked_integer_conversion() {
        assert_eq!(field_u32(&FieldValue::Integer(12)), Some(12));
        assert_eq!(field_u32(&FieldValue::Integer(-1)), None);
        assert_eq!(field_u32(&FieldValue::Bytes(12)), None);
    }

    #[test]
    fn permanent_enchant_projection_uses_separate_owned_equipment_and_backpack_slots() {
        let owner = EntityId(1);
        let mut player = inventory_object(owner.0, ObjectTypeId::Player);
        let mut worn = EMPTY_EQUIPPED.to_vec();
        worn[0] = Some(10);
        worn[19] = Some(20); // bag container is not sale gear
        player
            .player_fields
            .insert(PlayerField::InvSlot, FieldValue::LongArray(worn));
        let mut backpack = EMPTY_BACKPACK.to_vec();
        for (index, guid) in [11, 12, 13, 14].into_iter().enumerate() {
            backpack[index] = Some(guid);
        }
        player
            .player_fields
            .insert(PlayerField::PackSlot, FieldValue::LongArray(backpack));
        let item = |guid, player, enchant: Option<FieldValue>| {
            let mut object = inventory_object(guid, ObjectTypeId::Item);
            object
                .item_fields
                .insert(ItemField::Owner, FieldValue::Long(player));
            if let Some(enchant) = enchant {
                object.item_fields.insert(ItemField::Enchantment, enchant);
            }
            object
        };
        let mut map = ObjectMap::default();
        map.insert(PackedGuid(10), item(10, owner.0, None));
        map.insert(PackedGuid(11), item(11, owner.0, None));
        map.insert(
            PackedGuid(12),
            item(
                12,
                owner.0,
                Some(FieldValue::CustomArray(vec![vec![Some(
                    FieldValue::Integer(41),
                )]])),
            ),
        );
        map.insert(PackedGuid(13), item(13, 2, None)); // wrong owner
        // Slot 14 has no object evidence. Unreferenced buyback and bag containers must not appear.
        map.insert(PackedGuid(15), item(15, owner.0, None));
        map.insert(PackedGuid(20), item(20, owner.0, None));
        assert_eq!(
            owned_item_permanent_enchants(&player, &map, owner),
            BTreeMap::from([(EntityId(10), 0), (EntityId(11), 0), (EntityId(12), 41)])
        );
    }

    #[test]
    fn permanent_enchant_reads_only_slot_zero_and_checks_field_shape() {
        assert_eq!(permanent_enchant_id(None), Some(0));
        let fields = FieldValue::CustomArray(vec![
            vec![Some(FieldValue::Integer(41)), Some(FieldValue::Integer(0))],
            vec![Some(FieldValue::Integer(803))],
        ]);
        assert_eq!(permanent_enchant_id(Some(&fields)), Some(41));
        let fields =
            FieldValue::CustomArray(vec![vec![None], vec![Some(FieldValue::Integer(803))]]);
        assert_eq!(permanent_enchant_id(Some(&fields)), Some(0));
        assert_eq!(permanent_enchant_id(Some(&FieldValue::Integer(41))), None);
    }

    #[test]
    fn temporary_enchant_parser_reads_the_temporary_slot_and_fails_closed() {
        let fields = FieldValue::CustomArray(vec![
            vec![
                Some(FieldValue::Integer(700)),
                Some(FieldValue::Integer(60)),
            ],
            vec![Some(FieldValue::Integer(0)), Some(FieldValue::Integer(0))],
        ]);
        assert_eq!(temporary_enchant_id_from_field(Some(&fields)), Some(0));

        let fields = FieldValue::CustomArray(vec![
            vec![Some(FieldValue::Integer(700))],
            vec![Some(FieldValue::Integer(803))],
        ]);
        assert_eq!(temporary_enchant_id_from_field(Some(&fields)), Some(803));
        assert_eq!(temporary_enchant_id_from_field(None), None);
        assert_eq!(
            temporary_enchant_id_from_field(Some(&FieldValue::None)),
            None
        );
    }

    #[test]
    fn omitted_item_durability_is_zero_not_an_unknown_equipment_summary() {
        assert_eq!(item_durability(&BTreeMap::new()), Some(None));
        let mut fields = BTreeMap::from([(ItemField::MaxDurability, FieldValue::Integer(20))]);
        assert_eq!(item_durability(&fields), Some(Some((0, 20))));
        fields.insert(ItemField::Durability, FieldValue::Integer(15));
        assert_eq!(item_durability(&fields), Some(Some((15, 20))));
        fields.insert(ItemField::Durability, FieldValue::Integer(-1));
        assert_eq!(item_durability(&fields), None);
    }

    #[test]
    fn equipment_durability_summary_ignores_items_without_durability() {
        let summary = equipment_condition_from_durabilities(&[(0, 100), (26, 100), (90, 0)]);
        assert!(summary.observed);
        assert_eq!(summary.lowest_durability_percent, Some(0));
        assert_eq!(summary.broken_items, 1);

        let no_durable_items = equipment_condition_from_durabilities(&[]);
        assert!(no_durable_items.observed);
        assert_eq!(no_durable_items.lowest_durability_percent, None);
        assert_eq!(no_durable_items.broken_items, 0);
    }

    #[test]
    fn parses_active_talent_group_from_single_and_dual_spec_packets() {
        let mut single = player_talents_packet(0, &[talent_group(&[(74, 1)], &[123, 456])]);
        single[1..5].copy_from_slice(&12u32.to_le_bytes());
        let (count, active, ranks, glyphs, points, groups) =
            parse_player_talents_info(&single).unwrap();
        assert_eq!((count, active, points), (Some(1), Some(0), Some(12)));
        assert_eq!(
            ranks,
            [TalentRank {
                talent_id: 74,
                rank: 1
            }]
        );
        assert_eq!(glyphs, Some(vec![123, 456]));
        assert_eq!(groups.unwrap().len(), 1);
        for active in [0, 1] {
            let dual = player_talents_packet(
                active,
                &[
                    talent_group(&[(74, 1)], &[33]),
                    talent_group(&[(27, 0)], &[7]),
                ],
            );
            let (count, selected, ranks, glyphs, points, groups) =
                parse_player_talents_info(&dual).unwrap();
            assert_eq!((count, selected, points), (Some(2), Some(active), Some(0)));
            let groups = groups.unwrap();
            assert_eq!(
                groups[0].talents,
                [TalentRank {
                    talent_id: 74,
                    rank: 1
                }]
            );
            assert_eq!(groups[0].glyph_properties, [33]);
            assert_eq!(
                groups[1].talents,
                [TalentRank {
                    talent_id: 27,
                    rank: 0
                }]
            );
            assert_eq!(groups[1].glyph_properties, [7]);
            assert_eq!(ranks, groups[usize::from(active)].talents);
            assert_eq!(
                glyphs.unwrap(),
                groups[usize::from(active)].glyph_properties
            );
        }
    }

    #[test]
    fn truncated_or_invalid_player_talents_are_reported_as_unknown() {
        assert_eq!(
            parse_player_talents_info(&[0]),
            Some((None, None, Vec::new(), None, None, None))
        );
        assert_eq!(
            parse_player_talents_info(&player_talents_packet(0, &[vec![1, 74, 0]])),
            Some((None, None, Vec::new(), None, None, None))
        );
        let mut invalid_active = player_talents_packet(2, &[talent_group(&[], &[])]);
        assert_eq!(
            parse_player_talents_info(&invalid_active),
            Some((None, None, Vec::new(), None, None, None))
        );
        invalid_active = player_talents_packet(0, &[talent_group(&[(0, 0)], &[])]);
        assert_eq!(
            parse_player_talents_info(&invalid_active),
            Some((None, None, Vec::new(), None, None, None))
        );
        assert_eq!(parse_player_talents_info(&[1, 0, 0, 0, 0]), None);
    }
}
