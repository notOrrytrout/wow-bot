use anyhow::Result;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use wow_domain::orientation::Radians;
use wow_domain::{
    CMSG_EMOTE_OPCODE, CMSG_STANDSTATECHANGE_OPCODE, CMSG_TEXT_EMOTE_OPCODE, DebugEmote,
    DebugPosture, EntityId, GameplayCommand, Vec3, WorldPosition,
};
use wow_srp::wrath_header::ServerEncrypterHalf;
use wow_tentacli_adapter::movement::{MovementWireFields, TransportWireFields};

use super::packet::{
    read_f32_cursor as read_f32, read_packed_guid, read_u16_cursor as read_u16,
    read_u32_cursor as read_u32,
};
use crate::framing::{ClientFrame, ServerFrame, upstream_edge::write_server_frame};

pub(super) const SMSG_FORCE_RUN_SPEED_CHANGE_OPCODE: u16 = 0x00E2;

pub(super) const SMSG_TIME_SYNC_REQ_OPCODE: u16 = 0x0390;
const CMSG_TIME_SYNC_RESP_OPCODE: u32 = 0x0391;
pub(super) const BOT_VISUAL_ECHO_WINDOW: Duration = Duration::from_millis(1250);
const ECHO_POSITION_DRIFT_YARDS: f32 = 2.0;
const ECHO_DRIFT_SPEED_YARDS_PER_SECOND: f32 = 7.0;
const MAX_ECHO_POSITION_DRIFT_YARDS: f32 = 9.0;
const MAX_ECHO_ORIENTATION_DRIFT_RADIANS: f32 = 0.35;

#[derive(Debug)]
pub(super) struct MovementClock {
    client_time_ms: u32,
    anchored_at: Instant,
    last_generated: Option<u32>,
}

const MAX_ABS_COORDINATE: f32 = 200_000.0;
const MAX_BOT_PACKET_DELTA_YARDS: f32 = 40.0;
const MAX_PLAYER_PACKET_DELTA_YARDS: f32 = 250.0;
const BOT_DELTA_ALLOWANCE_YARDS: f32 = 2.0;
const BOT_DELTA_ALLOWANCE_PER_MS: f32 = 0.01;
const MIN_VISUAL_MOVE_MS: u32 = 40;
// Cover the next movement tick plus scheduling jitter. Each update starts
// at the interpolated pose and ends at an already written position.
const MOVE_TICK_MS: u32 = 100;
const VISUAL_DURATION_MS: u32 = MOVE_TICK_MS + 10;

pub(super) fn validate_movement_position(
    from: Option<WorldPosition>,
    to: Vec3,
    elapsed_ms: u32,
    source: MovementSource,
) -> Result<(), &'static str> {
    if !to.is_finite()
        || [to.x, to.y, to.z]
            .into_iter()
            .any(|v| v.abs() > MAX_ABS_COORDINATE)
    {
        return Err("position is non-finite or outside world coordinate bounds");
    }
    let Some(from) = from else {
        return Ok(());
    };
    if !from.point.is_finite()
        || [from.point.x, from.point.y, from.point.z]
            .into_iter()
            .any(|v| v.abs() > MAX_ABS_COORDINATE)
    {
        return Err("canonical position is invalid");
    }
    let max_delta = match source {
        MovementSource::Bot => {
            if elapsed_ms == 0 {
                12.0
            } else {
                (BOT_DELTA_ALLOWANCE_YARDS + BOT_DELTA_ALLOWANCE_PER_MS * elapsed_ms as f32)
                    .min(MAX_BOT_PACKET_DELTA_YARDS)
            }
        }
        MovementSource::Player => MAX_PLAYER_PACKET_DELTA_YARDS,
    };
    if from.point.distance(to) > max_delta {
        return Err("movement exceeds the allowed packet displacement");
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum MovementSource {
    Bot,
    Player,
}

#[derive(Clone, Copy)]
struct VisualSegment {
    start: WorldPosition,
    destination: WorldPosition,
    started_at: u32,
    duration_ms: u32,
}

#[derive(Default)]
pub(super) struct ServerMotionProjection {
    next_spline_id: u32,
    last: Option<(EntityId, WorldPosition, u32)>,
    visual: Option<VisualSegment>,
    playing_until: Option<Instant>,
}

impl ServerMotionProjection {
    pub(super) fn reset_to(&mut self, mover: EntityId, position: WorldPosition, client_time: u32) {
        self.last = Some((mover, position, client_time));
        self.visual = None;
        self.playing_until = None;
    }

    // The bridge owns both ends of the latest-only mirror. A queued or
    // discarded frame must never count as a playing client spline.
    pub(super) fn visual_written(&mut self, now: Instant) {
        self.playing_until = self
            .visual
            .map(|segment| now + Duration::from_millis(u64::from(segment.duration_ms)));
    }

    pub(super) fn accept_player_pose(
        &mut self,
        mover: EntityId,
        position: WorldPosition,
        client_time: u32,
        opcode: u32,
        now: Instant,
    ) -> Option<ServerFrame> {
        let interrupt = is_explicit_player_movement_intent(opcode)
            && self
                .last
                .is_some_and(|(id, pose, _)| id == mover && pose.map == position.map)
            && self.playing_until.is_some_and(|end| now < end);
        self.reset_to(mover, position, client_time);
        if interrupt {
            self.stop(mover, position)
        } else {
            None
        }
    }

    /// End a conflicting client spline only for a stationary server observation.
    pub(super) fn reconcile_stationary(
        &mut self,
        mover: EntityId,
        position: WorldPosition,
        client_time: u32,
    ) -> Option<ServerFrame> {
        let conflict = self
            .last
            .is_some_and(|(id, previous, _)| id == mover && previous.map == position.map)
            && self.visual.is_some_and(|segment| {
                position.point.is_finite()
                    && segment.destination.point.distance(position.point) > 0.001
            });
        self.reset_to(mover, position, client_time);
        if conflict {
            self.stop(mover, position)
        } else {
            None
        }
    }

    pub(super) fn project(
        &mut self,
        mover: EntityId,
        position: WorldPosition,
        client_time: u32,
        moving: bool,
    ) -> Option<ServerFrame> {
        let (last_mover, previous, previous_time) = self.last?;
        if last_mover != mover || !position.point.is_finite() || !position.orientation.is_finite() {
            self.reset_to(mover, position, client_time);
            return None;
        }
        let elapsed = client_time.wrapping_sub(previous_time);
        let distance = previous.point.distance(position.point);
        let facing_delta = signed_angle_delta(previous.orientation, position.orientation);
        if !moving {
            self.last = Some((mover, position, client_time));
            self.visual = None;
            if distance <= 0.001 && facing_delta.abs() <= 0.01 {
                return None;
            }
            return Some(self.move_frame(previous, position, 1));
        }
        if elapsed < MIN_VISUAL_MOVE_MS {
            return None;
        }
        if distance <= 0.001 && facing_delta.abs() <= 0.01 {
            self.last = Some((mover, position, client_time));
            return None;
        }
        let start = self
            .visual
            .and_then(|segment| project_segment(segment, client_time))
            .unwrap_or(previous);
        self.last = Some((mover, position, client_time));
        self.visual = Some(VisualSegment {
            start,
            destination: position,
            started_at: client_time,
            duration_ms: VISUAL_DURATION_MS,
        });
        Some(self.move_frame(start, position, VISUAL_DURATION_MS))
    }

    fn move_frame(
        &mut self,
        start: WorldPosition,
        destination: WorldPosition,
        duration_ms: u32,
    ) -> ServerFrame {
        self.next_spline_id = self.next_spline_id.wrapping_add(1).max(1);
        let mut body = Vec::with_capacity(48);
        push_packed_guid(
            &mut body,
            self.last.map(|(mover, _, _)| mover).unwrap_or(EntityId(0)),
        );
        body.push(0);
        push_position(&mut body, start.point);
        body.extend_from_slice(&self.next_spline_id.to_le_bytes());
        if signed_angle_delta(start.orientation, destination.orientation).abs() > 0.01 {
            body.push(4);
            body.extend_from_slice(&destination.orientation.to_le_bytes());
        } else {
            body.push(0);
        }
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&duration_ms.to_le_bytes());
        body.extend_from_slice(&1_u32.to_le_bytes());
        push_position(&mut body, destination.point);
        ServerFrame {
            opcode: 0x00DD,
            body,
        }
    }

    pub(super) fn stop(&mut self, mover: EntityId, position: WorldPosition) -> Option<ServerFrame> {
        self.visual = None;
        self.last = Some((
            mover,
            position,
            self.last.map(|(_, _, time)| time).unwrap_or_default(),
        ));
        self.next_spline_id = self.next_spline_id.wrapping_add(1).max(1);
        let mut body = Vec::with_capacity(32);
        push_packed_guid(&mut body, mover);
        body.push(0);
        push_position(&mut body, position.point);
        body.extend_from_slice(&self.next_spline_id.to_le_bytes());
        body.push(1);
        Some(ServerFrame {
            opcode: 0x00DD,
            body,
        })
    }
}

fn project_segment(segment: VisualSegment, client_time: u32) -> Option<WorldPosition> {
    let elapsed = client_time.wrapping_sub(segment.started_at);
    if elapsed > i32::MAX as u32 {
        return Some(segment.destination);
    }
    let t = (elapsed as f32 / segment.duration_ms.max(1) as f32).clamp(0.0, 1.0);
    let start = segment.start;
    let end = segment.destination;
    let delta = signed_angle_delta(start.orientation, end.orientation);
    Some(WorldPosition {
        map: end.map,
        point: Vec3::new(
            start.point.x + (end.point.x - start.point.x) * t,
            start.point.y + (end.point.y - start.point.y) * t,
            start.point.z + (end.point.z - start.point.z) * t,
        ),
        orientation: (start.orientation + delta * t).rem_euclid(std::f32::consts::TAU),
    })
}

fn signed_angle_delta(from: f32, to: f32) -> f32 {
    (to - from + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI
}
fn push_position(body: &mut Vec<u8>, point: Vec3) {
    body.extend_from_slice(&point.x.to_le_bytes());
    body.extend_from_slice(&point.y.to_le_bytes());
    body.extend_from_slice(&point.z.to_le_bytes());
}

impl Default for MovementClock {
    fn default() -> Self {
        Self {
            client_time_ms: 1,
            anchored_at: Instant::now(),
            last_generated: None,
        }
    }
}

impl MovementClock {
    pub(super) fn current_timestamp(&self) -> u32 {
        let current = self
            .client_time_ms
            .wrapping_add(self.anchored_at.elapsed().as_millis() as u32);
        match self.last_generated {
            Some(last) if !timestamp_is_after(current, last) => last,
            _ => current,
        }
    }

    pub(super) fn observe(&mut self, client_time_ms: u32) {
        let now = self.current_timestamp();
        // The first real client sample may use a different clock origin;
        // after calibration only newer projected-time samples can reanchor.
        if self.last_generated.is_some() && !timestamp_is_after(client_time_ms, now) {
            return;
        }
        self.client_time_ms = client_time_ms;
        self.anchored_at = Instant::now();
        self.last_generated = Some(client_time_ms);
    }

    pub(super) fn next_timestamp(&mut self) -> u32 {
        let current = self.current_timestamp();
        let next = match self.last_generated {
            Some(last) if !timestamp_is_after(current, last) => last.wrapping_add(1),
            _ => current,
        };
        self.last_generated = Some(next);
        next
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct NearTeleportRequest {
    pub mover: EntityId,
    pub order: u32,
    pub flags: u32,
    pub point: Vec3,
    pub orientation: f32,
}

pub(super) fn parse_server_near_teleport(body: &[u8]) -> Option<NearTeleportRequest> {
    let mut cursor = 0;
    let mover = EntityId(read_packed_guid(body, &mut cursor)?);
    let order = read_u32(body, &mut cursor)?;
    let (flags, _, point, orientation, _) = decode_movement_info_payload(body, &mut cursor)?;
    (mover.0 != 0
        && cursor == body.len()
        && orientation.is_finite()
        && validate_movement_position(None, point, 0, MovementSource::Player).is_ok())
    .then_some(NearTeleportRequest {
        mover,
        order,
        flags,
        point,
        orientation,
    })
}

pub(super) fn encode_near_teleport_ack(
    mover: EntityId,
    client_flags: u32,
    client_time: u32,
) -> ClientFrame {
    let mut body = Vec::with_capacity(17);
    push_packed_guid(&mut body, mover);
    body.extend_from_slice(&client_flags.to_le_bytes());
    body.extend_from_slice(&client_time.to_le_bytes());
    ClientFrame {
        opcode: 0x00C7,
        body,
    }
}

fn timestamp_is_after(candidate: u32, previous: u32) -> bool {
    (candidate.wrapping_sub(previous) as i32) > 0
}

#[cfg(test)]
fn timestamp_is_after_or_equal(candidate: u32, previous: u32) -> bool {
    candidate == previous || timestamp_is_after(candidate, previous)
}

pub(super) fn movement_pose_is_finite(position: WorldPosition) -> bool {
    position.point.is_finite() && position.orientation.is_finite()
}

pub(super) fn parse_time_sync_response(body: &[u8]) -> Option<(u32, u32)> {
    if body.len() != 8 {
        return None;
    }
    let counter = u32::from_le_bytes(body.get(..4)?.try_into().ok()?);
    let client_time_ms = u32::from_le_bytes(body.get(4..8)?.try_into().ok()?);
    Some((counter, client_time_ms))
}

pub(super) fn parse_time_sync_request(body: &[u8]) -> Option<u32> {
    if body.len() != 4 {
        return None;
    }
    Some(u32::from_le_bytes(body.get(..4)?.try_into().ok()?))
}

pub(super) fn encode_time_sync_response(counter: u32, client_time_ms: u32) -> ClientFrame {
    let mut body = Vec::with_capacity(8);
    body.extend_from_slice(&counter.to_le_bytes());
    body.extend_from_slice(&client_time_ms.to_le_bytes());
    ClientFrame {
        opcode: CMSG_TIME_SYNC_RESP_OPCODE,
        body,
    }
}

pub(super) fn parse_cast_failed(body: &[u8]) -> Option<(u8, u32, u8)> {
    // AzerothCore Spell::WriteCastResultInfo: cast_count:u8, spell:u32, reason:u8.
    let cast_count = *body.first()?;
    let spell = u32::from_le_bytes(body.get(1..5)?.try_into().ok()?);
    let reason = *body.get(5)?;
    Some((cast_count, spell, reason))
}

/// One unresolved exact spell request per spell. Different spells can proceed,
/// but absence of a result does not permit duplicating the same request.
pub(super) struct PendingBotCast {
    pub ranked_buff: bool,
    pub cast_count: u8,
    pub target: Option<EntityId>,
    pub caster: Option<EntityId>,
    pub owner: Option<wow_domain::OwnershipGeneration>,
    pub sent_at: Instant,
}

pub(super) fn take_bot_cast_failure(
    body: &[u8],
    pending: &mut HashMap<u32, PendingBotCast>,
    current_owner: Option<wow_domain::OwnershipGeneration>,
) -> Option<(u8, u32, u8, Option<EntityId>)> {
    let (cast_count, spell, reason) = parse_cast_failed(body)?;
    if pending.get(&spell)?.cast_count != cast_count {
        return None;
    }
    let cast = pending.remove(&spell)?;
    // Retire the physical correlation on the actual result, but never
    // publish old semantic evidence under a different owner.
    (cast.owner == current_owner).then_some((cast_count, spell, reason, cast.target))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LootResponse {
    pub guid: u64,
    pub loot_type: u8,
    pub error: Option<u8>,
    pub gold: u32,
    pub slots: Vec<u8>,
    pub unavailable_slots: bool,
}

pub(super) fn parse_loot_response(body: &[u8]) -> Option<LootResponse> {
    // Wrath SMSG_LOOT_RESPONSE: guid:u64, loot_type:u8, gold:u32,
    // item_count:u8, followed by 22-byte item records beginning with slot:u8.
    let guid = u64::from_le_bytes(body.get(0..8)?.try_into().ok()?);
    let loot_type = *body.get(8)?;
    if loot_type == 0 {
        // Rejections use the short form: guid:u64, loot_type:u8, error:u8.
        if body.len() != 10 {
            return None;
        }
        return Some(LootResponse {
            guid,
            loot_type,
            error: Some(body[9]),
            gold: 0,
            slots: Vec::new(),
            unavailable_slots: false,
        });
    }
    // These are the configured realm's client-normalized stock open types.
    if !matches!(loot_type, 1 | 2 | 3 | 4 | 6 | 7 | 8) {
        return None;
    }
    let gold = u32::from_le_bytes(body.get(9..13)?.try_into().ok()?);
    let count = usize::from(*body.get(13)?);
    if count > 18 {
        return None;
    }
    if body.len() != 14 + count * 22 {
        return None;
    }
    let mut slots = Vec::with_capacity(count);
    let mut seen = [false; 18];
    let mut unavailable_slots = false;
    for record in body[14..].chunks_exact(22) {
        let slot = record[0];
        if std::mem::replace(seen.get_mut(usize::from(slot))?, true) {
            return None;
        }
        match record[21] {
            0 | 4 => slots.push(slot),
            1..=3 => unavailable_slots = true,
            _ => return None,
        }
    }
    Some(LootResponse {
        guid,
        loot_type,
        error: None,
        gold,
        slots,
        unavailable_slots,
    })
}

pub(super) async fn write_bot_notice<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    encrypter: &mut ServerEncrypterHalf,
    message: &str,
) -> Result<()> {
    const SMSG_MESSAGECHAT_OPCODE: u16 = 0x0096;
    let mut body = Vec::with_capacity(32 + message.len());
    body.push(0); // CHAT_MSG_SYSTEM
    body.extend_from_slice(&0_u32.to_le_bytes()); // LANG_UNIVERSAL
    body.extend_from_slice(&0_u64.to_le_bytes()); // sender GUID
    body.extend_from_slice(&0_u32.to_le_bytes());
    body.extend_from_slice(&0_u64.to_le_bytes()); // target GUID
    body.extend_from_slice(&(u32::try_from(message.len() + 1).unwrap_or(u32::MAX)).to_le_bytes());
    body.extend_from_slice(message.as_bytes());
    body.push(0);
    body.push(0);
    write_server_frame(
        writer,
        encrypter,
        &ServerFrame {
            opcode: SMSG_MESSAGECHAT_OPCODE,
            body,
        },
    )
    .await
}

const WOTLK_CMSG_CAST_SPELL: u32 = 0x012E;

// Observe only a complete nonzero spell request from the real client.
// This does not accept, reject, or modify the packet sent to the realm.
pub(super) fn is_player_cast_request(opcode: u32, body: &[u8]) -> bool {
    opcode == WOTLK_CMSG_CAST_SPELL && body.len() >= 10 && body[1..5].iter().any(|&byte| byte != 0)
}

/// A complete manual targeted action signals player control. The realm still
/// validates the action and target; this observation grants no gameplay authority.
pub(super) fn is_player_targeted_action_request(opcode: u32, body: &[u8]) -> bool {
    (matches!(opcode, 0x0141 | 0x015D | 0x00B1 | 0x0481)
        && body.len() == 8
        && wow_domain::binary::u64_le_at(body, 0).is_some_and(|guid| guid != 0))
        || is_player_item_or_quest_mutation(opcode, body)
}

/// Stock item casts with a supported complete target layout, and explicit
/// quest mutations. Classification is player intent, never server success.
/// Unknown item cast extensions are not interpreted as validated input.
pub(super) fn is_player_item_or_quest_mutation(opcode: u32, body: &[u8]) -> bool {
    use wow_domain::binary::{u32_le_at, u64_le_at};
    match opcode {
        0x00AB => complete_player_item_use(body).is_some(),
        0x0189 | 0x018A | 0x018C | 0x018E => {
            let length = if matches!(opcode, 0x0189 | 0x018E) {
                16
            } else {
                12
            };
            body.len() == length
                && u64_le_at(body, 0).is_some_and(|giver| giver != 0)
                && u32_le_at(body, 8).is_some_and(|quest| quest != 0)
                && (opcode != 0x018E || u32_le_at(body, 12).is_some_and(|reward| reward < 6))
        }
        _ => false,
    }
}

fn complete_player_item_use(body: &[u8]) -> Option<()> {
    use wow_domain::binary::{u32_le_at, u64_le_at};
    if u32_le_at(body, 3)? == 0
        || u64_le_at(body, 7)? == 0
        || u32_le_at(body, 15)? >= 6
        || *body.get(19)? != 0
    {
        return None;
    }
    // SpellCastTargets::Read: support complete no-target, object/item GUID,
    // finite source/destination location, and terminated string forms. Cast
    // flag extensions (trajectory/embedded movement) are not inferred.
    const OBJECT: u32 = 0x0001_8A02;
    const ITEM: u32 = 0x0000_1010;
    const SOURCE: u32 = 0x20;
    const DESTINATION: u32 = 0x40;
    const STRING: u32 = 0x2000;
    let mut cursor = 20;
    let targets = read_u32(body, &mut cursor)?;
    if targets & !(OBJECT | ITEM | SOURCE | DESTINATION | STRING) != 0 {
        return None;
    }
    for mask in [OBJECT, ITEM] {
        if targets & mask != 0 && read_packed_guid(body, &mut cursor)? == 0 {
            return None;
        }
    }
    for mask in [SOURCE, DESTINATION] {
        if targets & mask != 0 {
            read_packed_guid(body, &mut cursor)?;
            for _ in 0..3 {
                if !read_f32(body, &mut cursor)?.is_finite() {
                    return None;
                }
            }
        }
    }
    if targets & STRING != 0 {
        cursor += body.get(cursor..)?.iter().position(|byte| *byte == 0)? + 1;
    }
    (cursor == body.len()).then_some(())
}

const WOTLK_CMSG_LEARN_TALENT: u32 = 0x0251;
const WOTLK_CMSG_LEARN_PREVIEW_TALENTS: u32 = 0x04C1;

fn complete_talent_request(pair: &[u8]) -> bool {
    wow_domain::binary::u32_le_at(pair, 0).is_some_and(|talent| talent != 0)
        && wow_domain::binary::u32_le_at(pair, 4).is_some_and(|rank| rank < 5)
}

/// Manual spending is real player input, not authority to learn a talent.
/// The original client packet is still forwarded to the stock server.
pub(super) fn is_player_talent_request(opcode: u32, body: &[u8]) -> bool {
    match opcode {
        WOTLK_CMSG_LEARN_TALENT => body.len() == 8 && complete_talent_request(body),
        WOTLK_CMSG_LEARN_PREVIEW_TALENTS => {
            wow_domain::binary::u32_le_at(body, 0).is_some_and(|count| {
                (1..=150).contains(&count)
                    && body.len() == 4 + count as usize * 8
                    && body[4..].chunks_exact(8).all(complete_talent_request)
            })
        }
        _ => false,
    }
}

type EncodedGameplay = (ClientFrame, Option<(WorldPosition, bool, u32, u32)>);

pub(super) fn encode_gameplay_command(
    command: GameplayCommand,
    player_guid: Option<EntityId>,
    current: Option<WorldPosition>,
    base_movement_flags: u32,
    movement_clock: &mut MovementClock,
) -> std::result::Result<Option<EncodedGameplay>, String> {
    const CMSG_USE_ITEM: u32 = 0x00AB;
    const CMSG_GAMEOBJ_USE: u32 = 0x00B1;
    const MSG_MOVE_STOP: u32 = 0x00B7;
    const MSG_MOVE_START_FORWARD: u32 = 0x00B5;
    const MSG_MOVE_SET_FACING: u32 = 0x00DA;
    const MSG_MOVE_HEARTBEAT: u32 = 0x00EE;
    const CMSG_ATTACKSWING: u32 = 0x0141;
    const CMSG_AUTOEQUIP_ITEM_SLOT: u32 = 0x010F;
    const CMSG_PET_ACTION: u32 = 0x0175;
    const CMSG_PET_SPELL_AUTOCAST: u32 = 0x02F3;
    const CMSG_LOOT: u32 = 0x015D;
    const CMSG_QUESTGIVER_HELLO: u32 = 0x0184;
    const CMSG_QUESTGIVER_ACCEPT_QUEST: u32 = 0x0189;
    const CMSG_QUESTGIVER_COMPLETE_QUEST: u32 = 0x018A;
    const CMSG_QUESTGIVER_REQUEST_REWARD: u32 = 0x018C;
    const CMSG_QUESTGIVER_CHOOSE_REWARD: u32 = 0x018E;
    const CMSG_QUESTGIVER_STATUS_MULTIPLE_QUERY: u32 = 0x0417;
    const CMSG_QUEST_QUERY: u32 = 0x005C;
    const CMSG_ITEM_QUERY_SINGLE: u32 = 0x0056;
    const CMSG_LIST_INVENTORY: u32 = 0x019E;
    const CMSG_BUY_ITEM: u32 = 0x01A2;
    const CMSG_SELL_ITEM: u32 = 0x01A0;
    const CMSG_REPAIR_ITEM: u32 = 0x02A8;
    const CMSG_TRAINER_LIST: u32 = 0x01B0;
    const CMSG_TRAINER_BUY_SPELL: u32 = 0x01B2;
    const CMSG_GET_MAIL_LIST: u32 = 0x023A;
    const CMSG_MAIL_TAKE_MONEY: u32 = 0x0245;
    const CMSG_MAIL_TAKE_ITEM: u32 = 0x0246;
    const CMSG_SET_AMMO: u32 = 0x0268;
    const CMSG_BINDER_ACTIVATE: u32 = 0x01B5;
    const CMSG_BANKER_ACTIVATE: u32 = 0x01B7;
    const CMSG_AUTOSTORE_BANK_ITEM: u32 = 0x0282;
    const CMSG_AUTOBANK_ITEM: u32 = 0x0283;
    const CMSG_BATTLEFIELD_STATUS: u32 = 0x02D3;
    const CMSG_BATTLEFIELD_PORT: u32 = 0x02D5;
    const CMSG_BATTLEMASTER_JOIN: u32 = 0x02EE;
    const CMSG_LEAVE_BATTLEFIELD: u32 = 0x02E1;
    match command {
        GameplayCommand::Raw {
            opcode: WOTLK_CMSG_LEARN_TALENT,
            ..
        } => Err("talent learning requires a typed gameplay command".into()),
        GameplayCommand::Raw {
            opcode: CMSG_EMOTE_OPCODE | CMSG_TEXT_EMOTE_OPCODE,
            ..
        } => Err("emotes require a typed gameplay command".into()),
        GameplayCommand::Raw {
            opcode: CMSG_STANDSTATECHANGE_OPCODE,
            ..
        } => Err("posture changes require a typed gameplay command".into()),
        GameplayCommand::Raw { opcode, body } => Ok(Some((ClientFrame { opcode, body }, None))),
        GameplayCommand::Posture { posture } => {
            if player_guid.is_none_or(|guid| guid == EntityId(0)) {
                return Err("posture change requires a selected player".into());
            }
            // Stock HandleStandStateChangeOpcode accepts the UnitStandStateType value.
            // The server applies the posture; this command does not project local state.
            let state: u32 = match posture {
                DebugPosture::Stand => 0,
                DebugPosture::Sit => 1,
            };
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_STANDSTATECHANGE_OPCODE,
                    body: state.to_le_bytes().to_vec(),
                },
                None,
            )))
        }
        GameplayCommand::Emote { emote } => {
            if player_guid.is_none_or(|guid| guid == EntityId(0)) {
                return Err("emote requires a selected player".into());
            }
            // Creature-independent stock text emotes (SharedDefines.h and EmotesText.dbc).
            // The server handles ordinary animation, chat throttling, and eligibility.
            let text_emote: u32 = match emote {
                DebugEmote::Wave => 101,
                DebugEmote::Bow => 17,
                DebugEmote::Cheer => 21,
                DebugEmote::Clap => 24,
                DebugEmote::Laugh => 60,
                DebugEmote::Salute => 78,
                DebugEmote::Dance => 34,
                DebugEmote::Shrug => 83,
            };
            let mut body = Vec::with_capacity(16);
            body.extend_from_slice(&text_emote.to_le_bytes());
            body.extend_from_slice(&0_u32.to_le_bytes()); // emote number
            body.extend_from_slice(&0_u64.to_le_bytes()); // no target
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_TEXT_EMOTE_OPCODE,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::BattlegroundJoinRandom => {
            let mut body = Vec::with_capacity(17);
            body.extend_from_slice(&0_u64.to_le_bytes()); // battlemaster GUID
            body.extend_from_slice(&32_u32.to_le_bytes()); // Random Battleground
            body.extend_from_slice(&0_u32.to_le_bytes()); // first available instance
            body.push(0); // solo queue
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_BATTLEMASTER_JOIN,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::BattlegroundStatus => Ok(Some((
            ClientFrame {
                opcode: CMSG_BATTLEFIELD_STATUS,
                body: Vec::new(),
            },
            None,
        ))),
        GameplayCommand::BattlegroundPort {
            battleground_type_id,
            enter,
        } => {
            let mut body = Vec::with_capacity(9);
            body.extend_from_slice(&[0, 0]); // arena type and client unknown byte
            body.extend_from_slice(&battleground_type_id.to_le_bytes());
            body.extend_from_slice(&0x1f90_u16.to_le_bytes());
            body.push(u8::from(enter));
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_BATTLEFIELD_PORT,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::BattlegroundLeave {
            battleground_type_id,
        } => {
            let mut body = Vec::with_capacity(8);
            body.extend_from_slice(&[0, 0]); // client unknown bytes
            body.extend_from_slice(&battleground_type_id.to_le_bytes());
            body.extend_from_slice(&0_u16.to_le_bytes()); // client unknown field
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_LEAVE_BATTLEFIELD,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::QueryQuestGivers => Ok(Some((
            ClientFrame {
                opcode: CMSG_QUESTGIVER_STATUS_MULTIPLE_QUERY,
                body: Vec::new(),
            },
            None,
        ))),
        GameplayCommand::QueryQuest { quest } => Ok(Some((
            ClientFrame {
                opcode: CMSG_QUEST_QUERY,
                body: quest.to_le_bytes().to_vec(),
            },
            None,
        ))),
        GameplayCommand::QueryItem { item } => {
            let mut body = item.to_le_bytes().to_vec();
            body.extend_from_slice(&0u64.to_le_bytes());
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_ITEM_QUERY_SINGLE,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::VendorList { vendor } => Ok(Some((
            ClientFrame {
                opcode: CMSG_LIST_INVENTORY,
                body: raw_guid_body(vendor),
            },
            None,
        ))),
        GameplayCommand::TrainerList { trainer } => Ok(Some((
            ClientFrame {
                opcode: CMSG_TRAINER_LIST,
                body: raw_guid_body(trainer),
            },
            None,
        ))),
        GameplayCommand::LearnTalent {
            character,
            talent,
            rank,
            ..
        } => {
            if player_guid != Some(character) || character.0 == 0 || talent == 0 || rank >= 5 {
                return Err("invalid talent learning character or rank".into());
            }
            let mut body = talent.to_le_bytes().to_vec();
            body.extend_from_slice(&u32::from(rank).to_le_bytes());
            Ok(Some((
                ClientFrame {
                    opcode: WOTLK_CMSG_LEARN_TALENT,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::TrainerBuy { trainer, spell } => {
            let mut body = raw_guid_body(trainer);
            body.extend_from_slice(&spell.to_le_bytes());
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_TRAINER_BUY_SPELL,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::VendorBuy {
            vendor,
            item,
            slot,
            count,
        } => {
            let mut body = raw_guid_body(vendor);
            body.extend_from_slice(&item.to_le_bytes());
            body.extend_from_slice(&slot.to_le_bytes());
            body.extend_from_slice(&count.to_le_bytes());
            body.push(0); // inventory bag
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_BUY_ITEM,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::SetAmmo { item } => Ok(Some((
            ClientFrame {
                opcode: CMSG_SET_AMMO,
                body: item.to_le_bytes().to_vec(),
            },
            None,
        ))),
        GameplayCommand::VendorSell {
            vendor,
            item_guid,
            count,
            ..
        } => {
            let mut body = raw_guid_body(vendor);
            body.extend_from_slice(&item_guid.0.to_le_bytes());
            body.extend_from_slice(&count.to_le_bytes());
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_SELL_ITEM,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::RepairEquipment { vendor } => {
            let mut body = raw_guid_body(vendor);
            body.extend_from_slice(&0_u64.to_le_bytes());
            body.push(0);
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_REPAIR_ITEM,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::BindInn { innkeeper } => Ok(Some((
            ClientFrame {
                opcode: CMSG_BINDER_ACTIVATE,
                body: raw_guid_body(innkeeper),
            },
            None,
        ))),
        GameplayCommand::BankActivate { banker } => Ok(Some((
            ClientFrame {
                opcode: CMSG_BANKER_ACTIVATE,
                body: banker.0.to_le_bytes().to_vec(),
            },
            None,
        ))),
        GameplayCommand::BankWithdraw { bank_slot, .. } if (39..=66).contains(&bank_slot) => {
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_AUTOSTORE_BANK_ITEM,
                    body: vec![0xff, bank_slot],
                },
                None,
            )))
        }
        GameplayCommand::BankDeposit { backpack_slot, .. } => Ok(Some((
            ClientFrame {
                opcode: CMSG_AUTOBANK_ITEM,
                body: vec![0xff, backpack_slot], // backpack bag sentinel, then absolute slot
            },
            None,
        ))),
        GameplayCommand::TaxiMenu { flightmaster } => Ok(Some((
            ClientFrame {
                opcode: 0x01ac,
                body: raw_guid_body(flightmaster),
            },
            None,
        ))),
        GameplayCommand::TaxiActivate {
            flightmaster,
            source,
            destination,
            ..
        } => {
            let mut body = raw_guid_body(flightmaster);
            body.extend_from_slice(&source.to_le_bytes());
            body.extend_from_slice(&destination.to_le_bytes());
            Ok(Some((
                ClientFrame {
                    opcode: 0x01ad,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::MailboxList { mailbox } => Ok(Some((
            ClientFrame {
                opcode: CMSG_GET_MAIL_LIST,
                body: mailbox.0.to_le_bytes().to_vec(),
            },
            None,
        ))),
        GameplayCommand::MailTake {
            mailbox,
            mail_id,
            target,
            ..
        } => {
            let mut body = Vec::with_capacity(16);
            body.extend_from_slice(&mailbox.0.to_le_bytes());
            body.extend_from_slice(&mail_id.to_le_bytes());
            let opcode = match target {
                wow_domain::MailTakeTarget::Money => CMSG_MAIL_TAKE_MONEY,
                wow_domain::MailTakeTarget::Attachment { low_guid } => {
                    body.extend_from_slice(&low_guid.to_le_bytes());
                    CMSG_MAIL_TAKE_ITEM
                }
            };
            Ok(Some((ClientFrame { opcode, body }, None)))
        }
        GameplayCommand::Interact(entity) => Ok(Some((
            ClientFrame {
                opcode: CMSG_QUESTGIVER_HELLO,
                body: raw_guid_body(entity),
            },
            None,
        ))),
        GameplayCommand::ExploreFrostmaneHold { player } => {
            if player_guid != Some(player)
                || !current.is_some_and(wow_domain::is_inside_frostmane_hold_trigger)
            {
                return Err("Frostmane Hold interaction requires the current player inside its verified trigger".to_owned());
            }
            Ok(Some((
                ClientFrame {
                    opcode: 0x00B4,
                    body: wow_domain::FROSTMANE_HOLD_TRIGGER_ID.to_le_bytes().to_vec(),
                },
                None,
            )))
        }
        GameplayCommand::CraftRecipe { recipe } => {
            if player_guid.is_none_or(|guid| guid.0 == 0)
                || wow_policy::gathering::crafting::craft_recipe(recipe).is_none()
            {
                return Err(
                    "craft requires the current player and a verified production recipe".into(),
                );
            }
            Ok(Some((
                ClientFrame {
                    opcode: WOTLK_CMSG_CAST_SPELL,
                    body: encode_cast_spell(recipe, None, 0),
                },
                None,
            )))
        }
        GameplayCommand::Fish => {
            let player = player_guid
                .filter(|guid| guid.0 != 0)
                .ok_or("Fishing requires the current player GUID")?;
            Ok(Some((
                ClientFrame {
                    opcode: WOTLK_CMSG_CAST_SPELL,
                    body: encode_cast_spell(
                        wow_domain::fishing::SPELL_ID,
                        Some(player),
                        0x0000_0002,
                    ),
                },
                None,
            )))
        }
        GameplayCommand::UseGameObject(entity) | GameplayCommand::UseFishingBobber(entity) => {
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_GAMEOBJ_USE,
                    body: raw_guid_body(entity),
                },
                None,
            )))
        }
        GameplayCommand::SkinCorpse { spell, target } => {
            if target.0 == 0 || !wow_domain::gathering::SKINNING_SPELLS.contains(&spell) {
                return Err("skinning requires observed corpse and a stock Skinning spell".into());
            }
            Ok(Some((
                ClientFrame {
                    opcode: WOTLK_CMSG_CAST_SPELL,
                    body: encode_cast_spell(spell, Some(target), 0x0000_0002),
                },
                None,
            )))
        }
        GameplayCommand::GatherResource { spell, target }
            if target.0 == 0 || !wow_domain::gathering::is_resource_spell(spell) =>
        {
            Err(
                "resource gathering requires an observed target and a stock profession spell"
                    .into(),
            )
        }
        GameplayCommand::GatherResource { spell, target }
        | GameplayCommand::CastGameObject { spell, target, .. } => Ok(Some((
            ClientFrame {
                opcode: WOTLK_CMSG_CAST_SPELL,
                body: encode_cast_spell(spell, Some(target), 0x0000_0800),
            },
            None,
        ))),
        GameplayCommand::ProcessProfessionItem {
            operation,
            selection,
        } => {
            if !selection.valid_for(operation) {
                return Err("profession processing requires a valid exact item selection".into());
            }
            Ok(Some((
                stock_item_cast_frame(operation.spell(), selection.item_guid),
                None,
            )))
        }
        GameplayCommand::EnchantEquipment {
            spell, item_guid, ..
        } if item_guid.0 != 0 && spell != 0 => {
            Ok(Some((stock_item_cast_frame(spell, item_guid), None)))
        }
        GameplayCommand::CastOnItem { spell, item_guid } => {
            Ok(Some((stock_item_cast_frame(spell, item_guid), None)))
        }
        GameplayCommand::UseItemInstance {
            item: _,
            item_guid,
            backpack_slot,
            spell,
            target,
            cast_count,
        } => {
            let mut body = Vec::with_capacity(32);
            body.push(0xff); // INVENTORY_SLOT_BAG_0
            body.push(backpack_slot);
            body.push(cast_count);
            body.extend_from_slice(&spell.to_le_bytes());
            append_raw_guid(&mut body, item_guid);
            body.extend_from_slice(&0_u32.to_le_bytes()); // glyph index
            body.push(0); // cast flags
            match target {
                Some(target) => {
                    body.extend_from_slice(&0x0000_0002_u32.to_le_bytes());
                    push_packed_guid(&mut body, target);
                }
                None => body.extend_from_slice(&0_u32.to_le_bytes()),
            }
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_USE_ITEM,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::UseItemOnItem {
            item: _,
            item_guid,
            backpack_slot,
            spell,
            target_item_guid,
        } => {
            let mut body = Vec::with_capacity(32);
            body.extend_from_slice(&[0xff, backpack_slot, 0]);
            body.extend_from_slice(&spell.to_le_bytes());
            append_raw_guid(&mut body, item_guid);
            body.extend_from_slice(&0_u32.to_le_bytes()); // glyph index
            body.push(0); // cast flags
            body.extend_from_slice(&0x0000_0010_u32.to_le_bytes()); // TARGET_FLAG_ITEM
            push_packed_guid(&mut body, target_item_guid);
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_USE_ITEM,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::Attack(entity) => Ok(Some((
            ClientFrame {
                opcode: CMSG_ATTACKSWING,
                body: raw_guid_body(entity),
            },
            None,
        ))),
        GameplayCommand::CancelMount => Ok(Some((
            ClientFrame {
                opcode: 0x0375,
                body: Vec::new(),
            },
            None,
        ))),
        GameplayCommand::CancelAura { spell } => Ok(Some((
            ClientFrame {
                opcode: 0x0136,
                body: spell.to_le_bytes().to_vec(),
            },
            None,
        ))),
        GameplayCommand::Loot(entity) => Ok(Some((
            ClientFrame {
                opcode: CMSG_LOOT,
                body: raw_guid_body(entity),
            },
            None,
        ))),
        GameplayCommand::LootRollVote {
            item,
            item_slot,
            choice,
        } => {
            let mut body = Vec::with_capacity(13);
            body.extend_from_slice(&item.0.to_le_bytes());
            body.extend_from_slice(&item_slot.to_le_bytes());
            body.push(choice.wire_value());
            Ok(Some((
                ClientFrame {
                    opcode: 0x02A0,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::AcceptQuest { quest, giver } => Ok(Some((
            ClientFrame {
                opcode: CMSG_QUESTGIVER_ACCEPT_QUEST,
                body: encode_questgiver_request(giver, quest, Some(0)),
            },
            None,
        ))),
        GameplayCommand::TurnInQuest { quest, giver } => Ok(Some((
            ClientFrame {
                opcode: CMSG_QUESTGIVER_COMPLETE_QUEST,
                body: encode_questgiver_request(giver, quest, None),
            },
            None,
        ))),
        GameplayCommand::RequestQuestReward { quest, giver } => Ok(Some((
            ClientFrame {
                opcode: CMSG_QUESTGIVER_REQUEST_REWARD,
                body: encode_questgiver_request(giver, quest, None),
            },
            None,
        ))),
        GameplayCommand::ChooseQuestReward {
            quest,
            giver,
            reward,
        } => Ok(Some((
            ClientFrame {
                opcode: CMSG_QUESTGIVER_CHOOSE_REWARD,
                body: encode_questgiver_request(giver, quest, Some(reward)),
            },
            None,
        ))),
        GameplayCommand::MaintainBuff { spell, target } => Ok(Some((
            ClientFrame {
                opcode: 0x012E,
                body: encode_cast_spell(spell, Some(target), 0x0000_0002),
            },
            None,
        ))),
        GameplayCommand::SummonPet { spell, .. } => Ok(Some((
            ClientFrame {
                opcode: 0x012E,
                body: encode_cast_spell(spell, None, 0x0000_0002),
            },
            None,
        ))),
        GameplayCommand::EquipItem {
            item_guid,
            destination_slot,
        } => {
            let mut body = item_guid.0.to_le_bytes().to_vec();
            body.push(destination_slot);
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_AUTOEQUIP_ITEM_SLOT,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::PetSetReaction { pet, reaction } => {
            let body = encode_pet_action(pet, u32::from(reaction), 0x06, EntityId(0));
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_PET_ACTION,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::PetFollow { pet } => {
            let body = encode_pet_action(pet, 1, 0x07, EntityId(0));
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_PET_ACTION,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::PetAttack { pet, target } => {
            let body = encode_pet_action(pet, 2, 0x07, target);
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_PET_ACTION,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::PetSetAutocast {
            pet,
            spell,
            enabled,
        } => {
            let mut body = pet.0.to_le_bytes().to_vec();
            body.extend_from_slice(&spell.to_le_bytes());
            body.push(u8::from(enabled));
            Ok(Some((
                ClientFrame {
                    opcode: CMSG_PET_SPELL_AUTOCAST,
                    body,
                },
                None,
            )))
        }
        GameplayCommand::Cast { spell, target }
        | GameplayCommand::VehicleCast { spell, target } => Ok(Some((
            ClientFrame {
                opcode: 0x012E,
                body: encode_cast_spell(spell, target, 0x0000_0002),
            },
            None,
        ))),
        GameplayCommand::FaceDirection { orientation } => {
            let guid = player_guid
                .ok_or_else(|| "facing requested before player GUID is authoritative".to_owned())?;
            let mut position = current
                .ok_or_else(|| "facing requested before canonical position is known".to_owned())?;
            if !movement_pose_is_finite(position) {
                return Err("facing requested from an invalid canonical position".into());
            }
            if !orientation.is_finite() {
                return Err("facing orientation is invalid".into());
            }
            position.orientation = Radians::normalized(orientation)
                .expect("finite facing orientation was checked above")
                .0;
            let movement_time = movement_clock.next_timestamp();
            let flags = stationary_command_flags(base_movement_flags);
            let body = encode_simple_movement(
                guid,
                flags,
                movement_time,
                position.point,
                position.orientation,
            )?;
            Ok(Some((
                ClientFrame {
                    opcode: MSG_MOVE_SET_FACING,
                    body,
                },
                Some((position, has_movement_flags(flags), flags, movement_time)),
            )))
        }
        GameplayCommand::ReleaseSpirit => Ok(Some((
            ClientFrame {
                opcode: 0x015A,
                body: vec![0],
            },
            None,
        ))),
        GameplayCommand::SelfResurrect {
            player,
            observed_spell,
        } => {
            if player_guid != Some(player) || observed_spell == 0 {
                return Err("self-resurrection is not tied to the current player's offer".into());
            }
            // The stock handler uses the server's selected spell. No target
            // or spell is serialized, and the server still decides the result.
            Ok(Some((
                ClientFrame {
                    opcode: 0x02B3,
                    body: Vec::new(),
                },
                None,
            )))
        }
        GameplayCommand::QueryCorpse => Ok(Some((
            ClientFrame {
                opcode: 0x0216,
                body: Vec::new(),
            },
            None,
        ))),
        GameplayCommand::ReclaimCorpse { player } => Ok(Some((
            ClientFrame {
                opcode: 0x01D2,
                body: raw_guid_body(player),
            },
            None,
        ))),
        GameplayCommand::MoveTo(destination) => {
            let guid = player_guid.ok_or_else(|| {
                "movement requested before player GUID is authoritative".to_owned()
            })?;
            let mut position = current.ok_or_else(|| {
                "movement requested before canonical position is known".to_owned()
            })?;
            if !movement_pose_is_finite(position) {
                return Err("movement requested from an invalid canonical position".into());
            }
            if !destination.is_finite() {
                return Err("movement destination is invalid".into());
            }
            let dx = destination.x - position.point.x;
            let dy = destination.y - position.point.y;
            if dx != 0.0 || dy != 0.0 {
                position.orientation = dy.atan2(dx);
            }
            position.point = destination;
            let movement_time = movement_clock.next_timestamp();
            // Preserve server-authoritative capabilities such as flying/disable-gravity,
            // while setting forward movement for this step.
            let flags = stationary_command_flags(base_movement_flags) | 1;
            let body = encode_simple_movement(
                guid,
                flags,
                movement_time,
                position.point,
                position.orientation,
            )?;
            Ok(Some((
                ClientFrame {
                    opcode: if base_movement_flags & 0x0000_0001 == 0 {
                        MSG_MOVE_START_FORWARD
                    } else {
                        MSG_MOVE_HEARTBEAT
                    },
                    body,
                },
                Some((position, true, flags, movement_time)),
            )))
        }
        GameplayCommand::StopMovement => {
            let guid = player_guid.ok_or_else(|| {
                "stop movement requested before player GUID is authoritative".to_owned()
            })?;
            let position = current.ok_or_else(|| {
                "stop movement requested before canonical position is known".to_owned()
            })?;
            if !movement_pose_is_finite(position) {
                return Err("stop movement requested from an invalid canonical position".into());
            }
            let movement_time = movement_clock.next_timestamp();
            let flags = stationary_command_flags(base_movement_flags);
            let body = encode_simple_movement(
                guid,
                flags,
                movement_time,
                position.point,
                position.orientation,
            )?;
            Ok(Some((
                ClientFrame {
                    opcode: MSG_MOVE_STOP,
                    body,
                },
                Some((position, has_movement_flags(flags), flags, movement_time)),
            )))
        }
        other => Err(format!("{other:?}")),
    }
}

fn stock_item_cast_frame(spell: u32, item_guid: EntityId) -> ClientFrame {
    ClientFrame {
        opcode: WOTLK_CMSG_CAST_SPELL,
        body: encode_cast_spell(spell, Some(item_guid), 0x0000_0010),
    }
}

#[cfg(test)]
#[test]
fn player_cast_activity_requires_a_real_spell_request() {
    let spell = encode_cast_spell(78, None, 0);
    assert!(is_player_cast_request(WOTLK_CMSG_CAST_SPELL, &spell));
    assert!(!is_player_cast_request(WOTLK_CMSG_CAST_SPELL, &spell[..9]));
    assert!(!is_player_cast_request(
        WOTLK_CMSG_CAST_SPELL,
        &encode_cast_spell(0, None, 0)
    ));
    assert!(!is_player_cast_request(0, &spell));
}

#[cfg(test)]
#[test]
fn player_targeted_activity_requires_complete_nonzero_target() {
    let target = 7_u64.to_le_bytes();
    for opcode in [0x0141, 0x015D, 0x00B1, 0x0481] {
        assert!(is_player_targeted_action_request(opcode, &target));
        assert!(!is_player_targeted_action_request(opcode, &target[..7]));
        assert!(!is_player_targeted_action_request(opcode, &[0; 8]));
    }
    assert!(!is_player_targeted_action_request(0, &target));
}

#[cfg(test)]
fn encoded_manual_action(command: GameplayCommand) -> ClientFrame {
    encode_gameplay_command(
        command,
        Some(EntityId(1)),
        None,
        0,
        &mut MovementClock::default(),
    )
    .unwrap()
    .unwrap()
    .0
}

#[cfg(test)]
#[test]
fn player_item_use_activity_requires_complete_current_request() {
    for command in [
        GameplayCommand::UseItemInstance {
            item: 6948,
            item_guid: EntityId(0x4000_0000_0000_0009),
            backpack_slot: 3,
            spell: 8690,
            target: None,
            cast_count: 0,
        },
        GameplayCommand::UseItemInstance {
            item: 16114,
            item_guid: EntityId(9),
            backpack_slot: 3,
            spell: 19938,
            target: Some(EntityId(4)),
            cast_count: 0,
        },
        GameplayCommand::UseItemOnItem {
            item: 1,
            item_guid: EntityId(9),
            backpack_slot: 3,
            spell: 19938,
            target_item_guid: EntityId(8),
        },
    ] {
        let frame = encoded_manual_action(command);
        assert_eq!(frame.opcode, 0x00AB);
        for len in 0..frame.body.len() {
            assert!(!is_player_targeted_action_request(
                frame.opcode,
                &frame.body[..len]
            ));
        }
        let mut extra = frame.body.clone();
        extra.push(0);
        assert!(!is_player_targeted_action_request(frame.opcode, &extra));
        let mut no_item = frame.body.clone();
        no_item[7..15].fill(0);
        assert!(!is_player_targeted_action_request(frame.opcode, &no_item));
        let mut no_spell = frame.body.clone();
        no_spell[3..7].fill(0);
        assert!(!is_player_targeted_action_request(frame.opcode, &no_spell));
        assert!(is_player_targeted_action_request(frame.opcode, &frame.body));
    }
}

#[cfg(test)]
#[test]
fn player_quest_mutation_activity_requires_complete_current_request() {
    for command in [
        GameplayCommand::AcceptQuest {
            quest: 42,
            giver: EntityId(77),
        },
        GameplayCommand::TurnInQuest {
            quest: 42,
            giver: EntityId(77),
        },
        GameplayCommand::RequestQuestReward {
            quest: 42,
            giver: EntityId(77),
        },
        GameplayCommand::ChooseQuestReward {
            quest: 42,
            giver: EntityId(77),
            reward: 5,
        },
    ] {
        let frame = encoded_manual_action(command);
        assert!(matches!(frame.opcode, 0x0189 | 0x018A | 0x018C | 0x018E));
        for len in 0..frame.body.len() {
            assert!(!is_player_targeted_action_request(
                frame.opcode,
                &frame.body[..len]
            ));
        }
        let mut extra = frame.body.clone();
        extra.push(0);
        assert!(!is_player_targeted_action_request(frame.opcode, &extra));
        let mut no_giver = frame.body.clone();
        no_giver[..8].fill(0);
        assert!(!is_player_targeted_action_request(frame.opcode, &no_giver));
        let mut no_quest = frame.body.clone();
        no_quest[8..12].fill(0);
        assert!(!is_player_targeted_action_request(frame.opcode, &no_quest));
        if frame.opcode == 0x018E {
            let mut wrong_reward = frame.body.clone();
            wrong_reward[12..16].copy_from_slice(&6_u32.to_le_bytes());
            assert!(!is_player_targeted_action_request(
                frame.opcode,
                &wrong_reward
            ));
        }
        assert!(is_player_targeted_action_request(frame.opcode, &frame.body));
    }
}

#[cfg(test)]
#[test]
fn player_read_only_quest_and_passive_activity_do_not_signal_takeover() {
    for command in [
        GameplayCommand::Interact(EntityId(77)),
        GameplayCommand::QueryQuestGivers,
    ] {
        let frame = encoded_manual_action(command);
        assert!(!is_player_targeted_action_request(
            frame.opcode,
            &frame.body
        ));
    }
    for opcode in [0x005C, 0x0182, 0x00EE, 0x00C9] {
        assert!(!is_player_targeted_action_request(
            opcode,
            &77_u64.to_le_bytes()
        ));
    }
}

#[cfg(test)]
#[test]
fn player_talent_activity_requires_a_complete_character_talent_request() {
    let pair = [124, 0, 0, 0, 2, 0, 0, 0];
    assert!(is_player_talent_request(WOTLK_CMSG_LEARN_TALENT, &pair));
    assert!(!is_player_talent_request(
        WOTLK_CMSG_LEARN_TALENT,
        &pair[..7]
    ));
    let mut invalid_rank = pair;
    invalid_rank[4] = 5;
    assert!(!is_player_talent_request(
        WOTLK_CMSG_LEARN_TALENT,
        &invalid_rank
    ));
    let mut preview = vec![2, 0, 0, 0];
    preview.extend_from_slice(&pair);
    preview.extend_from_slice(&[125, 0, 0, 0, 0, 0, 0, 0]);
    assert!(is_player_talent_request(
        WOTLK_CMSG_LEARN_PREVIEW_TALENTS,
        &preview
    ));
    assert!(!is_player_talent_request(
        WOTLK_CMSG_LEARN_PREVIEW_TALENTS,
        &preview[..19]
    ));
    assert!(!is_player_talent_request(0x04C2, &preview)); // pet talent preview
    preview[0] = 151;
    assert!(!is_player_talent_request(
        WOTLK_CMSG_LEARN_PREVIEW_TALENTS,
        &preview
    ));
}

fn encode_cast_spell(spell: u32, target: Option<EntityId>, target_flag: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(24);
    body.push(0); // cast count
    body.extend_from_slice(&spell.to_le_bytes());
    body.push(0); // cast flags
    if let Some(target) = target {
        body.extend_from_slice(&target_flag.to_le_bytes());
        push_packed_guid(&mut body, target);
    } else {
        body.extend_from_slice(&0_u32.to_le_bytes());
    }
    body
}

fn encode_questgiver_request(giver: EntityId, quest: u32, trailing_value: Option<u32>) -> Vec<u8> {
    let mut body = Vec::with_capacity(if trailing_value.is_some() { 16 } else { 12 });
    append_raw_guid(&mut body, giver);
    body.extend_from_slice(&quest.to_le_bytes());
    if let Some(value) = trailing_value {
        body.extend_from_slice(&value.to_le_bytes());
    }
    body
}

fn raw_guid_body(guid: EntityId) -> Vec<u8> {
    let mut body = Vec::with_capacity(8);
    append_raw_guid(&mut body, guid);
    body
}

fn append_raw_guid(body: &mut Vec<u8>, guid: EntityId) {
    body.extend_from_slice(&guid.0.to_le_bytes());
}

fn encode_pet_action(pet: EntityId, action: u32, action_type: u32, target: EntityId) -> Vec<u8> {
    let mut body = Vec::with_capacity(20);
    append_raw_guid(&mut body, pet);
    body.extend_from_slice(&((action & 0x00ff_ffff) | ((action_type & 0xff) << 24)).to_le_bytes());
    append_raw_guid(&mut body, target);
    body
}

pub(super) fn push_packed_guid(body: &mut Vec<u8>, guid: EntityId) {
    let bytes = guid.0.to_le_bytes();
    let mut mask = 0_u8;
    let start = body.len();
    body.push(0);
    for (index, byte) in bytes.into_iter().enumerate() {
        if byte != 0 {
            mask |= 1 << index;
            body.push(byte);
        }
    }
    body[start] = mask;
}

pub(super) fn parse_force_run_speed_change(body: &[u8]) -> Option<(EntityId, u32, f32)> {
    let (&mask, mut rest) = body.split_first()?;
    let mut guid = 0_u64;
    for index in 0..8 {
        if mask & (1 << index) != 0 {
            let (&byte, tail) = rest.split_first()?;
            rest = tail;
            guid |= u64::from(byte) << (index * 8);
        }
    }
    let move_event = u32::from_le_bytes(rest.get(..4)?.try_into().ok()?);
    let rest = rest.get(5..)?;
    let speed = f32::from_le_bytes(rest.get(..4)?.try_into().ok()?);
    (guid != 0 && rest.len() == 4 && speed.is_finite() && (0.1..=100.0).contains(&speed))
        .then_some((EntityId(guid), move_event, speed))
}

// Directional input (including pitch/turn), and voluntary climb/descent.
// Do not erase falling, spline, transport or capability evidence.
const VOLUNTARY_MOVEMENT_FLAGS: u32 = 0x00C0_00FF;
fn stationary_command_flags(flags: u32) -> u32 {
    flags & !VOLUNTARY_MOVEMENT_FLAGS
}

const ROOT: u32 = 0x0000_0800;
pub(super) fn has_movement_flags(flags: u32) -> bool {
    wow_state::position::has_movement_flags(flags)
}
pub(super) const FORCE_ROOT: u32 = 0x00E8;
pub(super) const FORCE_UNROOT: u32 = 0x00EA;

#[derive(Default)]
pub(super) struct PlayerMotion {
    disabled: bool,
    pub speed: Option<f32>,
    pub sent: Option<Instant>,
}

impl PlayerMotion {
    pub fn blocked(&self, flags: u32) -> bool {
        self.disabled || flags & ROOT != 0
    }

    pub fn root_flags(flags: u32, rooted: bool) -> u32 {
        if rooted {
            stationary_command_flags(flags) | ROOT
        } else {
            flags & !ROOT
        }
    }

    pub fn observe_control(&mut self, body: &[u8], player: Option<EntityId>) {
        let mut cursor = 0;
        if let Some(guid) = read_packed_guid(body, &mut cursor)
            && Some(EntityId(guid)) == player
            && let [allowed @ (0 | 1)] = &body[cursor..]
        {
            self.disabled = *allowed == 0;
        }
    }

    pub fn limit(&self, from: Vec3, to: Vec3, now: Instant) -> Vec3 {
        let elapsed = self.sent.map_or(Duration::from_millis(100), |last| {
            now.saturating_duration_since(last)
        });
        from.step_towards(to, self.speed.unwrap_or(7.0) * elapsed.as_secs_f32())
    }
}

pub(super) fn movement_ack(
    correction: MovementCorrectionExpectation,
    flags: u32,
    client_time: u32,
    position: WorldPosition,
    speed: Option<f32>,
    fields: MovementWireFields,
) -> Result<ClientFrame, String> {
    let mut body = encode_movement_info(
        correction.mover,
        flags,
        client_time,
        position.point,
        position.orientation,
        fields,
    )?;
    let guid_len = 1 + body[0].count_ones() as usize;
    body.splice(guid_len..guid_len, correction.counter.to_le_bytes());
    if let Some(speed) = speed {
        body.extend_from_slice(&speed.to_le_bytes());
    }
    Ok(ClientFrame {
        opcode: correction.ack_opcode,
        body,
    })
}

pub(super) fn encode_simple_movement(
    guid: EntityId,
    flags: u32,
    client_time: u32,
    point: Vec3,
    orientation: f32,
) -> Result<Vec<u8>, String> {
    if flags & (0x0000_3000 | 0x0800_0000) != 0 {
        return Err(
            "cannot generate ordinary locomotion while falling or following a server spline".into(),
        );
    }
    encode_movement_info(
        guid,
        flags,
        client_time,
        point,
        orientation,
        MovementWireFields::default(),
    )
}

fn encode_movement_info(
    guid: EntityId,
    flags: u32,
    client_time: u32,
    point: Vec3,
    orientation: f32,
    fields: MovementWireFields,
) -> Result<Vec<u8>, String> {
    let mut body = Vec::with_capacity(45);
    push_packed_guid(&mut body, guid);
    body.extend_from_slice(&flags.to_le_bytes());
    body.extend_from_slice(&fields.extra_flags.to_le_bytes());
    body.extend_from_slice(&client_time.to_le_bytes());
    for value in [point.x, point.y, point.z, orientation] {
        if !value.is_finite() {
            return Err("invalid movement pose".into());
        }
        body.extend_from_slice(&value.to_le_bytes());
    }
    let push_float = |body: &mut Vec<u8>, value: f32| -> Result<(), String> {
        if !value.is_finite() {
            return Err("invalid conditional movement field".into());
        }
        body.extend_from_slice(&value.to_le_bytes());
        Ok(())
    };
    if flags & 0x200 != 0 {
        let t = fields
            .transport
            .filter(|t| t.guid.0 != 0)
            .ok_or("transport movement lacks observed transport fields")?;
        push_packed_guid(&mut body, t.guid);
        for value in t.point {
            push_float(&mut body, value)?;
        }
        body.extend_from_slice(&t.time.to_le_bytes());
        body.push(t.seat);
        if fields.extra_flags & 0x0400 != 0 {
            body.extend_from_slice(
                &t.time2
                    .ok_or("transport movement lacks observed interpolated time")?
                    .to_le_bytes(),
            );
        }
    }
    if movement_requires_pitch(flags, fields.extra_flags) {
        push_float(
            &mut body,
            fields.pitch.ok_or("movement lacks observed pitch")?,
        )?;
    }
    body.extend_from_slice(&fields.fall_time.to_le_bytes());
    if flags & 0x1000 != 0 {
        for value in fields
            .jump
            .ok_or("falling movement lacks observed jump fields")?
        {
            push_float(&mut body, value)?;
        }
    }
    if flags & 0x0400_0000 != 0 {
        push_float(
            &mut body,
            fields
                .spline_elevation
                .ok_or("movement lacks observed spline elevation")?,
        )?;
    }
    Ok(body)
}

fn movement_requires_pitch(flags: u32, extra: u16) -> bool {
    flags & (0x0020_0000 | 0x0200_0000) != 0 || extra & 0x0020 != 0
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct MovementCorrectionExpectation {
    pub ack_opcode: u32,
    pub mover: EntityId,
    pub counter: u32,
}

fn decode_movement_info_payload(
    body: &[u8],
    cursor: &mut usize,
) -> Option<(u32, u32, Vec3, f32, MovementWireFields)> {
    let flags = read_u32(body, cursor)?;
    let extra_flags = read_u16(body, cursor)?;
    let client_time = read_u32(body, cursor)?;
    let point = Vec3::new(
        read_f32(body, cursor)?,
        read_f32(body, cursor)?,
        read_f32(body, cursor)?,
    );
    let orientation = read_f32(body, cursor)?;
    let transport = if flags & 0x200 != 0 {
        let guid = EntityId(read_packed_guid(body, cursor)?);
        let point = [
            read_f32(body, cursor)?,
            read_f32(body, cursor)?,
            read_f32(body, cursor)?,
            read_f32(body, cursor)?,
        ];
        let time = read_u32(body, cursor)?;
        let seat = *body.get(*cursor)?;
        *cursor += 1;
        let time2 = if extra_flags & 0x0400 != 0 {
            Some(read_u32(body, cursor)?)
        } else {
            None
        };
        Some(TransportWireFields {
            guid,
            point,
            time,
            seat,
            time2,
        })
    } else {
        None
    };
    let pitch = if movement_requires_pitch(flags, extra_flags) {
        Some(read_f32(body, cursor)?)
    } else {
        None
    };
    let fall_time = read_u32(body, cursor)?;
    let jump = if flags & 0x1000 != 0 {
        Some([
            read_f32(body, cursor)?,
            read_f32(body, cursor)?,
            read_f32(body, cursor)?,
            read_f32(body, cursor)?,
        ])
    } else {
        None
    };
    let spline_elevation = if flags & 0x0400_0000 != 0 {
        Some(read_f32(body, cursor)?)
    } else {
        None
    };
    Some((
        flags,
        client_time,
        point,
        orientation,
        MovementWireFields {
            extra_flags,
            transport,
            pitch,
            fall_time,
            jump,
            spline_elevation,
        },
    ))
}

/// Decode one complete WotLK MovementInfo body. Conditional fields follow the
/// same flags as AzerothCore's WorldSession::ReadMovementInfo.
pub(super) fn decode_simple_movement(
    opcode: u32,
    body: &[u8],
) -> Option<(EntityId, u32, u32, Vec3, f32)> {
    let mut cursor = 0usize;
    let guid = read_packed_guid(body, &mut cursor)?;
    let (flags, client_time, point, orientation, _) =
        decode_movement_info_payload(body, &mut cursor)?;
    if cursor != body.len() || guid == 0 || !point.is_finite() || !orientation.is_finite() {
        return None;
    }
    debug_assert!(is_player_movement_opcode(opcode));
    Some((EntityId(guid), flags, client_time, point, orientation))
}

pub(super) fn decode_near_teleport_ack(body: &[u8]) -> Option<(EntityId, u32, u32)> {
    let mut cursor = 0usize;
    let guid = read_packed_guid(body, &mut cursor)?;
    let flags = read_u32(body, &mut cursor)?;
    let client_time = read_u32(body, &mut cursor)?;
    (guid != 0 && cursor == body.len()).then_some((EntityId(guid), flags, client_time))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CorrectionAckFormat {
    NearTeleport,
    NoTail,
    FiniteFloatTail,
    OpaqueFourByteTail,
}

#[derive(Clone, Copy)]
struct CorrectionAckOpcode {
    request: u32,
    ack: u32,
    format: CorrectionAckFormat,
}

const CORRECTION_ACK_OPCODES: &[CorrectionAckOpcode] = &[
    CorrectionAckOpcode {
        request: 0x00C7,
        ack: 0x00C7,
        format: CorrectionAckFormat::NearTeleport,
    },
    CorrectionAckOpcode {
        request: 0x00EF,
        ack: 0x00F0,
        format: CorrectionAckFormat::NoTail,
    },
    CorrectionAckOpcode {
        request: FORCE_ROOT,
        ack: 0x00E9,
        format: CorrectionAckFormat::NoTail,
    },
    CorrectionAckOpcode {
        request: FORCE_UNROOT,
        ack: 0x00EB,
        format: CorrectionAckFormat::NoTail,
    },
    CorrectionAckOpcode {
        request: 0x00E2,
        ack: 0x00E3,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x00E4,
        ack: 0x00E5,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x00E6,
        ack: 0x00E7,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x00F2,
        ack: 0x02CF,
        format: CorrectionAckFormat::OpaqueFourByteTail,
    },
    CorrectionAckOpcode {
        request: 0x00F3,
        ack: 0x02CF,
        format: CorrectionAckFormat::OpaqueFourByteTail,
    },
    CorrectionAckOpcode {
        request: 0x00F4,
        ack: 0x00F6,
        format: CorrectionAckFormat::OpaqueFourByteTail,
    },
    CorrectionAckOpcode {
        request: 0x00F5,
        ack: 0x00F6,
        format: CorrectionAckFormat::OpaqueFourByteTail,
    },
    CorrectionAckOpcode {
        request: 0x00DE,
        ack: 0x02D0,
        format: CorrectionAckFormat::OpaqueFourByteTail,
    },
    CorrectionAckOpcode {
        request: 0x00DF,
        ack: 0x02D0,
        format: CorrectionAckFormat::OpaqueFourByteTail,
    },
    CorrectionAckOpcode {
        request: 0x02DA,
        ack: 0x02DB,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x02DC,
        ack: 0x02DD,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x02DE,
        ack: 0x02DF,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x0343,
        ack: 0x0345,
        format: CorrectionAckFormat::OpaqueFourByteTail,
    },
    CorrectionAckOpcode {
        request: 0x0344,
        ack: 0x0345,
        format: CorrectionAckFormat::OpaqueFourByteTail,
    },
    CorrectionAckOpcode {
        request: 0x033E,
        ack: 0x0340,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x033F,
        ack: 0x0340,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x0381,
        ack: 0x0382,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x0383,
        ack: 0x0384,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x045C,
        ack: 0x045D,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x04CE,
        ack: 0x04CF,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x04D0,
        ack: 0x04D1,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
    CorrectionAckOpcode {
        request: 0x0516,
        ack: 0x0517,
        format: CorrectionAckFormat::FiniteFloatTail,
    },
];

fn correction_ack_opcode(request_opcode: u32) -> Option<u32> {
    CORRECTION_ACK_OPCODES
        .iter()
        .find(|entry| entry.request == request_opcode)
        .map(|entry| entry.ack)
}

fn correction_ack_format(ack_opcode: u32) -> Option<CorrectionAckFormat> {
    CORRECTION_ACK_OPCODES
        .iter()
        .find(|entry| entry.ack == ack_opcode)
        .map(|entry| entry.format)
}

pub(super) fn is_movement_correction_ack_opcode(opcode: u32) -> bool {
    correction_ack_format(opcode).is_some()
}

pub(super) fn movement_correction_expectation(
    request_opcode: u32,
    body: &[u8],
) -> Option<MovementCorrectionExpectation> {
    let ack_opcode = correction_ack_opcode(request_opcode)?;
    let mut cursor = 0usize;
    let mover = EntityId(read_packed_guid(body, &mut cursor)?);
    if mover == EntityId(0) {
        return None;
    }
    let counter = read_u32(body, &mut cursor)?;
    if request_opcode == 0x00C7 {
        // The near request has a full MovementInfo; client ACK flags are
        // independent of both the order counter and server movement flags.
        parse_server_near_teleport(body)?;
    }

    Some(MovementCorrectionExpectation {
        ack_opcode,
        mover,
        counter,
    })
}

pub(super) fn validate_movement_correction_ack(
    opcode: u32,
    body: &[u8],
    expectation: MovementCorrectionExpectation,
) -> Result<EntityId, &'static str> {
    if opcode != expectation.ack_opcode {
        return Err("correction acknowledgement opcode does not match pending request");
    }
    let format = correction_ack_format(opcode)
        .ok_or("unsupported movement correction acknowledgement opcode")?;
    if format == CorrectionAckFormat::NearTeleport {
        let (mover, _, _) = decode_near_teleport_ack(body)
            .ok_or("near-teleport acknowledgement has malformed layout")?;
        if mover != expectation.mover {
            return Err("near-teleport acknowledgement mover does not match request");
        }
        return Ok(mover);
    }

    let mut cursor = 0usize;
    let mover = EntityId(
        read_packed_guid(body, &mut cursor)
            .ok_or("correction acknowledgement has malformed mover GUID")?,
    );
    let counter = read_u32(body, &mut cursor)
        .ok_or("correction acknowledgement is missing request counter")?;
    if mover != expectation.mover || counter != expectation.counter {
        return Err("correction acknowledgement mover or counter does not match request");
    }
    decode_movement_info_payload(body, &mut cursor)
        .ok_or("correction acknowledgement has malformed MovementInfo")?;
    let tail_len = body.len().saturating_sub(cursor);
    let expected_tail = match format {
        CorrectionAckFormat::NoTail => 0,
        CorrectionAckFormat::FiniteFloatTail | CorrectionAckFormat::OpaqueFourByteTail => 4,
        CorrectionAckFormat::NearTeleport => unreachable!("handled above"),
    };
    if tail_len != expected_tail {
        return Err("correction acknowledgement has invalid trailing fields");
    }
    if format == CorrectionAckFormat::FiniteFloatTail {
        let value = f32::from_le_bytes(
            body[cursor..]
                .try_into()
                .map_err(|_| "invalid correction value")?,
        );
        if !value.is_finite() {
            return Err("correction acknowledgement value is not finite");
        }
    }
    Ok(mover)
}

pub(super) struct ClientMotion {
    pub mover: EntityId,
    pub point: Vec3,
    pub orientation: f32,
    pub opcode: u32,
}

pub(super) fn movement_matches_bot_visual(
    visual: WorldPosition,
    visual_mover: EntityId,
    bot_opcode: u32,
    ClientMotion {
        mover: client_mover,
        point,
        orientation,
        opcode: client_opcode,
    }: ClientMotion,
    visual_age: Duration,
) -> bool {
    // Increase the position allowance as the client trails the bot visual.
    // A delayed client frame is an echo only inside the original visual window.
    if visual_age >= BOT_VISUAL_ECHO_WINDOW {
        return false;
    }
    let max_position_drift = (ECHO_POSITION_DRIFT_YARDS
        + ECHO_DRIFT_SPEED_YARDS_PER_SECOND * visual_age.as_secs_f32())
    .min(MAX_ECHO_POSITION_DRIFT_YARDS);
    if visual_mover == EntityId(0)
        || visual_mover != client_mover
        || !point.is_finite()
        || !orientation.is_finite()
    {
        return false;
    }
    let Some(delta) = Radians::normalized(visual.orientation - orientation).map(|value| value.0)
    else {
        return false;
    };
    let angular = delta.min(std::f32::consts::TAU - delta);
    point.distance(visual.point) <= max_position_drift
        && angular <= MAX_ECHO_ORIENTATION_DRIFT_RADIANS
        && (client_opcode == bot_opcode
            || client_opcode == 0x00EE
            || (is_explicit_player_movement_intent(client_opcode)
                && is_explicit_player_movement_intent(bot_opcode)))
}

pub(super) fn should_suppress_bot_echo(matching_echo: bool) -> bool {
    matching_echo
}

/// Validate position and active-mover evidence before any attended movement
/// can be forwarded or used as a takeover. Valid feedback is not takeover.
pub(super) fn validate_attended_player_movement(
    opcode: u32,
    (mover, flags, _, point, orientation): (EntityId, u32, u32, Vec3, f32),
    expected_mover: Option<EntityId>,
    canonical: Option<WorldPosition>,
) -> Result<bool, &'static str> {
    if !is_player_movement_opcode(opcode) || mover == EntityId(0) || expected_mover != Some(mover) {
        return Err("movement mover GUID does not match the active player");
    }
    if !orientation.is_finite() {
        return Err("movement orientation is not finite");
    }
    let canonical = canonical.ok_or("movement has no current canonical position")?;
    validate_movement_position(Some(canonical), point, 100, MovementSource::Player)?;
    if is_explicit_player_movement_intent(opcode) {
        validate_player_takeover(opcode, mover, flags, expected_mover)?;
        return Ok(true);
    }
    Ok(false)
}

/// Check whether a client movement packet is valid physical takeover input.
/// Passive feedback and correction acknowledgements do not pass this check.
pub(super) fn validate_player_takeover(
    opcode: u32,
    mover: EntityId,
    flags: u32,
    expected_mover: Option<EntityId>,
) -> Result<(), &'static str> {
    if !is_explicit_player_movement_intent(opcode) {
        return Err("packet is not explicit player movement intent");
    }
    if mover == EntityId(0) || expected_mover != Some(mover) {
        return Err("movement mover GUID does not match the active player");
    }
    if crate::configured_session::player::conflicting_player_directions(flags) {
        return Err("movement flags contain contradictory directions");
    }
    const KNOWN_MOVEMENT_FLAGS: u32 = 0x7FFF_FFFF;

    if flags & !KNOWN_MOVEMENT_FLAGS != 0 {
        return Err("movement flags contain an unsupported bit");
    }
    if flags & ROOT != 0 && has_movement_flags(flags) {
        return Err("rooted movement cannot contain active movement flags");
    }
    let required = match opcode {
        0x0B5 => Some(0x01),        // start forward
        0x0B6 => Some(0x02),        // start backward
        0x0B8 => Some(0x04),        // start strafe left
        0x0B9 => Some(0x08),        // start strafe right
        0x0BB => Some(0x0000_1000), // jump/falling movement info
        0x0BC => Some(0x10),        // start turn left
        0x0BD => Some(0x20),        // start turn right
        0x0BF => Some(0x40),        // start pitch up
        0x0C0 => Some(0x80),        // start pitch down
        0x0CA => Some(0x0020_0000), // start swim
        0x359 => Some(0x0040_0000), // start ascend
        0x3A7 => Some(0x0080_0000), // start descend
        0x0DA | 0x0DB => None,      // set facing / pitch: movement state may be unchanged
        _ => return Err("opcode has no takeover flag policy"),
    };
    if required.is_some_and(|flag| flags & flag == 0) {
        return Err("movement opcode does not match movement flags");
    }
    Ok(())
}

pub(super) fn is_player_movement_opcode(opcode: u32) -> bool {
    matches!(
        opcode,
        0x0B5
            | 0x0B6
            | 0x0B7
            | 0x0B8
            | 0x0B9
            | 0x0BA
            | 0x0BB
            | 0x0BC
            | 0x0BD
            | 0x0BE
            | 0x0BF
            | 0x0C0
            | 0x0C1
            | 0x0C2
            | 0x0C3
            | 0x0C5
            | 0x0C9
            | 0x0CA
            | 0x0CB
            | 0x0DA
            | 0x0DB
            | 0x0EE
            | 0x359
            | 0x35A
            | 0x3A7
    )
}

pub(super) fn is_explicit_player_movement_intent(opcode: u32) -> bool {
    // Start/change opcodes represent direct keyboard/mouse intent. Heartbeat,
    // stop, fall-land, and run/walk-mode packets are state feedback and are
    // not sufficient by themselves to steal locomotion from an active bot.
    matches!(
        opcode,
        0x0B5
            | 0x0B6
            | 0x0B8
            | 0x0B9
            | 0x0BB
            | 0x0BC
            | 0x0BD
            | 0x0BF
            | 0x0C0
            | 0x0CA
            | 0x0DA
            | 0x0DB
            | 0x359
            | 0x3A7
    )
}

#[cfg(test)]
mod movement_clock_tests {
    use super::*;

    #[test]
    fn root_and_release_preserve_client_control_and_acknowledge_the_mover() {
        let mut motion = PlayerMotion::default();
        let mut flags = 1;
        let mut request = vec![];
        push_packed_guid(&mut request, EntityId(3158));
        request.extend_from_slice(&42u32.to_le_bytes());
        for opcode in [FORCE_ROOT, FORCE_UNROOT] {
            let correction = movement_correction_expectation(opcode, &request).unwrap();
            flags = PlayerMotion::root_flags(flags, opcode == FORCE_ROOT);
            assert_eq!(flags & 1, 0);
            assert_eq!(motion.blocked(flags), opcode == FORCE_ROOT);
            let ack = movement_ack(
                correction,
                flags,
                12,
                WorldPosition::default(),
                None,
                MovementWireFields::default(),
            )
            .unwrap();
            assert_eq!(
                validate_movement_correction_ack(ack.opcode, &ack.body, correction),
                Ok(EntityId(3158))
            );
        }
        motion.observe_control(&[1, 7, 0], Some(EntityId(7)));
        assert!(motion.blocked(flags));
    }

    #[test]
    fn motion_tracks_player_control_and_elapsed_speed() {
        let now = Instant::now();
        let mut motion = PlayerMotion {
            sent: Some(now),
            speed: Some(5.),
            ..Default::default()
        };
        motion.observe_control(&[1, 7, 0], Some(EntityId(7)));
        motion.observe_control(&[1, 8, 1], Some(EntityId(7)));
        assert!(motion.disabled);
        motion.observe_control(&[1, 7, 1], Some(EntityId(7)));
        assert!(!motion.disabled);
        let step = motion.limit(
            Vec3::default(),
            Vec3::new(3., 0., 4.),
            now + Duration::from_millis(100),
        );
        assert_eq!(step, Vec3::new(0.3, 0., 0.4));
    }

    #[test]
    fn debug_posture_encodes_stock_standstate_without_projection() {
        let mut clock = MovementClock::default();
        for (posture, expected) in [(DebugPosture::Sit, 1_u32), (DebugPosture::Stand, 0)] {
            let (packet, motion) = encode_gameplay_command(
                GameplayCommand::Posture { posture },
                Some(EntityId(7)),
                None,
                0,
                &mut clock,
            )
            .unwrap()
            .unwrap();
            assert_eq!(packet.opcode, 0x0101);
            assert_eq!(packet.body, expected.to_le_bytes());
            assert!(motion.is_none());
        }
    }

    #[test]
    fn debug_posture_encoder_requires_selected_character_and_rejects_raw_posture() {
        let mut clock = MovementClock::default();
        for player in [None, Some(EntityId(0))] {
            assert!(
                encode_gameplay_command(
                    GameplayCommand::Posture {
                        posture: DebugPosture::Sit
                    },
                    player,
                    None,
                    0,
                    &mut clock,
                )
                .is_err()
            );
        }
        assert!(
            encode_gameplay_command(
                GameplayCommand::Raw {
                    opcode: 0x0101,
                    body: 1_u32.to_le_bytes().to_vec(),
                },
                Some(EntityId(7)),
                None,
                0,
                &mut clock,
            )
            .is_err()
        );
    }

    #[test]
    fn debug_emotes_encode_only_known_untargeted_text_emotes() {
        let mut clock = MovementClock::default();
        for (emote, expected_id) in [
            (DebugEmote::Wave, 101_u32),
            (DebugEmote::Bow, 17),
            (DebugEmote::Cheer, 21),
            (DebugEmote::Clap, 24),
            (DebugEmote::Laugh, 60),
            (DebugEmote::Salute, 78),
            (DebugEmote::Dance, 34),
            (DebugEmote::Shrug, 83),
        ] {
            let (packet, motion) = encode_gameplay_command(
                GameplayCommand::Emote { emote },
                Some(EntityId(7)),
                None,
                0,
                &mut clock,
            )
            .unwrap()
            .unwrap();
            assert_eq!(packet.opcode, 0x0104);
            assert_eq!(packet.body.len(), 16);
            assert_eq!(&packet.body[..4], &expected_id.to_le_bytes());
            assert_eq!(&packet.body[4..], &[0; 12]);
            assert!(motion.is_none());
        }
    }

    #[test]
    fn debug_emote_encoder_requires_selected_character_and_rejects_raw_emotes() {
        let mut clock = MovementClock::default();
        for player in [None, Some(EntityId(0))] {
            assert!(
                encode_gameplay_command(
                    GameplayCommand::Emote {
                        emote: DebugEmote::Wave
                    },
                    player,
                    None,
                    0,
                    &mut clock,
                )
                .is_err()
            );
        }
        for opcode in [0x0102, 0x0104] {
            assert!(
                encode_gameplay_command(
                    GameplayCommand::Raw {
                        opcode,
                        body: vec![0; 16],
                    },
                    Some(EntityId(7)),
                    None,
                    0,
                    &mut clock,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn battleground_commands_use_the_legacy_wotlk_packet_layouts() {
        let mut clock = MovementClock::default();
        let (join, _) = encode_gameplay_command(
            GameplayCommand::BattlegroundJoinRandom,
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(join.opcode, 0x02EE);
        assert_eq!(join.body.len(), 17);
        assert_eq!(&join.body[..8], &0_u64.to_le_bytes());
        assert_eq!(&join.body[8..12], &32_u32.to_le_bytes());
        assert_eq!(&join.body[12..16], &0_u32.to_le_bytes());
        assert_eq!(join.body[16], 0);

        let (status, _) = encode_gameplay_command(
            GameplayCommand::BattlegroundStatus,
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(status.opcode, 0x02D3);
        assert!(status.body.is_empty());

        let (port, _) = encode_gameplay_command(
            GameplayCommand::BattlegroundPort {
                battleground_type_id: 32,
                enter: true,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(port.opcode, 0x02D5);
        assert_eq!(port.body, [0, 0, 32, 0, 0, 0, 0x90, 0x1f, 1]);

        let (leave_queue, _) = encode_gameplay_command(
            GameplayCommand::BattlegroundPort {
                battleground_type_id: 32,
                enter: false,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(leave_queue.opcode, 0x02D5);
        assert_eq!(leave_queue.body[8], 0);

        let (leave, _) = encode_gameplay_command(
            GameplayCommand::BattlegroundLeave {
                battleground_type_id: 32,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(leave.opcode, 0x02E1);
        assert_eq!(leave.body, [0, 0, 32, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn group_loot_vote_uses_the_verified_wotlk_packet_layout() {
        let mut clock = MovementClock::default();
        let item = EntityId(0x1122_3344_5566_7788);
        let (packet, _) = encode_gameplay_command(
            GameplayCommand::LootRollVote {
                item,
                item_slot: 7,
                choice: wow_domain::LootRollChoice::Disenchant,
            },
            Some(EntityId(1)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(packet.opcode, 0x02A0);
        assert_eq!(packet.body.len(), 13);
        assert_eq!(&packet.body[..8], &item.0.to_le_bytes());
        assert_eq!(&packet.body[8..12], &7_u32.to_le_bytes());
        assert_eq!(packet.body[12], 3);
    }

    #[test]
    fn typed_travel_cleanup_uses_wotlk_mount_and_aura_cancel_commands() {
        let mut clock = MovementClock::default();
        let (mount, _) = encode_gameplay_command(
            GameplayCommand::CancelMount,
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(mount.opcode, 0x0375);
        assert!(mount.body.is_empty());

        let (aura, _) = encode_gameplay_command(
            GameplayCommand::CancelAura { spell: 783 },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(aura.opcode, 0x0136);
        assert_eq!(aura.body, 783_u32.to_le_bytes());
    }

    #[test]
    fn repair_all_uses_the_observed_vendor_and_never_uses_guild_funds() {
        let mut clock = MovementClock::default();
        let vendor = EntityId(0x1122334455667788);
        let (packet, _) = encode_gameplay_command(
            GameplayCommand::RepairEquipment { vendor },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();

        assert_eq!(packet.opcode, 0x02A8);
        assert_eq!(packet.body.len(), 17);
        assert_eq!(&packet.body[..8], &vendor.0.to_le_bytes());
        assert_eq!(&packet.body[8..16], &0_u64.to_le_bytes());
        assert_eq!(packet.body[16], 0);
    }

    #[test]
    fn bank_actions_use_wrath_banker_and_backpack_slot_layouts() {
        let mut clock = MovementClock::default();
        let banker = EntityId(0x1122_3344_5566_7788);
        let (open, _) = encode_gameplay_command(
            GameplayCommand::BankActivate { banker },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(open.opcode, 0x01B7);
        assert_eq!(open.body, banker.0.to_le_bytes());

        let (deposit, _) = encode_gameplay_command(
            GameplayCommand::BankDeposit {
                banker,
                item: 2589,
                item_guid: EntityId(99),
                backpack_slot: 23,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(deposit.opcode, 0x0283);
        assert_eq!(deposit.body, [0xff, 23]);
        let withdraw = |bank_slot, clock: &mut MovementClock| {
            encode_gameplay_command(
                GameplayCommand::BankWithdraw {
                    banker,
                    item: 2589,
                    item_guid: EntityId(99),
                    bank_slot,
                },
                Some(EntityId(7)),
                None,
                0,
                clock,
            )
        };
        let (withdrawn, _) = withdraw(39, &mut clock).unwrap().unwrap();
        assert_eq!(withdrawn.opcode, 0x0282);
        assert_eq!(withdrawn.body, [0xff, 39]);
        assert!(
            withdraw(23, &mut clock).is_err(),
            "never toggle an inventory source into the bank"
        );
        assert!(
            withdraw(67, &mut clock).is_err(),
            "never guess bank bag slots"
        );
    }

    #[test]
    fn mailbox_actions_match_wrath_packet_layouts() {
        let mailbox = EntityId(0x1122_3344_5566_7788);
        let mut clock = MovementClock::default();
        let (list, _) = encode_gameplay_command(
            GameplayCommand::MailboxList { mailbox },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(list.opcode, 0x023A);
        assert_eq!(list.body, mailbox.0.to_le_bytes());

        let (money, _) = encode_gameplay_command(
            GameplayCommand::MailTake {
                mailbox_generation: 4,
                mailbox,
                mail_id: 77,
                target: wow_domain::MailTakeTarget::Money,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(money.opcode, 0x0245);
        assert_eq!(&money.body[..8], &mailbox.0.to_le_bytes());
        assert_eq!(&money.body[8..], &77_u32.to_le_bytes());

        let (item, _) = encode_gameplay_command(
            GameplayCommand::MailTake {
                mailbox_generation: 4,
                mailbox,
                mail_id: 77,
                target: wow_domain::MailTakeTarget::Attachment { low_guid: 9001 },
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(item.opcode, 0x0246);
        assert_eq!(&item.body[..8], &mailbox.0.to_le_bytes());
        assert_eq!(&item.body[8..12], &77_u32.to_le_bytes());
        assert_eq!(&item.body[12..], &9001_u32.to_le_bytes());
    }

    #[test]
    fn vendor_purchase_uses_observed_slot_item_and_one_lot_count() {
        let mut clock = MovementClock::default();
        let vendor = EntityId(0x1122334455667788);
        let (packet, _) = encode_gameplay_command(
            GameplayCommand::VendorBuy {
                vendor,
                item: 6947,
                slot: 3,
                count: 1,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();

        assert_eq!(packet.opcode, 0x01a2);
        assert_eq!(&packet.body[..8], &vendor.0.to_le_bytes());
        assert_eq!(&packet.body[8..12], &6947_u32.to_le_bytes());
        assert_eq!(&packet.body[12..16], &3_u32.to_le_bytes());
        assert_eq!(&packet.body[16..20], &1_u32.to_le_bytes());
        assert_eq!(packet.body[20], 0);
    }

    #[test]
    fn set_ammo_uses_projectile_entry_payload() {
        let mut clock = MovementClock::default();
        let (packet, _) = encode_gameplay_command(
            GameplayCommand::SetAmmo { item: 2512 },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();

        assert_eq!(packet.opcode, 0x0268);
        assert_eq!(packet.body, 2512_u32.to_le_bytes());
    }

    #[test]
    fn learn_talent_encodes_only_id_and_zero_based_rank_for_current_character() {
        let character = EntityId(0x0102);
        let command = GameplayCommand::LearnTalent {
            character,
            talent: 0x0102_0304,
            rank: 3,
            tree: 1,
            active_group: 1,
            observation_revision: wow_domain::StateRevision(77),
        };
        let mut clock = MovementClock::default();
        let (packet, movement) =
            encode_gameplay_command(command.clone(), Some(character), None, 0, &mut clock)
                .unwrap()
                .unwrap();
        assert_eq!(packet.opcode, 0x0251);
        assert_eq!(packet.body, [4, 3, 2, 1, 3, 0, 0, 0]);
        assert!(
            encode_gameplay_command(
                GameplayCommand::Raw {
                    opcode: 0x0251,
                    body: packet.body.clone()
                },
                Some(character),
                None,
                0,
                &mut clock,
            )
            .is_err()
        );
        assert!(movement.is_none());
        assert!(encode_gameplay_command(command, Some(EntityId(9)), None, 0, &mut clock).is_err());
    }

    #[test]
    fn trainer_list_and_buy_use_wrath_guid_and_spell_layouts() {
        let mut clock = MovementClock::default();
        let trainer = EntityId(0x1122334455667788);
        let (list, _) = encode_gameplay_command(
            GameplayCommand::TrainerList { trainer },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(list.opcode, 0x01b0);
        assert_eq!(list.body, trainer.0.to_le_bytes());

        let (buy, _) = encode_gameplay_command(
            GameplayCommand::TrainerBuy {
                trainer,
                spell: 1234,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(buy.opcode, 0x01b2);
        assert_eq!(&buy.body[..8], &trainer.0.to_le_bytes());
        assert_eq!(&buy.body[8..], &1234_u32.to_le_bytes());
    }

    #[test]
    fn permanent_enchant_encodes_the_stock_normal_cast_to_exact_item() {
        let mut clock = MovementClock::default();
        let (frame, _) = encode_gameplay_command(
            GameplayCommand::EnchantEquipment {
                spell: 7420,
                item_guid: EntityId(0x1122334455667788),
                expected_current_enchant: 99,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(frame.opcode, 0x012e);
        assert_eq!(
            frame.body,
            [
                0, 0xfc, 0x1c, 0, 0, 0, 0x10, 0, 0, 0, 0xff, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33,
                0x22, 0x11,
            ]
        );
    }

    #[test]
    fn item_targeted_imbues_and_consumables_use_wrath_item_target_masks() {
        let mut clock = MovementClock::default();
        let weapon = EntityId(0x1122334455667788);
        let (cast, _) = encode_gameplay_command(
            GameplayCommand::CastOnItem {
                spell: 8232,
                item_guid: weapon,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(cast.opcode, 0x012e);
        assert_eq!(&cast.body[..6], &[0, 0x28, 0x20, 0, 0, 0]);
        assert_eq!(&cast.body[6..10], &0x10_u32.to_le_bytes());
        assert_eq!(cast.body.len(), 19);

        let poison = EntityId(0x0102030405060708);
        let (use_item, _) = encode_gameplay_command(
            GameplayCommand::UseItemOnItem {
                item: poison.0 as u32,
                item_guid: poison,
                backpack_slot: 23,
                spell: 11343,
                target_item_guid: weapon,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(use_item.opcode, 0x00ab);
        assert_eq!(&use_item.body[..3], &[0xff, 23, 0]);
        assert_eq!(&use_item.body[3..7], &11343_u32.to_le_bytes());
        assert_eq!(&use_item.body[20..24], &0x10_u32.to_le_bytes());
        assert_eq!(use_item.body.len(), 33);
    }

    #[test]
    fn self_resurrection_uses_stock_empty_request_for_the_current_player() {
        let mut clock = MovementClock::default();
        let action = GameplayCommand::SelfResurrect {
            player: EntityId(7),
            observed_spell: 20707,
        };
        let (frame, movement) =
            encode_gameplay_command(action.clone(), Some(EntityId(7)), None, 0, &mut clock)
                .unwrap()
                .unwrap();
        assert_eq!(frame.opcode, 0x02B3);
        assert!(frame.body.is_empty());
        assert!(movement.is_none());
        assert!(encode_gameplay_command(action, Some(EntityId(8)), None, 0, &mut clock).is_err());
    }

    #[test]
    fn equipment_and_pet_maintenance_use_wrath_wire_layouts() {
        let mut clock = MovementClock::default();
        let (equip, _) = encode_gameplay_command(
            GameplayCommand::EquipItem {
                item_guid: EntityId(0x1122334455667788),
                destination_slot: 10,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(equip.opcode, 0x010f);
        assert_eq!(
            equip.body,
            [0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 10]
        );

        let (stance, _) = encode_gameplay_command(
            GameplayCommand::PetSetReaction {
                pet: EntityId(9),
                reaction: 1,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(stance.opcode, 0x0175);
        assert_eq!(&stance.body[8..12], &0x0600_0001_u32.to_le_bytes());

        let (attack, _) = encode_gameplay_command(
            GameplayCommand::PetAttack {
                pet: EntityId(9),
                target: EntityId(10),
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(attack.opcode, 0x0175);
        assert_eq!(&attack.body[8..12], &0x0700_0002_u32.to_le_bytes());
        assert_eq!(&attack.body[12..20], &10_u64.to_le_bytes());

        let (follow, _) = encode_gameplay_command(
            GameplayCommand::PetFollow { pet: EntityId(9) },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(follow.opcode, 0x0175);
        assert_eq!(&follow.body[..8], &9_u64.to_le_bytes());
        assert_eq!(&follow.body[8..12], &0x0700_0001_u32.to_le_bytes());
        assert_eq!(&follow.body[12..], &0_u64.to_le_bytes());

        let (autocast, _) = encode_gameplay_command(
            GameplayCommand::PetSetAutocast {
                pet: EntityId(9),
                spell: 133,
                enabled: true,
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(autocast.opcode, 0x02f3);
        assert_eq!(autocast.body, [9, 0, 0, 0, 0, 0, 0, 0, 133, 0, 0, 0, 1]);
    }

    #[test]
    fn warlock_pet_summon_uses_implicit_self_target_encoding() {
        let mut clock = MovementClock::default();
        let (frame, movement) = encode_gameplay_command(
            GameplayCommand::SummonPet {
                spell: 688,
                player: EntityId(7),
            },
            Some(EntityId(7)),
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();

        assert_eq!(frame.opcode, 0x012E);
        assert_eq!(frame.body, encode_cast_spell(688, None, 0x0000_0002));
        assert_eq!(frame.body.len(), 10);
        assert!(movement.is_none());
    }

    #[test]
    fn frostmane_area_trigger_codec_is_fixed_and_requires_current_in_range_player() {
        let player = EntityId(7);
        let position = wow_domain::FROSTMANE_HOLD_TRIGGER;
        let mut clock = MovementClock::default();
        let action = GameplayCommand::ExploreFrostmaneHold { player };
        let (frame, movement) =
            encode_gameplay_command(action.clone(), Some(player), Some(position), 0, &mut clock)
                .unwrap()
                .unwrap();
        assert_eq!(frame.opcode, 0x00B4);
        assert_eq!(frame.body, [169, 0, 0, 0]);
        assert!(movement.is_none());
        for (mover, position) in [
            (Some(EntityId(8)), Some(position)),
            (Some(player), None),
            (Some(player), Some(WorldPosition { map: 1, ..position })),
            (
                Some(player),
                Some(WorldPosition {
                    point: Vec3::new(position.point.x, position.point.y, position.point.z + 8.1),
                    ..position
                }),
            ),
        ] {
            assert!(
                encode_gameplay_command(action.clone(), mover, position, 0, &mut clock).is_err()
            );
        }
    }

    #[test]
    fn quest_item_gameobject_open_matches_the_captured_client_cast() {
        let target = EntityId(0xF110_0244_1300_0C92);
        let mut clock = MovementClock::default();
        let (frame, movement) = encode_gameplay_command(
            GameplayCommand::CastGameObject {
                spell: wow_domain::QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID,
                target,
                report_use: true,
            },
            None,
            None,
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();

        assert_eq!(frame.opcode, 0x012E);
        assert_eq!(
            frame.body,
            [
                0x00, // cast count
                0x4E, 0x19, 0x00, 0x00, // Spell 6478 from the captured client packet
                0x00, // cast flags
                0x00, 0x08, 0x00, 0x00, // game-object target mask
                0xFB, 0x92, 0x0C, 0x13, 0x44, 0x02, 0x10, 0xF1, // packed GUID
            ]
        );
        assert!(movement.is_none());
    }

    #[test]
    fn facing_command_normalizes_negative_orientation() {
        let point = Vec3::new(1.0, 2.0, 3.0);
        let mut clock = MovementClock::default();
        let (frame, update) = encode_gameplay_command(
            GameplayCommand::FaceDirection { orientation: -1.0 },
            Some(EntityId(7)),
            Some(WorldPosition {
                map: 0,
                point,
                orientation: 0.0,
            }),
            0,
            &mut clock,
        )
        .unwrap()
        .unwrap();

        let (_, _, _, _, encoded_orientation) =
            decode_simple_movement(frame.opcode, &frame.body).unwrap();
        let expected = Radians::normalized(-1.0).unwrap().0;
        assert_eq!(frame.opcode, 0x00DA);
        assert!((encoded_orientation - expected).abs() < f32::EPSILON);
        assert_eq!(update.unwrap().0.orientation, expected);
    }

    #[test]
    fn generated_timestamps_use_observed_client_clock_and_stay_monotonic() {
        let mut clock = MovementClock::default();
        clock.observe(42_000);

        let first = clock.next_timestamp();
        let second = clock.next_timestamp();

        assert!(timestamp_is_after_or_equal(first, 42_000));
        assert!(timestamp_is_after(second, first));
    }

    #[test]
    fn generated_timestamps_remain_monotonic_across_wrap() {
        let mut clock = MovementClock {
            client_time_ms: u32::MAX - 2,
            anchored_at: Instant::now() - Duration::from_millis(5),
            last_generated: Some(u32::MAX - 2),
        };

        let timestamp = clock.next_timestamp();

        assert!(timestamp_is_after(timestamp, u32::MAX - 2));
    }

    #[test]
    fn stale_client_sample_does_not_move_the_clock_backwards() {
        let mut clock = MovementClock::default();
        clock.observe(42_000);
        let first = clock.next_timestamp();

        clock.observe(10);
        let second = clock.next_timestamp();

        assert!(timestamp_is_after(second, first));
    }

    #[test]
    fn clock_rejects_samples_behind_elapsed_projection_including_wrap() {
        for (anchor, stale) in [(10_000_u32, 9_900), (u32::MAX - 200, 20)] {
            let mut clock = MovementClock {
                client_time_ms: anchor,
                anchored_at: Instant::now() - Duration::from_millis(500),
                last_generated: Some(anchor),
            };
            let before = clock.current_timestamp();
            let old_anchor = clock.anchored_at;
            clock.observe(stale);
            assert_eq!(clock.anchored_at, old_anchor);
            assert!(timestamp_is_after_or_equal(
                clock.current_timestamp(),
                before
            ));
            assert!(timestamp_is_after_or_equal(clock.next_timestamp(), before));
        }
        let mut clock = MovementClock::default();
        clock.observe(u32::MAX - 2);
        assert!(timestamp_is_after_or_equal(
            clock.next_timestamp(),
            u32::MAX - 2
        ));
    }

    #[test]
    fn movement_codec_roundtrips_conditional_fields_and_ack_tails() {
        let p = Vec3::new(1.0, 2.0, 3.0);
        let transport = TransportWireFields {
            guid: EntityId(99),
            point: [0.2, 0.3, 0.4, 0.5],
            time: 96,
            seat: 3,
            time2: Some(91),
        };
        let all = MovementWireFields {
            extra_flags: 0x0420,
            transport: Some(transport),
            pitch: Some(0.3),
            fall_time: 11,
            jump: Some([1., 0.2, 0.9, 4.]),
            spline_elevation: Some(2.5),
        };
        for (flags, fields) in [
            (
                0x200,
                MovementWireFields {
                    extra_flags: 0x0400,
                    transport: Some(transport),
                    ..Default::default()
                },
            ),
            (
                0x00200000,
                MovementWireFields {
                    pitch: Some(0.3),
                    ..Default::default()
                },
            ),
            (
                0x02000000,
                MovementWireFields {
                    pitch: Some(0.4),
                    ..Default::default()
                },
            ),
            (
                0x1000,
                MovementWireFields {
                    jump: all.jump,
                    fall_time: 11,
                    ..Default::default()
                },
            ),
            (
                0x04000000,
                MovementWireFields {
                    spline_elevation: all.spline_elevation,
                    ..Default::default()
                },
            ),
            (0x200 | 0x1000 | 0x02000000 | 0x04000000, all),
        ] {
            assert!(encode_simple_movement(EntityId(7), flags, 12, p, 0.5).is_err());
            let encoded = encode_movement_info(EntityId(7), flags, 12, p, 0.5, fields).unwrap();
            let mut cursor = 0;
            assert_eq!(read_packed_guid(&encoded, &mut cursor), Some(7));
            assert_eq!(
                decode_movement_info_payload(&encoded, &mut cursor),
                Some((flags, 12, p, 0.5, fields))
            );
            assert_eq!(cursor, encoded.len());
            let mut request = Vec::new();
            push_packed_guid(&mut request, EntityId(7));
            request.extend_from_slice(&5_u32.to_le_bytes());
            let correction = movement_correction_expectation(FORCE_ROOT, &request).unwrap();
            let ack = movement_ack(
                correction,
                flags,
                12,
                WorldPosition {
                    point: p,
                    orientation: 0.5,
                    map: 1,
                },
                None,
                fields,
            )
            .unwrap();
            assert_eq!(
                validate_movement_correction_ack(ack.opcode, &ack.body, correction),
                Ok(EntityId(7))
            );
            let speed_correction = movement_correction_expectation(0x00E2, &request).unwrap();
            let speed_ack = movement_ack(
                speed_correction,
                flags,
                12,
                WorldPosition {
                    point: p,
                    orientation: 0.5,
                    map: 1,
                },
                Some(7.0),
                fields,
            )
            .unwrap();
            assert_eq!(
                validate_movement_correction_ack(
                    speed_ack.opcode,
                    &speed_ack.body,
                    speed_correction
                ),
                Ok(EntityId(7))
            );
            assert_eq!(
                &speed_ack.body[speed_ack.body.len() - 4..],
                &7.0_f32.to_le_bytes()
            );
            assert!(
                movement_ack(
                    correction,
                    flags,
                    12,
                    WorldPosition::default(),
                    None,
                    MovementWireFields::default()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn stop_and_face_clear_voluntary_flags_without_fabricating_physics() {
        let pose = WorldPosition::default();
        let flags = VOLUNTARY_MOVEMENT_FLAGS | 0x0100_0000;
        for command in [
            GameplayCommand::StopMovement,
            GameplayCommand::FaceDirection { orientation: 0.5 },
        ] {
            let (frame, update) = encode_gameplay_command(
                command.clone(),
                Some(EntityId(7)),
                Some(pose),
                flags,
                &mut MovementClock::default(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                decode_simple_movement(frame.opcode, &frame.body).unwrap().1,
                0x0100_0000
            );
            let (_, moving, flags, _) = update.unwrap();
            assert!(!moving);
            assert_eq!(flags, 0x0100_0000);
            assert!(
                encode_gameplay_command(
                    command,
                    Some(EntityId(7)),
                    Some(pose),
                    0x1000,
                    &mut MovementClock::default()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn time_sync_response_round_trips_counter_and_client_timestamp() {
        let frame = encode_time_sync_response(7, 12_345);

        assert_eq!(frame.opcode, CMSG_TIME_SYNC_RESP_OPCODE);
        assert_eq!(parse_time_sync_response(&frame.body), Some((7, 12_345)));
        assert_eq!(parse_time_sync_response(&frame.body[..7]), None);
        assert_eq!(parse_time_sync_response(&[0; 9]), None);
    }

    #[test]
    fn time_sync_request_reads_counter_and_rejects_short_body() {
        assert_eq!(parse_time_sync_request(&7_u32.to_le_bytes()), Some(7));
        assert_eq!(parse_time_sync_request(&[7, 0, 0]), None);
        assert_eq!(parse_time_sync_request(&[0; 5]), None);
    }

    #[test]
    fn movement_decoder_requires_complete_conditional_fields_and_no_trailing_bytes() {
        let body =
            encode_simple_movement(EntityId(7), 0x01, 12, Vec3::new(1.0, 2.0, 3.0), 0.5).unwrap();
        assert!(decode_simple_movement(0x0B5, &body).is_some());

        let mut truncated = body.clone();
        truncated.pop();
        assert!(decode_simple_movement(0x0B5, &truncated).is_none());

        let mut trailing = body.clone();
        trailing.push(0);
        assert!(decode_simple_movement(0x0B5, &trailing).is_none());

        let mut falling =
            encode_simple_movement(EntityId(7), 0, 12, Vec3::new(1.0, 2.0, 3.0), 0.5).unwrap();
        falling[2..6].copy_from_slice(&0x1000_u32.to_le_bytes());
        assert!(decode_simple_movement(0x0BB, &falling).is_none());
        let mut complete_jump = falling;
        for value in [1.0_f32, 0.25, 0.75, 7.0] {
            complete_jump.extend_from_slice(&value.to_le_bytes());
        }
        assert!(decode_simple_movement(0x0BB, &complete_jump).is_some());
    }

    #[test]
    fn takeover_flag_rules_cover_each_explicit_start_opcode() {
        let cases = [
            (0x0B5, 0x01),
            (0x0B6, 0x02),
            (0x0B8, 0x04),
            (0x0B9, 0x08),
            (0x0BB, 0x1000),
            (0x0BC, 0x10),
            (0x0BD, 0x20),
            (0x0BF, 0x40),
            (0x0C0, 0x80),
            (0x0CA, 0x0020_0000),
            (0x359, 0x0040_0000),
            (0x3A7, 0x0080_0000),
        ];
        for (opcode, required) in cases {
            assert!(
                validate_player_takeover(opcode, EntityId(7), required, Some(EntityId(7))).is_ok(),
                "opcode {opcode:#x}"
            );
            assert!(
                validate_player_takeover(opcode, EntityId(7), 0, Some(EntityId(7))).is_err(),
                "opcode {opcode:#x}"
            );
        }
        for contradictory in [0x03, 0x0C, 0x30, 0xC0, 0x00C0_0000] {
            assert!(
                validate_player_takeover(0x0DA, EntityId(7), contradictory, Some(EntityId(7)))
                    .is_err()
            );
        }
        assert!(
            validate_player_takeover(0x0B5, EntityId(7), 0x8000_0001, Some(EntityId(7))).is_err()
        );
        assert!(
            validate_player_takeover(0x0B5, EntityId(7), 0x0000_0801, Some(EntityId(7))).is_err()
        );
        assert!(validate_player_takeover(0x0B7, EntityId(7), 0, Some(EntityId(7))).is_err());
    }

    #[test]
    fn recent_bot_echo_match_takes_precedence_over_takeover_classification() {
        assert!(should_suppress_bot_echo(true));
        assert!(!should_suppress_bot_echo(false));
    }

    #[test]
    fn near_teleport_request_requires_complete_movement_info() {
        let mover = EntityId(7);
        let point = Vec3::new(12.0, 25.0, 3.0);
        let movement = encode_simple_movement(mover, 0, 123, point, 0.5).unwrap();
        let mut request = Vec::new();
        push_packed_guid(&mut request, mover);
        let guid_len = request.len();
        request.extend_from_slice(&33_u32.to_le_bytes());
        request.extend_from_slice(&movement[guid_len..]);
        assert_eq!(
            parse_server_near_teleport(&request),
            Some(NearTeleportRequest {
                mover,
                order: 33,
                flags: 0,
                point,
                orientation: 0.5
            })
        );
        // The server MovementInfo has a fall-time field even when grounded.
        assert!(
            parse_server_near_teleport(&request[..request.len() - 1]).is_none(),
            "missing fall-time byte cannot create a relocation lease"
        );
        request.push(0);
        assert!(
            parse_server_near_teleport(&request).is_none(),
            "trailing bytes cannot create a relocation lease"
        );
    }

    #[test]
    fn near_teleport_ack_shared_correction_contract_does_not_require_flag_echo() {
        let mover = EntityId(7);
        let movement =
            encode_simple_movement(mover, 0, 123, Vec3::new(12.0, 25.0, 3.0), 0.5).unwrap();
        let mut request = Vec::new();
        push_packed_guid(&mut request, mover);
        let guid_len = request.len();
        request.extend_from_slice(&33_u32.to_le_bytes());
        request.extend_from_slice(&movement[guid_len..]);
        let expected =
            movement_correction_expectation(0x00C7, &request).expect("known server request");
        assert_eq!(expected.counter, 33);
        let mut ack = Vec::new();
        push_packed_guid(&mut ack, mover);
        ack.extend_from_slice(&7_u32.to_le_bytes());
        ack.extend_from_slice(&999_u32.to_le_bytes());
        assert_eq!(
            validate_movement_correction_ack(0x00C7, &ack, expected),
            Ok(mover)
        );
    }

    #[test]
    fn near_teleport_ack_requires_exact_packed_guid_flags_time_layout() {
        let mut body = Vec::new();
        push_packed_guid(&mut body, EntityId(7));
        body.extend_from_slice(&0x20_u32.to_le_bytes());
        body.extend_from_slice(&99_u32.to_le_bytes());
        assert_eq!(
            decode_near_teleport_ack(&body),
            Some((EntityId(7), 0x20, 99))
        );
        body.push(0);
        assert_eq!(decode_near_teleport_ack(&body), None);
    }

    #[test]
    fn movement_correction_ack_requires_matching_request_and_exact_payload() {
        let mut request = Vec::new();
        push_packed_guid(&mut request, EntityId(7));
        request.extend_from_slice(&19_u32.to_le_bytes());
        let expected = movement_correction_expectation(0x00E2, &request).unwrap();
        assert_eq!(expected.ack_opcode, 0x00E3);

        let movement =
            encode_simple_movement(EntityId(7), 0, 12, Vec3::new(1.0, 2.0, 3.0), 0.5).unwrap();
        let mut ack = Vec::new();
        push_packed_guid(&mut ack, EntityId(7));
        ack.extend_from_slice(&19_u32.to_le_bytes());
        ack.extend_from_slice(&movement[2..]);
        ack.extend_from_slice(&7.0_f32.to_le_bytes());
        assert_eq!(
            validate_movement_correction_ack(0x00E3, &ack, expected),
            Ok(EntityId(7))
        );

        let mut wrong_counter = ack.clone();
        wrong_counter[2] = 20;
        assert!(validate_movement_correction_ack(0x00E3, &wrong_counter, expected).is_err());

        let mut malformed_tail = ack;
        malformed_tail.pop();
        assert!(validate_movement_correction_ack(0x00E3, &malformed_tail, expected).is_err());
    }

    #[test]
    fn attended_movement_checks_current_position_and_mover_before_explicit_takeover_or_feedback() {
        let player = EntityId(7);
        let canonical = WorldPosition {
            map: 0,
            point: Vec3::new(10., 20., 0.),
            orientation: 0.,
        };
        let motion = |mover, flags, point, orientation| (mover, flags, 1, point, orientation);
        let local = Vec3::new(11., 20., 0.);
        assert_eq!(
            validate_attended_player_movement(
                0x0B5,
                motion(player, 1, local, 0.),
                Some(player),
                Some(canonical)
            ),
            Ok(true)
        );
        assert_eq!(
            validate_attended_player_movement(
                0x0EE,
                motion(player, 0, local, 0.),
                Some(player),
                Some(canonical)
            ),
            Ok(false)
        );
        // Neither a direct command nor passive feedback may establish a new
        // position from missing, stale, or invalid coordinate evidence.
        for opcode in [0x0B5, 0x0EE] {
            let flags = if opcode == 0x0B5 { 1 } else { 0 };
            assert!(
                validate_attended_player_movement(
                    opcode,
                    motion(player, flags, local, 0.),
                    Some(player),
                    None
                )
                .is_err()
            );
            assert!(
                validate_attended_player_movement(
                    opcode,
                    motion(EntityId(8), flags, local, 0.),
                    Some(player),
                    Some(canonical)
                )
                .is_err()
            );
            assert!(
                validate_attended_player_movement(
                    opcode,
                    motion(player, flags, Vec3::new(f32::NAN, 0., 0.), 0.),
                    Some(player),
                    Some(canonical)
                )
                .is_err()
            );
            assert!(
                validate_attended_player_movement(
                    opcode,
                    motion(player, flags, local, f32::NAN),
                    Some(player),
                    Some(canonical)
                )
                .is_err()
            );
            let stale = Vec3::new(
                canonical.point.x + MAX_PLAYER_PACKET_DELTA_YARDS + 1.,
                canonical.point.y,
                0.,
            );
            assert!(
                validate_attended_player_movement(
                    opcode,
                    motion(player, flags, stale, 0.),
                    Some(player),
                    Some(canonical)
                )
                .is_err()
            );
            let outside = Vec3::new(MAX_ABS_COORDINATE + 1., 0., 0.);
            assert!(
                validate_attended_player_movement(
                    opcode,
                    motion(player, flags, outside, 0.),
                    Some(player),
                    Some(canonical)
                )
                .is_err()
            );
        }
        assert!(
            validate_attended_player_movement(
                0x0B5,
                motion(player, 0, local, 0.),
                Some(player),
                Some(canonical)
            )
            .is_err()
        );
    }

    #[test]
    fn bot_destination_limits_follow_elapsed_time_and_world_bounds() {
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        assert!(
            validate_movement_position(
                Some(origin),
                Vec3::new(3.0, 0.0, 0.0),
                100,
                MovementSource::Bot
            )
            .is_ok()
        );
        assert!(
            validate_movement_position(
                Some(origin),
                Vec3::new(4.0, 0.0, 0.0),
                100,
                MovementSource::Bot
            )
            .is_err()
        );
        assert!(
            validate_movement_position(
                None,
                Vec3::new(200_001.0, 0.0, 0.0),
                0,
                MovementSource::Bot
            )
            .is_err()
        );
    }

    #[test]
    fn continuous_run_covers_every_tick_and_turn_with_no_extrapolation() {
        let mut projection = ServerMotionProjection::default();
        let id = EntityId(7);
        let mut position = WorldPosition::default();
        let origin = u32::MAX - 500;
        projection.reset_to(id, position, origin);
        for tick in 1..=229 {
            let now = origin.wrapping_add(tick * MOVE_TICK_MS + tick % 4);
            let start = match projection.visual {
                Some(segment) => {
                    assert!(now.wrapping_sub(segment.started_at) < segment.duration_ms);
                    project_segment(segment, now).unwrap()
                }
                None => position,
            };
            position.orientation = if tick <= 150 { 0. } else { tick as f32 * 0.2 };
            position.point.x += 0.7 * position.orientation.cos();
            position.point.y += 0.7 * position.orientation.sin();
            let frame = projection.project(id, position, now, true).unwrap();
            let segment = projection.visual.unwrap();
            assert_eq!(segment.start, start);
            assert_eq!(segment.destination, position);
            assert!(start.point.distance(position.point) <= 0.8);
            let duration_offset = frame.body.len() - 20;
            assert_eq!(
                &frame.body[duration_offset..duration_offset + 4],
                &segment.duration_ms.to_le_bytes()
            );
            assert!(segment.duration_ms <= 120);
        }
        // An actual pause must not stretch the next movement over the gap.
        let previous = position;
        position.point.x += 0.7;
        projection.project(id, position, 30000, true).unwrap();
        let resumed = projection.visual.unwrap();
        assert_eq!(resumed.start.point, previous.point);
        assert_eq!(resumed.duration_ms, VISUAL_DURATION_MS);
    }

    #[test]
    fn explicit_input_interrupts_a_running_visual_on_the_first_written_packet() {
        let id = EntityId(7);
        let now = Instant::now();
        let origin = WorldPosition::default();
        let mut destination = origin;
        destination.point.x = 0.7;
        for (opcode, flags) in [
            (0xB5, 1),
            (0xB6, 2),
            (0xB8, 4),
            (0xB9, 8),
            (0xBC, 16),
            (0xBD, 32),
            (0xBB, 4096),
        ] {
            let mut projection = ServerMotionProjection::default();
            projection.reset_to(id, origin, 0);
            projection.project(id, destination, 100, true).unwrap();
            projection.visual_written(now);
            let pose = project_segment(projection.visual.unwrap(), 150).unwrap();
            assert!(
                validate_attended_player_movement(
                    opcode,
                    (id, flags, 150, pose.point, pose.orientation),
                    Some(id),
                    Some(destination)
                )
                .unwrap()
            );
            let stop = projection
                .accept_player_pose(id, pose, 150, opcode, now + Duration::from_millis(50))
                .unwrap();
            assert_eq!(stop.opcode, 0xDD);
            assert_eq!(stop.body.last(), Some(&1));
            assert_eq!(&stop.body[3..7], &pose.point.x.to_le_bytes());
            assert!(projection.visual.is_none());
            assert!(
                projection
                    .accept_player_pose(id, pose, 151, opcode, now)
                    .is_none()
            );
        }
    }

    #[test]
    fn takeover_never_cancels_unwritten_expired_or_unrelated_motion() {
        let id = EntityId(7);
        let now = Instant::now();
        let origin = WorldPosition::default();
        let mut destination = origin;
        destination.point.x = 0.7;
        for (written, mover, opcode, age) in [
            (false, id, 0xB5, 1),
            (true, id, 0xB5, 120),
            (true, EntityId(8), 0xB5, 1),
            (true, id, 0xEE, 1),
        ] {
            let mut projection = ServerMotionProjection::default();
            projection.reset_to(id, origin, 0);
            projection.project(id, destination, 100, true).unwrap();
            if written {
                projection.visual_written(now);
            }
            assert!(
                projection
                    .accept_player_pose(
                        mover,
                        origin,
                        101,
                        opcode,
                        now + Duration::from_millis(age)
                    )
                    .is_none()
            );
        }
    }

    #[test]
    fn corrected_position_replaces_an_unfinished_spline_before_resume() {
        let mut projection = ServerMotionProjection::default();
        let id = EntityId(7);
        let at = |x| WorldPosition {
            point: Vec3::new(x, 0., 0.),
            ..Default::default()
        };
        projection.reset_to(id, at(0.), 100);
        assert!(projection.project(id, at(0.5), 200, true).is_some());
        let correction = projection.reconcile_stationary(id, at(4.), 225).unwrap();
        assert_eq!(correction.opcode, 0x00DD);
        assert_eq!(&correction.body[3..7], &4f32.to_le_bytes());
        assert_eq!(correction.body.last(), Some(&1));
        assert!(projection.reconcile_stationary(id, at(4.), 226).is_none());
        assert!(projection.project(id, at(4.5), 325, true).is_some());
        assert_eq!(projection.visual.unwrap().start.point, at(4.).point);
    }

    #[test]
    fn server_motion_projection_emits_monster_move_and_terminal_stop() {
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 0.0,
        };
        let destination = WorldPosition {
            map: 0,
            point: Vec3::new(2.0, 2.0, 3.0),
            orientation: 0.2,
        };
        let mut projection = ServerMotionProjection::default();
        projection.reset_to(EntityId(7), origin, 10);
        assert!(
            projection
                .project(EntityId(7), destination, 30, true)
                .is_none()
        );
        let movement = projection
            .project(EntityId(7), destination, 110, true)
            .unwrap();
        assert_eq!(movement.opcode, 0x00DD);
        assert!(movement.body.len() > 30);
        let stop = projection.stop(EntityId(7), destination).unwrap();
        assert_eq!(stop.opcode, 0x00DD);
        assert_eq!(stop.body.last(), Some(&1));
    }
}
