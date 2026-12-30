mod gameplay;
mod headless_auction;
mod headless_social;
mod headless_taxi;
mod headless_trade;
mod packet;
mod protocol_observations;

use crate::{
    auth::{
        limits::{AdmissionController, AdmissionLimits},
        login::{ConfiguredCredential, UpstreamAuthConfig, upstream_login},
    },
    configured_session::{ConfiguredSessionActor, SessionMessage, state::ConfiguredSessionState},
    framing::{
        ClientFrame,
        client_edge::{read_client_frame, write_client_frame},
        upstream_edge::{read_server_frame, write_server_frame},
    },
    transparent_session::relay::relay as transparent_relay,
    warden::{client::WardenClient, relay::WardenBridge},
};
use anyhow::{Context, Result, bail};
use gameplay::*;
use protocol_observations::*;
use sha1::{Digest, Sha1};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::OpenOptions,
    io::Write as _,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{RwLock, broadcast, mpsc, oneshot, watch},
};
use wow_control_proto::{ProxyToWorker, SupervisorCommand, WorkerToProxy};
#[cfg(test)]
use wow_domain::Vec3;
use wow_domain::{
    AccountId, EntityId, GameplayCommand, LaneId, MissionId, QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID,
    WorkerGeneration, WorldPosition,
};
use wow_infra::logging::structured::{DiagnosticLogger, DiagnosticStream, diagnostic_path};
use wow_login_messages::Message as _;
use wow_login_messages::{
    all::ProtocolVersion,
    helper::{
        tokio_expect_client_message, tokio_expect_client_message_protocol,
        tokio_expect_server_message_protocol,
    },
    version_8::{CMD_REALM_LIST_Client, CMD_REALM_LIST_Server, Realm, RealmCategory, RealmType},
};
use wow_srp::{normalized_string::NormalizedString, wrath_header::ProofSeed};
use wow_state::{LocalMovementPrediction, ProtocolObservation, position::MovementProvenance};
use wow_tentacli_adapter::runtime::{ObjectObservationRuntime, login_verify_world, new_world};
use wow_world_messages::Message as _;
use wow_world_messages::wrath::{
    CMSG_AUTH_SESSION, CMSG_WARDEN_DATA, ClientMessage as _, SMSG_AUTH_CHALLENGE,
    SMSG_LOOT_CLEAR_MONEY, SMSG_WARDEN_DATA, ServerMessage as _,
    tokio_expect_client_message as world_expect_client_message,
    tokio_expect_server_message as world_expect_server_message,
};

/// Track loot responses only for targets that the bot explicitly activated for looting.
/// Game-object use can open a loot window just like a corpse loot request.
#[cfg(test)]
fn bot_loot_target_for_command(command: &GameplayCommand) -> Option<EntityId> {
    wow_control_proto::physical_loot_request(command).map(|(target, _)| target)
}

fn processing_loot_type(command: &GameplayCommand) -> Option<u8> {
    match wow_control_proto::physical_loot_request(command)?.1 {
        wow_control_proto::PhysicalLootKind::Processing { loot_type } => Some(loot_type),
        _ => None,
    }
}

fn expected_bot_loot(
    target: Option<EntityId>,
    kind: wow_control_proto::PhysicalLootKind,
    guid: u64,
    loot_type: u8,
) -> bool {
    target == Some(EntityId(guid)) && (loot_type == 0 || kind.supports_open_type(loot_type))
}

fn expected_bot_release(target: Option<EntityId>, body: &[u8]) -> bool {
    target.is_some_and(|target| {
        body.len() == 9 && body[..8] == target.0.to_le_bytes() && body[8] == 1
    })
}

fn gameobject_report_use_for_command(command: &GameplayCommand) -> Option<(EntityId, ClientFrame)> {
    match command {
        GameplayCommand::CastGameObject {
            target,
            report_use: true,
            ..
        } => Some((
            *target,
            ClientFrame {
                opcode: 0x0481,
                body: target.0.to_le_bytes().to_vec(),
            },
        )),
        _ => None,
    }
}

#[cfg(test)]
fn rejected_loot_target_without_response(
    target: Option<EntityId>,
    response_seen: bool,
) -> Option<EntityId> {
    if response_seen { None } else { target }
}

const BOT_LOOT_OPEN_TIMEOUT: Duration = Duration::from_secs(6);
const BOT_LOOT_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

struct BotLootLease {
    kind: wow_control_proto::PhysicalLootKind,
    admission: Option<crate::configured_session::AdmissionIdentity>,
    direct_loot_action: Option<wow_domain::ActionId>,
    quarantined: bool,
    // The lease belongs to this actual socket. Semantic retirement never
    // proves that the old physical request/window closed.
    authority_retired: bool,
    manual_ambiguous: bool,
    // A matching nonzero response with unsupported kind or malformed shape
    // may represent an occupied server window. No exact terminal lineage.
    unclassified_response: bool,
    target: EntityId,
    processing_type: Option<u8>,
    owner: wow_domain::OwnershipGeneration,
    movement: wow_domain::MovementEpoch,
    world: u64,
    request_written: bool,
    response_seen: bool,
    opened: bool,
    interrupted: bool,
    collection_interrupted: bool,
    deadline: Option<tokio::time::Instant>,
    release_prepared: bool,
    release_sent: bool,
    release_ambiguous: bool,
    collect: VecDeque<ClientFrame>,
    pending_slots: Vec<u8>,
    pending_money: bool,
    item_collection_confirmed: bool,
}

impl BotLootLease {
    fn for_command(
        command: &GameplayCommand,
        dispatch: &crate::configured_session::GameplayDispatch,
    ) -> Option<Self> {
        let (target, kind) = wow_control_proto::physical_loot_request(command)?;
        let (owner, movement, _, world) = dispatch.bot_stamp()?;
        let direct_loot_action = match (command, dispatch) {
            (
                GameplayCommand::Loot(_),
                crate::configured_session::GameplayDispatch::BotAction { action_id, .. },
            ) => *action_id,
            _ => None,
        };
        Some(Self {
            kind,
            admission: dispatch.admission_identity(),
            direct_loot_action,
            quarantined: false,
            authority_retired: false,
            manual_ambiguous: false,
            unclassified_response: false,
            target,
            processing_type: processing_loot_type(command),
            owner,
            movement,
            world,
            request_written: false,
            response_seen: false,
            opened: false,
            interrupted: false,
            collection_interrupted: false,
            deadline: None,
            release_prepared: false,
            release_sent: false,
            release_ambiguous: false,
            collect: VecDeque::new(),
            pending_slots: Vec::new(),
            pending_money: false,
            item_collection_confirmed: false,
        })
    }

    fn semantic_key(&self) -> Option<wow_control_proto::LootAdmissionKey> {
        self.admission
            .map(|identity| identity.loot_key(self.target, self.kind))
    }

    fn semantic_initial_eligible(&self) -> bool {
        self.request_written
            && !self.response_seen
            && !self.opened
            && !self.interrupted
            && !self.quarantined
            && !self.authority_retired
            && !self.manual_ambiguous
    }

    fn physical_snapshot(&self) -> Option<wow_control_proto::PhysicalLootLease> {
        self.request_written
            .then_some(wow_control_proto::PhysicalLootLease {
                target: self.target,
                kind: self.kind,
                action: self.admission.map(|key| key.action),
                sequence: self.admission.map(|key| key.sequence),
                action_worker: self.admission.map(|key| key.scope.worker),
                owner: self.owner,
                epoch: self.movement,
                world: self.world,
                response_seen: self.response_seen,
                opened: self.opened,
                release_written: self.release_sent,
                release_ambiguous: self.release_ambiguous,
                quarantined: self.quarantined,
                authority_retired: self.authority_retired,
                manual_ambiguous: self.manual_ambiguous,
            })
    }

    fn request_written(&mut self, now: tokio::time::Instant) {
        if !self.request_written {
            self.request_written = true;
            self.deadline = Some(now + BOT_LOOT_OPEN_TIMEOUT);
        }
    }

    fn release_written(&mut self, now: tokio::time::Instant) {
        self.release_prepared = false;
        self.release_sent = true;
        self.deadline = Some(now + BOT_LOOT_RELEASE_TIMEOUT);
        // A previously written slot/money request without terminal evidence
        // may still produce an untagged release indication. Preserve this
        // uncertainty even if later collection observations arrive.
        self.release_ambiguous |= !self.pending_slots.is_empty() || self.pending_money;
    }

    fn collection_written(&mut self, frame: &ClientFrame) {
        match (frame.opcode, frame.body.as_slice()) {
            (0x015E, []) => self.pending_money = true,
            (0x0108, [slot]) => self.pending_slots.push(*slot),
            _ => {}
        }
    }

    fn collection_observed(&mut self, opcode: u32, body: &[u8]) {
        match (opcode, body) {
            (0x0162, [slot]) => {
                if let Some(index) = self
                    .pending_slots
                    .iter()
                    .position(|pending| pending == slot)
                {
                    self.pending_slots.swap_remove(index);
                    self.item_collection_confirmed = true;
                }
            }
            (SMSG_LOOT_CLEAR_MONEY::OPCODE, []) => self.pending_money = false,
            _ => {}
        }
    }

    fn collection_complete(&self) -> bool {
        self.collect.is_empty()
            && self.pending_slots.is_empty()
            && !self.pending_money
            && !self.collection_interrupted
    }

    fn expire_reconciliation(&mut self, now: tokio::time::Instant) {
        if self.deadline.is_some_and(|deadline| now >= deadline)
            && (!self.response_seen || self.release_sent)
        {
            self.quarantined = true;
            self.interrupted = true;
            self.collection_interrupted = true;
            self.collect.clear();
            self.deadline = None;
        }
    }

    fn release_indication_is_terminal(&mut self, now: tokio::time::Instant) -> bool {
        self.expire_reconciliation(now);
        if self.opened && self.release_sent && self.release_ambiguous {
            // Same GUID does not identify the earlier request versus cleanup.
            // Keep the physical fence; never emit confirmed closure or another
            // cleanup write on this ambiguous observation.
            self.quarantined = true;
            self.interrupted = true;
            self.collection_interrupted = true;
            return false;
        }
        if !self.opened
            || self.release_sent
            || (self.processing_type.is_some()
                && self.item_collection_confirmed
                && self.collection_complete())
        {
            return true;
        }
        // A release indication may report a failed slot request without closing
        // the actual server window. Stop collection and send exact cleanup.
        self.collection_interrupted = true;
        self.interrupt(now);
        false
    }

    fn blocks_taxi(&self) -> bool {
        self.physical_snapshot()
            .is_some_and(|lease| lease.blocks_taxi())
    }

    // Irreversible semantic retirement. Retain socket-local physical evidence
    // until explicit correlated settlement, without sending any
    // further collection or cleanup under an obsolete authority.
    fn retire_authority(&mut self, _now: tokio::time::Instant) -> bool {
        if self.authority_retired {
            return false;
        }
        self.authority_retired = true;
        self.interrupted = true;
        self.collection_interrupted = true;
        self.collect.clear();
        self.opened
    }

    fn matching_supported_response(&mut self, body: &[u8]) -> Option<LootResponse> {
        let response = parse_loot_response(body);
        if response.as_ref().is_some_and(|response| {
            expected_bot_loot(
                Some(self.target),
                self.kind,
                response.guid,
                response.loot_type,
            )
        }) {
            return response;
        }
        if body.get(..8) == Some(self.target.0.to_le_bytes().as_slice())
            && body.get(8).is_some_and(|kind| *kind != 0)
        {
            self.deadline = None;
            self.unclassified_response = true;
            self.response_seen = true;
            // Only a fully parsed stock-shaped nonzero response can establish
            // an actual open observation; a malformed header means uncertainty.
            self.opened |= response.is_some_and(|response| response.loot_type != 0);
            self.quarantined = true;
            self.interrupted = true;
            self.collection_interrupted = true;
            self.collect.clear();
        }
        None
    }

    fn observe_retired(&mut self, opcode: u32, body: &[u8], _now: tokio::time::Instant) -> bool {
        if self.unclassified_response {
            return false;
        }
        match opcode {
            0x0160 => {
                let Some(response) = self.matching_supported_response(body) else {
                    return false;
                };
                if response.loot_type != 0 {
                    self.opened = true;
                    self.response_seen = true;
                    self.deadline = None;
                    return false;
                }
                // Only an unambiguous initial negative can settle a retired
                // unanswered request. Do not interpret later errors as closure.
                !self.manual_ambiguous && !self.opened && !self.response_seen
            }
            0x0161 if expected_bot_release(Some(self.target), body) => {
                // A manual write may have opened the same GUID, or introduced
                // untagged collection/release evidence. Do not guess lineage.
                !self.manual_ambiguous
                    && (!self.opened || (self.release_sent && !self.release_ambiguous))
            }
            0x0161
                if self.manual_ambiguous
                    && self.authority_retired
                    && body.len() == 9
                    && body[8] == 1
                    && body.get(..8) != Some(self.target.0.to_le_bytes().as_slice()) =>
            {
                // A confirmed release for a different GUID proves the server
                // moved past and closed the player's loot window.
                true
            }
            _ => false,
        }
    }

    fn is_current(&self, owner: crate::ownership::OwnershipSnapshot, world: u64) -> bool {
        !self.authority_retired
            && owner.permits(crate::ownership::ClientKind::Bot)
            && self.owner == owner.generation
            && self.movement == owner.movement_epoch
            && self.world == world
    }

    fn open(&mut self, response: &LootResponse, now: tokio::time::Instant) {
        self.expire_reconciliation(now);
        self.deadline = None;
        self.response_seen = true;
        self.opened = response.loot_type != 0;
        if !self.opened {
            return;
        }
        self.collection_interrupted |= response.unavailable_slots;
        if self.interrupted {
            return;
        }
        if response.gold > 0 {
            self.collect.push_back(ClientFrame {
                opcode: 0x015E,
                body: vec![],
            });
        }
        self.collect
            .extend(response.slots.iter().map(|&slot| ClientFrame {
                opcode: 0x0108,
                body: vec![slot],
            }));
    }

    fn interrupt(&mut self, _now: tokio::time::Instant) {
        if self.interrupted {
            return;
        }
        self.interrupted = true;
        self.collection_interrupted |= !self.response_seen || !self.collection_complete();
        self.collect.clear();
    }

    fn visibly_looting(&self) -> bool {
        self.opened && !self.interrupted
    }

    #[cfg(test)]
    fn initial_failure_action(&self) -> Option<wow_domain::ActionId> {
        rejected_loot_target_without_response(Some(self.target), self.response_seen)?;
        if !self.request_written
            || self.opened
            || self.quarantined
            || self.interrupted
            || self.authority_retired
            || self.manual_ambiguous
        {
            return None;
        }
        self.direct_loot_action
    }

    #[cfg(test)]
    fn failed_open_observation(&self) -> Option<ProtocolObservation> {
        self.initial_failure_action()
            .map(|action| ProtocolObservation::LootReleasedWithoutWindow {
                target: self.target,
                action,
            })
    }

    #[cfg(test)]
    fn close_observation(&self) -> Option<ProtocolObservation> {
        if !self.opened {
            return None;
        }
        Some(if !self.collection_complete() {
            ProtocolObservation::LootInterrupted {
                target: self.target,
                server_confirmed: true,
            }
        } else {
            ProtocolObservation::LootClosed {
                ownership: wow_state::observation::LootOwnership::Bot,
            }
        })
    }

    fn ready_to_write(&self) -> bool {
        !self.authority_retired
            && !self.unclassified_response
            && self.opened
            && !self.release_sent
            && !self.release_prepared
            // Never issue the next collection or ordinary release on silence.
            // Explicit interruption may request exact cleanup, preserving ambiguity.
            && (self.interrupted || (self.pending_slots.is_empty() && !self.pending_money))
    }

    fn take_due(&mut self, now: tokio::time::Instant) -> Option<ClientFrame> {
        self.expire_reconciliation(now);
        if !self.ready_to_write() {
            return None;
        }
        if let Some(frame) = self.collect.pop_front() {
            return Some(frame);
        }
        self.collection_interrupted |= !self.collection_complete();
        self.release_prepared = true;
        Some(ClientFrame {
            opcode: 0x015F,
            body: self.target.0.to_le_bytes().to_vec(),
        })
    }
}

fn command_interrupts_bot_loot(command: &GameplayCommand) -> bool {
    matches!(
        command,
        GameplayCommand::Attack(_)
            | GameplayCommand::MoveTo(_)
            | GameplayCommand::ReleaseSpirit
            | GameplayCommand::SelfResurrect { .. }
            | GameplayCommand::ReclaimCorpse { .. }
    ) || matches!(command, GameplayCommand::Cast { spell, .. }
            if wow_policy::combat::spells::metadata(*spell).is_some_and(|spell| spell.attack_spell))
}

// Called only after the incoming bot dispatch passes its existing ownership,
// world and sequence fences and while the same write gate is held.
fn interrupt_bot_loot(
    current: &mut Option<BotLootLease>,
    owner: crate::ownership::OwnershipSnapshot,
    world: u64,
    now: tokio::time::Instant,
) -> Option<ClientFrame> {
    let lease = current
        .as_mut()
        .filter(|lease| lease.is_current(owner, world))?;
    lease.interrupt(now);
    lease.take_due(now)
}

// Both relays share physical admission. The physical lease is socket-local,
// so changing semantic owner/world cannot permit a replacement or taxi.
/// A correlated taxi request fences movements and gameplay that can conflict
/// with a server-owned flight, not independent read-only data or local control.
fn taxi_blocks_dispatch(
    pending: bool,
    server_flight_known: bool,
    dispatch: &crate::configured_session::GameplayDispatch,
) -> bool {
    if !pending && !server_flight_known {
        return false;
    }
    if matches!(
        dispatch.command(),
        GameplayCommand::QueryCorpse
            | GameplayCommand::QueryQuestGivers
            | GameplayCommand::QueryQuest { .. }
            | GameplayCommand::QueryItem { .. }
            | GameplayCommand::BattlegroundStatus
    ) {
        return false;
    }
    // An explicit player handoff may stop previously-owned ordinary movement
    // while no server flight is known. Once a flight is observed, local
    // ownership still changes immediately; never send a conflicting spline stop.
    if dispatch.is_proxy_handoff_stop() && !server_flight_known {
        return false;
    }
    true
}

fn bot_loot_blocks_admission(
    current: Option<&BotLootLease>,
    loot_capable: bool,
    taxi: bool,
) -> bool {
    current.is_some_and(|lease| loot_capable || (taxi && lease.blocks_taxi()))
}

// Stock targeted spell forms emitted by the existing skinning, gathering,
// quest-object, profession processing and fishing encoders. This detects
// potential competing loot intent, not successful cast or a server window.
// Unsupported flag/target extensions are not guessed.
fn known_manual_loot_cast(body: &[u8]) -> bool {
    use wow_domain::binary::u32_le_at;
    use wow_domain::gathering::{SKINNING_SPELLS, is_processing_spell, is_resource_spell};
    let Some(spell) = u32_le_at(body, 1) else {
        return false;
    };
    if body.get(5) != Some(&0) {
        return false;
    }
    let expected_mask =
        if SKINNING_SPELLS.contains(&spell) || spell == wow_domain::fishing::SPELL_ID {
            0x0000_0002
        } else if is_resource_spell(spell) || spell == QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID {
            0x0000_0800
        } else if is_processing_spell(spell) {
            0x0000_0010
        } else {
            return false;
        };
    if u32_le_at(body, 6) != Some(expected_mask) {
        return false;
    }
    let mut cursor = 10;
    packet::read_packed_guid(body, &mut cursor).is_some_and(|guid| guid != 0)
        && cursor == body.len()
}

fn manual_loot_mutation(frame: &ClientFrame) -> bool {
    matches!(
        frame.opcode,
        0x015D | 0x015F | 0x00B1 | 0x012F | 0x00AB | 0x0481 | 0x015E | 0x0108
    ) || (frame.opcode == 0x012E && known_manual_loot_cast(&frame.body))
}

fn record_manual_loot_write(current: &mut Option<BotLootLease>, frame: &ClientFrame) {
    if let Some(lease) = current.as_mut().filter(|_| manual_loot_mutation(frame)) {
        lease.retire_authority(tokio::time::Instant::now());
        lease.manual_ambiguous = true;
    }
}

fn emit_loot_semantic(session: &SessionSender, event: wow_control_proto::LootSemanticEvent) {
    if session
        .writer
        .is_none_or(|writer| writer.0 != event.key.writer)
    {
        return;
    }
    if session
        .try_send(SessionMessage::LootSemantic(event))
        .is_err()
    {
        tracing::warn!(action=?event.key.action, writer=event.key.writer, phase=?event.phase,
            "exact loot semantic event unavailable; worker must retain uncertainty");
    }
}

fn emit_lease_semantic(
    account: &AccountRuntime,
    lease: &BotLootLease,
    phase: wow_control_proto::LootSemanticPhase,
) {
    if let Some(key) = lease.semantic_key() {
        emit_loot_semantic(
            &account.session_tx,
            wow_control_proto::LootSemanticEvent { key, phase },
        );
    }
}

fn install_written_bot_loot(
    account: &AccountRuntime,
    current: &mut Option<BotLootLease>,
    mut lease: BotLootLease,
    writer: crate::configured_session::WriterSessionId,
) {
    lease.request_written(tokio::time::Instant::now());
    account
        .writer_sessions
        .update_physical_loot(writer, lease.physical_snapshot());
    if let Some(physical_revision) = account.writer_sessions.physical_revision(writer) {
        emit_lease_semantic(
            account,
            &lease,
            wow_control_proto::LootSemanticPhase::PrimaryWritten { physical_revision },
        );
    }
    *current = Some(lease);
}

fn retire_bot_loot_authority(account: &AccountRuntime, lease: &mut BotLootLease) {
    let already_retired = lease.authority_retired;
    lease.retire_authority(tokio::time::Instant::now());
    if let Some(writer) = account.session_tx.writer {
        account
            .writer_sessions
            .update_physical_loot(writer, lease.physical_snapshot());
    }
    if !already_retired && lease.request_written {
        emit_lease_semantic(
            account,
            lease,
            wow_control_proto::LootSemanticPhase::AuthorityRevoked,
        );
    }
}

async fn abandon_bot_loot(account: &AccountRuntime, current: &mut Option<BotLootLease>) {
    if let Some(lease) = current.as_mut() {
        retire_bot_loot_authority(account, lease);
    }
}

const SMSG_STANDSTATE_UPDATE: u16 = 0x029D;
const UNIT_STAND_STATE_STAND: u8 = 0;
const UNIT_STAND_STATE_KNEEL: u8 = 8;

async fn sync_bot_loot_visual_kneel<W: tokio::io::AsyncWrite + Unpin>(
    should_kneel: bool,
    kneeling: &mut bool,
    writer: &mut W,
    encoder: &mut wow_srp::wrath_header::ServerEncrypterHalf,
) -> Result<()> {
    if *kneeling == should_kneel {
        return Ok(());
    }
    let frame = crate::framing::ServerFrame {
        opcode: SMSG_STANDSTATE_UPDATE,
        body: vec![if should_kneel {
            UNIT_STAND_STATE_KNEEL
        } else {
            UNIT_STAND_STATE_STAND
        }],
    };
    write_server_frame(writer, encoder, &frame).await?;
    *kneeling = should_kneel;
    Ok(())
}

async fn wait_optional_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

async fn observe_bot_loot(
    account: &AccountRuntime,
    world: u64,
    current: &mut Option<BotLootLease>,
    opcode: u32,
    body: &[u8],
) -> bool {
    let Some(lease) = current.as_mut().filter(|lease| lease.request_written) else {
        return false;
    };
    lease.expire_reconciliation(tokio::time::Instant::now());
    if !lease.is_current(*account.ownership_state.borrow(), world) {
        // No stale semantic observation, automation, or human packet
        // suppression. Only independently correlated physical evidence can
        // retire the socket-local barrier.
        retire_bot_loot_authority(account, lease);
        if lease.observe_retired(opcode, body, tokio::time::Instant::now()) {
            *current = None;
        }
        if let Some(writer) = account.session_tx.writer {
            account.writer_sessions.update_physical_loot(
                writer,
                current.as_ref().and_then(BotLootLease::physical_snapshot),
            );
        }
        return false;
    }
    let now = tokio::time::Instant::now();
    if lease.unclassified_response {
        return false;
    }
    match opcode {
        0x0160 => {
            let Some(response) = lease.matching_supported_response(body) else {
                if lease.unclassified_response
                    && let Some(writer) = account.session_tx.writer
                {
                    account
                        .writer_sessions
                        .update_physical_loot(writer, lease.physical_snapshot());
                }
                return false;
            };
            if !lease.response_seen {
                if response.loot_type == 0 {
                    // Exact physical settlement and actual error. Only an
                    // eligible modern key may carry a semantic rejection.
                    tracing::info!(
                        account=%account.config.account_name,
                        writer=?account.session_tx.writer,
                        world=lease.world, owner=?lease.owner, epoch=?lease.movement,
                        target=?lease.target, action=?lease.direct_loot_action,
                        error=?response.error, interrupted=lease.interrupted,
                        quarantined=lease.quarantined,
                        "initial loot type-zero rejection settled local physical request only"
                    );
                    // Exact initial negative: a physical request is settled,
                    // not an opened or completed worker inventory window.
                    let semantic_key = lease
                        .semantic_key()
                        .filter(|_| lease.semantic_initial_eligible());
                    *current = None;
                    if let Some(writer) = account.session_tx.writer {
                        account.writer_sessions.update_physical_loot(writer, None);
                        if let Some((key, physical_revision)) =
                            semantic_key.zip(account.writer_sessions.physical_revision(writer))
                        {
                            emit_loot_semantic(
                                &account.session_tx,
                                wow_control_proto::LootSemanticEvent {
                                    key,
                                    phase: wow_control_proto::LootSemanticPhase::InitialRejected {
                                        physical_revision,
                                        form: wow_control_proto::LootInitialRejection::TypeZero {
                                            error: response.error,
                                        },
                                    },
                                },
                            );
                        }
                    }
                    return true;
                }
                lease.open(&response, now);
                if let Some(writer) = account.session_tx.writer {
                    account
                        .writer_sessions
                        .update_physical_loot(writer, lease.physical_snapshot());
                }
                if !lease.interrupted
                    && let Some(physical_revision) = account
                        .session_tx
                        .writer
                        .and_then(|writer| account.writer_sessions.physical_revision(writer))
                {
                    emit_lease_semantic(
                        account,
                        lease,
                        wow_control_proto::LootSemanticPhase::OpenObserved {
                            physical_revision,
                            loot_type: response.loot_type,
                        },
                    );
                }
            } else if response.loot_type == 0 && lease.opened {
                lease.collection_interrupted = true;
                lease.interrupt(now);
            }
            true
        }
        0x0161 if expected_bot_release(Some(lease.target), body) => {
            if !lease.release_indication_is_terminal(now) {
                return true;
            }
            // Initial release-form rejection and actual opened-window
            // cleanup are disjoint. A physical-only initial terminal never
            // fabricates a semantic interruption/close.
            let semantic_key = lease
                .semantic_key()
                .filter(|_| lease.opened || lease.semantic_initial_eligible());
            let opened = lease.opened;
            let collection_complete = lease.collection_complete();
            *current = None;
            if let Some(writer) = account.session_tx.writer {
                account.writer_sessions.update_physical_loot(writer, None);
                if let Some((key, physical_revision)) =
                    semantic_key.zip(account.writer_sessions.physical_revision(writer))
                {
                    let phase = if opened {
                        wow_control_proto::LootSemanticPhase::Closed {
                            physical_revision,
                            collection_complete,
                        }
                    } else {
                        wow_control_proto::LootSemanticPhase::InitialRejected {
                            physical_revision,
                            form: wow_control_proto::LootInitialRejection::ReleaseForm,
                        }
                    };
                    emit_loot_semantic(
                        &account.session_tx,
                        wow_control_proto::LootSemanticEvent { key, phase },
                    );
                }
            }
            true
        }
        0x0162 | 0x0163 | SMSG_LOOT_CLEAR_MONEY::OPCODE if lease.opened => {
            lease.collection_observed(opcode, body);
            true
        }
        _ => false,
    }
}

async fn write_bot_loot_frame<W: tokio::io::AsyncWrite + Unpin>(
    shared: &SharedRuntime,
    name: &str,
    writer: &mut W,
    encoder: &mut wow_srp::wrath_header::ClientEncrypterHalf,
    frame: &ClientFrame,
) -> Result<()> {
    log_loot_wire_packet(name, "bot_to_server", frame.opcode, &frame.body);
    shared
        .action_logs
        .packet(name, "proxy", "C2S", frame.opcode, &frame.body)
        .await;
    write_client_frame(writer, encoder, frame).await
}

// Shared primary write boundary after an optional awaited loot cleanup.
// Claim the immutable identity after the actual relay's current writer and
// unique sequence checks. Receipt availability never gates gameplay.
fn begin_admission_delivery(
    account: &AccountRuntime,
    dispatch: &crate::configured_session::GameplayDispatch,
    writer_session: crate::configured_session::WriterSessionId,
) -> Option<crate::configured_session::admission_receipts::AdmissionDelivery> {
    let identity = dispatch.admission_identity()?;
    let crate::configured_session::GameplayDispatch::BotAction {
        writer,
        action_id: Some(action),
        generation,
        movement_epoch,
        sequence,
        world_generation,
        ..
    } = dispatch
    else {
        return None;
    };
    let scope = identity.scope;
    if scope.account != account.config.account
        || scope.lane != account.config.lane
        || Some(scope.worker) != account.config.worker
        || scope.writer != writer_session
        || *writer != writer_session
        || scope.world != *world_generation
        || scope.owner != *generation
        || scope.epoch != *movement_epoch
        || identity.action != *action
        || identity.sequence != *sequence
    {
        return None;
    }
    let delivery = crate::configured_session::admission_receipts::AdmissionDelivery::new(
        account.admission_receipts.clone(),
        identity,
        account.admission_diagnostics.clone(),
    );
    Some(
        if let Some((target, kind)) = wow_control_proto::physical_loot_request(dispatch.command()) {
            let key = identity.loot_key(target, kind);
            let session = account.session_tx.clone();
            delivery.with_loot_terminal_sink(move |phase| {
                emit_loot_semantic(
                    &session,
                    wow_control_proto::LootSemanticEvent { key, phase },
                )
            })
        } else if let GameplayCommand::TrainerBuy { trainer, spell } = dispatch.command() {
            let key = identity.trainer_key(*trainer, *spell);
            let session = account.session_tx.clone();
            delivery.with_trainer_terminal_sink(move |phase| {
                // Both relays call the shared write boundary synchronously.
                // Queue this event on the same SessionSender before the relay
                // can read and publish subsequent server observations.
                if session.writer.is_some_and(|writer|writer.0==key.writer)
                    && session.try_send(SessionMessage::TrainerAdmission(
                        wow_control_proto::TrainerAdmissionEvent{key,phase})).is_err()
                {
                    tracing::warn!(action=?key.action,?phase,"trainer write evidence unavailable; retain uncertainty");
                }
            })
        } else {
            delivery
        },
    )
}

// Shared primary write boundary after any independent optional cleanup.
// Current scope is revalidated before the writer future can be polled.
async fn write_primary_after_cleanup(
    current: impl FnOnce() -> bool,
    write: impl std::future::Future<Output = Result<()>>,
    mut delivery: Option<&mut crate::configured_session::admission_receipts::AdmissionDelivery>,
    auxiliary_required: bool,
) -> Result<bool> {
    if !current() {
        return Ok(false);
    }
    if let Some(delivery) = delivery.as_mut() {
        delivery.primary_started();
    }
    let result = write.await;
    if let Some(delivery) = delivery.as_mut() {
        delivery.primary_result(result.is_ok(), auxiliary_required);
    }
    result?;
    Ok(true)
}

// Revalidate before the required auxiliary write. A skipped auxiliary
// cannot undo the primary write or establish a complete transport receipt.
async fn write_required_auxiliary(
    current: impl FnOnce() -> bool,
    write: impl std::future::Future<Output = Result<()>>,
    mut delivery: Option<&mut crate::configured_session::admission_receipts::AdmissionDelivery>,
) -> Result<bool> {
    if !current() {
        if let Some(delivery) = delivery.as_mut() {
            delivery.auxiliary_result(false);
        }
        return Ok(false);
    }
    let result = write.await;
    if let Some(delivery) = delivery.as_mut() {
        delivery.auxiliary_result(result.is_ok());
    }
    result?;
    Ok(true)
}

macro_rules! write_due_bot_loot {
    ($lease:expr, $account:expr, $shared:expr, $world:expr, $writer:expr, $encoder:expr) => {{
        if let Some(lease) = $lease.as_mut() {
            let movement_guard = $account.movement_gate.clone().lock_owned().await;
            if !lease.is_current(*$account.ownership_state.borrow(), $world) {
                drop(movement_guard);
                abandon_bot_loot(&$account, &mut $lease).await;
                Ok(())
            } else if let Some(frame) = lease.take_due(tokio::time::Instant::now()) {
                let name = &$account.config.account_name;
                let result = write_bot_loot_frame(&$shared, name, $writer, $encoder, &frame).await;
                if result.is_ok() {
                    if frame.opcode == 0x015F {
                        lease.release_written(tokio::time::Instant::now());
                    } else {
                        lease.collection_written(&frame);
                    }
                }
                result
            } else {
                Ok(())
            }
        } else {
            Ok(())
        }
    }};
}

/// Tracks only server-originated relocation. Normal acknowledgement still
/// follows the existing attended/headless protocol paths.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum AttendedTransfer {
    #[default]
    None,
    Near,
    FarPending,
    FarAwaitingClientAck,
}

impl AttendedTransfer {
    fn holds_bot_actions(self) -> bool {
        self != Self::None
    }

    fn can_finish_far(self, frame: &ClientFrame) -> bool {
        self == Self::FarAwaitingClientAck && frame.opcode == 0x00DC && frame.body.is_empty()
    }
}

fn headless_near_transfer_starts(
    player: Option<EntityId>,
    mover: EntityId,
    position_known: bool,
    world_transfer_pending: bool,
) -> bool {
    player == Some(mover) && position_known && !world_transfer_pending
}

fn headless_near_transfer_can_finish(
    pending: Option<PendingNearTeleport>,
    request: NearTeleportRequest,
    session: u64,
    world: u64,
) -> bool {
    pending.is_some_and(|pending| {
        !pending.ambiguous
            && pending.request == request
            && pending.session == session
            && pending.world == world
            && pending.position.is_some()
    })
}

const NEAR_TRANSFER_ACK_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
struct PendingNearTeleport {
    request: NearTeleportRequest,
    position: Option<WorldPosition>,
    session: u64,
    world: u64,
    deadline: tokio::time::Instant,
    timed_out: bool,
    ambiguous: bool,
}

impl PendingNearTeleport {
    fn new(
        request: NearTeleportRequest,
        origin: Option<WorldPosition>,
        session: u64,
        world: u64,
        now: tokio::time::Instant,
    ) -> Self {
        Self {
            request,
            position: origin.map(|origin| WorldPosition {
                map: origin.map,
                point: request.point,
                orientation: request.orientation,
            }),
            session,
            world,
            deadline: now + NEAR_TRANSFER_ACK_WAIT,
            timed_out: false,
            ambiguous: false,
        }
    }

    fn register(current: &mut Option<Self>, next: Self) {
        if let Some(previous) = current.as_mut()
            && previous.session == next.session
            && previous.world == next.world
        {
            // A repeated identical request does not renew the deadline. Two
            // distinct outstanding requests are not distinguishable by ACK.
            if previous.request != next.request || previous.position != next.position {
                previous.ambiguous = true;
            }
        } else {
            *current = Some(next);
        }
    }

    fn wait_deadline(self) -> Option<tokio::time::Instant> {
        (!self.timed_out).then_some(self.deadline)
    }

    fn expire(&mut self, now: tokio::time::Instant) -> bool {
        if !self.timed_out && now >= self.deadline {
            self.timed_out = true;
            return true;
        }
        false
    }

    fn validate(
        self,
        body: &[u8],
        session: u64,
        world: u64,
        player: Option<EntityId>,
        controlled: Option<EntityId>,
    ) -> Result<(EntityId, u32, u32), &'static str> {
        if self.session != session || self.world != world || self.ambiguous {
            return Err("near-teleport acknowledgement has no unique current correction");
        }
        validate_near_teleport_ack(body, Some(self.request.mover), player, controlled)
    }

    fn committed_pose(
        self,
        write_succeeded: bool,
        client_time: u32,
    ) -> Option<(EntityId, WorldPosition, u32, u32)> {
        if !write_succeeded || self.ambiguous {
            return None;
        }
        self.position.map(|position| {
            (
                self.request.mover,
                position,
                self.request.flags,
                client_time,
            )
        })
    }
}

fn validate_near_teleport_ack(
    body: &[u8],
    expected: Option<EntityId>,
    player_guid: Option<EntityId>,
    controlled_mover: Option<EntityId>,
) -> Result<(EntityId, u32, u32), &'static str> {
    let decoded =
        decode_near_teleport_ack(body).ok_or("malformed near-teleport acknowledgement")?;
    if expected != Some(decoded.0) {
        return Err("near-teleport acknowledgement does not match pending correction");
    }
    if player_guid != Some(decoded.0) && controlled_mover != Some(decoded.0) {
        return Err("near-teleport acknowledgement mover is not controlled by this session");
    }
    Ok(decoded)
}

fn encode_body_hex(body: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(body.len().saturating_mul(2));
    for byte in body {
        encoded.push(HEX[usize::from(byte >> 4)] as char);
        encoded.push(HEX[usize::from(byte & 0x0F)] as char);
    }
    encoded
}

fn log_loot_wire_packet(account: &str, direction: &str, opcode: u32, body: &[u8]) {
    if !matches!(opcode, 0x0108 | 0x015D..=0x015F | 0x0160..=0x0163 | SMSG_LOOT_CLEAR_MONEY::OPCODE)
    {
        return;
    }
    let packet_guid = body
        .get(..8)
        .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        .map(u64::from_le_bytes);
    let release_confirmed = (opcode == 0x0161).then(|| body.get(8).copied()).flatten();
    let body_hex = encode_body_hex(body);
    tracing::info!(
        account,
        direction,
        opcode = format_args!("0x{opcode:04X}"),
        body_len = body.len(),
        packet_guid,
        release_confirmed,
        body_hex,
        "loot protocol packet"
    );
}

#[cfg(test)]
mod auth_registry_tests {
    use super::*;

    fn proof(account: &str, client_seed: u32, server_seed: u32, key: &[u8; 40]) -> [u8; 20] {
        let mut hasher = Sha1::new();
        hasher.update(account.to_ascii_uppercase().as_bytes());
        hasher.update([0_u8; 4]);
        hasher.update(client_seed.to_le_bytes());
        hasher.update(server_seed.to_le_bytes());
        hasher.update(key);
        hasher.finalize().into()
    }

    #[tokio::test]
    async fn auth_registry_matches_world_login_to_the_right_key_behind_one_ip() {
        let registry = AuthRegistry::default();
        let ip = IpAddr::from([203, 0, 113, 7]);
        let first = [0x11; 40];
        let second = [0x22; 40];
        registry.put("TEST1", ip, first).await;
        registry.put("TEST2", ip, second).await;

        let matched = registry
            .verify("TEST1", ip, 3, 5, &proof("TEST1", 3, 5, &first))
            .await
            .unwrap();
        assert_eq!(matched.key, first);
        assert!(
            registry
                .verify("TEST1", ip, 3, 5, &proof("TEST1", 3, 5, &first))
                .await
                .is_none()
        );
        assert!(
            registry
                .verify("TEST1", ip, 3, 5, &proof("TEST1", 3, 5, &second))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn expired_unclaimed_login_is_not_a_current_world_session() {
        let registry = AuthRegistry::default();
        let ip = IpAddr::from([203, 0, 113, 7]);
        let key = [55; 40];
        registry.put("TEST", ip, key).await;
        registry.keys.write().await.get_mut("TEST").unwrap()[0].created_at -=
            AuthRegistry::SESSION_TTL + Duration::from_secs(1);
        assert!(
            registry
                .verify("TEST", ip, 3, 5, &proof("TEST", 3, 5, &key))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn auth_registry_rejects_proof_from_a_different_peer_ip() {
        let registry = AuthRegistry::default();
        let ip = IpAddr::from([203, 0, 113, 7]);
        let other_ip = IpAddr::from([203, 0, 113, 8]);
        let key = [0x5a; 40];
        registry.put("TEST1", ip, key).await;

        assert!(
            registry
                .verify("TEST1", other_ip, 3, 5, &proof("TEST1", 3, 5, &key))
                .await
                .is_none()
        );
    }
}

#[derive(Clone, Debug)]
pub struct ProxyRuntimeConfig {
    /// Start listeners, but never spawn an autonomous session manager.
    pub attended_only: bool,
    pub auth_bind: String,
    pub world_bind: String,
    pub transparent_world_bind: String,
    pub advertise_host: String,
    pub upstream_auth_host: String,
    pub upstream_auth_port: u16,
    pub upstream_world_host: String,
    pub upstream_world_port: u16,
    pub realm_name: String,
    pub handshake_timeout: Duration,
    pub max_pre_auth_connections: usize,
    pub max_pre_auth_connections_per_ip: usize,
    pub log_dir: PathBuf,
    pub run_id: String,
    pub warden_client_image: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct ProxyAccountConfig {
    pub account: AccountId,
    pub lane: LaneId,
    pub worker: Option<WorkerGeneration>,
    pub account_name: String,
    pub bot_id: String,
    pub password: String,
    pub character: Option<String>,
    pub memory_database_url_env: String,
    pub debug_enabled: bool,
}

pub struct ManagedLane {
    pub config: ProxyAccountConfig,
    pub worker_rx: Option<mpsc::Receiver<WorkerToProxy>>,
    pub worker_tx: Option<mpsc::Sender<ProxyToWorker>>,
    pub supervisor_tx: mpsc::Sender<SupervisorCommand>,
    pub terminal_commands: mpsc::Receiver<TerminalBotCommand>,
    pub worker_lifecycle: watch::Receiver<crate::configured_session::WorkerLifecycle>,
}

pub struct TerminalBotCommand {
    pub text: String,
    pub attended_only: bool,
    pub reply: oneshot::Sender<Result<Vec<String>, String>>,
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MovementStamp {
    source: MovementVisualSource,
    session_id: u64,
    sequence: u64,
    ownership_generation: u64,
    movement_epoch: u64,
    route_epoch: u64,
    world_generation: u64,
}

#[derive(Clone)]
struct MovementMirror {
    stamp: MovementStamp,
    frame: crate::framing::ServerFrame,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MovementVisualSource {
    Player,
    Bot,
    Server,
    ProxyHandoff,
}

impl MovementStamp {
    fn new(
        source: MovementVisualSource,
        session_id: u64,
        sequence: u64,
        owner: crate::ownership::OwnershipSnapshot,
        route_epoch: u64,
        world_generation: u64,
    ) -> Self {
        Self {
            source,
            session_id,
            sequence,
            ownership_generation: owner.generation.get(),
            movement_epoch: owner.movement_epoch.get(),
            route_epoch,
            world_generation,
        }
    }
}

fn movement_visual_is_current(stamp: MovementStamp, current: MovementStamp) -> bool {
    // The current stamp holds the last accepted sequence for this source.
    // Server corrections remain valid across control changes on the same socket.
    stamp.source == current.source
        && stamp.session_id == current.session_id
        && stamp.world_generation == current.world_generation
        && stamp.sequence > current.sequence
        && (current.source == MovementVisualSource::Server
            || (stamp.ownership_generation == current.ownership_generation
                && stamp.movement_epoch == current.movement_epoch
                && stamp.route_epoch == current.route_epoch))
}

// The bridge publishes and consumes visuals on the same task. Packet sequence
// numbers also cover player input and server corrections. Only replacement
// of an unread visual loses a frame. An unread invalidation contains None.
fn mirror_pending(receiver: &watch::Receiver<Option<MovementMirror>>) -> bool {
    receiver.has_changed().unwrap_or(false) && receiver.borrow().is_some()
}

fn invalidate_movement_mirror(epoch: &mut u64, updates: &watch::Sender<Option<MovementMirror>>) {
    *epoch = epoch.wrapping_add(1).max(1);
    updates.send_replace(None);
}

fn next_movement_sequence(sequence: &mut u64) -> u64 {
    *sequence = sequence.wrapping_add(1).max(1);
    *sequence
}

fn is_server_movement_visual_opcode(opcode: u32) -> bool {
    matches!(opcode, 0x00C7 | 0x00DD | 0x02AE)
}

fn movement_visual_source_is_owned(
    source: MovementVisualSource,
    owner: crate::ownership::OwnershipSnapshot,
) -> bool {
    match source {
        MovementVisualSource::Bot => owner.permits(crate::ownership::ClientKind::Bot),
        MovementVisualSource::ProxyHandoff => owner.mode == crate::ownership::ControlMode::Manual,
        MovementVisualSource::Player | MovementVisualSource::Server => false,
    }
}

fn server_spline_for_mover(opcode: u32, body: &[u8], mover: Option<EntityId>) -> bool {
    matches!(opcode, 0x00DD | 0x02AE)
        && mover.is_some_and(|id| packet::read_packed_guid(body, &mut 0) == Some(id.0))
}

fn is_movement_observation(observation: &ProtocolObservation) -> bool {
    matches!(
        observation,
        ProtocolObservation::PlayerPosition { .. } | ProtocolObservation::ControlledMover { .. }
    )
}

async fn register_upstream_writer(
    account: &mut AccountRuntime,
    writer: crate::configured_session::WriterSessionId,
) -> Option<(wow_domain::MovementEpoch, u64)> {
    let (committed, receiver) = oneshot::channel();
    if account
        .session_tx
        .send(SessionMessage::RegisterWriter { writer, committed })
        .await
        .is_err()
    {
        return None;
    }
    let fence = receiver.await.ok()?;
    account.session_tx.writer = Some(writer);
    Some(fence)
}

async fn fence_actor_movement(
    account: &AccountRuntime,
    hold_for_server: bool,
) -> Option<(wow_domain::MovementEpoch, u64)> {
    let (committed, receiver) = oneshot::channel();
    if account
        .session_tx
        .send(SessionMessage::WorldTransition {
            hold_for_server,
            committed,
        })
        .await
        .is_err()
    {
        return None;
    }
    receiver.await.ok()
}

async fn fence_world_movement(
    account: &AccountRuntime,
    world_generation: &mut u64,
    mirror_epoch: &mut u64,
    mirror_updates: &watch::Sender<Option<MovementMirror>>,
    hold_for_server: bool,
) -> bool {
    *world_generation = world_generation.wrapping_add(1).max(1);
    invalidate_movement_mirror(mirror_epoch, mirror_updates);
    match fence_actor_movement(account, hold_for_server).await {
        Some((epoch, committed_world_generation)) => {
            *world_generation = committed_world_generation;
            tracing::info!(account=%account.config.account_name, world_generation=*world_generation, movement_epoch=epoch.get(), "movement fenced for world transition");
            true
        }
        None => {
            tracing::error!(account=%account.config.account_name, world_generation=*world_generation, "world transition movement fence was not committed");
            false
        }
    }
}

// Frame reads must complete before another branch can cancel a select. A
// dedicated reader owns its IO state; only receiving complete frames is raced.
macro_rules! frame_reader {
    ($read:expr) => {{
        let (tx, rx) = mpsc::channel(8);
        let task = AbortOnDrop(tokio::spawn(async move {
            loop {
                let result = $read.await;
                let finished = result.is_err();
                if tx.send(result).await.is_err() || finished {
                    break;
                }
            }
        }));
        (task, rx)
    }};
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone)]
struct SessionSender {
    inner: mpsc::Sender<SessionMessage>,
    attended: Option<u64>,
    writer: Option<crate::configured_session::WriterSessionId>,
}

impl SessionSender {
    fn scoped_message(&self, event: SessionMessage) -> SessionMessage {
        let event = if let Some(writer) = self.writer {
            SessionMessage::Writer {
                writer,
                event: Box::new(event),
            }
        } else {
            event
        };
        if let Some(connection) = self.attended {
            SessionMessage::Attended {
                connection,
                event: Box::new(event),
            }
        } else {
            event
        }
    }

    async fn send(
        &self,
        event: SessionMessage,
    ) -> Result<(), mpsc::error::SendError<SessionMessage>> {
        self.inner.send(self.scoped_message(event)).await
    }

    fn try_send(
        &self,
        event: SessionMessage,
    ) -> Result<(), Box<mpsc::error::TrySendError<SessionMessage>>> {
        self.inner
            .try_send(self.scoped_message(event))
            .map_err(Box::new)
    }
}

#[derive(Clone)]
struct AccountRuntime {
    config: ProxyAccountConfig,
    session_tx: SessionSender,
    command_bus: broadcast::Sender<crate::configured_session::GameplayDispatch>,
    supervisor_tx: mpsc::Sender<SupervisorCommand>,
    mission_counter: Arc<AtomicU64>,
    headless_enabled: watch::Sender<bool>,
    worker_lifecycle: watch::Receiver<crate::configured_session::WorkerLifecycle>,
    headless_active: watch::Sender<bool>,
    assistance_armed: watch::Sender<bool>,
    ownership_state: watch::Sender<crate::ownership::OwnershipSnapshot>,
    visual_fence: broadcast::Sender<()>,
    movement_gate: Arc<tokio::sync::Mutex<()>>,
    manual_input_revision: crate::configured_session::ManualInputRevision,
    writer_sessions: crate::configured_session::WriterSessions,
    admission_receipts: crate::configured_session::admission_receipts::ReceiptAdmissionLedger,
    admission_diagnostics: DiagnosticLogger,
    player_worlds: Arc<Mutex<PlayerWorlds>>,
    #[cfg(debug_assertions)]
    debug_say_tx: broadcast::Sender<DebugSayRequest>,
}

#[cfg(debug_assertions)]
#[derive(Clone, Copy, Debug)]
enum DebugChatKind {
    Say,
    Gm,
}

#[cfg(debug_assertions)]
type DebugSayReply = Arc<Mutex<Option<oneshot::Sender<Result<String, String>>>>>;

#[cfg(debug_assertions)]
#[derive(Clone, Debug)]
struct DebugSayRequest {
    kind: DebugChatKind,
    text: String,
    reply: DebugSayReply,
}

#[derive(Default)]
struct PlayerWorlds {
    next_id: u64,
    active: HashSet<u64>,
}

struct PlayerWorldHandoff {
    connection: u64,
    worlds: Arc<Mutex<PlayerWorlds>>,
    headless_enabled: watch::Sender<bool>,
    registered_actor: Option<mpsc::Sender<SessionMessage>>,
}

impl PlayerWorldHandoff {
    fn begin(worlds: Arc<Mutex<PlayerWorlds>>, headless_enabled: watch::Sender<bool>) -> Self {
        let mut state = worlds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.next_id = state
            .next_id
            .checked_add(1)
            .expect("player connection IDs exhausted");
        let connection = state.next_id;
        state.active.insert(connection);
        headless_enabled.send_replace(false);
        drop(state);
        Self {
            connection,
            worlds,
            headless_enabled,
            registered_actor: None,
        }
    }

    fn register_actor(&mut self, actor: mpsc::Sender<SessionMessage>) {
        self.registered_actor = Some(actor);
    }

    async fn finish(mut self) {
        if let Some(actor) = self.registered_actor.as_ref() {
            let _ = actor
                .send(SessionMessage::PlayerDetached {
                    connection: self.connection,
                })
                .await;
            self.registered_actor = None;
        }
    }
}

fn release_player_world(
    worlds: &Mutex<PlayerWorlds>,
    headless_enabled: &watch::Sender<bool>,
    connection: u64,
) {
    let mut state = worlds
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.active.remove(&connection);
    if state.active.is_empty() {
        headless_enabled.send_replace(true);
    }
}

impl Drop for PlayerWorldHandoff {
    fn drop(&mut self) {
        if let Some(actor) = self.registered_actor.take()
            && let Err(mpsc::error::TrySendError::Full(detach)) =
                actor.try_send(SessionMessage::PlayerDetached {
                    connection: self.connection,
                })
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let worlds = self.worlds.clone();
            let headless_enabled = self.headless_enabled.clone();
            let connection = self.connection;
            runtime.spawn(async move {
                // Queue normal actor teardown before waking the next headless session.
                let _ = actor.send(detach).await;
                release_player_world(&worlds, &headless_enabled, connection);
            });
            return;
        }
        release_player_world(&self.worlds, &self.headless_enabled, self.connection);
    }
}

#[derive(Clone, Default)]
struct AuthRegistry {
    keys: Arc<RwLock<HashMap<String, VecDeque<DownstreamAuthSession>>>>,
    next_generation: Arc<AtomicU64>,
}
#[derive(Clone)]
struct DownstreamAuthSession {
    peer_ip: IpAddr,
    generation: u64,
    created_at: tokio::time::Instant,
    key: [u8; 40],
}
impl AuthRegistry {
    const SESSION_TTL: Duration = Duration::from_secs(45);
    async fn put(&self, account: &str, peer_ip: IpAddr, key: [u8; 40]) {
        const MAX_SESSIONS_PER_ACCOUNT: usize = 32;
        let now = tokio::time::Instant::now();
        let generation = self.next_generation.fetch_add(1, Ordering::AcqRel).max(1);
        let mut keys = self.keys.write().await;
        let sessions = keys.entry(account.to_uppercase()).or_default();
        sessions.retain(|session| now.duration_since(session.created_at) <= Self::SESSION_TTL);
        sessions.push_back(DownstreamAuthSession {
            peer_ip,
            generation,
            created_at: now,
            key,
        });
        while sessions.len() > MAX_SESSIONS_PER_ACCOUNT {
            sessions.pop_front();
        }
    }

    async fn verify(
        &self,
        account: &str,
        peer_ip: IpAddr,
        client_seed: u32,
        server_seed: u32,
        client_proof: &[u8; 20],
    ) -> Option<DownstreamAuthSession> {
        let now = tokio::time::Instant::now();
        let mut keys = self.keys.write().await;
        let sessions = keys.get_mut(&account.to_uppercase())?;
        sessions.retain(|session| now.duration_since(session.created_at) <= Self::SESSION_TTL);
        let index = sessions.iter().rposition(|session| {
            session.peer_ip == peer_ip
                && world_auth_proof_matches(
                    account,
                    client_seed,
                    server_seed,
                    &session.key,
                    client_proof,
                )
        })?;
        sessions.remove(index)
    }
}

fn world_auth_proof_matches(
    account: &str,
    client_seed: u32,
    server_seed: u32,
    session_key: &[u8; 40],
    client_proof: &[u8; 20],
) -> bool {
    let mut hasher = Sha1::new();
    hasher.update(account.to_ascii_uppercase().as_bytes());
    hasher.update([0_u8; 4]);
    hasher.update(client_seed.to_le_bytes());
    hasher.update(server_seed.to_le_bytes());
    hasher.update(session_key);
    let expected = hasher.finalize();
    expected
        .iter()
        .zip(client_proof)
        .fold(0_u8, |difference, (expected, actual)| {
            difference | (expected ^ actual)
        })
        == 0
}

#[derive(Clone)]
struct ActionLogManager {
    dir: PathBuf,
    sessions: Arc<tokio::sync::Mutex<HashMap<String, ActionLogSession>>>,
    operation: Arc<tokio::sync::Mutex<()>>,
}

struct ActionLogSession {
    path: PathBuf,
    tx: mpsc::Sender<ActionLogRecord>,
    failure: Arc<Mutex<Option<String>>>,
}

enum ActionLogRecord {
    Value(serde_json::Value),
    Stop(oneshot::Sender<Result<(), String>>),
}

static NEXT_ACTION_LOG_ID: AtomicU64 = AtomicU64::new(1);

struct PositionMetadata {
    mover: Option<EntityId>,
    opcode: Option<u32>,
    flags: Option<u32>,
    client_time: Option<u32>,
}

impl ActionLogManager {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            operation: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    async fn start(&self, account: &str, label: Option<&str>) -> Result<PathBuf> {
        let _operation = self.operation.lock().await;
        let _ = self.stop_inner(account).await?;
        prepare_action_log_directory(&self.dir)?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let unique = NEXT_ACTION_LOG_ID.fetch_add(1, Ordering::Relaxed);
        let safe = account
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect::<String>();
        let path = self.dir.join(format!(
            "action-{safe}-{stamp}-{}-{unique}.jsonl",
            std::process::id(),
        ));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let mut file = options.open(&path)?;
        let start = serde_json::json!({
            "event": "start",
            "account": account,
            "label": label,
            "unix_s": stamp,
        });
        writeln!(file, "{start}")?;
        file.flush()?;
        let (tx, mut rx) = mpsc::channel::<ActionLogRecord>(4096);
        let failure = Arc::new(Mutex::new(None));
        let writer_failure = failure.clone();
        tokio::task::spawn_blocking(move || {
            while let Some(record) = rx.blocking_recv() {
                match record {
                    ActionLogRecord::Value(value) => {
                        if let Err(error) = writeln!(file, "{value}").and_then(|_| file.flush()) {
                            *writer_failure
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                Some(error.to_string());
                            break;
                        }
                    }
                    ActionLogRecord::Stop(reply) => {
                        let result = file.flush().map_err(|error| error.to_string());
                        let _ = reply.send(result);
                        break;
                    }
                }
            }
        });
        self.sessions.lock().await.insert(
            account.to_uppercase(),
            ActionLogSession {
                path: path.clone(),
                tx,
                failure,
            },
        );
        Ok(path)
    }

    async fn stop(&self, account: &str) -> Result<Option<(PathBuf, Option<String>)>> {
        let _operation = self.operation.lock().await;
        self.stop_inner(account).await
    }

    async fn stop_inner(&self, account: &str) -> Result<Option<(PathBuf, Option<String>)>> {
        let mut sessions = self.sessions.lock().await;
        if let Some(session) = sessions.remove(&account.to_uppercase()) {
            let failure = session
                .failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if failure.is_some() {
                return Ok(Some((session.path, failure)));
            }
            let (reply, result) = oneshot::channel();
            let record = serde_json::json!({"event": "stop"});
            if session
                .tx
                .send(ActionLogRecord::Value(record))
                .await
                .is_err()
            {
                return Ok(Some((
                    session.path,
                    Some("Action Log writer stopped before capture completed".into()),
                )));
            }
            if session.tx.send(ActionLogRecord::Stop(reply)).await.is_err() {
                return Ok(Some((
                    session.path,
                    Some("Action Log writer stopped before flush".into()),
                )));
            }
            let flush = result.await.context("Action Log writer result was lost")?;
            if let Err(error) = flush {
                return Ok(Some((session.path, Some(error))));
            }
            return Ok(Some((session.path, failure)));
        }
        Ok(None)
    }

    async fn status(&self, account: &str) -> Option<(PathBuf, Option<String>)> {
        self.sessions
            .lock()
            .await
            .get(&account.to_uppercase())
            .map(|session| {
                (
                    session.path.clone(),
                    session
                        .failure
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone(),
                )
            })
    }

    async fn mark(&self, account: &str, label: Option<&str>) -> Result<bool> {
        let sessions = self.sessions.lock().await;
        let Some(session) = sessions.get(&account.to_uppercase()) else {
            return Ok(false);
        };
        let record = serde_json::json!({"event": "mark", "label": label.unwrap_or("mark")});
        match session.tx.try_send(ActionLogRecord::Value(record)) {
            Ok(()) => Ok(true),
            Err(error) => {
                *session
                    .failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(format!("Action Log queue unavailable: {error}"));
                Err(anyhow::anyhow!("Action Log queue is unavailable"))
            }
        }
    }

    async fn packet(&self, account: &str, stream: &str, direction: &str, opcode: u32, body: &[u8]) {
        let sessions = self.sessions.lock().await;
        let Some(session) = sessions.get(&account.to_uppercase()) else {
            return;
        };
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let fingerprint = body.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
        const MAX_LOGGED_PACKET_BODY: usize = 4096;
        let body_hex = encode_body_hex(&body[..body.len().min(MAX_LOGGED_PACKET_BODY)]);
        let redaction_reason = action_log_redaction_reason(direction, opcode);
        let record = serde_json::json!({
            "event": "packet",
            "unix_ms": unix_ms,
            "stream": stream,
            "direction": direction,
            "opcode": opcode,
            "body_len": body.len(),
            "body_truncated": redaction_reason.is_none() && body.len() > MAX_LOGGED_PACKET_BODY,
            "fingerprint": format!("{fingerprint:016X}"),
            "body_hex": if redaction_reason.is_none() { Some(body_hex) } else { None },
            "redaction_reason": redaction_reason,
        });
        if let Err(error) = session.tx.try_send(ActionLogRecord::Value(record)) {
            *session
                .failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(format!("Action Log queue unavailable: {error}"));
            tracing::warn!(
                account,
                "Action Log dropped a packet record because its bounded writer queue is full"
            );
        }
    }

    async fn position(
        &self,
        account: &str,
        source: &str,
        position: WorldPosition,
        PositionMetadata {
            mover,
            opcode,
            flags,
            client_time,
        }: PositionMetadata,
    ) {
        if !position.point.is_finite() || !position.orientation.is_finite() {
            return;
        }
        let sessions = self.sessions.lock().await;
        let Some(session) = sessions.get(&account.to_uppercase()) else {
            return;
        };
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let record = serde_json::json!({
            "event": "position",
            "unix_ms": unix_ms,
            "source": source,
            "map": position.map,
            "x": position.point.x,
            "y": position.point.y,
            "z": position.point.z,
            "orientation": position.orientation,
            "mover": mover.map(|id| id.0),
            "opcode": opcode,
            "flags": flags,
            "client_time": client_time,
        });
        if let Err(error) = session.tx.try_send(ActionLogRecord::Value(record)) {
            *session
                .failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(format!("Action Log queue unavailable: {error}"));
            tracing::warn!(
                account,
                "Action Log dropped a position record because its bounded writer queue is full"
            );
        }
    }
}

fn action_log_redaction_reason(direction: &str, opcode: u32) -> Option<&'static str> {
    match (direction, opcode) {
        ("C2S", 0x0095) | ("S2C", 0x0096 | 0x03B3) => Some("chat payload redacted"),
        ("C2S", opcode) if opcode == CMSG_WARDEN_DATA::OPCODE => Some("Warden payload redacted"),
        ("S2C", opcode) if opcode == SMSG_WARDEN_DATA::OPCODE => Some("Warden payload redacted"),
        _ => None,
    }
}

fn prepare_action_log_directory(path: &Path) -> Result<()> {
    wow_infra::security::paths::reject_symlink_path(path)
        .context("Action Log path cannot traverse a symbolic link")?;
    if path.exists() {
        let metadata = std::fs::symlink_metadata(path)?;
        anyhow::ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "Action Log path must be a real directory"
        );
    } else {
        std::fs::create_dir_all(path)?;
    }
    wow_infra::security::paths::reject_symlink_path(path)
        .context("Action Log path cannot traverse a symbolic link")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[derive(Clone)]
struct SharedRuntime {
    config: Arc<ProxyRuntimeConfig>,
    accounts: Arc<HashMap<String, AccountRuntime>>,
    auth: AuthRegistry,
    admission: AdmissionController,
    action_logs: ActionLogManager,
}

fn should_start_headless(attended_only: bool, worker: Option<WorkerGeneration>) -> bool {
    !attended_only && worker.is_some()
}

#[cfg(test)]
#[test]
fn attended_only_never_selects_a_headless_worker() {
    assert!(!should_start_headless(true, Some(WorkerGeneration(1))));
    assert!(!should_start_headless(true, None));
    assert!(should_start_headless(false, Some(WorkerGeneration(1))));
    assert!(!should_start_headless(false, None));
}

pub async fn run(config: ProxyRuntimeConfig, lanes: Vec<ManagedLane>) -> Result<()> {
    run_with_readiness(config, lanes, None).await
}

pub async fn run_with_readiness(
    config: ProxyRuntimeConfig,
    lanes: Vec<ManagedLane>,
    ready: Option<oneshot::Sender<()>>,
) -> Result<()> {
    let diagnostic_files = lanes.iter().flat_map(|lane| {
        DiagnosticStream::PROXY.into_iter().map(|stream| {
            (
                stream,
                lane.config.lane,
                diagnostic_path(&config.log_dir, stream, lane.config.lane),
            )
        })
    });
    let diagnostics = DiagnosticLogger::new(config.run_id.clone(), diagnostic_files);
    let mut session_actors = Vec::new();
    let mut accounts = HashMap::new();
    let mut terminal_command_receivers = Vec::new();
    for lane in lanes {
        for stream in DiagnosticStream::PROXY {
            diagnostics.record(
                stream,
                lane.config.lane,
                "run_started",
                serde_json::json!({
                    "process_id": std::process::id(),
                }),
            );
        }
        let (session_tx, session_rx) = mpsc::channel(256);
        let (command_tx, mut command_rx) = mpsc::channel(256);
        let (command_bus, _) = broadcast::channel(256);
        let (headless_enabled, _) = watch::channel(true);
        let (assistance_armed, _) = watch::channel(false);
        let (visual_fence, _) = broadcast::channel(16);
        #[cfg(debug_assertions)]
        let (debug_say_tx, _) = broadcast::channel(16);
        let headless_active = watch::channel(false).0;
        let state =
            ConfiguredSessionState::new(lane.config.account, lane.config.lane, lane.config.worker);
        let (ownership_state, _) = watch::channel(state.ownership.snapshot());
        let movement_gate = Arc::new(tokio::sync::Mutex::new(()));
        let manual_input_revision = crate::configured_session::ManualInputRevision::default();
        let writer_sessions = crate::configured_session::WriterSessions::default();
        let admission_receipts =
            crate::configured_session::admission_receipts::ReceiptAdmissionLedger::default();
        let supervisor_for_runtime = lane.supervisor_tx.clone();
        session_actors.push(tokio::spawn(
            ConfiguredSessionActor {
                worker_lifecycle: lane.worker_lifecycle.clone(),
                state,
                rx: session_rx,
                worker_tx: lane.worker_tx.clone(),
                upstream_tx: command_tx.clone(),
                supervisor_tx: lane.supervisor_tx,
                diagnostics: diagnostics.clone(),
                assistance_armed: assistance_armed.clone(),
                ownership_state: ownership_state.clone(),
                movement_gate: movement_gate.clone(),
                manual_input_revision: manual_input_revision.clone(),
                writer_sessions: writer_sessions.clone(),
                admission_receipts: admission_receipts.clone(),
                world_generation: 1,
                movement_sequence: 0,
                last_worker_movement_sequence: None,
            }
            .run(),
        ));
        if let Some(mut worker_rx) = lane.worker_rx {
            let session = session_tx.clone();
            let mut lifecycle = lane.worker_lifecycle.clone();
            let expected = lane.config.worker;
            tokio::spawn(async move {
                loop {
                    let message = tokio::select! {
                        biased;
                        _ = lifecycle.wait_for(|status| !status.live_for(expected)) => break,
                        message = worker_rx.recv() => match message {
                            Some(message) => message,
                            None => break,
                        },
                    };
                    if session.send(SessionMessage::Worker(message)).await.is_err() {
                        return;
                    }
                }
                let _ = session.send(SessionMessage::WorkerUnavailable).await;
            });
        }
        let bus = command_bus.clone();
        tokio::spawn(async move {
            while let Some(command) = command_rx.recv().await {
                let _ = bus.send(command);
            }
        });
        let account_key = lane.config.account_name.to_uppercase();
        accounts.insert(
            account_key.clone(),
            AccountRuntime {
                config: lane.config,
                session_tx: SessionSender {
                    inner: session_tx,
                    attended: None,
                    writer: None,
                },
                command_bus,
                supervisor_tx: supervisor_for_runtime,
                mission_counter: Arc::new(AtomicU64::new(1)),
                headless_enabled,
                worker_lifecycle: lane.worker_lifecycle,
                headless_active,
                assistance_armed,
                ownership_state,
                visual_fence,
                movement_gate,
                manual_input_revision,
                writer_sessions,
                admission_receipts,
                admission_diagnostics: diagnostics.clone(),
                player_worlds: Arc::new(Mutex::new(PlayerWorlds::default())),
                #[cfg(debug_assertions)]
                debug_say_tx,
            },
        );
        terminal_command_receivers.push((account_key, lane.terminal_commands));
    }
    let action_logs = ActionLogManager::new(config.log_dir.clone());
    let admission = AdmissionController::new(AdmissionLimits {
        max_total: config.max_pre_auth_connections,
        max_per_ip: config.max_pre_auth_connections_per_ip,
    });
    let shared = SharedRuntime {
        config: Arc::new(config),
        accounts: Arc::new(accounts),
        auth: AuthRegistry::default(),
        admission,
        action_logs,
    };
    let mut terminal_tasks = Vec::new();
    for (account_key, mut receiver) in terminal_command_receivers {
        let account = shared.accounts[&account_key].clone();
        let logs = shared.action_logs.clone();
        let attended_mode = shared.config.attended_only;
        terminal_tasks.push(tokio::spawn(async move {
            while let Some(request) = receiver.recv().await {
                let reply = if let Some(command) = crate::commands::log::parse(&request.text) {
                    handle_log_command(&logs, &account.config.account_name, command)
                        .await
                        .map(|notice| vec![notice])
                } else if request.attended_only
                    && (!attended_mode || account.ownership_state.borrow().attendance
                        != crate::ownership::AccountAttendance::PlayerPresent)
                {
                    Err("chat gameplay controls require an attached real client in attended-only mode".into())
                } else {
                    execute_terminal_bot_command(&account, &request.text).await
                };
                let _ = request.reply.send(reply);
            }
        }));
    }
    let (ready_tx, mut ready_rx) = mpsc::unbounded_channel();
    let auth_ready = ready_tx.clone();
    let world_ready = ready_tx.clone();
    let auth = tokio::spawn(serve_player_auth(shared.clone(), auth_ready));
    let world = tokio::spawn(serve_configured_world(shared.clone(), world_ready));
    let transparent = tokio::spawn(serve_transparent_world(shared.clone(), ready_tx));
    let mut auth = auth;
    let mut world = world;
    let mut transparent = transparent;
    if let Err(error) =
        wait_for_listener_readiness(&mut ready_rx, &mut auth, &mut world, &mut transparent).await
    {
        stop_listener(&mut auth).await;
        stop_listener(&mut world).await;
        stop_listener(&mut transparent).await;
        for task in terminal_tasks {
            task.abort();
            let _ = task.await;
        }
        for account in shared.accounts.values() {
            let _ = account.session_tx.send(SessionMessage::Shutdown).await;
        }
        for actor in session_actors {
            let _ = actor.await;
        }
        diagnostics.flush();
        return Err(error);
    }
    tracing::info!(
        attended_only = shared.config.attended_only,
        "all proxy listeners are ready"
    );
    if let Some(ready) = ready {
        let _ = ready.send(());
    }
    let mut headless_tasks = Vec::new();
    for account in shared
        .accounts
        .values()
        .filter(|account| should_start_headless(shared.config.attended_only, account.config.worker))
        .cloned()
    {
        let shared_for_headless = shared.clone();
        headless_tasks.push(tokio::spawn(async move {
            headless_session_manager(shared_for_headless, account).await;
        }));
    }
    let runtime_result = tokio::select! {
        r = &mut auth => r.context("auth listener task failed").and_then(|result| result),
        r = &mut world => r.context("configured world listener task failed").and_then(|result| result),
        r = &mut transparent => r.context("transparent world listener task failed").and_then(|result| result),
        _ = tokio::signal::ctrl_c() => Ok(()),
    };
    stop_listener(&mut auth).await;
    stop_listener(&mut world).await;
    stop_listener(&mut transparent).await;
    for task in terminal_tasks {
        task.abort();
        let _ = task.await;
    }
    for task in headless_tasks {
        task.abort();
        let _ = task.await;
    }
    for account in shared.accounts.values() {
        let _ = account.session_tx.send(SessionMessage::Shutdown).await;
    }
    for actor in session_actors {
        if let Err(error) = actor.await {
            tracing::warn!(%error, "configured session actor stopped unexpectedly during proxy shutdown");
        }
    }
    diagnostics.flush();
    runtime_result
}

async fn wait_for_listener_readiness(
    ready_rx: &mut mpsc::UnboundedReceiver<()>,
    auth: &mut tokio::task::JoinHandle<Result<()>>,
    world: &mut tokio::task::JoinHandle<Result<()>>,
    transparent: &mut tokio::task::JoinHandle<Result<()>>,
) -> Result<()> {
    for _ in 0..3 {
        tokio::select! {
            ready = ready_rx.recv() => { ready.context("proxy listener readiness channel closed")?; }
            result = &mut *auth => { result.context("auth listener task failed")??; bail!("auth listener stopped before startup completed"); }
            result = &mut *world => { result.context("configured world listener task failed")??; bail!("configured world listener stopped before startup completed"); }
            result = &mut *transparent => { result.context("transparent world listener task failed")??; bail!("transparent world listener stopped before startup completed"); }
            _ = tokio::signal::ctrl_c() => bail!("proxy startup cancelled before listeners were ready"),
        }
    }
    Ok(())
}

async fn stop_listener(listener: &mut tokio::task::JoinHandle<Result<()>>) {
    if !listener.is_finished() {
        listener.abort();
        let _ = listener.await;
    }
}

async fn serve_player_auth(shared: SharedRuntime, ready: mpsc::UnboundedSender<()>) -> Result<()> {
    let listener = TcpListener::bind(&shared.config.auth_bind).await?;
    let _ = ready.send(());
    tracing::info!(bind=%shared.config.auth_bind, "player auth listener ready");
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => accepted?,
            completed = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = completed { tracing::warn!(%error, "player auth connection task failed"); }
                continue;
            }
        };
        let permit = match shared.admission.try_acquire(peer.ip()) {
            Ok(p) => p,
            Err(reason) => {
                tracing::warn!(%peer, reason, "rejected pre-auth connection");
                continue;
            }
        };
        let shared = shared.clone();
        connections.spawn(async move {
            let result = handle_auth(shared.clone(), stream, peer.ip(), permit).await;
            match result {
                Ok(()) => {}
                Err(e) => {
                    tracing::warn!(%peer, error=%format_args!("{e:#}"), "single-port player connection failed")
                }
            }
        });
    }
}

async fn serve_configured_world(
    shared: SharedRuntime,
    ready: mpsc::UnboundedSender<()>,
) -> Result<()> {
    let listener = TcpListener::bind(&shared.config.world_bind).await?;
    let _ = ready.send(());
    tracing::info!(bind=%shared.config.world_bind, "configured player world listener ready");
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => accepted?,
            completed = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = completed { tracing::warn!(%error, "configured world connection task failed"); }
                continue;
            }
        };
        let permit = match shared.admission.try_acquire(peer.ip()) {
            Ok(permit) => permit,
            Err(reason) => {
                tracing::warn!(%peer, reason, "rejected configured world connection");
                continue;
            }
        };
        let shared = shared.clone();
        connections.spawn(async move {
            let result = configured_world(shared.clone(), stream, peer.ip(), permit).await;
            if let Err(error) = result {
                tracing::warn!(%peer, error=%format_args!("{error:#}"), "configured world connection failed");
            }
        });
    }
}

async fn serve_transparent_world(
    shared: SharedRuntime,
    ready: mpsc::UnboundedSender<()>,
) -> Result<()> {
    let listener = TcpListener::bind(&shared.config.transparent_world_bind).await?;
    let _ = ready.send(());
    tracing::info!(bind=%shared.config.transparent_world_bind, "transparent world listener ready");
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let (mut downstream, peer) = tokio::select! {
            accepted = listener.accept() => accepted?,
            completed = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = completed { tracing::warn!(%error, "transparent world connection task failed"); }
                continue;
            }
        };
        let permit = match shared.admission.try_acquire(peer.ip()) {
            Ok(permit) => permit,
            Err(reason) => {
                tracing::warn!(%peer, reason, "rejected transparent world connection");
                continue;
            }
        };
        let shared = shared.clone();
        connections.spawn(async move {
            let addr = advertised(
                &shared.config.upstream_world_host,
                shared.config.upstream_world_port,
            );
            let result = async {
                let deadline = tokio::time::Instant::now() + shared.config.handshake_timeout;
                let mut upstream = tokio::time::timeout_at(deadline, TcpStream::connect(&addr))
                    .await.context("transparent world connect timed out")?
                    .with_context(|| format!("connect upstream world {addr}"))?;
                let mut initial = [0_u8; 1];
                let received = tokio::time::timeout_at(deadline, upstream.peek(&mut initial))
                    .await
                    .map_err(|_| anyhow::anyhow!("transparent world handshake timed out"))??;
                if received == 0 { bail!("upstream world closed before its first handshake byte"); }
                drop(permit);
                let (up, down) = transparent_relay(&mut downstream, &mut upstream).await?;
                tracing::debug!(%peer, up, down, upstream=%addr, "transparent world relay ended");
                Ok::<(), anyhow::Error>(())
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(%peer, error=%format_args!("{error:#}"), "transparent world connection failed");
            }
        });
    }
}

struct StockChallenge {
    account: String,
    raw: Vec<u8>,
}
async fn read_stock_challenge(stream: &mut TcpStream) -> Result<StockChallenge> {
    let mut prefix = [0_u8; 4];
    stream.read_exact(&mut prefix).await?;
    if prefix[0] != 0 || prefix[1] != 8 {
        bail!("expected WotLK 3.3.5a login challenge");
    }
    let size = usize::from(u16::from_le_bytes([prefix[2], prefix[3]]));
    if !(30..=4096).contains(&size) {
        bail!("invalid login challenge length {size}");
    }
    let mut body = vec![0_u8; size];
    stream.read_exact(&mut body).await?;
    let n = usize::from(*body.get(29).context("missing account length")?);
    let account =
        std::str::from_utf8(body.get(30..30 + n).context("truncated account name")?)?.to_owned();
    let mut raw = prefix.to_vec();
    raw.extend_from_slice(&body);
    Ok(StockChallenge { account, raw })
}

async fn handle_auth(
    shared: SharedRuntime,
    mut downstream: TcpStream,
    peer_ip: IpAddr,
    permit: crate::auth::limits::AdmissionPermit,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + shared.config.handshake_timeout;
    let challenge = tokio::time::timeout_at(deadline, read_stock_challenge(&mut downstream))
        .await
        .context("downstream auth challenge timed out")??;
    let key = challenge.account.to_uppercase();
    if let Some(account) = shared.accounts.get(&key) {
        let upstream = tokio::time::timeout_at(
            deadline,
            upstream_login(&upstream_config(&shared, account), &account.config.password),
        )
        .await
        .context("upstream auth handshake timed out")??;
        let authenticated = tokio::time::timeout_at(
            deadline,
            crate::auth::login::terminate_configured_downstream(
                &mut downstream,
                &ConfiguredCredential {
                    account: account.config.account_name.clone(),
                    password: account.config.password.clone(),
                },
            ),
        )
        .await
        .context("downstream auth proof timed out")??;
        shared
            .auth
            .put(&key, peer_ip, authenticated.session_key)
            .await;
        drop(permit);
        serve_configured_realms(&shared, &mut downstream, &upstream.realm_name, peer_ip).await
    } else {
        transparent_auth(shared, challenge, downstream, peer_ip, permit, deadline).await
    }
}

fn upstream_config(shared: &SharedRuntime, account: &AccountRuntime) -> UpstreamAuthConfig {
    UpstreamAuthConfig {
        host: shared.config.upstream_auth_host.clone(),
        port: shared.config.upstream_auth_port,
        realm_name: shared.config.realm_name.clone(),
        world_host: shared.config.upstream_world_host.clone(),
        world_port: shared.config.upstream_world_port,
        account: account.config.account_name.clone(),
    }
}

async fn serve_configured_realms(
    shared: &SharedRuntime,
    stream: &mut TcpStream,
    realm_name: &str,
    peer_ip: IpAddr,
) -> Result<()> {
    let address = downstream_realm_address(shared, peer_ip)?;
    tracing::info!(%peer_ip, %address, "selected downstream realm address");
    while tokio_expect_client_message::<CMD_REALM_LIST_Client, _>(&mut *stream)
        .await
        .is_ok()
    {
        CMD_REALM_LIST_Server {
            realms: vec![Realm {
                realm_type: RealmType::PlayerVsEnvironment,
                locked: false,
                flag: Default::default(),
                name: realm_name.to_owned(),
                address: address.clone(),
                population: Default::default(),
                number_of_characters_on_realm: 1,
                category: RealmCategory::One,
                realm_id: 1,
            }],
        }
        .tokio_write(&mut *stream)
        .await?;
    }
    Ok(())
}

async fn transparent_auth(
    shared: SharedRuntime,
    challenge: StockChallenge,
    mut downstream: TcpStream,
    peer_ip: IpAddr,
    permit: crate::auth::limits::AdmissionPermit,
    deadline: tokio::time::Instant,
) -> Result<()> {
    let addr = advertised(
        &shared.config.upstream_auth_host,
        shared.config.upstream_auth_port,
    );
    let mut upstream = tokio::time::timeout_at(deadline, TcpStream::connect(&addr))
        .await
        .context("transparent upstream auth connect timed out")??;
    tokio::time::timeout_at(deadline, upstream.write_all(&challenge.raw))
        .await
        .context("transparent challenge write timed out")??;
    // Relay challenge and proof without deriving the unknown account session key.
    let response = tokio::time::timeout_at(
        deadline,
        tokio_expect_server_message_protocol::<
            wow_login_messages::version_8::CMD_AUTH_LOGON_CHALLENGE_Server,
            _,
        >(&mut upstream, ProtocolVersion::Eight),
    )
    .await
    .context("transparent auth challenge response timed out")??;
    tokio::time::timeout_at(deadline, response.tokio_write(&mut downstream))
        .await
        .context("transparent challenge relay timed out")??;
    let proof = tokio::time::timeout_at(
        deadline,
        tokio_expect_client_message_protocol::<
            wow_login_messages::version_8::CMD_AUTH_LOGON_PROOF_Client,
            _,
        >(&mut downstream, ProtocolVersion::Eight),
    )
    .await
    .context("transparent downstream proof timed out")??;
    tokio::time::timeout_at(deadline, proof.tokio_write(&mut upstream))
        .await
        .context("transparent proof relay timed out")??;
    let response = tokio::time::timeout_at(
        deadline,
        tokio_expect_server_message_protocol::<
            wow_login_messages::version_8::CMD_AUTH_LOGON_PROOF_Server,
            _,
        >(&mut upstream, ProtocolVersion::Eight),
    )
    .await
    .context("transparent upstream proof response timed out")??;
    tokio::time::timeout_at(deadline, response.tokio_write(&mut downstream))
        .await
        .context("transparent proof response timed out")??;
    let authenticated = matches!(
        &response,
        wow_login_messages::version_8::CMD_AUTH_LOGON_PROOF_Server::Success { .. }
    );
    if !authenticated {
        return Ok(());
    }
    drop(permit);
    loop {
        let request = match tokio_expect_client_message_protocol::<CMD_REALM_LIST_Client, _>(
            &mut downstream,
            ProtocolVersion::Eight,
        )
        .await
        {
            Ok(v) => v,
            Err(_) => break,
        };
        request.tokio_write(&mut upstream).await?;
        let mut realms = tokio_expect_server_message_protocol::<CMD_REALM_LIST_Server, _>(
            &mut upstream,
            ProtocolVersion::Eight,
        )
        .await?;
        for realm in &mut realms.realms {
            if realm.name.eq_ignore_ascii_case(&shared.config.realm_name) {
                realm.address = advertised(
                    realm_advertise_host(
                        peer_ip,
                        &shared.config.upstream_world_host,
                        &shared.config.advertise_host,
                    ),
                    port_of(&shared.config.transparent_world_bind)?,
                );
            }
        }
        realms.tokio_write(&mut downstream).await?;
    }
    Ok(())
}

fn downstream_realm_address(shared: &SharedRuntime, peer_ip: IpAddr) -> Result<String> {
    Ok(advertised(
        realm_advertise_host(
            peer_ip,
            &shared.config.upstream_world_host,
            &shared.config.advertise_host,
        ),
        port_of(&shared.config.world_bind)?,
    ))
}

fn realm_advertise_host<'a>(peer_ip: IpAddr, local_host: &'a str, remote_host: &'a str) -> &'a str {
    if is_local_network(peer_ip) {
        // The upstream world host is the LAN address for the colocated
        // AzerothCore and proxy setup. Remote clients use the public proxy host.
        local_host
    } else {
        remote_host
    }
}

fn is_local_network(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

async fn configured_world(
    shared: SharedRuntime,
    mut downstream: TcpStream,
    peer_ip: IpAddr,
    permit: crate::auth::limits::AdmissionPermit,
) -> Result<()> {
    let handshake_deadline = tokio::time::Instant::now() + shared.config.handshake_timeout;
    let seed = ProofSeed::new();
    tokio::time::timeout_at(
        handshake_deadline,
        SMSG_AUTH_CHALLENGE {
            unknown1: 1,
            server_seed: seed.seed(),
            seed: [0_u8; 32],
        }
        .tokio_write_unencrypted_server(&mut downstream),
    )
    .await
    .context("configured world challenge write timed out")??;
    let auth = tokio::time::timeout_at(
        handshake_deadline,
        world_expect_client_message::<CMSG_AUTH_SESSION, _>(&mut downstream),
    )
    .await
    .map_err(|_| anyhow::anyhow!("configured world auth session timed out"))??;
    let account_name = auth.username.to_uppercase();
    let mut account = shared
        .accounts
        .get(&account_name)
        .with_context(|| format!("world account {account_name} is not configured"))?
        .clone();
    let downstream_session = shared
        .auth
        .verify(
            &account_name,
            peer_ip,
            auth.client_seed,
            seed.seed(),
            &auth.client_proof,
        )
        .await
        .context("no matching fresh downstream auth proof for configured world connection")?;
    tracing::debug!(account=%account_name, auth_generation=downstream_session.generation, "matched configured world login to auth session");
    let downstream_key = downstream_session.key;
    let mut handoff = PlayerWorldHandoff::begin(
        account.player_worlds.clone(),
        account.headless_enabled.clone(),
    );
    tokio::time::timeout_at(handshake_deadline, wait_for_headless_state(&account, false))
        .await
        .context("headless session handoff timed out")??;
    let normalized = NormalizedString::new(&account_name)?;
    let downstream_crypto = seed.into_server_header_crypto(
        &normalized,
        downstream_key,
        auth.client_proof,
        auth.client_seed,
    )?;
    let (mut down_enc, mut down_dec) = downstream_crypto.split();

    let upstream_login = tokio::time::timeout_at(
        handshake_deadline,
        upstream_login(
            &upstream_config(&shared, &account),
            &account.config.password,
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("upstream player authentication timed out"))??;
    let addr = advertised(&upstream_login.world_host, upstream_login.world_port);
    let mut upstream = tokio::time::timeout_at(handshake_deadline, TcpStream::connect(&addr))
        .await
        .map_err(|_| anyhow::anyhow!("upstream world connect timed out"))?
        .with_context(|| format!("connect upstream world {addr}"))?;
    let challenge = tokio::time::timeout_at(
        handshake_deadline,
        world_expect_server_message::<SMSG_AUTH_CHALLENGE, _>(&mut upstream),
    )
    .await
    .map_err(|_| anyhow::anyhow!("upstream world challenge timed out"))??;
    let up_seed = ProofSeed::new();
    let client_seed = up_seed.seed();
    let (proof, up_crypto) = up_seed.into_client_header_crypto(
        &normalized,
        upstream_login.session_key,
        challenge.server_seed,
    );
    let connection = handoff.connection;
    let (ready, paused) = oneshot::channel();
    tokio::time::timeout_at(
        handshake_deadline,
        account
            .session_tx
            .send(SessionMessage::PreparePlayerLogin { connection, ready }),
    )
    .await
    .context("configured player admission timed out")?
    .context("configured session actor is unavailable during player login")?;
    handoff.register_actor(account.session_tx.inner.clone());
    if !tokio::time::timeout_at(handshake_deadline, paused)
        .await
        .context("configured session actor handoff timed out")?
        .context("configured session actor stopped before player login handoff")?
    {
        bail!("failed to pause configured bot lane before player login");
    }
    // Every observation and transition from this bridge is scoped to its
    // registered attendance; raw detach still runs for superseded bridges.
    account.session_tx.attended = Some(connection);
    tokio::time::timeout_at(
        handshake_deadline,
        CMSG_AUTH_SESSION {
            client_build: 12340,
            login_server_id: 0,
            username: account_name.clone(),
            login_server_type: 0,
            client_seed,
            region_id: 0,
            battleground_id: 0,
            realm_id: upstream_login.realm_id,
            dos_response: 0,
            client_proof: proof,
            addon_info: auth.addon_info,
        }
        .tokio_write_unencrypted_client(&mut upstream),
    )
    .await
    .context("upstream auth session write timed out")??;
    drop(permit);
    let (mut up_enc, mut up_dec) = up_crypto.split();
    let mut warden = WardenBridge::new(&upstream_login.session_key, &downstream_key);

    let mut commands = account.command_bus.subscribe();
    #[cfg(debug_assertions)]
    let mut debug_say_rx = account.debug_say_tx.subscribe();
    #[cfg(not(debug_assertions))]
    let mut debug_say_rx = ();
    #[cfg(debug_assertions)]
    let mut debug_social_character: Option<(String, u8)> = None;
    let assistance_armed = account.assistance_armed.subscribe();
    let ownership_state = account.ownership_state.subscribe();
    let mut visual_fence = account.visual_fence.subscribe();
    let writer_session = account
        .writer_sessions
        .allocate()
        .context("upstream writer incarnation exhausted")?;
    let (_, registered_world) = register_upstream_writer(&mut account, writer_session)
        .await
        .context("could not register configured upstream writer")?;
    tracing::info!(account=%account_name, upstream=%addr, "configured player world bridge attached");

    let mut object_observer =
        ObjectObservationRuntime::new().context("initialize Tentacli object observer")?;
    let mut player_guid: Option<EntityId> = None;
    let mut canonical_position: Option<WorldPosition> = None;
    let mut controlled_mover: Option<EntityId> = None;
    let mut controlled_position: Option<WorldPosition> = None;
    let mut controlled_flags: u32 = 0;
    let mut canonical_flags: u32 = 0;
    let mut movement_clock = MovementClock::default();
    let mut server_motion = ServerMotionProjection::default();
    let mut projected_mover: Option<EntityId> = None;
    let movement_session_id = writer_session.0;
    let mut movement_world_generation = registered_world;
    let mut last_bot_visual: Option<(WorldPosition, EntityId, u32, std::time::Instant)> = None;
    let mut last_bot_movement_at: Option<std::time::Instant> = None;
    let mut last_bot_command_sequence: Option<(u64, u64, u64)> = None;
    let mut transfer = AttendedTransfer::default();
    let mut pending_near_teleport: Option<PendingNearTeleport> = None;
    let mut pending_movement_corrections: VecDeque<MovementCorrectionExpectation> = VecDeque::new();
    let (movement_mirror_tx, mut movement_mirror_rx) = watch::channel(None::<MovementMirror>);
    let mut movement_mirror_sequence = 0_u64;
    let mut movement_mirror_epoch = 1_u64;
    let mut last_mirrored_sequence = 0_u64;
    let mut last_player_sequence = 0_u64;
    let mut last_server_sequence = 0_u64;
    let mut bot_loot: Option<BotLootLease> = None;
    let mut bot_loot_visual_kneel = false;
    let mut taxi_guard = wow_state::taxi::TaxiState::default();
    let mut taxi_request_pending = false;
    let mut cast_wire = PlayerCastWireState::default();
    let mut pending_bot_casts: HashMap<u32, PendingBotCast> = HashMap::new();
    let (mut dr, mut dw) = downstream.into_split();
    let (mut ur, mut uw) = upstream.into_split();
    let (client_reader, mut client_frames) =
        frame_reader!(read_client_frame(&mut dr, &mut down_dec));
    let (server_reader, mut server_frames) = frame_reader!(read_server_frame(&mut ur, &mut up_dec));
    let result: Result<()> = loop {
        account.writer_sessions.update_physical_loot(
            writer_session,
            bot_loot.as_ref().and_then(BotLootLease::physical_snapshot),
        );
        let loot_ready = bot_loot.as_ref().is_some_and(BotLootLease::ready_to_write);
        let loot_deadline = bot_loot.as_ref().and_then(|lease| lease.deadline);
        let near_deadline = pending_near_teleport.and_then(PendingNearTeleport::wait_deadline);
        tokio::select! {
            biased;
            _ = wait_optional_deadline(near_deadline) => {
                if let Some(pending) = pending_near_teleport.as_mut()
                    && pending.expire(tokio::time::Instant::now()) {
                    tracing::warn!(account=%account_name, session=pending.session, world=pending.world, mover=?pending.request.mover, order=pending.request.order, ambiguous=pending.ambiguous,
                        "near transfer acknowledgement timed out; movement remains fenced until a valid unique acknowledgement or fresh world entry");
                }
            }
            _ = wait_optional_deadline(loot_deadline) => {
                if let Some(lease) = bot_loot.as_mut() {
                    lease.expire_reconciliation(tokio::time::Instant::now());
                }
            }
            debug_say = recv_debug_say(&mut debug_say_rx) => {
                #[cfg(debug_assertions)]
                if let Err(error) = handle_debug_say_request(
                    &shared,
                    &account_name,
                    player_guid.is_some() && canonical_position.is_some(),
                    debug_social_character.as_ref().map(|(_, race)| *race),
                    debug_say,
                    &mut uw,
                    &mut up_enc,
                ).await
                {
                    break Err(error);
                }
                #[cfg(not(debug_assertions))]
                let _ = debug_say;
            }
            _ = std::future::ready(()), if loot_ready => {
                if let Err(error) = write_due_bot_loot!(bot_loot, account, shared, movement_world_generation, &mut uw, &mut up_enc) { break Err(error); }
            }
            client = client_frames.recv() => {
                let mut frame = match client {
                    Some(Ok(frame)) => frame,
                    Some(Err(error)) => break Err(error),
                    None => break Err(anyhow::anyhow!("attended client frame reader ended")),
                };
                shared.action_logs.packet(
                    &account_name,
                    "player",
                    "C2S",
                    frame.opcode,
                    &frame.body,
                ).await;
                if frame.opcode == 0x0391
                    && let Some((counter, client_time_ms)) = parse_time_sync_response(&frame.body)
                {
                    movement_clock.observe(client_time_ms);
                    tracing::debug!(account=%account_name, counter, client_time_ms, "observed client movement time synchronization response");
                }
                if frame.opcode == 0x003D
                    && let Some(bytes) = frame.body.get(0..8) {
                        let guid = EntityId(u64::from_le_bytes(bytes.try_into().unwrap_or([0; 8])));
                        player_guid = Some(guid);
                        object_observer.set_player_guid(guid);
                        tracing::info!(account=%account_name, ?guid, "captured configured character GUID from CMSG_PLAYER_LOGIN");
                    }
                let mut suppress_client_movement_upstream = false;
                let mut player_movement_stamp = None;
                let mut player_movement_prediction = None;
                let mut manual_continuation = false;
                let mut airborne_intent = None;
                let mut proxy_handoff_stamp = None;
                let mut near_transfer_arrival = None;
                let mut validated_near_teleport_pose = None;
                if frame.opcode == 0x00C7 {
                    let decoded_ack = pending_near_teleport.ok_or("no pending near correction").and_then(|pending| pending.validate(&frame.body, movement_session_id, movement_world_generation, player_guid, controlled_mover));
                    let Ok((_, _, client_time)) = decoded_ack else {
                        tracing::warn!(account=%account_name, source="server_correction", session=movement_session_id, world_generation=movement_world_generation, opcode=frame.opcode, reason=?decoded_ack.err(), "dropped unmatched or malformed near-teleport acknowledgement");
                        continue;
                    };
                    // Stash only the validated lease and ACK time. Commit the
                    // server-owned pose after the fenced upstream write below.
                    validated_near_teleport_pose = pending_near_teleport.map(|pending| (pending, client_time));
                    let sequence = next_movement_sequence(&mut movement_mirror_sequence);
                    proxy_handoff_stamp = Some(MovementStamp::new(
                        MovementVisualSource::ProxyHandoff,
                        movement_session_id,
                        sequence,
                        *ownership_state.borrow(),
                        movement_mirror_epoch,
                        movement_world_generation,
                    ));
                    tracing::info!(account=%account_name, source="server_correction", sequence=movement_mirror_sequence, opcode=frame.opcode, mover=?decoded_ack.ok().map(|value| value.0), session=movement_session_id, world_generation=movement_world_generation, ownership_generation=?ownership_state.borrow().generation, movement_epoch=?ownership_state.borrow().movement_epoch, reason="matched pending correction", "accepted validated near-teleport acknowledgement");
                }
                if is_movement_correction_ack_opcode(frame.opcode) && frame.opcode != 0x00C7 {
                    let matched = pending_movement_corrections.iter().position(|expected| {
                        expected.ack_opcode == frame.opcode
                            && (player_guid == Some(expected.mover) || controlled_mover == Some(expected.mover))
                            && validate_movement_correction_ack(frame.opcode, &frame.body, *expected).is_ok()
                    });
                    if let Some(index) = matched {
                        let expected = pending_movement_corrections.remove(index).expect("matched correction index exists");
                        let sequence = next_movement_sequence(&mut movement_mirror_sequence);
                        proxy_handoff_stamp = Some(MovementStamp::new(
                            MovementVisualSource::ProxyHandoff,
                            movement_session_id,
                            sequence,
                            *ownership_state.borrow(),
                            movement_mirror_epoch,
                            movement_world_generation,
                        ));
                        tracing::info!(account=%account_name, source="server_correction", sequence=movement_mirror_sequence, opcode=frame.opcode, mover=?expected.mover, session=movement_session_id, world_generation=movement_world_generation, ownership_generation=?ownership_state.borrow().generation, movement_epoch=?ownership_state.borrow().movement_epoch, reason="matched pending correction", "accepted validated movement correction acknowledgement");
                    } else {
                        tracing::warn!(account=%account_name, source="server_correction", sequence=movement_mirror_sequence, opcode=frame.opcode, session=movement_session_id, world_generation=movement_world_generation, ownership_generation=?ownership_state.borrow().generation, movement_epoch=?ownership_state.borrow().movement_epoch, reason="no matching pending correction", "dropped unmatched or malformed movement correction acknowledgement");
                        continue;
                    }
                }
                if is_player_movement_opcode(frame.opcode) {
                    let packet_sequence = next_movement_sequence(&mut movement_mirror_sequence);
                    let now = std::time::Instant::now();
                    let decoded = decode_simple_movement(frame.opcode, &frame.body);
                    let bot_visual_age = last_bot_visual.map(|(_, _, _, at)| at.elapsed());
                    let bot_locomotion_recent = ownership_state
                        .borrow()
                        .permits(crate::ownership::ClientKind::Bot)
                        || bot_visual_age.is_some_and(|age| age < BOT_VISUAL_ECHO_WINDOW);
                    let matching_bot_echo = match (last_bot_visual, decoded, bot_visual_age) {
                        (Some((visual, visual_mover, bot_opcode, _)), Some((client_mover, _, _, point, orientation)), Some(age)) => {
                            movement_matches_bot_visual(visual, visual_mover, bot_opcode, ClientMotion { mover: client_mover, point, orientation, opcode: frame.opcode }, age)
                        }
                        _ => false,
                    };
                    let active = gameplay_movement_context(controlled_mover, controlled_position,
                        controlled_flags, player_guid, canonical_position, canonical_flags);
                    let explicit_opcode = is_explicit_player_movement_intent(frame.opcode);
                    let explicit_player_intent = match decoded {
                        Some(motion) => match active.validate_manual(frame.opcode, motion, canonical_position, transfer) {
                            Ok(explicit) => explicit,
                            Err(reason) => {
                                suppress_client_movement_upstream = true;
                                tracing::warn!(account=%account_name, source="player", opcode=frame.opcode, sequence=movement_mirror_sequence, mover=?motion.0, expected_mover=?active.mover, reason, "dropped invalid attended player movement");
                                false
                            }
                        },
                        None => false,
                    };
                    let invalid_explicit_packet = explicit_opcode && !explicit_player_intent;

                    if invalid_explicit_packet {
                        suppress_client_movement_upstream = true;
                    } else if explicit_player_intent {
                        // Explicit validated input wins even if its starting position
                        // happens to match the most recent visual update.
                        tracing::info!(account=%account_name, source="player", opcode=frame.opcode, sequence=movement_mirror_sequence, owner=?ownership_state.borrow().mode, session=movement_session_id, world_generation=movement_world_generation, movement_epoch=?ownership_state.borrow().movement_epoch, ownership_generation=?ownership_state.borrow().generation, reason="validated explicit player intent", "accepted player movement takeover");
                        last_bot_visual = None;
                        invalidate_movement_mirror(&mut movement_mirror_epoch, &movement_mirror_tx);
                        airborne_intent = decoded.filter(|(guid, ..)| Some(*guid) == player_guid && controlled_mover.is_none()).zip(canonical_position).and_then(|((mover, flags, client_time, _, _), position)| {
                            wow_state::position::has_ground_falling_flag(flags).then_some(crate::configured_session::state::ManualAirborneSample { mover, map: position.map, client_time, world: movement_world_generation })
                        });
                        let (committed, receiver) = oneshot::channel();
                        if account.session_tx.send(SessionMessage::PlayerMovement { at: now, airborne: airborne_intent, committed }).await.is_err() {
                            tracing::warn!(account=%account_name, opcode=frame.opcode, reason="session actor unavailable", "dropped player movement because ownership handoff could not be committed");
                            continue;
                        }
                        if receiver.await.is_err() {
                            tracing::warn!(account=%account_name, opcode=frame.opcode, reason="ownership handoff did not commit", "dropped player movement because ownership handoff did not complete");
                            continue;
                        }
                    } else if should_suppress_bot_echo(matching_bot_echo) {
                        suppress_client_movement_upstream = true;
                        tracing::trace!(account=%account_name, source="bot", opcode=frame.opcode, sequence=movement_mirror_sequence, owner=?ownership_state.borrow().mode, session=movement_session_id, world_generation=movement_world_generation, movement_epoch=?ownership_state.borrow().movement_epoch, ownership_generation=?ownership_state.borrow().generation, reason="matched recent bot visual", "suppressed matching bot-authored movement/facing echo");
                    } else if bot_locomotion_recent {
                        // AzerothCore intentionally does not echo the mover's movement
                        // packet back to that same player. We mirror bot movement locally
                        // for the attended client, which can cause the stock client to emit
                        // passive heartbeat/stop feedback. That feedback is not new human
                        // intent and must not fence the bot or overwrite its upstream path.
                        suppress_client_movement_upstream = true;
                        tracing::trace!(account=%account_name, source="player", opcode=frame.opcode, sequence=movement_mirror_sequence, owner=?ownership_state.borrow().mode, session=movement_session_id, world_generation=movement_world_generation, movement_epoch=?ownership_state.borrow().movement_epoch, ownership_generation=?ownership_state.borrow().generation, reason="passive feedback while bot locomotion is active", "dropped passive client movement feedback");
                    }

                    if decoded.is_none() {
                        suppress_client_movement_upstream = true;
                        let owner = *ownership_state.borrow();
                        tracing::warn!(account=%account_name, source="player", sequence=packet_sequence, session=movement_session_id, opcode=frame.opcode, owner=?owner.mode, attended_control=?owner.attended_control, ownership_generation=owner.generation.get(), movement_epoch=owner.movement_epoch.get(), world_generation=movement_world_generation, reason="malformed movement packet layout", "dropped malformed player movement packet");
                    }

                    if !suppress_client_movement_upstream && !explicit_player_intent
                        && let Some((mover, flags, _, point, _)) = decoded
                    {
                        const MSG_MOVE_HEARTBEAT: u32 = 0x00EE;
                        let owner = *ownership_state.borrow();
                        let user_moving = owner.attended_control
                            == crate::ownership::AttendedControlState::PlayerAttachedBotOnUserMoving;
                        let displaced = active.position
                            .is_some_and(|position| position.point.distance(point) > 0.01);
                        manual_continuation = !matching_bot_echo
                            && owner.permits(crate::ownership::ClientKind::Player)
                            && player_guid == Some(mover) && controlled_mover.is_none();
                        if crate::configured_session::player::refresh_player_movement_grace(
                            user_moving, displaced, frame.opcode == MSG_MOVE_HEARTBEAT, flags,
                        ) {
                            let _ = account.session_tx.send(SessionMessage::PlayerMovementContinued {
                                at: now,
                                generation: owner.generation,
                            }).await;
                        }
                    }

                    if !suppress_client_movement_upstream && decoded.is_some() {
                        player_movement_stamp = Some(MovementStamp::new(
                            MovementVisualSource::Player,
                            movement_session_id,
                            packet_sequence,
                            *ownership_state.borrow(),
                            movement_mirror_epoch,
                            movement_world_generation,
                        ));
                    }

                    if let Some((guid, flags, client_time, point, orientation)) = decoded
                        && active.mover == Some(guid)
                        && let Some(mut current) = active.position
                    {
                        current.point = point;
                        current.orientation = orientation;
                        let source = if explicit_player_intent {
                            "client_intent"
                        } else if matching_bot_echo {
                            "client_bot_echo"
                        } else if suppress_client_movement_upstream {
                            "client_movement_suppressed"
                        } else {
                            "client_movement"
                        };
                        shared.action_logs.position(
                            &account_name, source, current,
                            PositionMetadata { mover: Some(guid), opcode: Some(frame.opcode), flags: Some(flags), client_time: Some(client_time) },
                        ).await;
                        if !suppress_client_movement_upstream {
                            player_movement_prediction = Some((guid, current, flags, client_time));
                        }
                    }
                }
                if let Some(request) = client_idle_request(&frame) {
                    // Only the actual current attended bot owner may discard
                    // passive client AFK/sit feedback. Do not suppress a
                    // request received under stale or temporary manual control.
                    let observed_owner = account.manual_input_revision.stamp(*ownership_state.borrow());
                    let movement_guard = account.movement_gate.clone().lock_owned().await;
                    let owner = account.manual_input_revision.stamp(*ownership_state.borrow());
                    let player_ready = movement_world_generation != 0
                        && player_guid.is_some_and(|guid| guid.0 != 0)
                        && canonical_position.is_some_and(|pose| pose.point.is_finite() && pose.orientation.is_finite())
                        && controlled_mover.is_none()
                        && !transfer.holds_bot_actions();
                    let suppress = suppress_attended_client_idle_request(
                        observed_owner, owner,
                        account.writer_sessions.current() == Some(writer_session),
                        player_ready, *assistance_armed.borrow(),
                    );
                    drop(movement_guard);
                    if suppress {
                        tracing::info!(account=%account_name, ?request, writer=writer_session.0,
                            world=movement_world_generation, ownership_generation=owner.generation.get(),
                            movement_epoch=owner.movement_epoch.get(), "suppressed passive attended client idle request during bot ownership");
                        continue;
                    }
                }
                if frame.opcode == 0x0095
                    && let Some((family, text)) = proxy_chat(&frame.body)
                {
                        if crate::commands::chat::is_local_namespace(text) {
                            tracing::info!(account=%account_name, ?family, command=%text, "local proxy chat command received");
                        }
                        let mission_id = MissionId(account.mission_counter.fetch_add(1, Ordering::Relaxed));
                        match crate::commands::parse_local(text, family, true, mission_id) {
                            Ok(Some(crate::commands::LocalCommand::Bot(command))) => {
                                match execute_bot_command(&account, command).await {
                                    Ok(lines) => {
                                        for line in lines {
                                            let notice = format!("[wow-bot] {line}");
                                            let _ = write_bot_notice(&mut dw, &mut down_enc, &notice).await;
                                        }
                                    }
                                    Err(error) => {
                                        tracing::warn!(account=%account_name, %error, "local bot command failed");
                                        let notice = format!("[wow-bot] {error}");
                                        let _ = write_bot_notice(&mut dw, &mut down_enc, &notice).await;
                                    }
                                }
                                continue;
                            }
                            Ok(Some(crate::commands::LocalCommand::Log(log))) => {
                                let notice =
                                    handle_log_command(&shared.action_logs, &account_name, log)
                                        .await
                                        .unwrap_or_else(|notice| notice);
                                let _ = write_bot_notice(&mut dw, &mut down_enc, &notice).await;
                                continue;
                            }
                            #[cfg(debug_assertions)]
                            Ok(Some(crate::commands::LocalCommand::DebugSay(text))) => {
                                // This loop owns the writer. Waiting on its broadcast receiver
                                // here would create a circular wait.
                                let notice = if account.config.debug_enabled {
                                    let (request, reply) = DebugSayRequest::new(DebugChatKind::Say, text);
                                    if let Err(error) = handle_debug_say_request(
                                        &shared, &account_name,
                                        player_guid.is_some() && canonical_position.is_some(),
                                        debug_social_character.as_ref().map(|(_, race)| *race),
                                        request, &mut uw, &mut up_enc,
                                    ).await {
                                        break Err(error);
                                    }
                                    match reply.await {
                                        Ok(Ok(message) | Err(message)) => format!("[wow-bot] {message}"),
                                        Err(_) => "[wow-bot] debug chat result was lost".into(),
                                    }
                                } else {
                                    "[wow-bot] debug_actions_disabled".into()
                                };
                                let _ = write_bot_notice(&mut dw, &mut down_enc, &notice).await;
                                continue;
                            }
                            #[cfg(debug_assertions)]
                            Ok(Some(crate::commands::LocalCommand::DebugGm(command))) => {
                                let notice = match execute_debug_chat(&account, DebugChatKind::Gm, &command).await {
                                    Ok(lines) => format!("[wow-bot] {}", lines.join(" ")),
                                    Err(error) => {
                                        tracing::warn!(account=%account_name, %error, "debug gm command failed");
                                        format!("[wow-bot] {error}")
                                    }
                                };
                                let _ = write_bot_notice(&mut dw, &mut down_enc, &notice).await;
                                continue;
                            }
                            Ok(None) => {}
                            Err(error) => {
                                tracing::warn!(account=%account_name, %error, command=%text, "invalid local proxy command");
                                // Recognized malformed bot commands give local usage
                                // feedback instead of becoming ordinary upstream chat.
                                // Existing debug/log namespaces retain their behavior.
                                if crate::commands::bot::is_namespace(text) {
                                    let notice = format!("[wow-bot] {error}");
                                    let _ = write_bot_notice(&mut dw, &mut down_enc, &notice).await;
                                }
                                continue;
                            }
                        }
                }
                if suppress_client_movement_upstream {
                    if let Some(sample) = airborne_intent {
                        let _ = account.session_tx.send(SessionMessage::PlayerAirborneWriteAbandoned(sample)).await;
                    }
                    continue;
                }
                let manual_talent = is_player_talent_request(frame.opcode, &frame.body);
                let manual_mutation = is_player_item_or_quest_mutation(frame.opcode, &frame.body);
                if manual_mutation && (player_guid.is_none() || canonical_position.is_none()
                    || controlled_mover.is_some() || transfer != AttendedTransfer::None)
                {
                    tracing::warn!(account=%account_name, opcode=frame.opcode, "dropped validated manual action without current player scope");
                    continue;
                }
                let manual_interact = player_guid.is_some()
                    && canonical_position.is_some()
                    && is_player_targeted_action_request(frame.opcode, &frame.body);
                if manual_talent || manual_interact || is_player_cast_request(frame.opcode, &frame.body) {
                    let original_owner = ownership_state.borrow().generation;
                    let (committed, receiver) = oneshot::channel();
                    let at = std::time::Instant::now();
                    let input = if manual_talent {
                        SessionMessage::PlayerTalentInput { at, committed }
                    } else {
                        SessionMessage::PlayerCast { at, committed }
                    };
                    let committed = account.session_tx.send(input).await.is_ok() && receiver.await.is_ok();
                    if committed && ownership_state.borrow().generation != original_owner {
                        last_bot_visual = None;
                        invalidate_movement_mirror(&mut movement_mirror_epoch, &movement_mirror_tx);
                    }
                    if manual_mutation {
                        let owner = *ownership_state.borrow();
                        if !committed || !owner.permits(crate::ownership::ClientKind::Player) {
                            tracing::warn!(account=%account_name, opcode=frame.opcode, "dropped manual action because ownership handoff did not commit");
                            continue;
                        }
                        // Reuse the current player write fence, not a movement
                        // prediction. This action carries no position evidence.
                        player_movement_stamp = Some(MovementStamp::new(
                            MovementVisualSource::Player,
                            movement_session_id,
                            next_movement_sequence(&mut movement_mirror_sequence),
                            owner,
                            movement_mirror_epoch,
                            movement_world_generation,
                        ));
                    }
                }
                log_loot_wire_packet(&account_name, "client_to_server", frame.opcode, &frame.body);
                if manual_loot_mutation(&frame)
                    || (bot_loot_visual_kneel && player_movement_stamp.is_some())
                {
                    if manual_loot_mutation(&frame) {
                        abandon_bot_loot(&account, &mut bot_loot).await;
                    }
                    if let Err(error) = sync_bot_loot_visual_kneel(
                        false,
                        &mut bot_loot_visual_kneel,
                        &mut dw,
                        &mut down_enc,
                    )
                    .await
                    {
                        break Err(error);
                    }
                }
                if frame.opcode == 0x015D && frame.body.len() >= 8 {
                    let guid = u64::from_le_bytes(frame.body[0..8].try_into().unwrap());
                    let _ = account.session_tx.send(SessionMessage::Observation(ProtocolObservation::LootOpened { target: EntityId(guid), ownership: wow_state::observation::LootOwnership::Player })).await;
                }
                if frame.opcode == 0x015F {
                    let _ = account.session_tx.send(SessionMessage::Observation(ProtocolObservation::LootClosed { ownership: wow_state::observation::LootOwnership::Player })).await;
                }
                if frame.opcode == CMSG_WARDEN_DATA::OPCODE { warden.client_to_server(&mut frame.body); }
                if let Some(stamp) = player_movement_stamp.or(proxy_handoff_stamp) {
                    let movement_guard = account.movement_gate.clone().lock_owned().await;
                    let owner = *ownership_state.borrow();
                    let source_is_permitted = match stamp.source {
                        MovementVisualSource::Player => owner.permits(crate::ownership::ClientKind::Player),
                        MovementVisualSource::ProxyHandoff => !owner.transitioning(),
                        MovementVisualSource::Bot | MovementVisualSource::Server => false,
                    };
                    if account.writer_sessions.current() != Some(writer_session)
                        || !source_is_permitted
                        || !movement_visual_is_current(stamp,
                            MovementStamp::new(stamp.source, movement_session_id, last_player_sequence, owner, movement_mirror_epoch, movement_world_generation),
                        )
                    {
                        tracing::warn!(account=%account_name, source=?stamp.source, sequence=stamp.sequence, session=stamp.session_id, owner=?owner.mode, ownership_generation=stamp.ownership_generation, movement_epoch=stamp.movement_epoch, world_generation=stamp.world_generation, reason="movement fence changed before upstream write", "dropped stale player movement packet");
                        drop(movement_guard);
                        if let Some(sample) = airborne_intent {
                            let _ = account.session_tx.send(SessionMessage::PlayerAirborneWriteAbandoned(sample)).await;
                        }
                        continue;
                    }
                    if stamp.source == MovementVisualSource::Player {
                        last_player_sequence = stamp.sequence;
                    }
                    let write_result = write_client_frame(&mut uw, &mut up_enc, &frame).await;
                    account.manual_input_revision.record_written_continuation(
                        write_result.is_ok(), manual_continuation && stamp.source == MovementVisualSource::Player
                            && owner.permits(crate::ownership::ClientKind::Player),
                        canonical_position, player_movement_prediction.as_ref().map(|(_, pose, _, _)| *pose),
                    );
                    // End only a delivered bot spline, under the same ownership
                    // fence as the successful player write. Server splines win.
                    if write_result.is_ok() && stamp.source == MovementVisualSource::Player
                        && controlled_mover.is_none()
                        && let Some((guid, current, _, client_time)) = player_movement_prediction
                    {
                        if projected_mover == Some(guid) {
                            if let Some(stop) = server_motion.accept_player_pose(
                                guid, current, client_time, frame.opcode, std::time::Instant::now(),
                            ) && let Err(error) = write_server_frame(&mut dw, &mut down_enc, &stop).await {
                                break Err(error);
                            }
                        } else {
                            server_motion.reset_to(guid, current, client_time);
                        }
                    }
                    drop(movement_guard);
                    if let Err(error) = write_result {
                        if let Some(sample) = airborne_intent {
                            let _ = account.session_tx.send(SessionMessage::PlayerAirborneWriteAbandoned(sample)).await;
                        }
                        break Err(error);
                    }
                    if stamp.source == MovementVisualSource::Player
                        && let Some((guid, current, flags, client_time)) = player_movement_prediction.take()
                    {
                        movement_clock.observe(client_time);
                        if controlled_mover == Some(guid) {
                            controlled_position = Some(current);
                            controlled_flags = flags;
                            // A delivered manual vehicle write is not a player position receipt.
                            continue;
                        }
                        canonical_position = Some(current);
                        canonical_flags = flags;
                        projected_mover = Some(guid);
                        let source = WrittenMovementSource::Player {
                            sequence: (player_guid == Some(guid) && controlled_mover.is_none()).then_some(stamp.sequence),
                            fall_land: frame.opcode == 0x00C9,
                        };
                        publish_local_movement(&account, owner, movement_world_generation,
                            source, Some(guid), client_time,
                            ProtocolObservation::PlayerPosition { position: current, moving: has_movement_flags(flags), flags, client_time }).await;
                    } else if let Some(sample) = airborne_intent {
                        let _ = account.session_tx.send(SessionMessage::PlayerAirborneWriteAbandoned(sample)).await;
                    }
                } else if let Err(e)=write_client_frame(&mut uw, &mut up_enc, &frame).await { break Err(e); }
                // Reached only after the original client frame was written.
                // A same-GUID manual mutation makes old/new responses ambiguous.
                record_manual_loot_write(&mut bot_loot, &frame);
                if frame.opcode == 0x00C7
                    && let Some((pending, client_time)) = validated_near_teleport_pose
                {
                    if let Some((mover, position, flags, client_time)) = pending.committed_pose(true, client_time) {
                        if transfer == AttendedTransfer::Near && player_guid == Some(mover) {
                            near_transfer_arrival = Some((mover, position, flags, client_time));
                        }
                        movement_clock.observe(client_time);
                        if controlled_mover == Some(mover) && player_guid != Some(mover) {
                            controlled_position = Some(position);
                            controlled_flags = flags;
                            let _ = account.session_tx.send(SessionMessage::Observation(ProtocolObservation::ControlledMover { mover: Some(mover), position: Some(position), flags })).await;
                        } else {
                            canonical_position = Some(position);
                            canonical_flags = flags;
                        }
                        server_motion.reset_to(mover, position, client_time);
                        projected_mover = Some(mover);
                    }
                    pending_near_teleport = None;
                }
                if let Some((mover, position, flags, client_time)) = near_transfer_arrival {
                    canonical_flags = flags;
                    let _ = account.session_tx.send(SessionMessage::Observation(
                        ProtocolObservation::PlayerPosition { position, moving: has_movement_flags(flags), flags, client_time }
                    )).await;
                    let _ = account.session_tx.send(SessionMessage::WorldTransferReady { world: movement_world_generation }).await;
                    transfer = AttendedTransfer::None;
                    tracing::debug!(?mover, "resumed after authoritative near transfer was acknowledged");
                }
                if transfer.can_finish_far(&frame) {
                    let _ = account.session_tx.send(SessionMessage::WorldAuthoritative(true)).await;
                    let _ = account.session_tx.send(SessionMessage::WorldTransferReady { world: movement_world_generation }).await;
                    transfer = AttendedTransfer::None;
                }
            }
            command = commands.recv() => {
                match command {
                    Ok(dispatch) => {
                        if transfer.holds_bot_actions() {
                            continue;
                        }
                        let owner = *ownership_state.borrow();
                        if !dispatch.is_current_for_writer(
                            account.manual_input_revision.stamp(owner), movement_world_generation,
                            *account.worker_lifecycle.borrow(), account.config.worker,
                            writer_session, account.writer_sessions.current(),
                        ) || !dispatch.is_new_sequence(&mut last_bot_command_sequence)
                        {
                            let (generation, movement_epoch, sequence, world_generation) = match &dispatch {
                                crate::configured_session::GameplayDispatch::BotAction { generation, movement_epoch, sequence, world_generation, .. } =>
                                    (Some(generation.get()), Some(movement_epoch.get()), Some(*sequence), Some(*world_generation)),
                                crate::configured_session::GameplayDispatch::Unfenced(_) | crate::configured_session::GameplayDispatch::ProxyHandoffStop { .. } => (None, None, None, None),
                            };
                            tracing::warn!(account=%account_name, source="bot", sequence, session=movement_session_id, ownership_generation=generation, current_generation=owner.generation.get(), movement_epoch, current_epoch=owner.movement_epoch.get(), world_generation, current_world_generation=movement_world_generation, owner=?owner.mode, attended_control=?owner.attended_control, reason="stale stamp or sequence", "dropped stale bot gameplay command before upstream routing");
                            continue;
                        }
                        let mut delivery = begin_admission_delivery(&account, &dispatch, writer_session);
                        if (dispatch.is_proxy_handoff_stop() && transfer != AttendedTransfer::None)
                            || !dispatch.owned_stop_matches(player_guid, controlled_mover, canonical_position, canonical_flags) {
                            tracing::warn!("dropped scoped owned stop before encoding because mover or map changed");
                            continue;
                        }
                        let command = dispatch.command().clone();
                        if taxi_blocks_dispatch(taxi_request_pending, taxi_guard.blocks_commands(), &dispatch) { continue; }
                        let taxi_activation=matches!(&command,GameplayCommand::TaxiActivate{..});
                        if bot_loot_blocks_admission(bot_loot.as_ref(), false, matches!(&command, GameplayCommand::TaxiMenu { .. } | GameplayCommand::TaxiActivate { .. })) { continue; }
                        {
                        let loot_candidate = BotLootLease::for_command(&command, &dispatch);
                        let bot_cast = bot_targeted_cast(&command).map(|(spell, target)| {
                                    let cast_count = match &command {
                                        GameplayCommand::UseItemInstance { cast_count, .. } => *cast_count,
                                        _ => 0,
                                    };
                                    let caster = if matches!(&command, GameplayCommand::VehicleCast { .. }) {
                                        controlled_mover
                                    } else { player_guid };
                                    (spell, target, cast_count, caster)
                                });
                                if bot_cast.as_ref().is_some_and(|(spell, _, _, _)| pending_bot_casts.contains_key(spell)) {
                                    tracing::debug!("deferred duplicate spell while correlated result remains unresolved");
                                    continue;
                                }
                        let gameobject_report_use = gameobject_report_use_for_command(&command);
                        let publish_movement_prediction =
                            should_publish_movement_prediction(&command);
                        let movement_context = gameplay_movement_context(
                            controlled_mover,
                            controlled_position,
                            controlled_flags,
                            player_guid,
                            canonical_position,
                            canonical_flags,
                        );
                        let bot_movement_elapsed_ms = last_bot_movement_at
                            .map(|at| at.elapsed().as_millis().min(u128::from(u32::MAX)) as u32)
                            .unwrap_or_default();
                        if let GameplayCommand::MoveTo(destination) = &command
                            && let Err(reason) = validate_movement_position(movement_context.position, *destination, bot_movement_elapsed_ms, MovementSource::Bot)
                        {
                            tracing::warn!(account=%account_name, source="bot", destination=?destination, reason, "dropped bot movement outside the accepted position bounds");
                            continue;
                        }
                        let interrupts_loot = command_interrupts_bot_loot(&command);
                        let command_is_stop = matches!(&command, GameplayCommand::StopMovement);
                        let command_is_move = matches!(&command, GameplayCommand::MoveTo(_));
                        match encode_gameplay_command(
                            command,
                            movement_context.mover,
                            movement_context.position,
                            movement_context.flags,
                            &mut movement_clock,
                        ) {
                            Ok(Some((frame, movement))) => {
                                tracing::info!(account=%account_name, opcode=frame.opcode, "bot gameplay packet transmitted");
                                shared.action_logs.packet(
                                    &account_name,
                                    "bot",
                                    "C2S",
                                    frame.opcode,
                                    &frame.body,
                                ).await;
                                log_loot_wire_packet(&account_name, "bot_to_server", frame.opcode, &frame.body);
                                let movement_guard = if dispatch.requires_write_fence() {
                                    Some(account.movement_gate.clone().lock_owned().await)
                                } else {
                                    None
                                };
                                if !dispatch.is_current_for_writer(
                                    account.manual_input_revision.stamp(*ownership_state.borrow()), movement_world_generation,
                                    *account.worker_lifecycle.borrow(), account.config.worker,
                                    writer_session, account.writer_sessions.current(),
                                ) || !dispatch.owned_stop_matches(player_guid, controlled_mover, canonical_position, canonical_flags) {
                                    tracing::warn!(account=%account_name, opcode=frame.opcode, "dropped bot gameplay command after ownership changed during encoding");
                                    continue;
                                }
                                if bot_loot_blocks_admission(bot_loot.as_ref(), loot_candidate.is_some(), false) {
                                    tracing::debug!("deferred loot-capable command while current loot reconciliation remains unresolved");
                                    continue;
                                }
                                if interrupts_loot && dispatch.bot_stamp().is_some() {
                                    let loot_owner = *ownership_state.borrow();
                                    if let Some(release) = interrupt_bot_loot(&mut bot_loot, loot_owner, movement_world_generation, tokio::time::Instant::now()) {
                                        if let Err(error) = write_bot_loot_frame(&shared, &account_name, &mut uw, &mut up_enc, &release).await {
                                            break Err(error);
                                        }
                                        if let Some(lease) = bot_loot.as_mut() {
                                            lease.release_written(tokio::time::Instant::now());
                                        }
                                    }
                                }
                                match write_primary_after_cleanup(
                                    || dispatch.is_current_for_writer(
                                        account.manual_input_revision.stamp(*ownership_state.borrow()), movement_world_generation,
                                        *account.worker_lifecycle.borrow(), account.config.worker,
                                        writer_session, account.writer_sessions.current(),
                                    ) && dispatch.owned_stop_matches(player_guid, controlled_mover, canonical_position, canonical_flags),
                                    write_client_frame(&mut uw, &mut up_enc, &frame),
                                    delivery.as_mut(), gameobject_report_use.is_some(),
                                ).await {
                                    Ok(true) => {}
                                    Ok(false) => continue,
                                    Err(error) => break Err(error),
                                }
                                if let Some(lease) = loot_candidate {
                                    install_written_bot_loot(&account,&mut bot_loot,lease,writer_session);
                                }
                                if interrupts_loot
                                    && (bot_loot_visual_kneel
                                        || (dispatch.bot_stamp().is_some()
                                            && bot_loot.as_ref().is_some_and(|lease| lease.interrupted)))
                                    && let Err(error) = sync_bot_loot_visual_kneel(false, &mut bot_loot_visual_kneel, &mut dw, &mut down_enc).await
                                {
                                    break Err(error);
                                }
                                if taxi_activation { taxi_request_pending=true; }
                                if command_is_move { last_bot_movement_at = Some(std::time::Instant::now()); }
                                if let Some((spell, target, cast_count, caster)) = bot_cast {
                                    pending_bot_casts.insert(spell, PendingBotCast {
                                        cast_count, target, caster, ranked_buff: matches!(dispatch.command(), GameplayCommand::MaintainBuff{..}), owner: dispatch.bot_stamp().map(|(owner, _, _, _)| owner), sent_at: std::time::Instant::now(),
                                    });
                                    tracing::info!(account=%account_name, opcode=frame.opcode, spell, ?target, "bot cast request transmitted");
                                }
                                if let Some((target, report)) = gameobject_report_use {
                                    shared.action_logs.packet(
                                        &account_name,
                                        "bot",
                                        "C2S",
                                        report.opcode,
                                        &report.body,
                                    ).await;
                                    match write_required_auxiliary(
                                        || dispatch.is_current_for_writer(
                                            account.manual_input_revision.stamp(*ownership_state.borrow()), movement_world_generation,
                                            *account.worker_lifecycle.borrow(), account.config.worker, writer_session, account.writer_sessions.current(),
                                        ),
                                        write_client_frame(&mut uw, &mut up_enc, &report), delivery.as_mut(),
                                    ).await {
                                        Ok(true) => tracing::info!(account=%account_name, opcode=report.opcode, ?target, "bot game-object report-use packet transmitted"),
                                        Ok(false) => {}
                                        Err(e) => break Err(e),
                                    }
                                }
                                let written_owner = *account.ownership_state.borrow();
                                let prediction_current = dispatch.is_current_for_writer(
                                    account.manual_input_revision.stamp(written_owner), movement_world_generation,
                                    *account.worker_lifecycle.borrow(), account.config.worker,
                                    writer_session, account.writer_sessions.current(),
                                );
                                drop(movement_guard);
                                if let Some((position, moving, flags, client_time)) = movement {
                                    let current_owner = *ownership_state.borrow();
                                    let bot_visual_stamp = dispatch.bot_stamp();
                                    if let Some(observation) = written_player_stop(&dispatch, current_owner, movement_world_generation, controlled_mover, movement_context.mover, position, flags, client_time) {
                                        canonical_position = Some(position);
                                        canonical_flags = flags;
                                        publish_local_movement(&account, written_owner, movement_world_generation, local_dispatch_provenance(&dispatch), movement_context.mover, client_time, observation).await;
                                    } else if let Some(observation) = written_player_facing(&dispatch, current_owner, movement_world_generation, controlled_mover, movement_context.mover, position) {
                                        // Keep the local encoding pose aligned with what was written;
                                        // the worker receives a distinct non-authoritative receipt.
                                        canonical_position = Some(position);
                                        publish_local_movement(&account, written_owner, movement_world_generation, local_dispatch_provenance(&dispatch), movement_context.mover, client_time, observation).await;
                                    } else if publish_movement_prediction
                                        && let Some(observation) = apply_written_movement_prediction(
                                            prediction_current && dispatch.is_current(current_owner, movement_world_generation),
                                            controlled_mover,
                                            (position, moving, flags, client_time),
                                            (&mut canonical_position, &mut canonical_flags),
                                            (&mut controlled_position, &mut controlled_flags),
                                        )
                                    {
                                        shared.action_logs.position(
                                            &account_name, "bot_prediction", position,
                                            PositionMetadata { mover: movement_context.mover, opcode: Some(frame.opcode), flags: Some(flags), client_time: Some(client_time) },
                                        ).await;
                                        publish_local_movement(&account, written_owner, movement_world_generation, local_dispatch_provenance(&dispatch), movement_context.mover, client_time, observation).await;
                                    }
                                    let visual_source = if let Some((_, _, _, world_generation)) = bot_visual_stamp
                                        && dispatch.is_current(*ownership_state.borrow(), movement_world_generation)
                                    {
                                        Some((MovementVisualSource::Bot, world_generation))
                                    } else if command_is_stop {
                                        Some((MovementVisualSource::ProxyHandoff, movement_world_generation))
                                    } else {
                                        None
                                    };
                                    if let Some((source, stamped_world_generation)) = visual_source
                                        && movement_visual_source_is_owned(source, *ownership_state.borrow()) {
                                            if source == MovementVisualSource::Bot {
                                                last_bot_visual = Some((position, movement_context.mover.unwrap_or(EntityId(0)), frame.opcode, std::time::Instant::now()));
                                            }
                                            let mover = movement_context.mover.unwrap_or(EntityId(0));
                                            if projected_mover != Some(mover) {
                                                if let Some(start) = movement_context.position {
                                                    server_motion.reset_to(mover, start, client_time.wrapping_sub(100));
                                                }
                                                projected_mover = Some(mover);
                                            }
                                            let visual = if command_is_stop {
                                                server_motion.stop(mover, position)
                                            } else {
                                                server_motion.project(mover, position, client_time, command_is_move)
                                            };
                                            if let Some(visual) = visual {
                                                let sequence = next_movement_sequence(&mut movement_mirror_sequence);
                                                let stamp = MovementStamp::new(
                                                    source,
                                                    movement_session_id,
                                                    sequence,
                                                    *ownership_state.borrow(),
                                                    movement_mirror_epoch,
                                                    stamped_world_generation,
                                                );
                                                if mirror_pending(&movement_mirror_rx) {
                                                    tracing::warn!(account=%account_name, skipped=1_u64, sequence, "replaced unread movement visual");
                                                }
                                                movement_mirror_tx.send_replace(Some(MovementMirror {
                                                    stamp,
                                                    frame: visual,
                                                }));
                                                tracing::debug!(account=%account_name, source=?stamp.source, sequence=stamp.sequence, session=stamp.session_id, ownership_generation=stamp.ownership_generation, movement_epoch=stamp.movement_epoch, world_generation=stamp.world_generation, reason="accepted", "stamped movement visual");
                                            }
                                        }
                                }
                            }
                            Ok(None) => {}
                            Err(other) => tracing::warn!(account=%account_name, command=%other, "gameplay command has no WotLK encoder yet; command rejected before upstream write"),
                        }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => tracing::warn!(account=%account_name, skipped=n, "gameplay command bus lagged"),
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            mirror = movement_mirror_rx.changed() => {
                match mirror {
                    Ok(()) => {
                        let update = movement_mirror_rx.borrow_and_update().clone();
                        if let Some(update) = update {
                            let current_owner = *ownership_state.borrow();
                            let source_owned = movement_visual_source_is_owned(update.stamp.source, current_owner);
                            if !source_owned
                                || !movement_visual_is_current(update.stamp,
                                    MovementStamp::new(update.stamp.source, movement_session_id, last_mirrored_sequence, current_owner, movement_mirror_epoch, movement_world_generation),
                                ) {
                                last_mirrored_sequence = last_mirrored_sequence.max(update.stamp.sequence);
                                tracing::debug!(account=%account_name, source=?update.stamp.source, sequence=update.stamp.sequence, session=update.stamp.session_id, current_session=movement_session_id, update_generation=update.stamp.ownership_generation, current_generation=?current_owner.generation, update_epoch=update.stamp.movement_epoch, current_epoch=?current_owner.movement_epoch, world_generation=update.stamp.world_generation, reason="stale or mismatched movement visual", "dropped movement mirror");
                                continue;
                            }
                            shared.action_logs.packet(
                                &account_name,
                                "bot_mirror",
                                "S2C",
                                u32::from(update.frame.opcode),
                                &update.frame.body,
                            ).await;
                            let movement_guard = account.movement_gate.clone().lock_owned().await;
                            let owner_before_write = *ownership_state.borrow();
                            let source_owned = movement_visual_source_is_owned(update.stamp.source, owner_before_write);
                            if !source_owned
                                || !movement_visual_is_current(update.stamp,
                                    MovementStamp::new(update.stamp.source, movement_session_id, last_mirrored_sequence, owner_before_write, movement_mirror_epoch, movement_world_generation),
                                )
                            {
                                last_mirrored_sequence = last_mirrored_sequence.max(update.stamp.sequence);
                                tracing::debug!(account=%account_name, source=?update.stamp.source, sequence=update.stamp.sequence, session=update.stamp.session_id, ownership_generation=update.stamp.ownership_generation, movement_epoch=update.stamp.movement_epoch, world_generation=update.stamp.world_generation, reason="fence changed before downstream write", "dropped queued movement visual");
                                continue;
                            }
                            if let Err(error) = write_server_frame(&mut dw, &mut down_enc, &update.frame)
                                .await
                                .with_context(|| format!("failed to mirror bot movement update {} to the player client", update.stamp.sequence))
                            {
                                tracing::error!(account=%account_name, sequence=update.stamp.sequence, %error, "player movement mirror failed; closing this world bridge for safe reconnect");
                                break Err(error);
                            }
                            server_motion.visual_written(std::time::Instant::now());
                            last_mirrored_sequence = update.stamp.sequence;
                            drop(movement_guard);
                        }
                    }
                    Err(_) => {
                        break Err(anyhow::anyhow!("bot movement mirror channel closed while the world bridge was active"));
                    }
                }
            }
            fence = visual_fence.recv() => {
                match fence {
                    Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        last_bot_visual = None;
                        invalidate_movement_mirror(&mut movement_mirror_epoch, &movement_mirror_tx);
                    }
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            server = server_frames.recv() => {
                let mut frame = match server {
                    Some(Ok(frame)) => frame,
                    Some(Err(error)) => break Err(error),
                    None => break Err(anyhow::anyhow!("attended server frame reader ended")),
                };
                let opcode = u32::from(frame.opcode);
                #[cfg(debug_assertions)]
                if opcode == 0x003B
                    && let Some((_, name, race)) =
                        select_wrath_character(&frame.body, account.config.character.as_deref())
                {
                    debug_social_character = Some((name, race));
                }
                if matches!(opcode, 0x003E | 0x003F | 0x0236) {
                    // Grants belong to this world/session, even when a new-world packet is invalid.
                    controlled_mover = None;
                    controlled_position = None;
                    controlled_flags = 0;
                    let hold_for_server = matches!(opcode, 0x003E | 0x003F);
                    if hold_for_server {
                        transfer = AttendedTransfer::FarPending;
                        abandon_bot_loot(&account, &mut bot_loot).await;
                        if let Err(error) = sync_bot_loot_visual_kneel(
                            false,
                            &mut bot_loot_visual_kneel,
                            &mut dw,
                            &mut down_enc,
                        )
                        .await
                        {
                            break Err(error);
                        }
                        pending_bot_casts.clear();
                    }
                    if !fence_world_movement(
                        &account,
                        &mut movement_world_generation,
                        &mut movement_mirror_epoch,
                        &movement_mirror_tx,
                        hold_for_server,
                    ).await {
                        break Err(anyhow::anyhow!("world-transition movement fence failed"));
                    }
                    last_bot_visual = None;
                    pending_near_teleport = None;
                    taxi_request_pending = false;
                    pending_movement_corrections.clear();
                    if hold_for_server {
                        let _ = account.session_tx.send(SessionMessage::WorldAuthoritative(false)).await;
                    }
                }
                if opcode == 0x003E {
                    match player_guid.and_then(|guid| {
                        new_world(&frame.body, guid.0).map(|observation| (guid, observation))
                    }) {
                        Some((guid, observation)) => {
                            let ProtocolObservation::WorldChanged { position, .. } = &observation else {
                                unreachable!("new-world parser returns a world-change observation");
                            };
                            let position = *position;
                            object_observer.change_world(position, Some(guid))?;
                            canonical_position = Some(position);
                            server_motion.reset_to(guid, position, movement_clock.current_timestamp());
                            projected_mover = Some(guid);
                            canonical_flags = 0;
                            controlled_mover = None;
                            controlled_position = None;
                            controlled_flags = 0;
                            let _ = account
                                .session_tx
                                .send(SessionMessage::Observation(observation))
                                .await;
                            transfer = AttendedTransfer::FarAwaitingClientAck;
                            tracing::info!(account=%account_name, map=position.map, "attended world transfer is waiting for the normal client acknowledgement");
                        }
                        None => {
                            tracing::error!(account=%account_name, body_len=frame.body.len(), has_player_guid=player_guid.is_some(), "failed to parse attended SMSG_NEW_WORLD; world state remains unchanged");
                        }
                    }
                }
                let mover_spline = server_spline_for_mover(
                    u32::from(frame.opcode), &frame.body, controlled_mover.or(player_guid),
                );
                let mut replaces_projection = mover_spline;
                let mut client_correction = None;
                if u32::from(frame.opcode) == 0x00C7 {
                    let parsed = parse_server_near_teleport(&frame.body)
                        .filter(|request| player_guid == Some(request.mover) || controlled_mover == Some(request.mover));
                    if !transfer.holds_bot_actions() && canonical_position.is_some()
                        && parsed.is_some_and(|request| Some(request.mover) == player_guid) {
                        if !fence_world_movement(&account, &mut movement_world_generation, &mut movement_mirror_epoch, &movement_mirror_tx, true).await {
                            break Err(anyhow::anyhow!("near-transfer action fence failed"));
                        }
                        transfer = AttendedTransfer::Near;
                        last_bot_visual = None;
                        abandon_bot_loot(&account, &mut bot_loot).await;
                        if let Err(error) = sync_bot_loot_visual_kneel(
                            false,
                            &mut bot_loot_visual_kneel,
                            &mut dw,
                            &mut down_enc,
                        )
                        .await
                        {
                            break Err(error);
                        }
                        pending_bot_casts.clear();
                    }
                    if let Some(request) = parsed {
                        let origin = if player_guid == Some(request.mover) { canonical_position } else { controlled_position };
                        PendingNearTeleport::register(&mut pending_near_teleport, PendingNearTeleport::new(request, origin, movement_session_id, movement_world_generation, tokio::time::Instant::now()));
                    } else {
                        tracing::warn!(account=%account_name, opcode=frame.opcode, "server near-teleport request has an invalid or unexpected mover; client acknowledgement will be rejected");
                    }
                } else if let Some(expected) = movement_correction_expectation(u32::from(frame.opcode), &frame.body)
                    && (player_guid == Some(expected.mover) || controlled_mover == Some(expected.mover))
                {
                    if pending_movement_corrections.len() == 64 {
                        pending_movement_corrections.pop_front();
                    }
                    pending_movement_corrections.push_back(expected);
                }
                shared.action_logs.packet(
                    &account_name,
                    "world",
                    "S2C",
                    u32::from(frame.opcode),
                    &frame.body,
                ).await;
                log_loot_wire_packet(&account_name, "server_to_bot", u32::from(frame.opcode), &frame.body);
                log_bot_cast_progress(
                    &account_name,
                    u32::from(frame.opcode),
                    &frame.body,
                    player_guid,
                    Some(account.ownership_state.borrow().generation),
                    &mut pending_bot_casts,
                );
                let loot_owner = *ownership_state.borrow();
                let suppress_bot_loot_frame = observe_bot_loot(
                    &account, movement_world_generation, &mut bot_loot, opcode, &frame.body,
                ).await && {
                    let current = *ownership_state.borrow();
                    current.permits(crate::ownership::ClientKind::Bot)
                        && current.generation == loot_owner.generation
                        && current.movement_epoch == loot_owner.movement_epoch
                };
                let should_kneel = suppress_bot_loot_frame
                    && bot_loot.as_ref().is_some_and(BotLootLease::visibly_looting)
                    || (bot_loot_visual_kneel && bot_loot.as_ref().is_some_and(BotLootLease::visibly_looting));
                if let Err(error) = sync_bot_loot_visual_kneel(
                    should_kneel,
                    &mut bot_loot_visual_kneel,
                    &mut dw,
                    &mut down_enc,
                )
                .await
                {
                    break Err(error);
                }
                const SMSG_CAST_FAILED_OPCODE: u32 = 0x0130;
                let current_cast_owner = Some(account.ownership_state.borrow().generation);
                if u32::from(frame.opcode) == SMSG_CAST_FAILED_OPCODE
                    && let Some((cast_count, spell, reason, target)) =
                        take_bot_cast_failure(&frame.body, &mut pending_bot_casts, current_cast_owner)
                    {
                        tracing::info!(account=%account_name, cast_count, spell, reason, ?target, "authoritative bot cast failure observed");
                        let _ = account.session_tx.send(SessionMessage::Observation(ProtocolObservation::CastFailed { spell, reason, target })).await;
                    }
                const SMSG_LOGIN_VERIFY_WORLD_OPCODE: u32 = 0x0236;
                if u32::from(frame.opcode) == SMSG_LOGIN_VERIFY_WORLD_OPCODE {
                    tracing::info!(account=%account_name, body_len=frame.body.len(), has_player_guid=player_guid.is_some(), "received SMSG_LOGIN_VERIFY_WORLD");
                    match player_guid {
                        Some(guid) => match login_verify_world(&frame.body, guid.0) {
                            Some(observation) => {
                                if let ProtocolObservation::EnteredWorld { position: Some(position), .. } = &observation {
                                    object_observer.set_world(*position, Some(guid))?;
                                    canonical_position = Some(*position);
                                    server_motion.reset_to(guid, *position, movement_clock.current_timestamp());
                                    projected_mover = Some(guid);
                                    canonical_flags = 0;
                                    if let Some(stop) = crate::configured_session::GameplayDispatch::proxy_handoff_stop(
                                        account.manual_input_revision.stamp(*ownership_state.borrow()), movement_world_generation, guid, position.map,
                                    ) {
                                        let _ = account.command_bus.send(stop);
                                    }
                                }
                                tracing::info!(account=%account_name, ?guid, "authoritative world-entry observation received");
                                let _ = account.session_tx.send(SessionMessage::Observation(observation)).await;
                                let _ = account.session_tx.send(SessionMessage::Observation(ProtocolObservation::TaxiClientAvailable { attended: true, headless_completion: false })).await;
                                let _ = account.session_tx.send(SessionMessage::WorldAuthoritative(true)).await;
                                let _ = account.session_tx.send(SessionMessage::WorldTransferReady { world: movement_world_generation }).await;
                                transfer = AttendedTransfer::None;
                            }
                            None => {
                                tracing::error!(account=%account_name, body_len=frame.body.len(), "failed to parse SMSG_LOGIN_VERIFY_WORLD; world authority remains false");
                            }
                        },
                        None => {
                            tracing::error!(account=%account_name, body_len=frame.body.len(), "SMSG_LOGIN_VERIFY_WORLD arrived before character GUID was captured; world authority remains false");
                        }
                    }
                }
                if let Some(ProtocolObservation::TaxiActivationReply {accepted})=protocol_observations::taxi_observations(u32::from(frame.opcode),&frame.body){taxi_guard.observe_reply(accepted);taxi_request_pending=false;}
                forward_protocol_observations(&account, &mut object_observer, (&mut cast_wire, movement_world_generation), (player_guid, (controlled_mover.is_none() && transfer == AttendedTransfer::None).then_some(movement_world_generation)), &account_name, u32::from(frame.opcode), &frame.body).await;
                match object_observer.observe(frame.opcode, &frame.body).await {
                    Ok(observations) => {
                        replaces_projection |= observations.iter().any(is_movement_observation);
                        for mut observation in observations {
                            if let ProtocolObservation::EntityUpsert{entity}=&observation && Some(entity.id)==player_guid && let Some(flags)=entity.unit_flags {taxi_guard.observe_unit_flags(flags);}
                            match &mut observation {
                            ProtocolObservation::PlayerPosition { position, flags, moving, client_time } => {
                                // Compare inbound and local movement on the same proxy clock.
                                *client_time = movement_clock.current_timestamp();
                                canonical_position = Some(*position);
                                canonical_flags = *flags;
                                if let Some(guid) = player_guid {
                                    let time = movement_clock.current_timestamp();
                                    client_correction = if !*moving && *flags == 0 && !mover_spline
                                        && !taxi_guard.blocks_commands() && !taxi_request_pending
                                        && controlled_mover.is_none() && !transfer.holds_bot_actions()
                                        && pending_near_teleport.is_none()
                                    {
                                        server_motion.reconcile_stationary(guid, *position, time)
                                    } else {
                                        server_motion.reset_to(guid, *position, time);
                                        None
                                    };
                                    projected_mover = Some(guid);
                                }
                                shared.action_logs.position(
                                    &account_name, "server_player_position", *position,
                                    PositionMetadata { mover: player_guid, opcode: Some(u32::from(frame.opcode)), flags: Some(*flags), client_time: None },
                                ).await;
                            }
                            ProtocolObservation::ControlledMover { mover, position, flags } => {
                                controlled_mover = *mover;
                                controlled_position = *position;
                                controlled_flags = *flags;
                                if let Some(position) = position {
                                    shared.action_logs.position(
                                        &account_name, "server_controlled_mover", *position,
                                        PositionMetadata { mover: *mover, opcode: Some(u32::from(frame.opcode)), flags: Some(*flags), client_time: None },
                                    ).await;
                                }
                                tracing::info!(account=%account_name, ?controlled_mover, has_position=controlled_position.is_some(), "authoritative controlled mover changed");
                            }
                            _ => {}
                            }
                            let _ = account.session_tx.send(SessionMessage::Observation(observation)).await;
                        }
                    }
                    Err(error) => tracing::warn!(account=%account_name, opcode=frame.opcode, %error, "Tentacli object observation failed; packet still relayed to client"),
                }
                if u32::from(frame.opcode) == SMSG_WARDEN_DATA::OPCODE { warden.server_to_client(&mut frame.body); }
                if !suppress_bot_loot_frame {
                    if replaces_projection || is_server_movement_visual_opcode(u32::from(frame.opcode)) {
                        // A near teleport advances the world fence itself. Stamp the
                        // frame after that transition or it will reject its own update.
                        let stamp = MovementStamp::new(
                            MovementVisualSource::Server,
                            movement_session_id,
                            next_movement_sequence(&mut movement_mirror_sequence),
                            *ownership_state.borrow(),
                            movement_mirror_epoch,
                            movement_world_generation,
                        );
                        let movement_guard = account.movement_gate.clone().lock_owned().await;
                        let owner = *ownership_state.borrow();
                        if !movement_visual_is_current(stamp,
                            MovementStamp::new(MovementVisualSource::Server, movement_session_id, last_server_sequence, owner, movement_mirror_epoch, movement_world_generation),
                        )
                        {
                            tracing::warn!(account=%account_name, source=?stamp.source, sequence=stamp.sequence, session=stamp.session_id, owner=?owner.mode, ownership_generation=stamp.ownership_generation, movement_epoch=stamp.movement_epoch, world_generation=stamp.world_generation, reason="movement fence changed before downstream write", "dropped stale server movement visual");
                            continue;
                        }
                        if replaces_projection {
                            invalidate_movement_mirror(&mut movement_mirror_epoch, &movement_mirror_tx);
                            last_bot_visual = None;
                            if mover_spline {
                                projected_mover = None;
                            }
                        }
                        last_server_sequence = stamp.sequence;
                        // The original server update must always follow the optional visual stop.
                        if let Some(stop) = client_correction
                            && controlled_mover.is_none() && !owner.transitioning()
                            && owner.permits(crate::ownership::ClientKind::Bot)
                            && owner.generation.get() == stamp.ownership_generation
                            && owner.movement_epoch.get() == stamp.movement_epoch
                            && let Err(error) = write_server_frame(&mut dw, &mut down_enc, &stop).await {
                                break Err(error);
                            }
                        let write_result = write_server_frame(&mut dw, &mut down_enc, &frame).await;
                        drop(movement_guard);
                        if let Err(error) = write_result { break Err(error); }
                    } else if let Err(e)=write_server_frame(&mut dw, &mut down_enc, &frame).await { break Err(e); }
                }
            }
        }
    };
    drop(client_reader);
    drop(server_reader);
    handoff.finish().await;
    result
}

async fn wait_for_headless_state(account: &AccountRuntime, expected: bool) -> Result<()> {
    let mut active = account.headless_active.subscribe();
    let mut lifecycle = account.worker_lifecycle.clone();
    loop {
        if *active.borrow_and_update() == expected {
            return Ok(());
        }
        if !lifecycle
            .borrow_and_update()
            .live_for(account.config.worker)
        {
            bail!("headless worker retired during player handoff");
        }
        tokio::select! {
            result = active.changed() => result.context("headless manager closed during handoff")?,
            result = lifecycle.changed() => result.context("worker lifecycle closed during handoff")?,
        }
    }
}

async fn wait_for_headless_permission(
    enabled: &mut watch::Receiver<bool>,
    lifecycle: &mut watch::Receiver<crate::configured_session::WorkerLifecycle>,
    expected: Option<WorkerGeneration>,
) -> bool {
    loop {
        let status = *lifecycle.borrow_and_update();
        if !status.live_for(expected) || lifecycle.has_changed().is_err() {
            return false;
        }
        if *enabled.borrow_and_update() && status.ready_for(expected) {
            return true;
        }
        tokio::select! {
            changed = lifecycle.changed() => if changed.is_err() { return false; },
            changed = enabled.changed() => if changed.is_err() { return false; },
        }
    }
}

async fn while_headless_enabled<T>(
    enabled: &mut watch::Receiver<bool>,
    lifecycle: &mut watch::Receiver<crate::configured_session::WorkerLifecycle>,
    expected: Option<WorkerGeneration>,
    session: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::pin!(session);
    loop {
        let status = *lifecycle.borrow_and_update();
        if !*enabled.borrow_and_update()
            || !status.live_for(expected)
            || lifecycle.has_changed().is_err()
        {
            return None;
        }
        if !status.ready_for(expected) {
            tokio::select! {
                changed = lifecycle.changed() => if changed.is_err() { return None; },
                changed = enabled.changed() => if changed.is_err() { return None; },
            }
            continue;
        }
        tokio::select! {
            biased;
            changed = lifecycle.changed() => if changed.is_err() { return None; },
            changed = enabled.changed() => if changed.is_err() { return None; },
            result = &mut session => {
                return (*enabled.borrow() && lifecycle.borrow().ready_for(expected)).then_some(result);
            }
        }
    }
}

/// A disconnected session cannot infer that a retry is now safe from silence.
async fn wait_for_headless_reentry(
    enabled: &mut watch::Receiver<bool>,
    lifecycle: &mut watch::Receiver<crate::configured_session::WorkerLifecycle>,
    expected: Option<WorkerGeneration>,
) -> bool {
    loop {
        let status = *lifecycle.borrow_and_update();
        if !status.live_for(expected) {
            return false;
        }
        if !*enabled.borrow_and_update() || !status.ready_for(expected) {
            return wait_for_headless_permission(enabled, lifecycle, expected).await;
        }
        tokio::select! {
            changed = enabled.changed() => if changed.is_err() { return false; },
            changed = lifecycle.changed() => if changed.is_err() { return false; },
        }
    }
}

fn transient_headless_network_failure(error: &anyhow::Error, entered_world: bool) -> bool {
    use std::io::ErrorKind;
    if !entered_world && error.is::<tokio::time::error::Elapsed>() {
        return true;
    }
    error.downcast_ref::<std::io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            ErrorKind::NetworkDown | ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable
        ) || (!entered_world
            && matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::TimedOut))
    })
}

async fn headless_session_manager(shared: SharedRuntime, account: AccountRuntime) {
    let mut enabled = account.headless_enabled.subscribe();
    let mut lifecycle = account.worker_lifecycle.clone();
    let expected = account.config.worker;
    let mut reconnect_delay = Duration::from_secs(1);
    loop {
        if !wait_for_headless_permission(&mut enabled, &mut lifecycle, expected).await {
            return;
        }
        tracing::info!(account=%account.config.account_name, ?account.config.character, "headless autonomous session requested");
        let Some(writer_session) = account.writer_sessions.allocate() else {
            tracing::error!(account=%account.config.account_name, "upstream writer incarnation exhausted");
            return;
        };
        account.headless_active.send_replace(true);
        let session_started = tokio::time::Instant::now();
        // Cancel startup as well as the established session on player handoff.
        let mut entered_world = false;
        let result = while_headless_enabled(
            &mut enabled,
            &mut lifecycle,
            expected,
            run_headless_world_session(
                shared.clone(),
                account.clone(),
                writer_session,
                &mut entered_world,
            ),
        )
        .await;
        let connected_for = session_started.elapsed();
        // Post teardown before a waiting attended bridge can enqueue its
        // connected/world events. The single actor mailbox preserves that order.
        let _ = account
            .session_tx
            .send(SessionMessage::Writer {
                writer: writer_session,
                event: Box::new(SessionMessage::UpstreamConnected(false)),
            })
            .await;
        account.headless_active.send_replace(false);
        if !lifecycle.borrow().live_for(expected) || lifecycle.has_changed().is_err() {
            return;
        }
        let result = match result {
            Some(result) if *enabled.borrow() => result,
            _ => {
                reconnect_delay = Duration::from_secs(1);
                tracing::info!(account=%account.config.account_name, "headless autonomous session yielded to attended player");
                continue;
            }
        };
        match result {
            Ok(()) => {
                tracing::info!(account=%account.config.account_name, connected_for_ms=connected_for.as_millis(), entered_world, "headless autonomous session ended; awaiting explicit readiness change")
            }
            Err(error) => {
                if error.is::<crate::auth::login::AccountBanned>() {
                    tracing::error!(lane=%account.config.lane,"server denied account access; automatic reconnection stopped");
                    let _ = account.headless_enabled.send(false);
                    return;
                }
                if is_missing_warden_client_image(&error) {
                    tracing::error!(
                        account=%account.config.account_name,
                        error=%format_args!("{error:#}"),
                        "headless session stopped; configure proxy.warden_client_image before retrying"
                    );
                    let _ = account.headless_enabled.send(false);
                    continue;
                }
                if transient_headless_network_failure(&error, entered_world) {
                    if entered_world {
                        reconnect_delay = Duration::from_secs(1);
                    }
                    tracing::warn!(account=%account.config.account_name, ?reconnect_delay, error=%format_args!("{error:#}"), "transient upstream network failure; reconnect scheduled");
                    let wait = while_headless_enabled(
                        &mut enabled,
                        &mut lifecycle,
                        expected,
                        tokio::time::sleep(reconnect_delay),
                    )
                    .await;
                    reconnect_delay = if wait.is_some() {
                        (reconnect_delay * 2).min(Duration::from_secs(15))
                    } else {
                        Duration::from_secs(1)
                    };
                    continue;
                }
                tracing::warn!(account=%account.config.account_name, connected_for_ms=connected_for.as_millis(), entered_world, error=%format_args!("{error:#}"), "headless autonomous session failed; awaiting explicit readiness change")
            }
        }
        reconnect_delay = Duration::from_secs(1);
        if !wait_for_headless_reentry(&mut enabled, &mut lifecycle, expected).await {
            return;
        }
    }
}

fn is_missing_warden_client_image(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string() == "Warden checks require proxy.warden_client_image")
}

async fn run_headless_world_session(
    shared: SharedRuntime,
    mut account: AccountRuntime,
    writer_session: crate::configured_session::WriterSessionId,
    entered_world: &mut bool,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + shared.config.handshake_timeout;
    let (upstream_login, addr, upstream, crypto) = tokio::time::timeout_at(deadline, async {
        let upstream_login = upstream_login(
            &upstream_config(&shared, &account),
            &account.config.password,
        )
        .await?;
        let addr = advertised(&upstream_login.world_host, upstream_login.world_port);
        let mut upstream = TcpStream::connect(&addr)
            .await
            .with_context(|| format!("connect headless upstream world {addr}"))?;
        let challenge =
            world_expect_server_message::<SMSG_AUTH_CHALLENGE, _>(&mut upstream).await?;
        let normalized = NormalizedString::new(account.config.account_name.to_uppercase())?;
        let seed = ProofSeed::new();
        let client_seed = seed.seed();
        let (proof, crypto) = seed.into_client_header_crypto(
            &normalized,
            upstream_login.session_key,
            challenge.server_seed,
        );
        CMSG_AUTH_SESSION {
            client_build: 12340,
            login_server_id: 0,
            username: account.config.account_name.to_uppercase(),
            login_server_type: 0,
            client_seed,
            region_id: 0,
            battleground_id: 0,
            realm_id: upstream_login.realm_id,
            dos_response: 0,
            client_proof: proof,
            addon_info: Vec::new(),
        }
        .tokio_write_unencrypted_client(&mut upstream)
        .await?;
        Ok::<_, anyhow::Error>((upstream_login, addr, upstream, crypto))
    })
    .await
    .context("headless upstream handshake timed out")??;
    let (mut enc, mut dec) = crypto.split();
    let (mut reader, mut writer) = upstream.into_split();
    let mut warden = WardenClient::new(
        &upstream_login.session_key,
        shared.config.warden_client_image.as_deref(),
    )?;
    let mut commands = account.command_bus.subscribe();
    #[cfg(debug_assertions)]
    let mut debug_say_rx = account.debug_say_tx.subscribe();
    #[cfg(not(debug_assertions))]
    let mut debug_say_rx = ();
    let mut object_observer =
        ObjectObservationRuntime::new().context("initialize headless Tentacli object observer")?;
    let mut player_guid = None;
    #[cfg(debug_assertions)]
    let mut pending_say_echo: Option<(std::time::Instant, String)> = None;
    let mut social_character: Option<(String, u8)> = None;
    let mut motion = PlayerMotion::default();
    let mut canonical_position = None;
    let mut canonical_flags = 0_u32;
    let mut controlled_mover = None;
    let mut controlled_position = None;
    let mut controlled_flags = 0_u32;
    let mut movement_clock = MovementClock::default();
    let mut headless_trade = headless_trade::HeadlessTrade::default();
    let mut auction = headless_auction::AuctionActor::default();
    let mut auction_owner = None;
    let mut taxi = headless_taxi::HeadlessTaxi::default();
    let mut bot_loot: Option<BotLootLease> = None;
    let mut cast_wire = PlayerCastWireState::default();
    let mut pending_bot_casts: HashMap<u32, PendingBotCast> = HashMap::new();
    let mut char_enum_requested = false;
    let mut player_login_requested = false;
    let mut world_transfer_pending = false;
    let mut movement_world_generation = register_upstream_writer(&mut account, writer_session)
        .await
        .context("could not register headless upstream writer")?
        .1;
    let headless_session = writer_session.0;
    let mut headless_near_pending: Option<PendingNearTeleport> = None;
    let mut last_bot_command_sequence: Option<(u64, u64, u64)> = None;
    let (_server_reader, mut server_rx) = frame_reader!(read_server_frame(&mut reader, &mut dec));
    const PONG_TIMEOUT: Duration = Duration::from_secs(15);
    let ping_interval = Duration::from_secs(30);
    let mut next_ping = tokio::time::Instant::now() + ping_interval;
    let mut ping_sequence = 1_u32;
    let mut pending_ping: Option<(u32, tokio::time::Instant)> = None;

    tracing::info!(account=%account.config.account_name, upstream=%addr, "headless upstream world authenticated socket established");

    loop {
        account.writer_sessions.update_physical_loot(
            writer_session,
            bot_loot.as_ref().and_then(BotLootLease::physical_snapshot),
        );
        let loot_ready = bot_loot.as_ref().is_some_and(BotLootLease::ready_to_write);
        let loot_deadline = bot_loot.as_ref().and_then(|lease| lease.deadline);
        let spline_completion_at = taxi.spline_completion_at();
        let trade_scope = headless_trade::TradeScope::current(
            *account.ownership_state.borrow(),
            movement_world_generation,
            player_guid,
            canonical_position.is_some() && controlled_mover.is_none() && !world_transfer_pending,
        );
        headless_trade.sync_scope(trade_scope);
        let near_deadline = headless_near_pending.and_then(PendingNearTeleport::wait_deadline);
        let trade_deadline = headless_trade.deadline();
        let pong_deadline = pending_ping.map(|(_, sent)| sent + PONG_TIMEOUT);
        tokio::select! {
            biased;
            _ = wait_optional_deadline(near_deadline) => {
                if let Some(pending) = headless_near_pending.as_mut() && pending.expire(tokio::time::Instant::now()) {
                    tracing::warn!(account=%account.config.account_name, world=pending.world, mover=?pending.request.mover, order=pending.request.order, ambiguous=pending.ambiguous,
                        "headless near transfer acknowledgement timed out; awaiting an exact repeated correction or fresh world entry");
                }
            }
            _ = wait_optional_deadline(loot_deadline) => {
                if let Some(lease) = bot_loot.as_mut() {
                    lease.expire_reconciliation(tokio::time::Instant::now());
                }
            }
            _ = wait_optional_deadline(trade_deadline) => {
                // Recheck exact scope under the same gate as explicit writes.
                let _guard = account.movement_gate.clone().lock_owned().await;
                if account.writer_sessions.current() != Some(writer_session)
                    || !account.worker_lifecycle.borrow().ready_for(account.config.worker)
                    || !*account.headless_enabled.borrow()
                {
                    headless_trade.sync_scope(None);
                    continue;
                }
                let scope = headless_trade::TradeScope::current(
                    *account.ownership_state.borrow(), movement_world_generation, player_guid,
                    canonical_position.is_some() && controlled_mover.is_none() && !world_transfer_pending,
                );
                headless_trade.sync_scope(scope);
                if scope.is_some() && headless_trade.expire_closing(tokio::time::Instant::now()) {
                    tracing::warn!(account=%account.config.account_name, "headless trade close unconfirmed; waiting for ordered new server proposal or terminal status");
                } else if scope.is_some() && let Some(decline) = headless_trade.decline_on_timeout() {
                    write_client_frame(&mut writer, &mut enc, &decline).await?;
                    headless_trade.sent(headless_trade::Response::Decline);
                    tracing::info!(account=%account.config.account_name, "declined unserviced headless trade proposal");
                }
            }
            _ = wait_optional_deadline(pong_deadline) => {
                bail!("headless world keepalive timed out");
            }
            debug_say = recv_debug_say(&mut debug_say_rx) => {
                #[cfg(debug_assertions)]
                if matches!(debug_say.kind, DebugChatKind::Say) {
                    pending_say_echo = Some((std::time::Instant::now(), debug_say.text.clone()));
                }
                #[cfg(debug_assertions)]
                handle_debug_say_request(
                    &shared,
                    &account.config.account_name,
                    player_guid.is_some() && canonical_position.is_some(),
                    social_character.as_ref().map(|(_, race)| *race),
                    debug_say,
                    &mut writer,
                    &mut enc,
                ).await?;
                #[cfg(not(debug_assertions))]
                let _ = debug_say;
            }
            _ = wait_optional_deadline(spline_completion_at) => {
                let _guard = account.movement_gate.clone().lock_owned().await;
                let owner = *account.ownership_state.borrow();
                if !world_transfer_pending && controlled_mover.is_none()
                    && let Some(completion) = taxi.service_spline_completion(tokio::time::Instant::now(), player_guid, owner, movement_world_generation, &mut movement_clock)
                {
                    shared.action_logs.packet(&account.config.account_name, "proxy", "C2S", completion.opcode, &completion.body).await;
                    write_client_frame(&mut writer, &mut enc, &completion).await?;
                    tracing::info!(account=%account.config.account_name, "headless taxi acknowledged the completed server-defined spline; waiting for authoritative landing");
                } else if world_transfer_pending || controlled_mover.is_some() {
                    taxi.suspend_completion();
                }
            }
            _ = std::future::ready(()), if loot_ready => {
                write_due_bot_loot!(bot_loot, account, shared, movement_world_generation, &mut writer, &mut enc)?;
            }
            command = commands.recv() => {
                match command {
                    Ok(dispatch) => {
                        let owner = *account.ownership_state.borrow();
                        if !dispatch.is_current_for_writer(
                            account.manual_input_revision.stamp(owner), movement_world_generation,
                            *account.worker_lifecycle.borrow(), account.config.worker,
                            writer_session, account.writer_sessions.current(),
                        ) || !dispatch.is_new_sequence(&mut last_bot_command_sequence)
                        {
                            let (generation, movement_epoch, sequence, world_generation) = match &dispatch {
                                crate::configured_session::GameplayDispatch::BotAction { generation, movement_epoch, sequence, world_generation, .. } =>
                                    (Some(generation.get()), Some(movement_epoch.get()), Some(*sequence), Some(*world_generation)),
                                crate::configured_session::GameplayDispatch::Unfenced(_) | crate::configured_session::GameplayDispatch::ProxyHandoffStop { .. } => (None, None, None, None),
                            };
                            tracing::warn!(account=%account.config.account_name, source="bot", sequence, session="headless", ownership_generation=generation, current_generation=owner.generation.get(), movement_epoch, current_epoch=owner.movement_epoch.get(), world_generation, current_world_generation=movement_world_generation, owner=?owner.mode, attended_control=?owner.attended_control, reason="stale stamp or sequence", "dropped stale bot gameplay command before headless routing");
                            continue;
                        }
                        let mut delivery = begin_admission_delivery(&account, &dispatch, writer_session);
                        if (dispatch.is_proxy_handoff_stop() && world_transfer_pending)
                            || !dispatch.owned_stop_matches(player_guid, controlled_mover, canonical_position, canonical_flags) {
                            tracing::warn!("dropped scoped owned stop before headless encoding because mover or map changed");
                            continue;
                        }
                        let mut command = dispatch.command().clone();
                        if taxi_blocks_dispatch(taxi.blocks_commands(), taxi.server_flight_known(), &dispatch) { continue; }
                        if matches!(command, GameplayCommand::TaxiMenu { .. } | GameplayCommand::TaxiActivate { .. })
                            && (!taxi.can_dispatch(&dispatch, player_guid, canonical_position, owner, movement_world_generation) || controlled_mover.is_some() || bot_loot_blocks_admission(bot_loot.as_ref(), false, true) || headless_trade.transition_pending())
                        { continue; }
                        if world_transfer_pending {
                            tracing::debug!(account=%account.config.account_name, "discarded bot action during world transfer");
                            continue;
                        }
                        if matches!(&command, GameplayCommand::TradeRespond { .. } | GameplayCommand::TradeAccept { .. }) {
                            let _guard = account.movement_gate.clone().lock_owned().await;
                            let owner = *account.ownership_state.borrow();
                            let scope = headless_trade::TradeScope::current(owner, movement_world_generation, player_guid,
                                canonical_position.is_some() && controlled_mover.is_none() && !world_transfer_pending);
                            headless_trade.sync_scope(scope);
                            if dispatch.bot_stamp().is_some()
                                && scope.is_some()
                                && dispatch.is_current_for_writer(
                                    owner, movement_world_generation,
                                    *account.worker_lifecycle.borrow(), account.config.worker,
                                    writer_session, account.writer_sessions.current(),
                                )
                                && let Some((trade_frame, response)) = headless_trade.prepare(&command)
                            {
                                // Revalidation and write share the headless world's
                                // same reader/actor; the server verifies partner index.
                                if !write_primary_after_cleanup(
                                    || dispatch.is_current_for_writer(
                                        account.manual_input_revision.stamp(*account.ownership_state.borrow()), movement_world_generation,
                                        *account.worker_lifecycle.borrow(), account.config.worker,
                                        writer_session, account.writer_sessions.current(),
                                    ),
                                    write_client_frame(&mut writer, &mut enc, &trade_frame), delivery.as_mut(), false,
                                ).await? { continue; }
                                headless_trade.sent(response);
                                tracing::debug!(account=%account.config.account_name, ?response, "sent a verified headless trade response");
                            }
                            continue;
                        }
                        if let GameplayCommand::AuctionInspect(work)|GameplayCommand::AuctionListSurplus(work)=&command {
                            let Some(player)=player_guid.filter(|_|controlled_mover.is_none() && canonical_position.is_some()) else{continue;};
                            let owner_now=*account.ownership_state.borrow();
                            if !owner_now.permits(crate::ownership::ClientKind::Bot) || owner_now.attendance != crate::ownership::AccountAttendance::Unattended {continue;}
                            let generation=(owner_now.generation,owner_now.movement_epoch);
                            if auction_owner.is_some_and(|old|old!=generation) {auction.quarantine();continue;}
                            if work.realm!=shared.config.realm_name || dispatch.bot_stamp().is_none()
                                || !object_observer.auction_source_matches(work).await {continue;}
                            let frame=if matches!(command,GameplayCommand::AuctionInspect(_)){
                                auction.start(headless_session,movement_world_generation,player,work)
                            }else{auction.list(headless_session,movement_world_generation,player,work)};
                            if let Some(frame)=frame {
                                auction_owner=Some(generation);
                                if !write_primary_after_cleanup(
                                    || dispatch.is_current_for_writer(account.manual_input_revision.stamp(*account.ownership_state.borrow()),movement_world_generation,*account.worker_lifecycle.borrow(),account.config.worker,writer_session,account.writer_sessions.current()),
                                    write_client_frame(&mut writer,&mut enc,&frame), delivery.as_mut(),false,
                                ).await? {auction.quarantine();}
                            }
                            continue;
                        }
                        let movement_context = gameplay_movement_context(
                            controlled_mover,
                            controlled_position,
                            controlled_flags,
                            player_guid,
                            canonical_position,
                            canonical_flags,
                        );
                        if controlled_mover.is_none() {
                            if motion.blocked(canonical_flags) && is_locomotion(&command) {
                                tracing::debug!("server suspended player movement");
                                continue;
                            }
                            if let GameplayCommand::MoveTo(ref mut to) = command
                                && let Some(from) = canonical_position {
                                *to = motion.limit(from.point, *to, std::time::Instant::now());
                            }
                        }
                        let encoded = match &command {
                            GameplayCommand::Chat { channel, text } => {
                                let Some(chat) = social_character.as_ref()
                                    .filter(|_| player_guid.is_some() && canonical_position.is_some()
                                        && dispatch.bot_stamp().is_some())
                                    .and_then(|(_, race)| headless_social::encode_fixed_reply(*channel, text, *race))
                                else {
                                    tracing::debug!(account=%account.config.account_name, "discarded unsupported or out-of-world headless chat");
                                    continue;
                                };
                                Ok(Some((chat, None)))
                            }
                            _ => encode_gameplay_command(
                                command.clone(),
                                movement_context.mover,
                                movement_context.position,
                                movement_context.flags,
                                &mut movement_clock,
                            ),
                        };
                        match encoded {
                            Ok(Some((frame, movement))) => {
                                if headless_trade::is_trade_client_opcode(frame.opcode) {
                                    tracing::warn!(account=%account.config.account_name, "blocked headless trade opcode outside its gift handler");
                                    continue;
                                }
                                let bot_cast = bot_targeted_cast(&command).map(|(spell, target)| {
                                    let cast_count = match &command {
                                        GameplayCommand::UseItemInstance { cast_count, .. } => *cast_count,
                                        _ => 0,
                                    };
                                    let caster = if matches!(&command, GameplayCommand::VehicleCast { .. }) {
                                        controlled_mover
                                    } else { player_guid };
                                    (spell, target, cast_count, caster)
                                });
                                if bot_cast.as_ref().is_some_and(|(spell, _, _, _)| pending_bot_casts.contains_key(spell)) {
                                    tracing::debug!("deferred duplicate spell while correlated result remains unresolved");
                                    continue;
                                }
                                let gameobject_report_use =
                                    gameobject_report_use_for_command(&command);
                                let loot_candidate = BotLootLease::for_command(&command, &dispatch);
                                shared.action_logs.packet(
                                    &account.config.account_name,
                                    "bot",
                                    "C2S",
                                    frame.opcode,
                                    &frame.body,
                                ).await;
                                log_loot_wire_packet(&account.config.account_name, "bot_to_server", frame.opcode, &frame.body);
                                let movement_guard = if dispatch.requires_write_fence() {
                                    Some(account.movement_gate.clone().lock_owned().await)
                                } else {
                                    None
                                };
                                if !dispatch.is_current_for_writer(
                                    account.manual_input_revision.stamp(*account.ownership_state.borrow()), movement_world_generation,
                                    *account.worker_lifecycle.borrow(), account.config.worker,
                                    writer_session, account.writer_sessions.current(),
                                ) || !dispatch.owned_stop_matches(player_guid, controlled_mover, canonical_position, canonical_flags) {
                                    tracing::warn!(account=%account.config.account_name, opcode=frame.opcode, "dropped bot gameplay command after ownership changed during headless encoding");
                                    continue;
                                }
                                let loot_owner = *account.ownership_state.borrow();
                                if bot_loot_blocks_admission(bot_loot.as_ref(), loot_candidate.is_some(), false) {
                                    tracing::debug!("deferred loot-capable command while current loot reconciliation remains unresolved");
                                    continue;
                                }
                                if command_interrupts_bot_loot(&command) && dispatch.bot_stamp().is_some()
                                    && let Some(release) = interrupt_bot_loot(&mut bot_loot, loot_owner, movement_world_generation, tokio::time::Instant::now())
                                {
                                    let name = &account.config.account_name;
                                    write_bot_loot_frame(&shared, name, &mut writer, &mut enc, &release).await?;
                                    if let Some(lease) = bot_loot.as_mut() {
                                        lease.release_written(tokio::time::Instant::now());
                                    }
                                }
                                if !write_primary_after_cleanup(
                                    || dispatch.is_current_for_writer(
                                        account.manual_input_revision.stamp(*account.ownership_state.borrow()), movement_world_generation,
                                        *account.worker_lifecycle.borrow(), account.config.worker,
                                        writer_session, account.writer_sessions.current(),
                                    ) && dispatch.owned_stop_matches(player_guid, controlled_mover, canonical_position, canonical_flags),
                                    write_client_frame(&mut writer, &mut enc, &frame),
                                    delivery.as_mut(), gameobject_report_use.is_some(),
                                ).await? { continue; }
                                taxi.dispatched(&dispatch, player_guid, canonical_position, tokio::time::Instant::now());
                                if let Some(lease) = loot_candidate {
                                    install_written_bot_loot(&account,&mut bot_loot,lease,writer_session);
                                }
                                tracing::info!(account=%account.config.account_name, opcode=frame.opcode, "headless bot gameplay packet transmitted");
                                if movement.is_some() && controlled_mover.is_none() {
                                    motion.sent = Some(std::time::Instant::now());
                                }
                                if let Some((spell, target, cast_count, caster)) = bot_cast {
                                    pending_bot_casts.insert(spell, PendingBotCast {
                                        cast_count, target, caster, ranked_buff: matches!(dispatch.command(), GameplayCommand::MaintainBuff{..}), owner: dispatch.bot_stamp().map(|(owner, _, _, _)| owner), sent_at: std::time::Instant::now(),
                                    });
                                    tracing::info!(account=%account.config.account_name, opcode=frame.opcode, spell, ?target, "headless bot cast request transmitted");
                                }
                                if let Some((target, report)) = gameobject_report_use {
                                    shared.action_logs.packet(
                                        &account.config.account_name,
                                        "bot",
                                        "C2S",
                                        report.opcode,
                                        &report.body,
                                    ).await;
                                    log_loot_wire_packet(
                                        &account.config.account_name,
                                        "bot_to_server",
                                        report.opcode,
                                        &report.body,
                                    );
                                    if write_required_auxiliary(
                                        || dispatch.is_current_for_writer(
                                            account.manual_input_revision.stamp(*account.ownership_state.borrow()), movement_world_generation,
                                            *account.worker_lifecycle.borrow(), account.config.worker, writer_session, account.writer_sessions.current(),
                                        ),
                                        write_client_frame(&mut writer, &mut enc, &report), delivery.as_mut(),
                                    ).await? {
                                        tracing::info!(account=%account.config.account_name, opcode=report.opcode, ?target, "headless bot game-object report-use packet transmitted");
                                    }
                                }
                                let written_owner = *account.ownership_state.borrow();
                                let prediction_current = dispatch.is_current_for_writer(
                                    account.manual_input_revision.stamp(written_owner), movement_world_generation,
                                    *account.worker_lifecycle.borrow(), account.config.worker,
                                    writer_session, account.writer_sessions.current(),
                                );
                                drop(movement_guard);
                                if let Some((position, moving, flags, client_time)) = movement {
                                    let current_owner = *account.ownership_state.borrow();
                                    if let Some(observation) = written_player_stop(&dispatch, current_owner, movement_world_generation, controlled_mover, movement_context.mover, position, flags, client_time) {
                                        canonical_position = Some(position);
                                        canonical_flags = flags;
                                        publish_local_movement(&account, written_owner, movement_world_generation, local_dispatch_provenance(&dispatch), movement_context.mover, client_time, observation).await;
                                    } else if let Some(observation) = written_player_facing(&dispatch, current_owner, movement_world_generation, controlled_mover, movement_context.mover, position) {
                                        canonical_position = Some(position);
                                        publish_local_movement(&account, written_owner, movement_world_generation, local_dispatch_provenance(&dispatch), movement_context.mover, client_time, observation).await;
                                    } else if should_publish_movement_prediction(&command)
                                        && let Some(observation) = apply_written_movement_prediction(
                                            prediction_current && dispatch.is_current(current_owner, movement_world_generation),
                                            controlled_mover,
                                            (position, moving, flags, client_time),
                                            (&mut canonical_position, &mut canonical_flags),
                                            (&mut controlled_position, &mut controlled_flags),
                                        )
                                    {
                                        shared.action_logs.position(
                                            &account.config.account_name, "bot_prediction", position,
                                            PositionMetadata { mover: movement_context.mover, opcode: Some(frame.opcode), flags: Some(flags), client_time: Some(client_time) },
                                        ).await;
                                        publish_local_movement(&account, written_owner, movement_world_generation, local_dispatch_provenance(&dispatch), movement_context.mover, client_time, observation).await;
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(reason) => tracing::warn!(account=%account.config.account_name, command=?command, %reason, "headless gameplay command has no encoder"),
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => tracing::warn!(account=%account.config.account_name, skipped, "headless command bus lagged"),
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            _ = tokio::time::sleep_until(next_ping) => {
                let sequence = ping_sequence;
                ping_sequence = ping_sequence.wrapping_add(1);
                let frame = make_headless_ping(sequence, 0);
                shared.action_logs.packet(
                    &account.config.account_name,
                    "proxy",
                    "C2S",
                    frame.opcode,
                    &frame.body,
                ).await;
                write_client_frame(&mut writer, &mut enc, &frame).await?;
                pending_ping = Some((sequence, tokio::time::Instant::now()));
                tracing::debug!(account=%account.config.account_name, sequence, opcode=frame.opcode, "headless client keepalive ping transmitted");
                next_ping = tokio::time::Instant::now() + ping_interval;
            }
            server = server_rx.recv() => {
                let frame = server.context("headless upstream reader ended")??;
                let opcode = u32::from(frame.opcode);
                if matches!(opcode, 0x003E | 0x003F | 0x0236) {
                    headless_near_pending = None;

                    taxi = headless_taxi::HeadlessTaxi::default();
                    let hold_for_server = matches!(opcode, 0x003E | 0x003F);
                    if hold_for_server {
                        world_transfer_pending = true;
                        abandon_bot_loot(&account, &mut bot_loot).await;
                        pending_bot_casts.clear();
                        let _ = account.session_tx.send(SessionMessage::WorldAuthoritative(false)).await;
                    }
                    match fence_actor_movement(&account, hold_for_server).await {
                        Some((epoch, generation)) => {
                            movement_world_generation = generation;
                            tracing::info!(account=%account.config.account_name, movement_epoch=epoch.get(), world_generation=generation, opcode, "headless movement fenced for world transition");
                        }
                        None => bail!("headless world-transition movement fence failed"),
                    }
                }
                shared.action_logs.packet(
                    &account.config.account_name,
                    "world",
                    "S2C",
                    opcode,
                    &frame.body,
                ).await;
                let in_world_player = player_guid.filter(|_| {
                    canonical_position.is_some() && !world_transfer_pending
                });
                #[cfg(debug_assertions)]
                if let (Some(player), Some((_sent, text))) = (in_world_player, pending_say_echo.as_ref())
                    && headless_social::matches_say_echo(opcode, &frame.body, player, text)
                {
                    tracing::info!(bytes=text.len(), "realm echoed exact debug say from controlled character");
                    pending_say_echo = None;
                }
                if let Some(player) = in_world_player
                    && let Some((name, _)) = social_character.as_ref()
                    && let Some((sender, channel, text)) =
                        headless_social::decode_player_chat(opcode, &frame.body, player)
                {
                    let _ = account.session_tx.send(SessionMessage::Observation(
                        ProtocolObservation::SocialChat {
                            sender, character_name: name.clone(), channel, text: text.to_owned(),
                        },
                    )).await;
                }
                let trade_scope = headless_trade::TradeScope::current(
                    *account.ownership_state.borrow(), movement_world_generation, in_world_player,
                    canonical_position.is_some() && controlled_mover.is_none() && !world_transfer_pending,
                );
                headless_trade.sync_scope(trade_scope);
                if trade_scope.is_some()
                    && let Some(trade) = headless_trade.observe(opcode, &frame.body, in_world_player)
                {
                    let _ = account.session_tx.send(SessionMessage::Observation(
                        ProtocolObservation::Trade(trade),
                    )).await;
                }
                log_bot_cast_progress(
                    &account.config.account_name,
                    opcode,
                    &frame.body,
                    player_guid,
                    Some(account.ownership_state.borrow().generation),
                    &mut pending_bot_casts,
                );
                if opcode == 0x0159 {
                    motion.observe_control(&frame.body,player_guid);
                }
                if matches!(opcode, FORCE_ROOT | FORCE_UNROOT)
                    && let Some(correction) = movement_correction_expectation(opcode,&frame.body)
                    && Some(correction.mover) == player_guid {
                    let prior_flags = canonical_flags;
                    canonical_flags = PlayerMotion::root_flags(canonical_flags, opcode == FORCE_ROOT);
                    if let Some(position) = canonical_position {
                        let fields = object_observer.movement_wire_fields(correction.mover,position,prior_flags).await.unwrap_or_default();
                        let ack = movement_ack(correction,canonical_flags,movement_clock.next_timestamp(),position,None,fields)
                            .map_err(anyhow::Error::msg).context("cannot safely encode root correction acknowledgement")?;
                        write_client_frame(&mut writer,&mut enc,&ack).await?;
                        motion.sent = Some(std::time::Instant::now());
                    }
                }
                if opcode == u32::from(SMSG_FORCE_RUN_SPEED_CHANGE_OPCODE)
                    && let Some((mover, move_event, speed)) =
                        parse_force_run_speed_change(&frame.body)
                    && player_guid == Some(mover)
                {
                    motion.speed = Some(speed);
                    if let Some(position) = canonical_position {
                        let correction = movement_correction_expectation(opcode,&frame.body).context("invalid speed correction")?;
                        let fields = object_observer.movement_wire_fields(correction.mover,position,canonical_flags).await.unwrap_or_default();
                        let ack = movement_ack(correction,canonical_flags,movement_clock.next_timestamp(),position,Some(speed),fields)
                            .map_err(anyhow::Error::msg).context("cannot safely encode speed correction acknowledgement")?;
                        shared.action_logs.packet(
                            &account.config.account_name,
                            "proxy",
                            "C2S",
                            ack.opcode,
                            &ack.body,
                        ).await;
                        write_client_frame(&mut writer, &mut enc, &ack).await?;
                        motion.sent = Some(std::time::Instant::now());
                        tracing::info!(
                            account=%account.config.account_name,
                            speed_yards_per_second=speed,
                            move_event,
                            opcode=ack.opcode,
                            "headless run speed update acknowledged"
                        );
                    } else {
                        tracing::warn!(
                            account=%account.config.account_name,
                            ?mover,
                            move_event,
                            "run speed update arrived before the player position was known; acknowledgement was not sent"
                        );
                    }
                }
                if frame.opcode == SMSG_TIME_SYNC_REQ_OPCODE {
                    let counter = parse_time_sync_request(&frame.body)
                        .context("SMSG_TIME_SYNC_REQ must contain exactly one u32 counter")?;
                    let response = encode_time_sync_response(
                        counter,
                        movement_clock.current_timestamp(),
                    );
                    shared.action_logs.packet(
                        &account.config.account_name,
                        "proxy",
                        "C2S",
                        response.opcode,
                        &response.body,
                    ).await;
                    write_client_frame(&mut writer, &mut enc, &response).await?;
                    tracing::debug!(account=%account.config.account_name, counter, "headless movement time synchronization response sent");
                    continue;
                }
                if opcode == 0x00C7
                    && let Some(request) = parse_server_near_teleport(&frame.body)
                    && (player_guid == Some(request.mover) || controlled_mover == Some(request.mover))
                {
                    taxi.suspend_completion();
                    let mover = request.mover;
                    let flags = request.flags;
                    let origin = if player_guid == Some(mover) { canonical_position } else { controlled_position };
                    if headless_near_transfer_starts(player_guid, mover, canonical_position.is_some(), world_transfer_pending) {
                        let (_, generation) = fence_actor_movement(&account, true).await.context("headless near-transfer action fence failed")?;
                        movement_world_generation = generation;
                        world_transfer_pending = true;
                        headless_near_pending = Some(PendingNearTeleport::new(request, origin, headless_session, movement_world_generation, tokio::time::Instant::now()));
                        abandon_bot_loot(&account, &mut bot_loot).await;
                        pending_bot_casts.clear();
                    } else if headless_near_pending.is_some() {
                        PendingNearTeleport::register(&mut headless_near_pending, PendingNearTeleport::new(request, origin, headless_session, movement_world_generation, tokio::time::Instant::now()));
                    }
                    let holding_near_transfer = headless_near_transfer_can_finish(headless_near_pending, request, headless_session, movement_world_generation);
                    if headless_near_pending.is_some() && !holding_near_transfer {
                        // Competing outstanding near requests have no ACK token
                        // to disambiguate them. Never release the existing fence.
                        continue;
                    }
                    let client_time = movement_clock.next_timestamp();
                    let ack = encode_near_teleport_ack(mover, flags, client_time);
                    shared.action_logs.packet(&account.config.account_name, "proxy", "C2S", ack.opcode, &ack.body).await;
                    let movement_guard = account.movement_gate.clone().lock_owned().await;
                    let owner = *account.ownership_state.borrow();
                    if owner.transitioning() {
                        // Do not acknowledge under a handoff in progress. A
                        // fresh world/server correction can resolve this fence.
                        tracing::warn!(account=%account.config.account_name, ?mover, "headless near teleport remains fenced during ownership transition");
                        drop(movement_guard);
                        continue;
                    }
                    write_client_frame(&mut writer, &mut enc, &ack).await?;
                    drop(movement_guard);
                    let arrived = if holding_near_transfer {
                        headless_near_pending.and_then(|pending| pending.committed_pose(true, client_time)).map(|(_, position, _, _)| position)
                    } else {
                        origin.map(|origin| WorldPosition { map: origin.map, point: request.point, orientation: request.orientation })
                    };
                    if let Some(position) = arrived {
                        if player_guid == Some(mover) {
                            canonical_position = Some(position);
                            canonical_flags = flags;
                            let _ = account.session_tx.send(SessionMessage::Observation(ProtocolObservation::PlayerPosition {position, moving: has_movement_flags(flags), flags, client_time})).await;
                        } else if controlled_mover == Some(mover) {
                            controlled_position = Some(position);
                            controlled_flags = flags;
                            let _ = account.session_tx.send(SessionMessage::Observation(ProtocolObservation::ControlledMover { mover: Some(mover), position: Some(position), flags })).await;
                        }
                        if holding_near_transfer {
                            headless_near_pending = None;
                            world_transfer_pending = false;
                            let _ = account.session_tx.send(SessionMessage::WorldTransferReady { world: movement_world_generation }).await;
                        }
                    }
                    tracing::info!(account=%account.config.account_name, ?mover, "headless near teleport acknowledged");
                }
                if opcode == 0x01DD
                    && let Some(sequence) = parse_headless_pong(&frame.body) {
                        if let Some((pending, sent_at)) = pending_ping.filter(|(pending, _)| *pending == sequence) {
                            pending_ping = None;
                            tracing::debug!(account=%account.config.account_name, sequence=pending, rtt_ms=sent_at.elapsed().as_millis(), "headless server keepalive pong received");
                        } else {
                            tracing::debug!(account=%account.config.account_name, sequence, "headless server pong did not match pending ping");
                        }
                    }
                if opcode == 0x01EE && !char_enum_requested {
                    let request = ClientFrame { opcode: 0x0037, body: Vec::new() };
                    shared.action_logs.packet(&account.config.account_name, "proxy", "C2S", request.opcode, &request.body).await;
                    write_client_frame(&mut writer, &mut enc, &request).await?;
                    char_enum_requested = true;
                    tracing::info!(account=%account.config.account_name, "headless character enumeration requested");
                    continue;
                }
                if opcode == 0x003B && !player_login_requested {
                    let (guid, name, race) = select_wrath_character(&frame.body, account.config.character.as_deref())
                        .context("configured headless character was not present in SMSG_CHAR_ENUM")?;
                    player_guid = Some(EntityId(guid));
                    object_observer.set_player_guid(EntityId(guid));
                    let request = ClientFrame { opcode: 0x003D, body: guid.to_le_bytes().to_vec() };
                    shared.action_logs.packet(&account.config.account_name, "proxy", "C2S", request.opcode, &request.body).await;
                    write_client_frame(&mut writer, &mut enc, &request).await?;
                    player_login_requested = true;
                    tracing::info!(account=%account.config.account_name, character=%name, guid=%format_args!("0x{guid:016X}"), "headless configured character login requested");
                    social_character = Some((name, race));
                    continue;
                }
                if opcode == SMSG_WARDEN_DATA::OPCODE {
                    let reply = warden.handle(&frame.body).context("headless Warden exchange failed")?;
                    if let Some(body) = reply.body {
                        let response = ClientFrame {
                            opcode: CMSG_WARDEN_DATA::OPCODE,
                            body,
                        };
                        shared.action_logs.packet(&account.config.account_name, "proxy", "C2S", response.opcode, &response.body).await;
                        write_client_frame(&mut writer, &mut enc, &response).await?;
                    }
                    if reply.event != "module chunk" {
                        tracing::info!(account=%account.config.account_name, event=reply.event, "headless Warden exchange advanced");
                    }
                    continue;
                }
                log_loot_wire_packet(&account.config.account_name, "server_to_bot", opcode, &frame.body);
                observe_bot_loot(&account, movement_world_generation, &mut bot_loot, opcode, &frame.body).await;
                let current_cast_owner = Some(account.ownership_state.borrow().generation);
                if opcode == 0x0130
                    && let Some((cast_count, spell, reason, target)) =
                        take_bot_cast_failure(&frame.body, &mut pending_bot_casts, current_cast_owner)
                    {
                        tracing::warn!(account=%account.config.account_name, cast_count, spell, reason, ?target, "authoritative bot cast failure observed");
                        let _ = account.session_tx.send(SessionMessage::Observation(ProtocolObservation::CastFailed { spell, reason, target })).await;
                    }
                if opcode == 0x003E {
                    let mut valid_world = false;
                    if let Some(guid) = player_guid
                        && let Some(ProtocolObservation::WorldChanged { position, .. }) = new_world(&frame.body, guid.0)
                    {
                        canonical_position = Some(position);
                        canonical_flags = 0;
                        controlled_mover = None;
                        controlled_position = None;
                        controlled_flags = 0;
                        object_observer.change_world(position, Some(guid))?;
                        let _ = account.session_tx.send(SessionMessage::Observation(ProtocolObservation::WorldChanged {
                            character_guid: guid.0,
                            position,
                        })).await;
                        valid_world = true;
                    }
                    // Keep movement_clock alive across the transfer. The
                    // server's clockDelta still maps this client clock to its
                    // clock for the lifetime of this world session.
                    // MSG_MOVE_WORLDPORT_ACK has an empty body. The server holds
                    // a far teleport open until this packet arrives.
                    let ack = ClientFrame {
                        opcode: 0x00DC,
                        body: Vec::new(),
                    };
                    shared.action_logs.packet(&account.config.account_name, "proxy", "C2S", ack.opcode, &ack.body).await;
                    write_client_frame(&mut writer, &mut enc, &ack).await?;
                    if valid_world {
                        world_transfer_pending = false;
                        let _ = account.session_tx.send(SessionMessage::WorldAuthoritative(true)).await;
                        let _ = account.session_tx.send(SessionMessage::WorldTransferReady { world: movement_world_generation }).await;
                    }
                    tracing::info!(account=%account.config.account_name, opcode, "headless world transfer acknowledged");
                }
                if opcode == 0x0236
                    && let Some(guid) = player_guid
                        && let Some(observation) = login_verify_world(&frame.body, guid.0) {
                            if let ProtocolObservation::EnteredWorld { position: Some(position), .. } = &observation {
                                object_observer.set_world(*position, Some(guid))?;
                                canonical_position = Some(*position);
                                canonical_flags = 0;
                                *entered_world = true;
                            }
                            let _ = account.session_tx.send(SessionMessage::Observation(observation)).await;
                            let _ = account.session_tx.send(SessionMessage::Observation(ProtocolObservation::TaxiClientAvailable { attended: false, headless_completion: true })).await;
                            let _ = account.session_tx.send(SessionMessage::WorldAuthoritative(true)).await;
                            let _ = account.session_tx.send(SessionMessage::WorldTransferReady { world: movement_world_generation }).await;
                            world_transfer_pending = false;
                            let default_mission = MissionId(account.mission_counter.fetch_add(1, Ordering::Relaxed));
                            let (committed, receiver) = oneshot::channel();
                            if account.session_tx.send(SessionMessage::HeadlessReady {
                                character_guid: guid.0,
                                default_mission,
                                committed,
                            }).await.is_ok() {
                                let automation = receiver.await == Ok(true);
                                tracing::info!(account=%account.config.account_name, ?guid, automation, "headless configured character entered world authoritatively");
                            }
                        }
                if let Some(observation) = protocol_observations::taxi_observations(opcode, &frame.body) {
                    taxi.observe(&observation, tokio::time::Instant::now());
                }
                if !world_transfer_pending && controlled_mover.is_none() {
                    taxi.observe_spline(opcode, &frame.body, player_guid, tokio::time::Instant::now());
                }
                forward_protocol_observations(&account, &mut object_observer, (&mut cast_wire, movement_world_generation), (player_guid, None), &account.config.account_name, opcode, &frame.body).await;
                let auction_ownership=*account.ownership_state.borrow();
                let auction_current=auction_owner.is_some_and(|old|old==(auction_ownership.generation,auction_ownership.movement_epoch))
                    && auction_ownership.permits(crate::ownership::ClientKind::Bot)
                    && auction_ownership.attendance==crate::ownership::AccountAttendance::Unattended
                    && account.writer_sessions.current()==Some(writer_session);
                if !auction_current && auction_owner.is_some(){auction.quarantine();}
                if let Some(player)=player_guid.filter(|_| auction_current && !world_transfer_pending && controlled_mover.is_none()) {
                    if opcode==0x255 {
                        if let Some(query)=auction.inspect_hello(headless_session,movement_world_generation,player,&frame.body) {
                            let _auction_gate = account.movement_gate.clone().lock_owned().await;
                            let current=*account.ownership_state.borrow();
                            if auction_owner==Some((current.generation,current.movement_epoch))
                                && current.permits(crate::ownership::ClientKind::Bot)
                                && current.attendance==crate::ownership::AccountAttendance::Unattended
                                && account.writer_sessions.current()==Some(writer_session) {
                                write_client_frame(&mut writer,&mut enc,&query).await?;
                            }else{auction.quarantine();}
                        }
                    } else if opcode==0x25c {
                        if let Some(view)=auction.quote(headless_session,movement_world_generation,player,&frame.body) {
                            let _=account.session_tx.send(SessionMessage::Observation(ProtocolObservation::AuctionInspectionObserved(view))).await;
                        }
                    } else if opcode==0x25b {
                        if let Some(owner_query)=auction.listed(headless_session,movement_world_generation,player,&frame.body) {
                            let _auction_gate = account.movement_gate.clone().lock_owned().await;
                            let current=*account.ownership_state.borrow();
                            if auction_owner==Some((current.generation,current.movement_epoch))
                                && current.permits(crate::ownership::ClientKind::Bot)
                                && current.attendance==crate::ownership::AccountAttendance::Unattended
                                && account.writer_sessions.current()==Some(writer_session) {
                                write_client_frame(&mut writer,&mut enc,&owner_query).await?;
                            }else{auction.quarantine();}
                        }
                    } else if opcode==0x25d {auction.owner_page(&frame.body);}
                    if let Some(work)=auction.source()
                        && let Some((absent,count,money))=object_observer.auction_settlement(work).await
                    {
                        let unchanged=object_observer.auction_source_matches(work).await;
                        if let Some(rejection)=auction.rejected(headless_session,movement_world_generation,player,unchanged,count,money) {
                            let _=account.session_tx.send(SessionMessage::Observation(ProtocolObservation::AuctionListingRejected(rejection))).await;
                        }else if let Some(receipt)=auction.reconcile(headless_session,movement_world_generation,player,absent,count,money) {
                            let _=account.session_tx.send(SessionMessage::Observation(ProtocolObservation::AuctionListingConfirmed(receipt))).await;
                        } else if let Some(refresh)=auction.refresh_owned_after_physical_evidence(headless_session,movement_world_generation,player,absent,count,money){
                            let _auction_gate=account.movement_gate.clone().lock_owned().await;
                            let current=*account.ownership_state.borrow();
                            if auction_owner==Some((current.generation,current.movement_epoch))
                                && current.permits(crate::ownership::ClientKind::Bot)
                                && current.attendance==crate::ownership::AccountAttendance::Unattended
                                && account.writer_sessions.current()==Some(writer_session){
                                write_client_frame(&mut writer,&mut enc,&refresh).await?;
                            }else{auction.quarantine();}
                        }
                    }
                }
                match object_observer.observe(frame.opcode, &frame.body).await {
                    Ok(observations) => for mut observation in observations {
                        if let ProtocolObservation::EntityUpsert { entity } = &observation
                            && Some(entity.id) == player_guid
                            && let Some(flags) = entity.unit_flags
                        {
                            taxi.observe_flags(flags, tokio::time::Instant::now());
                        }
                        // Server object updates use server uptime. Progress checks
                        // compare samples on the headless client's monotonic clock.
                        if let ProtocolObservation::PlayerPosition { position, flags, client_time, .. } = &mut observation {
                            *client_time = movement_clock.current_timestamp();
                            canonical_position = Some(*position);
                            canonical_flags = *flags;
                        }
                        if let ProtocolObservation::RunSpeedChanged { yards_per_second } = &observation {
                            motion.speed = Some(*yards_per_second);
                        }
                        if let ProtocolObservation::ControlledMover { mover, position, flags } = &observation {
                            controlled_mover = *mover;
                            controlled_position = *position;
                            controlled_flags = *flags;
                            if let Some(position) = position {
                                shared.action_logs.position(
                                    &account.config.account_name, "server_controlled_mover", *position,
                                    PositionMetadata { mover: *mover, opcode: Some(opcode), flags: Some(*flags), client_time: None },
                                ).await;
                            }
                        }
                        let _ = account.session_tx.send(SessionMessage::Observation(observation)).await;
                    },
                    Err(error) => tracing::warn!(account=%account.config.account_name, opcode, %error, "headless Tentacli observation failed"),
                }
                // A server stop spline is actual positional evidence, not the
                // estimated flight endpoint or a queued completion request.
                if !world_transfer_pending && controlled_mover.is_none()
                    && let Some(position) = taxi.confirmed_terminal(canonical_position, canonical_flags)
                {
                    canonical_position = Some(position);
                    let _ = account.session_tx.send(SessionMessage::Observation(ProtocolObservation::PlayerPosition {
                        position, moving: false, flags: canonical_flags, client_time: movement_clock.current_timestamp(),
                    })).await;
                }
                taxi.release_if_grounded(canonical_position, canonical_flags, controlled_mover.is_none());
            }
        }
    }
}

fn select_wrath_character(body: &[u8], configured: Option<&str>) -> Option<(u64, String, u8)> {
    const FIXED_TAIL_AFTER_NAME: usize = 9 + 4 + 4 + 12 + 4 + 4 + 4 + 1 + 4 + 4 + 4 + 23 * 9;
    let (&count, mut rest) = body.split_first()?;
    let mut first = None;
    for _ in 0..count {
        let guid = u64::from_le_bytes(rest.get(..8)?.try_into().ok()?);
        rest = rest.get(8..)?;
        let end = rest.iter().position(|byte| *byte == 0)?;
        let name = std::str::from_utf8(rest.get(..end)?).ok()?.to_owned();
        rest = rest.get(end + 1..)?;
        let race = *rest.first()?;
        if first.is_none() {
            first = Some((guid, name.clone(), race));
        }
        if configured.is_some_and(|wanted| name.eq_ignore_ascii_case(wanted)) {
            return Some((guid, name, race));
        }
        rest = rest.get(FIXED_TAIL_AFTER_NAME..)?;
    }
    if configured.is_none_or(|name| name.trim().is_empty()) {
        first
    } else {
        None
    }
}

fn bot_targeted_cast(command: &GameplayCommand) -> Option<(u32, Option<EntityId>)> {
    match command {
        GameplayCommand::ProcessProfessionItem {
            operation,
            selection,
        } => Some((operation.spell(), Some(selection.item_guid))),
        GameplayCommand::Fish => Some((wow_domain::fishing::SPELL_ID, None)),
        GameplayCommand::CraftRecipe { recipe } => Some((*recipe, None)),
        GameplayCommand::Cast { spell, target }
        | GameplayCommand::VehicleCast { spell, target } => Some((*spell, *target)),
        GameplayCommand::CastOnItem { spell, item_guid }
        | GameplayCommand::EnchantEquipment {
            spell, item_guid, ..
        } => Some((*spell, Some(*item_guid))),
        GameplayCommand::MaintainBuff { spell, target } => Some((*spell, Some(*target))),
        GameplayCommand::SummonPet { spell, player } => Some((*spell, Some(*player))),
        GameplayCommand::CastGameObject { spell, target, .. }
        | GameplayCommand::GatherResource { spell, target }
        | GameplayCommand::SkinCorpse { spell, target } => Some((*spell, Some(*target))),
        GameplayCommand::UseItemInstance { spell, target, .. } if *spell != 0 => {
            Some((*spell, *target))
        }
        _ => None,
    }
}

fn log_bot_cast_progress(
    account_name: &str,
    opcode: u32,
    body: &[u8],
    player_guid: Option<EntityId>,
    owner: Option<wow_domain::OwnershipGeneration>,
    pending_bot_casts: &mut HashMap<u32, PendingBotCast>,
) {
    let response = maintenance_observations(opcode, body)
        .into_iter()
        .find_map(|observation| match observation {
            ProtocolObservation::CastStarted {
                caster,
                spell,
                ends_at_ms,
                ..
            } => Some(("started", caster, spell, Some(ends_at_ms))),
            ProtocolObservation::CastFinished { caster, spell } => {
                Some(("finished", caster, spell, None))
            }
            _ => None,
        });
    let Some((event, caster, spell, ends_at_ms)) = response else {
        return;
    };
    let mut key = spell;
    if event == "finished"
        && !pending_bot_casts.contains_key(&spell)
        && let Some((wire_caster, seq, actual, target)) = party_buff_go(body)
        && let Some(current_owner) = owner
    {
        let mut matches = pending_bot_casts.iter().filter(|(id, cast)| {
            cast.ranked_buff
                && cast.owner == Some(current_owner)
                && cast.caster == Some(wire_caster)
                && cast.cast_count == seq
                && cast.target == Some(target)
                && wow_policy::maintenance::verified_lower_party_buff_rank(**id, actual)
        });
        if let Some((&candidate, _)) = matches.next()
            && matches.next().is_none()
        {
            key = candidate;
        }
    }
    let pending = pending_bot_casts.get(&key).filter(|cast| {
        cast.caster == Some(caster)
            && cast_prefix(body).is_some_and(|(_, seq, _, _)| seq == cast.cast_count)
    });
    if player_guid != Some(caster) && pending.is_none() {
        return;
    }
    let target = pending.and_then(|cast| cast.target);
    let pending_age_ms = pending.map(|cast| cast.sent_at.elapsed().as_millis());
    if pending.is_some() && event == "finished" {
        pending_bot_casts.remove(&key);
    }
    tracing::info!(
        account = account_name,
        opcode,
        ?caster,
        spell,
        ?target,
        ?pending_age_ms,
        ?ends_at_ms,
        event,
        "authoritative spell cast progress"
    );
}

fn is_locomotion(command: &GameplayCommand) -> bool {
    matches!(
        command,
        GameplayCommand::MoveTo(_)
            | GameplayCommand::FaceDirection { .. }
            | GameplayCommand::StopMovement
    )
}

enum WrittenMovementSource {
    Ordinary(MovementProvenance),
    Player {
        sequence: Option<u64>,
        fall_land: bool,
    },
}
impl From<MovementProvenance> for WrittenMovementSource {
    fn from(source: MovementProvenance) -> Self {
        Self::Ordinary(source)
    }
}

async fn publish_local_movement(
    account: &AccountRuntime,
    owner: crate::ownership::OwnershipSnapshot,
    world: u64,
    source: impl Into<WrittenMovementSource>,
    mover: Option<EntityId>,
    client_time: u32,
    observation: ProtocolObservation,
) {
    if let Some(mover) = mover {
        let (source, fall_land, player_sequence) = match source.into() {
            WrittenMovementSource::Ordinary(source) => (source, false, None),
            WrittenMovementSource::Player {
                sequence,
                fall_land,
            } => (MovementProvenance::PlayerPrediction, fall_land, sequence),
        };
        let prediction = LocalMovementPrediction {
            source,
            owner: owner.generation,
            epoch: owner.movement_epoch,
            mover,
            client_time,
            observation,
        };
        let _ = account
            .session_tx
            .send(SessionMessage::MovementPrediction {
                world,
                prediction,
                fall_land,
                player_sequence,
            })
            .await;
    }
}

fn local_dispatch_provenance(
    dispatch: &crate::configured_session::GameplayDispatch,
) -> MovementProvenance {
    if dispatch.bot_stamp().is_some() {
        MovementProvenance::BotPrediction
    } else {
        MovementProvenance::ProxyPrediction
    }
}

fn should_publish_movement_prediction(command: &GameplayCommand) -> bool {
    !matches!(command, GameplayCommand::FaceDirection { .. })
}

/// Commit the exact encoded pose and movement flags to the writer's local
/// encoding context, never to authoritative server evidence. Both writer
/// modes call this only after a successful socket write and check the fence
/// again before committing. Subsequent server/manual samples replace it.
fn apply_written_movement_prediction(
    written_and_current: bool,
    controlled_mover: Option<EntityId>,
    movement: (WorldPosition, bool, u32, u32),
    player: (&mut Option<WorldPosition>, &mut u32),
    controlled: (&mut Option<WorldPosition>, &mut u32),
) -> Option<ProtocolObservation> {
    if !written_and_current {
        return None;
    }
    let (position, moving, flags, client_time) = movement;
    if controlled_mover.is_some() {
        *controlled.0 = Some(position);
        *controlled.1 = flags;
        Some(ProtocolObservation::ControlledMover {
            mover: controlled_mover,
            position: Some(position),
            flags,
        })
    } else {
        *player.0 = Some(position);
        *player.1 = flags;
        Some(ProtocolObservation::PlayerPosition {
            position,
            moving,
            flags,
            client_time,
        })
    }
}

/// Call only after the movement frame was successfully written. Do not publish
/// a facing request as a server position observation or accept a stale owner.
fn written_player_facing(
    dispatch: &crate::configured_session::GameplayDispatch,
    owner: crate::ownership::OwnershipSnapshot,
    world_generation: u64,
    controlled_mover: Option<EntityId>,
    mover: Option<EntityId>,
    position: WorldPosition,
) -> Option<ProtocolObservation> {
    let crate::configured_session::GameplayDispatch::BotAction {
        command: GameplayCommand::FaceDirection { .. },
        action_id: Some(action),
        ..
    } = dispatch
    else {
        return None;
    };
    if controlled_mover.is_some()
        || !dispatch.is_current(owner, world_generation)
        || !movement_pose_is_finite(position)
    {
        return None;
    }
    Some(ProtocolObservation::FacingWritten {
        action: *action,
        mover: mover?,
        position,
    })
}

/// Exact post-write bot stop evidence. Residual flags are retained, not cleared.
#[allow(clippy::too_many_arguments)]
fn written_player_stop(
    dispatch: &crate::configured_session::GameplayDispatch,
    owner: crate::ownership::OwnershipSnapshot,
    world_generation: u64,
    controlled_mover: Option<EntityId>,
    mover: Option<EntityId>,
    position: WorldPosition,
    flags: u32,
    client_time: u32,
) -> Option<ProtocolObservation> {
    let crate::configured_session::GameplayDispatch::BotAction {
        command: GameplayCommand::StopMovement,
        action_id: Some(action),
        owned_stop_scope: Some(scope),
        ..
    } = dispatch
    else {
        return None;
    };
    if controlled_mover.is_some()
        || mover != Some(scope.player)
        || position.map != scope.map
        || !dispatch.is_current(owner, world_generation)
        || !movement_pose_is_finite(position)
    {
        return None;
    }
    Some(ProtocolObservation::StopWritten {
        action: *action,
        mover: mover?,
        position,
        flags,
        client_time,
    })
}

#[derive(Clone, Copy)]
struct GameplayMovementContext {
    mover: Option<EntityId>,
    position: Option<WorldPosition>,
    flags: u32,
}

impl GameplayMovementContext {
    fn validate_manual(
        self,
        opcode: u32,
        motion: (EntityId, u32, u32, wow_domain::Vec3, f32),
        player_position: Option<WorldPosition>,
        transfer: AttendedTransfer,
    ) -> Result<bool, &'static str> {
        let position = self.position.filter(|pose| {
            transfer == AttendedTransfer::None
                && player_position.is_some_and(|player| player.map == pose.map)
        });
        validate_attended_player_movement(opcode, motion, self.mover, position)
    }
}

fn gameplay_movement_context(
    controlled_mover: Option<EntityId>,
    controlled_position: Option<WorldPosition>,
    controlled_flags: u32,
    player_guid: Option<EntityId>,
    player_position: Option<WorldPosition>,
    player_flags: u32,
) -> GameplayMovementContext {
    GameplayMovementContext {
        mover: controlled_mover.or(player_guid),
        position: if controlled_mover.is_some() {
            controlled_position
        } else {
            player_position
        },
        flags: if controlled_mover.is_some() {
            controlled_flags
        } else {
            player_flags
        },
    }
}

#[cfg(test)]
mod action_log_position_tests {
    use super::*;

    #[tokio::test]
    async fn action_log_records_position_coordinates_and_source() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = PathBuf::from("/private/tmp").join(format!("wow-proxy-position-log-{unique}"));
        let logs = ActionLogManager::new(dir.clone());
        let path = logs.start("TEST1", None).await.expect("log should start");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        logs.position(
            "TEST1",
            "bot_prediction",
            WorldPosition {
                map: 0,
                point: Vec3::new(1.25, -2.5, 3.75),
                orientation: 0.5,
            },
            PositionMetadata {
                mover: Some(EntityId(42)),
                opcode: Some(238),
                flags: Some(1),
                client_time: Some(1234),
            },
        )
        .await;
        logs.stop("TEST1").await.expect("log should stop");

        let contents = std::fs::read_to_string(path).expect("log should be readable");
        let position_record = contents
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|record| record["event"] == "position")
            .expect("position record should exist");
        assert_eq!(position_record["source"], "bot_prediction");
        assert_eq!(position_record["map"], 0);
        assert_eq!(position_record["x"], 1.25);
        assert_eq!(position_record["y"], -2.5);
        assert_eq!(position_record["z"], 3.75);
        assert_eq!(position_record["mover"], 42);
        std::fs::remove_dir_all(dir).expect("temporary log directory should be removed");
    }
}

#[cfg(test)]
mod action_log_redaction_tests {
    use super::*;

    #[test]
    fn action_logs_redact_chat_and_warden_bodies() {
        assert_eq!(
            action_log_redaction_reason("C2S", 0x0095),
            Some("chat payload redacted")
        );
        assert_eq!(
            action_log_redaction_reason("S2C", SMSG_WARDEN_DATA::OPCODE),
            Some("Warden payload redacted")
        );
        assert_eq!(action_log_redaction_reason("C2S", 0x00B5), None);
    }
}

#[cfg(test)]
mod bot_loot_target_tests {
    use super::*;

    #[test]
    fn pending_taxi_defers_only_conflicting_work_and_keeps_local_handoff_stop() {
        use crate::{
            configured_session::GameplayDispatch,
            ownership::{AccountOwnership, ControlMode},
        };
        let owner = AccountOwnership::new(ControlMode::Bot).snapshot();
        let query = GameplayDispatch::Unfenced(GameplayCommand::QueryQuest { quest: 7 });
        let movement = GameplayDispatch::Unfenced(GameplayCommand::MoveTo(Vec3::new(1., 2., 3.)));
        assert!(!taxi_blocks_dispatch(true, false, &query));
        assert!(!taxi_blocks_dispatch(true, true, &query));
        assert!(taxi_blocks_dispatch(true, false, &movement));
        assert!(taxi_blocks_dispatch(false, true, &movement));
        let mut manual = AccountOwnership::new(ControlMode::Bot);
        manual.player_attached_manual_off();
        let stop = GameplayDispatch::proxy_handoff_stop(manual.snapshot(), 1, EntityId(7), 1)
            .expect("explicit manual handoff stop");
        assert!(!taxi_blocks_dispatch(true, false, &stop));
        assert!(taxi_blocks_dispatch(true, true, &stop));
        assert!(owner.bot_allowed());
    }

    #[test]
    fn deferred_loot_is_tied_to_the_confirmed_owner_and_world() {
        use crate::{
            configured_session::GameplayDispatch,
            ownership::{AccountOwnership, ControlMode},
        };
        let mut ownership = AccountOwnership::new(ControlMode::Bot);
        let original = ownership.snapshot();
        let command = GameplayCommand::Loot(EntityId(22));
        let dispatch = GameplayDispatch::BotAction {
            writer: crate::configured_session::WriterSessionId(1),
            admission: None,
            command: command.clone(),
            action_id: None,
            owned_stop_scope: None,
            generation: original.generation,
            movement_epoch: original.movement_epoch,
            sequence: 1,
            world_generation: 8,
        };
        let mut lease = BotLootLease::for_command(&command, &dispatch).unwrap();
        let now = tokio::time::Instant::now();
        lease.open(
            &LootResponse {
                guid: 22,
                loot_type: 1,
                error: None,
                gold: 1,
                slots: vec![3],
                unavailable_slots: false,
            },
            now,
        );
        let money = lease.take_due(now).unwrap();
        assert_eq!(money.opcode, 0x015E);
        lease.collection_written(&money);
        let later = now + Duration::from_secs(60);
        assert!(
            lease.take_due(later).is_none(),
            "no collection retry without server evidence"
        );
        lease.collection_observed(SMSG_LOOT_CLEAR_MONEY::OPCODE, &[]);
        let item = lease.take_due(later).unwrap();
        assert_eq!(item.body, vec![3]);
        lease.collection_written(&item);
        assert!(lease.take_due(later).is_none());
        lease.collection_observed(0x0162, &[3]);
        assert!(lease.is_current(original, 8));
        assert!(!lease.is_current(original, 9));
        ownership.player_attached_manual_off();
        assert!(!lease.is_current(ownership.snapshot(), 8));
        assert_eq!(lease.take_due(later).unwrap().opcode, 0x015F);
    }

    #[test]
    fn combat_interrupt_releases_current_bot_loot_once_without_waiting_or_claiming_items() {
        use crate::{
            configured_session::GameplayDispatch,
            ownership::{AccountOwnership, ControlMode},
        };
        let mut ownership = AccountOwnership::new(ControlMode::Bot);
        let original = ownership.snapshot();
        let target = EntityId(22);
        let command = GameplayCommand::Loot(target);
        let dispatch = GameplayDispatch::BotAction {
            writer: crate::configured_session::WriterSessionId(1),
            admission: None,
            command: command.clone(),
            action_id: None,
            owned_stop_scope: None,
            generation: original.generation,
            movement_epoch: original.movement_epoch,
            sequence: 1,
            world_generation: 8,
        };
        let now = tokio::time::Instant::now();
        let response = LootResponse {
            guid: 22,
            loot_type: 1,
            error: None,
            gold: 1,
            slots: vec![3],
            unavailable_slots: false,
        };
        let new_lease = || BotLootLease::for_command(&command, &dispatch).unwrap();
        let mut current = Some(new_lease());
        current.as_mut().unwrap().open(&response, now);
        assert!(current.as_ref().unwrap().visibly_looting());
        assert!(command_interrupts_bot_loot(&GameplayCommand::Attack(
            EntityId(29)
        )));
        assert!(command_interrupts_bot_loot(&GameplayCommand::MoveTo(
            wow_domain::Vec3::default()
        )));
        assert!(command_interrupts_bot_loot(&GameplayCommand::ReleaseSpirit));
        assert!(!command_interrupts_bot_loot(&command));
        assert!(!command_interrupts_bot_loot(
            &GameplayCommand::QueryQuestGivers
        ));
        let release =
            interrupt_bot_loot(&mut current, original, 8, now).expect("immediate release");
        assert_eq!(release.opcode, 0x015F);
        assert_eq!(release.body, target.0.to_le_bytes());
        let lease = current.as_ref().unwrap();
        assert!(!lease.visibly_looting());
        assert!(
            matches!(lease.close_observation(), Some(ProtocolObservation::LootInterrupted { target: closed, server_confirmed: true }) if closed == target)
        );
        assert!(interrupt_bot_loot(&mut current, original, 8, now).is_none());
        assert!(
            current
                .as_mut()
                .unwrap()
                .take_due(now + Duration::from_secs(6))
                .is_none()
        );
        // Interrupted before a response: do not send a speculative release. A
        // later matching open is closed immediately without collection or a pose.
        current = Some(new_lease());
        assert!(interrupt_bot_loot(&mut current, original, 8, now).is_none());
        current.as_mut().unwrap().open(&response, now);
        assert!(!current.as_ref().unwrap().visibly_looting());
        assert_eq!(
            current.as_mut().unwrap().take_due(now).unwrap().opcode,
            0x015F
        );
        // If all collection writes already happened, expedite close without
        // turning the ordinary transaction into interrupted collection.
        current = Some(new_lease());
        current.as_mut().unwrap().open(&response, now);
        let due = now + Duration::from_millis(250);
        let lease = current.as_mut().unwrap();
        let money = lease.take_due(due).unwrap();
        assert_eq!(money.opcode, 0x015E);
        lease.collection_written(&money);
        lease.collection_observed(0x0165, &[]);
        let item = lease.take_due(due).unwrap();
        assert_eq!(item.opcode, 0x0108);
        lease.collection_written(&item);
        lease.collection_observed(0x0162, &[3]);
        assert_eq!(
            interrupt_bot_loot(&mut current, original, 8, due)
                .unwrap()
                .opcode,
            0x015F
        );
        assert!(matches!(
            current.as_ref().unwrap().close_observation(),
            Some(ProtocolObservation::LootClosed { .. })
        ));
        // No lease or stale owner/world cannot issue a release against the user's window.
        assert!(interrupt_bot_loot(&mut None, original, 8, now).is_none());
        current = Some(new_lease());
        current.as_mut().unwrap().open(&response, now);
        assert!(interrupt_bot_loot(&mut current, original, 9, now).is_none());
        ownership.player_attached_manual_off();
        assert!(interrupt_bot_loot(&mut current, ownership.snapshot(), 8, now).is_none());
        assert!(current.as_ref().unwrap().visibly_looting());
    }

    #[test]
    fn tracks_corpse_loot_and_game_object_use_as_bot_loot_sources() {
        let target = EntityId(42);
        assert_eq!(
            bot_loot_target_for_command(&GameplayCommand::Loot(target)),
            Some(target)
        );
        assert_eq!(
            bot_loot_target_for_command(&GameplayCommand::UseGameObject(target)),
            Some(target)
        );
        assert_eq!(
            bot_loot_target_for_command(&GameplayCommand::CastGameObject {
                spell: QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID,
                target,
                report_use: true,
            }),
            Some(target)
        );
        assert_eq!(
            bot_loot_target_for_command(&GameplayCommand::CastGameObject {
                spell: QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID,
                target,
                report_use: false,
            }),
            None
        );
        assert_eq!(
            bot_loot_target_for_command(&GameplayCommand::CastGameObject {
                spell: 6247,
                target,
                report_use: true,
            }),
            None
        );
        assert_eq!(
            bot_loot_target_for_command(&GameplayCommand::Interact(target)),
            None
        );
    }

    #[test]
    fn quest_item_open_emits_the_client_gameobject_report_use_packet() {
        let target = EntityId(0xF110_0244_1300_0C92);
        let (reported_target, frame) =
            gameobject_report_use_for_command(&GameplayCommand::CastGameObject {
                spell: QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID,
                target,
                report_use: true,
            })
            .expect("quest item chest cast must report its use");

        assert_eq!(reported_target, target);
        assert_eq!(frame.opcode, 0x0481);
        assert_eq!(frame.body, target.0.to_le_bytes());
        assert!(
            gameobject_report_use_for_command(&GameplayCommand::CastGameObject {
                spell: 6247,
                target,
                report_use: false,
            })
            .is_none()
        );
    }

    #[test]
    fn direct_loot_release_provenance_requires_exact_uninterrupted_unanswered_lease() {
        use crate::{
            configured_session::GameplayDispatch,
            ownership::{AccountOwnership, ControlMode},
        };
        let owner = AccountOwnership::new(ControlMode::Bot).snapshot();
        let target = EntityId(42);
        let action = wow_domain::ActionId(91);
        let command = GameplayCommand::Loot(target);
        let dispatch = GameplayDispatch::BotAction {
            writer: crate::configured_session::WriterSessionId(1),
            admission: None,
            command: command.clone(),
            action_id: Some(action),
            owned_stop_scope: None,
            generation: owner.generation,
            movement_epoch: owner.movement_epoch,
            sequence: 1,
            world_generation: 8,
        };
        let mut lease = BotLootLease::for_command(&command, &dispatch).unwrap();
        assert!(lease.is_current(owner, 8));
        assert!(!lease.is_current(owner, 9));
        assert!(!expected_bot_release(
            Some(target),
            &EntityId(43).0.to_le_bytes()
        ));
        assert!(lease.failed_open_observation().is_none());
        lease.request_written(tokio::time::Instant::now());
        assert!(
            matches!(lease.failed_open_observation(), Some(ProtocolObservation::LootReleasedWithoutWindow {target: id, action: sent}) if id == target && sent == action)
        );
        // Any actual response, including an incomplete type-zero response, uses
        // the existing generic rejection path, never the special release proof.
        lease.open(
            &LootResponse {
                guid: target.0,
                loot_type: 0,
                error: None,
                gold: 0,
                slots: vec![],
                unavailable_slots: false,
            },
            tokio::time::Instant::now(),
        );
        assert!(lease.failed_open_observation().is_none());
        let mut lease = BotLootLease::for_command(&command, &dispatch).unwrap();
        lease.open(
            &LootResponse {
                guid: target.0,
                loot_type: 1,
                error: None,
                gold: 0,
                slots: vec![],
                unavailable_slots: false,
            },
            tokio::time::Instant::now(),
        );
        assert!(lease.failed_open_observation().is_none());
        let mut lease = BotLootLease::for_command(&command, &dispatch).unwrap();
        let now = tokio::time::Instant::now();
        lease.request_written(now);
        lease.interrupt(now);
        assert!(lease.failed_open_observation().is_none());
    }

    #[test]
    fn unanswered_owned_loot_request_and_interruption_have_bounded_reconciliation() {
        use crate::{
            configured_session::GameplayDispatch,
            ownership::{AccountOwnership, ControlMode},
        };
        let mut authority = AccountOwnership::new(ControlMode::Bot);
        let owner = authority.snapshot();
        let target = EntityId(42);
        let action = wow_domain::ActionId(91);
        let command = GameplayCommand::Loot(target);
        let dispatch = GameplayDispatch::BotAction {
            writer: crate::configured_session::WriterSessionId(1),
            admission: None,
            command: command.clone(),
            action_id: Some(action),
            owned_stop_scope: None,
            generation: owner.generation,
            movement_epoch: owner.movement_epoch,
            sequence: 1,
            world_generation: 8,
        };
        // Current relay constructs before write and installs only after the
        // successful upstream write. Model that exact installed lease here.
        let mut current = Some(BotLootLease::for_command(&command, &dispatch).unwrap());
        let now = tokio::time::Instant::now();
        current.as_mut().unwrap().request_written(now);
        assert!(current.as_ref().unwrap().is_current(owner, 8));
        assert_eq!(current.as_ref().unwrap().direct_loot_action, Some(action));
        assert_eq!(current.as_ref().unwrap().target, target);
        assert!(
            interrupt_bot_loot(&mut current, owner, 8, now).is_none(),
            "no known window to release"
        );
        let lease = current.as_mut().unwrap();
        let deadline = lease
            .deadline
            .expect("actual request/interruption needs finite reconciliation");
        assert!(deadline > now);
        assert!(!lease.response_seen && !lease.opened && lease.interrupted);
        assert!(lease.collect.is_empty());
        lease.interrupt(now + Duration::from_millis(100));
        assert_eq!(
            lease.deadline,
            Some(deadline),
            "duplicate interruption cannot renew wait"
        );
        assert!(
            lease.take_due(deadline).is_none(),
            "no speculative release on unanswered expiry"
        );
        assert!(lease.quarantined && lease.deadline.is_none());
        assert!(
            lease.failed_open_observation().is_none(),
            "timeout cannot become special release proof"
        );
        lease.open(
            &LootResponse {
                guid: target.0,
                loot_type: 1,
                error: None,
                gold: 1,
                slots: vec![3],
                unavailable_slots: false,
            },
            deadline,
        );
        assert!(
            lease.collect.is_empty() && !lease.visibly_looting(),
            "late matching window never auto-collects"
        );
        let release = lease
            .take_due(deadline)
            .expect("real late matching window permits exact release");
        assert_eq!(release.body, target.0.to_le_bytes());
        lease.release_written(deadline);
        assert!(lease.take_due(deadline).is_none());
        assert!(!expected_bot_loot(
            Some(target),
            wow_control_proto::PhysicalLootKind::Direct,
            43,
            1
        ));
        assert!(!expected_bot_release(Some(target), &43_u64.to_le_bytes()));
        assert!(!lease.is_current(owner, 9));
        authority.player_attached_manual_off();
        assert!(!lease.is_current(authority.snapshot(), 8));
    }

    #[test]
    fn actual_loot_release_write_keeps_bounded_unconfirmed_close_without_duplicate() {
        use crate::{
            configured_session::GameplayDispatch,
            ownership::{AccountOwnership, ControlMode},
        };
        let owner = AccountOwnership::new(ControlMode::Bot).snapshot();
        let target = EntityId(42);
        let command = GameplayCommand::Loot(target);
        let dispatch = GameplayDispatch::BotAction {
            writer: crate::configured_session::WriterSessionId(1),
            admission: None,
            command: command.clone(),
            action_id: Some(wow_domain::ActionId(91)),
            owned_stop_scope: None,
            generation: owner.generation,
            movement_epoch: owner.movement_epoch,
            sequence: 1,
            world_generation: 8,
        };
        let mut lease = BotLootLease::for_command(&command, &dispatch).unwrap();
        let now = tokio::time::Instant::now();
        lease.open(
            &LootResponse {
                guid: target.0,
                loot_type: 1,
                error: None,
                gold: 0,
                slots: vec![],
                unavailable_slots: false,
            },
            now,
        );
        let due = now;
        let release = lease.take_due(due).expect("actual release frame due");
        assert_eq!(release.opcode, 0x015F);
        assert_eq!(release.body, target.0.to_le_bytes());
        assert!(!lease.release_sent);
        lease.release_written(due);
        assert!(lease.release_sent);
        let deadline = lease
            .deadline
            .expect("written release has bounded wait for actual matching ACK");
        assert!(deadline > due);
        assert!(lease.take_due(due).is_none());
        assert!(lease.take_due(deadline).is_none());
        assert!(lease.quarantined && lease.deadline.is_none());
        assert!(
            matches!(lease.close_observation(), Some(ProtocolObservation::LootInterrupted { target: id, server_confirmed: true }) if id == target),
            "only real matching terminal uses this non-success receipt"
        );
        assert!(
            lease.failed_open_observation().is_none(),
            "actual prior window cannot become release-without-window proof"
        );
        assert!(lease.is_current(owner, 8));
        assert!(!lease.is_current(owner, 9));
    }

    fn exact_loot_fixture() -> BotLootLease {
        use crate::{
            configured_session::GameplayDispatch,
            ownership::{AccountOwnership, ControlMode},
        };
        let owner = AccountOwnership::new(ControlMode::Bot).snapshot();
        let command = GameplayCommand::Loot(EntityId(42));
        let dispatch = GameplayDispatch::BotAction {
            writer: crate::configured_session::WriterSessionId(1),
            admission: None,
            command: command.clone(),
            action_id: Some(wow_domain::ActionId(91)),
            owned_stop_scope: None,
            generation: owner.generation,
            movement_epoch: owner.movement_epoch,
            sequence: 1,
            world_generation: 8,
        };
        BotLootLease::for_command(&command, &dispatch).unwrap()
    }

    // In-memory relay account fixture. Call the existing production
    // abandon/observe paths directly without a network connection.
    fn physical_loot_account_fixture() -> (
        AccountRuntime,
        crate::ownership::AccountOwnership,
        mpsc::Receiver<SessionMessage>,
    ) {
        use crate::{
            configured_session::{
                ManualInputRevision, WorkerLifecycle, WriterSessionId, WriterSessions,
            },
            ownership::{AccountOwnership, ControlMode},
        };
        let authority = AccountOwnership::new(ControlMode::Bot);
        let (session_tx, session_rx) = mpsc::channel(8);
        let account = AccountRuntime {
            config: ProxyAccountConfig {
                account: AccountId(1),
                lane: LaneId(1),
                worker: Some(WorkerGeneration(1)),
                account_name: "fixture".into(),
                bot_id: "fixture".into(),
                password: String::new(),
                character: None,
                memory_database_url_env: String::new(),
                debug_enabled: false,
            },
            session_tx: SessionSender {
                inner: session_tx,
                attended: None,
                writer: Some(WriterSessionId(1)),
            },
            command_bus: broadcast::channel(8).0,
            supervisor_tx: mpsc::channel(8).0,
            mission_counter: Arc::new(AtomicU64::new(1)),
            headless_enabled: watch::channel(false).0,
            worker_lifecycle: watch::channel(WorkerLifecycle::Ready(WorkerGeneration(1))).1,
            headless_active: watch::channel(false).0,
            assistance_armed: watch::channel(false).0,
            ownership_state: watch::channel(authority.snapshot()).0,
            visual_fence: broadcast::channel(8).0,
            movement_gate: Arc::new(tokio::sync::Mutex::new(())),
            manual_input_revision: ManualInputRevision::default(),
            writer_sessions: WriterSessions::default(),
            admission_receipts: Default::default(),
            admission_diagnostics: DiagnosticLogger::new("test-physical-loot", Vec::new()),
            player_worlds: Arc::new(Mutex::new(PlayerWorlds::default())),
            #[cfg(debug_assertions)]
            debug_say_tx: broadcast::channel(8).0,
        };
        (account, authority, session_rx)
    }

    fn physical_loot_open_body() -> Vec<u8> {
        let mut body = 42_u64.to_le_bytes().to_vec();
        body.push(1);
        body.extend_from_slice(&7_u32.to_le_bytes());
        body.push(0);
        body
    }

    #[tokio::test]
    async fn physical_loot_unanswered_request_survives_authority_abandonment() {
        let (account, mut authority, mut observations) = physical_loot_account_fixture();
        let mut current = Some(exact_loot_fixture());
        let now = tokio::time::Instant::now();
        current.as_mut().unwrap().request_written(now);
        authority.player_attached_manual_off();
        account.ownership_state.send_replace(authority.snapshot());
        abandon_bot_loot(&account, &mut current).await;
        let old = current
            .as_ref()
            .expect("same-writer request may still open");
        assert_eq!(old.target, EntityId(42));
        assert_eq!(old.direct_loot_action, Some(wow_domain::ActionId(91)));
        assert!(!old.is_current(authority.snapshot(), 8));
        assert!(!old.ready_to_write());
        assert!(observations.try_recv().is_err());
        assert!(interrupt_bot_loot(&mut current, authority.snapshot(), 8, now).is_none());
    }

    #[tokio::test]
    async fn physical_loot_open_survives_abandonment_without_old_cleanup() {
        let (account, mut authority, mut observations) = physical_loot_account_fixture();
        let mut current = Some(exact_loot_fixture());
        current
            .as_mut()
            .unwrap()
            .request_written(tokio::time::Instant::now());
        assert!(
            observe_bot_loot(
                &account,
                8,
                &mut current,
                0x0160,
                &physical_loot_open_body()
            )
            .await
        );
        assert!(
            observations.try_recv().is_err(),
            "unkeyed request has physical evidence only"
        );
        authority.player_attached_manual_off();
        account.ownership_state.send_replace(authority.snapshot());
        abandon_bot_loot(&account, &mut current).await;
        assert!(
            observations.try_recv().is_err(),
            "unkeyed retirement is not a semantic close"
        );
        let old = current
            .as_mut()
            .expect("known physical window remains unresolved");
        assert!(old.opened && old.interrupted && old.collect.is_empty() && !old.visibly_looting());
        assert!(
            old.take_due(tokio::time::Instant::now() + Duration::from_secs(10))
                .is_none()
        );
        assert!(old.blocks_taxi());
        abandon_bot_loot(&account, &mut current).await;
        assert!(current.is_some());
        assert!(
            observations.try_recv().is_err(),
            "semantic retirement is one-shot"
        );
    }

    #[tokio::test]
    async fn physical_loot_delayed_old_open_not_adopted_by_new_authority_on_same_writer() {
        let (account, mut authority, mut observations) = physical_loot_account_fixture();
        let mut current = Some(exact_loot_fixture());
        let now = tokio::time::Instant::now();
        current.as_mut().unwrap().request_written(now);
        authority.player_attached_manual_off();
        account.ownership_state.send_replace(authority.snapshot());
        // A matching delayed response while the player owns the same writer
        // must not be suppressed or collected by the retired bot request.
        assert!(
            !observe_bot_loot(
                &account,
                8,
                &mut current,
                0x0160,
                &physical_loot_open_body()
            )
            .await
        );
        let old = current
            .as_mut()
            .expect("retain unresolved physical evidence");
        assert!(old.opened && old.interrupted && old.collect.is_empty());
        assert!(old.blocks_taxi());
        assert!(old.take_due(now + Duration::from_secs(10)).is_none());
        assert!(
            observations.try_recv().is_err(),
            "no old bot open or completion"
        );
        authority.player_attached_bot_on();
        account.ownership_state.send_replace(authority.snapshot());
        // A new semantic epoch/world on the same socket is not physical proof
        // that the old request/window closed.
        assert!(
            !observe_bot_loot(
                &account,
                9,
                &mut current,
                0x0160,
                &physical_loot_open_body()
            )
            .await
        );
        let old = current
            .as_ref()
            .expect("retain same-writer barrier across semantic fence");
        assert!(old.opened && old.blocks_taxi());
        assert!(!old.is_current(authority.snapshot(), 9));
        let same_target_command = GameplayCommand::Loot(EntityId(42));
        assert!(bot_loot_blocks_admission(
            current.as_ref(),
            bot_loot_target_for_command(&same_target_command).is_some(),
            false
        ));
        assert!(bot_loot_blocks_admission(current.as_ref(), false, true));
        assert!(!bot_loot_blocks_admission(current.as_ref(), false, false));
        assert!(observations.try_recv().is_err());
    }

    #[tokio::test]
    async fn physical_loot_retired_unambiguous_terminal_and_manual_write_ambiguity() {
        let (account, mut authority, mut observations) = physical_loot_account_fixture();
        let mut current = Some(exact_loot_fixture());
        let now = tokio::time::Instant::now();
        current.as_mut().unwrap().request_written(now);
        authority.player_attached_manual_off();
        account.ownership_state.send_replace(authority.snapshot());
        abandon_bot_loot(&account, &mut current).await;
        let mut rejection = 42_u64.to_le_bytes().to_vec();
        rejection.extend([0, 6]);
        assert!(!observe_bot_loot(&account, 8, &mut current, 0x0160, &rejection).await);
        assert!(
            current.is_none(),
            "unambiguous old initial rejection settles physical uncertainty only"
        );
        assert!(observations.try_recv().is_err());

        let mut current = Some(exact_loot_fixture());
        current.as_mut().unwrap().request_written(now);
        abandon_bot_loot(&account, &mut current).await;
        // The production relay calls this only after an actual client write.
        record_manual_loot_write(
            &mut current,
            &ClientFrame {
                opcode: 0x015D,
                body: 42_u64.to_le_bytes().to_vec(),
            },
        );
        assert!(!observe_bot_loot(&account, 8, &mut current, 0x0160, &rejection).await);
        assert!(current.as_ref().unwrap().manual_ambiguous);
        assert!(
            !observe_bot_loot(
                &account,
                8,
                &mut current,
                0x0160,
                &physical_loot_open_body()
            )
            .await
        );
        let mut release = 42_u64.to_le_bytes().to_vec();
        release.push(1);
        assert!(!observe_bot_loot(&account, 8, &mut current, 0x0161, &release).await);
        let old = current
            .as_mut()
            .expect("untagged old/manual response is not definitive");
        assert!(old.opened && old.take_due(now + Duration::from_secs(10)).is_none());
        assert!(bot_loot_blocks_admission(current.as_ref(), true, false));
        assert!(bot_loot_blocks_admission(current.as_ref(), false, true));
        assert!(!bot_loot_blocks_admission(current.as_ref(), false, false));
        assert!(observations.try_recv().is_err());
        // A genuinely new writer begins with no old local lease.
        assert!(!bot_loot_blocks_admission(None, true, true));
        // A confirmed release for a different GUID proves the server closed
        // the player's window and must clear the retired manual-ambiguous barrier.
        let mut other_release = 99_u64.to_le_bytes().to_vec();
        other_release.push(1);
        assert!(!observe_bot_loot(&account, 8, &mut current, 0x0161, &other_release).await);
        assert!(current.is_none());
    }

    async fn physical_loot_manual_cast_response_fixture(
        command: GameplayCommand,
        expected_taint: bool,
    ) {
        let (account, mut authority, mut observations) = physical_loot_account_fixture();
        let mut current = Some(exact_loot_fixture());
        current
            .as_mut()
            .unwrap()
            .request_written(tokio::time::Instant::now());
        authority.player_attached_manual_off();
        account.ownership_state.send_replace(authority.snapshot());
        abandon_bot_loot(&account, &mut current).await;
        let (frame, movement) = encode_gameplay_command(
            command,
            Some(EntityId(9)),
            None,
            0,
            &mut MovementClock::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(frame.opcode, 0x012E);
        assert!(movement.is_none());
        // Invoke the same post-successful-write helper as the attended relay.
        // This fixture supplies the real encoded command, without a socket.
        record_manual_loot_write(&mut current, &frame);
        let mut rejection = 42_u64.to_le_bytes().to_vec();
        rejection.extend([0, 6]);
        assert!(!observe_bot_loot(&account, 8, &mut current, 0x0160, &rejection).await);
        if expected_taint {
            let old = current
                .as_mut()
                .expect("manual loot-capable cast may still open after old rejection");
            assert!(old.manual_ambiguous && old.authority_retired);
            assert!(
                old.take_due(tokio::time::Instant::now() + Duration::from_secs(10))
                    .is_none()
            );
            let mut release = 42_u64.to_le_bytes().to_vec();
            release.push(1);
            assert!(!observe_bot_loot(&account, 8, &mut current, 0x0161, &release).await);
            assert!(bot_loot_blocks_admission(current.as_ref(), true, false));
        } else {
            assert!(
                current.is_none(),
                "ordinary cast did not introduce a competing loot request"
            );
        }
        assert!(observations.try_recv().is_err());
    }

    #[tokio::test]
    async fn physical_loot_manual_skinning_cast_taints_same_target() {
        physical_loot_manual_cast_response_fixture(
            GameplayCommand::SkinCorpse {
                spell: 8613,
                target: EntityId(42),
            },
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn physical_loot_manual_gathering_cast_taints_same_target() {
        physical_loot_manual_cast_response_fixture(
            GameplayCommand::GatherResource {
                spell: 2575,
                target: EntityId(42),
            },
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn physical_loot_manual_quest_object_cast_taints_same_target() {
        physical_loot_manual_cast_response_fixture(
            GameplayCommand::CastGameObject {
                spell: QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID,
                target: EntityId(42),
                report_use: true,
            },
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn physical_loot_manual_processing_cast_taints_same_target() {
        use wow_domain::gathering::{ProfessionItemSelection, ProfessionProcess};
        physical_loot_manual_cast_response_fixture(
            GameplayCommand::ProcessProfessionItem {
                operation: ProfessionProcess::Disenchant,
                selection: ProfessionItemSelection {
                    item: 2447,
                    item_guid: EntityId(42),
                    backpack_slot: 23,
                    stack_count: 1,
                },
            },
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn physical_loot_manual_fishing_cast_taints_existing_uncertainty() {
        physical_loot_manual_cast_response_fixture(GameplayCommand::Fish, true).await;
    }

    #[tokio::test]
    async fn physical_loot_manual_ordinary_damage_cast_does_not_taint() {
        physical_loot_manual_cast_response_fixture(
            GameplayCommand::Cast {
                spell: 133,
                target: Some(EntityId(42)),
            },
            false,
        )
        .await;
    }

    #[test]
    fn physical_loot_manual_truncated_cast_and_read_only_do_not_taint() {
        let mut current = Some(exact_loot_fixture());
        let now = tokio::time::Instant::now();
        current.as_mut().unwrap().request_written(now);
        current.as_mut().unwrap().retire_authority(now);
        let (mut frame, _) = encode_gameplay_command(
            GameplayCommand::SkinCorpse {
                spell: 8613,
                target: EntityId(42),
            },
            Some(EntityId(9)),
            None,
            0,
            &mut MovementClock::default(),
        )
        .unwrap()
        .unwrap();
        assert!(known_manual_loot_cast(&frame.body));
        // A valid frame that was never written does not taint the lease.
        assert!(!current.as_ref().unwrap().manual_ambiguous);
        let original = frame.body.clone();
        for invalid in [
            original[..9].to_vec(),
            original[..original.len() - 1].to_vec(),
            {
                let mut body = original.clone();
                body.push(1);
                body
            },
            {
                let mut body = original.clone();
                body[5] = 1;
                body
            },
            {
                let mut body = original.clone();
                body[6] = 0;
                body
            },
            {
                let mut body = original[..10].to_vec();
                body.push(0);
                body
            },
        ] {
            frame.body = invalid;
            assert!(!known_manual_loot_cast(&frame.body));
            record_manual_loot_write(&mut current, &frame);
            assert!(!current.as_ref().unwrap().manual_ambiguous);
        }
        record_manual_loot_write(
            &mut current,
            &ClientFrame {
                opcode: 0x0186,
                body: vec![],
            },
        ); // read-only query
        assert!(!current.as_ref().unwrap().manual_ambiguous);
    }

    #[test]
    fn physical_loot_shared_taxi_gate_preserves_uncertain_potential_nonloot() {
        let mut lease = exact_loot_fixture();
        lease.kind = wow_control_proto::PhysicalLootKind::ObjectUse;
        let now = tokio::time::Instant::now();
        lease.request_written(now);
        lease.retire_authority(now);
        assert!(bot_loot_blocks_admission(Some(&lease), false, true));
        assert!(lease.take_due(now + Duration::from_secs(10)).is_none());
        assert!(bot_loot_blocks_admission(Some(&lease), false, true));
        assert!(bot_loot_blocks_admission(Some(&lease), true, false));
        assert!(!bot_loot_blocks_admission(Some(&lease), false, false));
        assert!(!lease.observe_retired(
            0x0160,
            &physical_loot_open_body(),
            now + Duration::from_secs(10)
        ));
        assert!(bot_loot_blocks_admission(Some(&lease), false, true));
    }

    fn exact_semantic_proxy_fixture(
        kind: wow_control_proto::PhysicalLootKind,
    ) -> (
        AccountRuntime,
        mpsc::Receiver<SessionMessage>,
        BotLootLease,
        wow_control_proto::LootAdmissionKey,
    ) {
        let (account, authority, rx) = physical_loot_account_fixture();
        let writer = account.writer_sessions.allocate().unwrap();
        assert!(account.writer_sessions.register_test_writer(writer));
        let owner = authority.snapshot();
        let command = match kind {
            wow_control_proto::PhysicalLootKind::Direct => GameplayCommand::Loot(EntityId(42)),
            wow_control_proto::PhysicalLootKind::ObjectUse => {
                GameplayCommand::UseGameObject(EntityId(42))
            }
            wow_control_proto::PhysicalLootKind::QuestObject => GameplayCommand::CastGameObject {
                spell: QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID,
                target: EntityId(42),
                report_use: true,
            },
            wow_control_proto::PhysicalLootKind::FishingBobber => {
                GameplayCommand::UseFishingBobber(EntityId(42))
            }
            wow_control_proto::PhysicalLootKind::Resource => GameplayCommand::GatherResource {
                spell: 2366,
                target: EntityId(42),
            },
            wow_control_proto::PhysicalLootKind::Skin => GameplayCommand::SkinCorpse {
                spell: 8613,
                target: EntityId(42),
            },
            wow_control_proto::PhysicalLootKind::Processing { loot_type } => {
                use wow_domain::gathering::{ProfessionItemSelection, ProfessionProcess};
                let operation = match loot_type {
                    4 => ProfessionProcess::Disenchant,
                    7 => ProfessionProcess::Prospecting,
                    8 => ProfessionProcess::Milling,
                    _ => panic!("fixture processing kind"),
                };
                GameplayCommand::ProcessProfessionItem {
                    operation,
                    selection: ProfessionItemSelection {
                        item: 2447,
                        item_guid: EntityId(42),
                        backpack_slot: 23,
                        stack_count: operation.input_count(),
                    },
                }
            }
        };
        let identity = crate::configured_session::AdmissionIdentity {
            scope: crate::configured_session::admission_receipts::AdmissionScope {
                account: account.config.account,
                lane: account.config.lane,
                worker: account.config.worker.unwrap(),
                writer,
                world: 8,
                owner: owner.generation,
                epoch: owner.movement_epoch,
            },
            action: wow_domain::ActionId(91),
            sequence: 1,
        };
        let dispatch = crate::configured_session::GameplayDispatch::BotAction {
            writer,
            admission: Some(Box::new(identity)),
            command: command.clone(),
            action_id: Some(identity.action),
            owned_stop_scope: None,
            generation: owner.generation,
            movement_epoch: owner.movement_epoch,
            sequence: identity.sequence,
            world_generation: 8,
        };
        let lease = BotLootLease::for_command(&command, &dispatch).unwrap();
        let key = lease.semantic_key().unwrap();
        (account, rx, lease, key)
    }

    fn exact_semantic_proxy_message(
        rx: &mut mpsc::Receiver<SessionMessage>,
    ) -> wow_control_proto::LootSemanticEvent {
        let SessionMessage::Writer { event, .. } =
            rx.try_recv().expect("ordered exact typed event")
        else {
            panic!("unscoped event");
        };
        let SessionMessage::LootSemantic(event) = *event else {
            panic!("legacy or wrong semantic event");
        };
        event
    }

    fn loot_type_test_packet(guid: u64, loot_type: u8, slots: &[(u8, u8)]) -> Vec<u8> {
        let mut body = guid.to_le_bytes().to_vec();
        body.push(loot_type);
        body.extend_from_slice(&7_u32.to_le_bytes());
        body.push(slots.len().try_into().unwrap());
        for &(slot, slot_type) in slots {
            let mut record = [0_u8; 22];
            record[0] = slot;
            record[1..5].copy_from_slice(&100_u32.to_le_bytes());
            record[5..9].copy_from_slice(&1_u32.to_le_bytes());
            record[21] = slot_type;
            body.extend_from_slice(&record);
        }
        body
    }

    #[test]
    fn loot_type_parser_sparse_visible_slot_bound() {
        let valid = loot_type_test_packet(42, 1, &[(17, 0), (4, 4), (2, 1), (5, 2), (8, 3)]);
        let parsed = parse_loot_response(&valid).expect("sparse slot 17 and existing eligibility");
        assert_eq!(parsed.slots, vec![17, 4]);
        assert!(parsed.unavailable_slots);
        assert!(parse_loot_response(&valid[..valid.len() - 1]).is_none());
        for slot in [18, 255] {
            assert!(
                parse_loot_response(&loot_type_test_packet(42, 1, &[(slot, 0)])).is_none(),
                "invalid visible slot {slot}"
            );
        }
    }

    #[test]
    fn loot_type_parser_only_normalized_stock_nonzero_types() {
        for loot_type in [1, 2, 3, 4, 6, 7, 8] {
            assert_eq!(
                parse_loot_response(&loot_type_test_packet(42, loot_type, &[]))
                    .unwrap()
                    .loot_type,
                loot_type
            );
        }
        for loot_type in [5, 9, 20, 21, 22, 255] {
            assert!(
                parse_loot_response(&loot_type_test_packet(42, loot_type, &[])).is_none(),
                "unrecognized or server-normalized type {loot_type}"
            );
        }
    }

    #[tokio::test]
    async fn loot_type_proxy_supported_kind_mapping() {
        use wow_control_proto::{LootSemanticPhase as P, PhysicalLootKind as K};
        for (kind, loot_type) in [
            (K::Direct, 1),
            (K::ObjectUse, 1),
            (K::ObjectUse, 3),
            (K::FishingBobber, 3),
            (K::Resource, 6),
            (K::Skin, 6),
            (K::QuestObject, 6),
            (K::Processing { loot_type: 4 }, 4),
            (K::Processing { loot_type: 7 }, 7),
            (K::Processing { loot_type: 8 }, 8),
        ] {
            let (account, mut rx, lease, key) = exact_semantic_proxy_fixture(kind);
            let mut current = None;
            install_written_bot_loot(
                &account,
                &mut current,
                lease,
                account.writer_sessions.current().unwrap(),
            );
            assert_eq!(exact_semantic_proxy_message(&mut rx).key, key);
            assert!(
                observe_bot_loot(
                    &account,
                    8,
                    &mut current,
                    0x0160,
                    &loot_type_test_packet(42, loot_type, &[(17, 4)])
                )
                .await
            );
            assert!(
                matches!(exact_semantic_proxy_message(&mut rx),wow_control_proto::LootSemanticEvent {
                key: received, phase: P::OpenObserved {loot_type: actual,..}
            } if received==key && actual==loot_type),
                "{kind:?}/{loot_type}"
            );
            let lease = current.as_mut().unwrap();
            assert!(lease.opened && lease.response_seen);
            assert_eq!(
                lease.take_due(tokio::time::Instant::now()).unwrap().opcode,
                0x015E
            );
            assert!(rx.try_recv().is_err());
        }
    }

    async fn loot_type_proxy_unclassified_response_retains_fence(
        kind: wow_control_proto::PhysicalLootKind,
        body: Vec<u8>,
    ) {
        let (account, mut rx, lease, key) = exact_semantic_proxy_fixture(kind);
        let mut current = None;
        install_written_bot_loot(
            &account,
            &mut current,
            lease,
            account.writer_sessions.current().unwrap(),
        );
        assert_eq!(exact_semantic_proxy_message(&mut rx).key, key);
        observe_bot_loot(&account, 8, &mut current, 0x0160, &body).await;
        assert!(
            rx.try_recv().is_err(),
            "unsupported response cannot publish typed open"
        );
        let lease = current.as_mut().expect("possible physical window retained");
        assert!(
            lease
                .take_due(tokio::time::Instant::now() + Duration::from_secs(30))
                .is_none(),
            "no auto collection or speculative release for unsupported response"
        );
        assert!(bot_loot_blocks_admission(current.as_ref(), true, false));
        assert!(bot_loot_blocks_admission(current.as_ref(), false, true));
        let (opcode, release) = initial_rejection_packet(false);
        observe_bot_loot(&account, 8, &mut current, opcode, &release).await;
        assert!(
            current.is_some(),
            "untagged release cannot prove unsupported window cleared"
        );
        assert!(
            rx.try_recv().is_err(),
            "unsupported response cannot convert to typed terminal"
        );
    }

    #[tokio::test]
    async fn loot_type_proxy_direct_skin_remnant_is_not_supported_without_context() {
        loot_type_proxy_unclassified_response_retains_fence(
            wow_control_proto::PhysicalLootKind::Direct,
            loot_type_test_packet(42, 6, &[(0, 0)]),
        )
        .await;
    }

    #[tokio::test]
    async fn loot_type_proxy_mismatched_processing_keeps_physical_uncertainty() {
        loot_type_proxy_unclassified_response_retains_fence(
            wow_control_proto::PhysicalLootKind::Processing { loot_type: 8 },
            loot_type_test_packet(42, 4, &[]),
        )
        .await;
    }

    #[tokio::test]
    async fn loot_type_proxy_unknown_object_response_keeps_physical_uncertainty() {
        loot_type_proxy_unclassified_response_retains_fence(
            wow_control_proto::PhysicalLootKind::ObjectUse,
            loot_type_test_packet(42, 255, &[]),
        )
        .await;
    }

    #[tokio::test]
    async fn loot_type_proxy_malformed_matching_response_keeps_physical_uncertainty() {
        loot_type_proxy_unclassified_response_retains_fence(
            wow_control_proto::PhysicalLootKind::ObjectUse,
            loot_type_test_packet(42, 1, &[(18, 0)]),
        )
        .await;
    }

    #[tokio::test]
    async fn loot_type_proxy_wrong_guid_remains_unassociated_then_exact_type_zero() {
        let (account, mut rx, lease, key) =
            exact_semantic_proxy_fixture(wow_control_proto::PhysicalLootKind::FishingBobber);
        let mut current = None;
        install_written_bot_loot(
            &account,
            &mut current,
            lease,
            account.writer_sessions.current().unwrap(),
        );
        assert_eq!(exact_semantic_proxy_message(&mut rx).key, key);
        assert!(
            !observe_bot_loot(
                &account,
                8,
                &mut current,
                0x0160,
                &loot_type_test_packet(43, 3, &[])
            )
            .await
        );
        assert!(!current.as_ref().unwrap().response_seen);
        assert!(rx.try_recv().is_err());
        let (opcode, body) = initial_rejection_packet(true);
        assert!(observe_bot_loot(&account, 8, &mut current, opcode, &body).await);
        assert!(matches!(
            exact_semantic_proxy_message(&mut rx).phase,
            wow_control_proto::LootSemanticPhase::InitialRejected {
                form: wow_control_proto::LootInitialRejection::TypeZero { .. },
                ..
            }
        ));
        assert!(current.is_none());
    }

    #[tokio::test]
    async fn loot_exact_semantic_proxy_actual_primary_open_close_no_dual_legacy() {
        assert_direct_loot_close(false).await;
    }

    #[tokio::test]
    async fn money_only_loot_requires_clear_money_before_confirmed_release() {
        assert_direct_loot_close(true).await;
    }

    async fn assert_direct_loot_close(with_money: bool) {
        let (account, mut rx, lease, key) =
            exact_semantic_proxy_fixture(wow_control_proto::PhysicalLootKind::Direct);
        let writer = account.writer_sessions.current().unwrap();
        let mut current = None;
        assert!(
            write_primary_after_cleanup(|| true, async { Ok(()) }, None, false)
                .await
                .unwrap()
        );
        install_written_bot_loot(&account, &mut current, lease, writer);
        let written = exact_semantic_proxy_message(&mut rx);
        assert_eq!(written.key, key);
        let wow_control_proto::LootSemanticPhase::PrimaryWritten { physical_revision } =
            written.phase
        else {
            panic!("expected written phase");
        };
        let mut opened = physical_loot_open_body();
        if !with_money {
            opened[9..13].fill(0);
        }
        assert!(observe_bot_loot(&account, 8, &mut current, 0x0160, &opened).await);
        let open = exact_semantic_proxy_message(&mut rx);
        assert_eq!(open.key, key);
        assert!(
            matches!(open.phase,wow_control_proto::LootSemanticPhase::OpenObserved {physical_revision:r,loot_type:1} if r>physical_revision)
        );
        if with_money {
            let lease = current.as_mut().unwrap();
            let money = lease.take_due(tokio::time::Instant::now()).unwrap();
            assert_eq!(money.opcode, 0x015E);
            lease.collection_written(&money);
            // The chat notification and malformed packets cannot settle collection.
            for (opcode, body) in [
                (0x0163, &[7, 0, 0, 0, 1][..]),
                (0x0163, &[]),
                (0x0165, &[1]),
            ] {
                observe_bot_loot(&account, 8, &mut current, opcode, body).await;
                assert!(current.as_ref().unwrap().pending_money);
            }
            assert!(observe_bot_loot(&account, 8, &mut current, 0x0165, &[]).await);
            assert!(current.as_ref().unwrap().collection_complete());
            assert!(rx.try_recv().is_err());
        }
        let lease = current.as_mut().unwrap();
        let due = tokio::time::Instant::now();
        assert_eq!(lease.take_due(due).unwrap().opcode, 0x015F);
        lease.release_written(due);
        let (opcode, body) = initial_rejection_packet(false);
        assert!(observe_bot_loot(&account, 8, &mut current, opcode, &body).await);
        let close = exact_semantic_proxy_message(&mut rx);
        assert_eq!(close.key, key);
        assert!(matches!(
            close.phase,
            wow_control_proto::LootSemanticPhase::Closed {
                collection_complete: true,
                ..
            }
        ));
        assert!(current.is_none() && rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn loot_exact_semantic_proxy_primary_before_required_auxiliary_skip() {
        let (account, mut rx, lease, key) =
            exact_semantic_proxy_fixture(wow_control_proto::PhysicalLootKind::QuestObject);
        let writer = account.writer_sessions.current().unwrap();
        let mut current = None;
        assert!(
            write_primary_after_cleanup(|| true, async { Ok(()) }, None, true)
                .await
                .unwrap()
        );
        install_written_bot_loot(&account, &mut current, lease, writer);
        assert_eq!(exact_semantic_proxy_message(&mut rx).key, key);
        assert!(
            !write_required_auxiliary(|| false, async { panic!("must not poll auxiliary") }, None)
                .await
                .unwrap()
        );
        assert!(current.as_ref().unwrap().request_written);
        assert!(
            rx.try_recv().is_err(),
            "auxiliary skip cannot fabricate a terminal"
        );
    }

    #[tokio::test]
    async fn loot_exact_semantic_proxy_initial_release_and_type_zero_exact_not_dual() {
        for type_zero in [false, true] {
            let (account, mut rx, lease, key) =
                exact_semantic_proxy_fixture(wow_control_proto::PhysicalLootKind::Direct);
            let mut current = None;
            install_written_bot_loot(
                &account,
                &mut current,
                lease,
                account.writer_sessions.current().unwrap(),
            );
            assert_eq!(exact_semantic_proxy_message(&mut rx).key, key);
            let (opcode, body) = initial_rejection_packet(type_zero);
            assert!(observe_bot_loot(&account, 8, &mut current, opcode, &body).await);
            let terminal = exact_semantic_proxy_message(&mut rx);
            assert_eq!(terminal.key, key);
            assert!(matches!(
                (type_zero, terminal.phase),
                (
                    false,
                    wow_control_proto::LootSemanticPhase::InitialRejected {
                        form: wow_control_proto::LootInitialRejection::ReleaseForm,
                        ..
                    }
                ) | (
                    true,
                    wow_control_proto::LootSemanticPhase::InitialRejected {
                        form: wow_control_proto::LootInitialRejection::TypeZero { error: Some(6) },
                        ..
                    }
                )
            ));
            assert!(current.is_none() && rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn trainer_admission_shared_writer_boundary_orders_terminal_before_observation() {
        use wow_control_proto::TrainerAdmissionPhase as Phase;
        for attended in [false, true] {
            for phase in [Phase::Written, Phase::RejectedBeforeWrite, Phase::Unknown] {
                let (mut account, mut rx, lease, _) =
                    exact_semantic_proxy_fixture(wow_control_proto::PhysicalLootKind::Direct);
                if attended {
                    account.session_tx.attended = Some(7);
                }
                let identity = lease.admission.unwrap();
                let writer = identity.scope.writer;
                let key = identity.trainer_key(EntityId(42), 116);
                account
                    .admission_receipts
                    .prepare(identity, std::time::Instant::now());
                account.admission_receipts.record_queue(
                    identity,
                    &wow_control_proto::ActionTransportResult::Accepted,
                    std::time::Instant::now(),
                );
                let dispatch = crate::configured_session::GameplayDispatch::BotAction {
                    writer,
                    admission: Some(Box::new(identity)),
                    command: GameplayCommand::TrainerBuy {
                        trainer: EntityId(42),
                        spell: 116,
                    },
                    action_id: Some(identity.action),
                    owned_stop_scope: None,
                    generation: identity.scope.owner,
                    movement_epoch: identity.scope.epoch,
                    sequence: identity.sequence,
                    world_generation: identity.scope.world,
                };
                let mut delivery = begin_admission_delivery(&account, &dispatch, writer).unwrap();
                let outcome = write_primary_after_cleanup(
                    || phase != Phase::RejectedBeforeWrite,
                    async {
                        if phase == Phase::Unknown {
                            Err(anyhow::anyhow!("uncertain write"))
                        } else {
                            Ok(())
                        }
                    },
                    Some(&mut delivery),
                    false,
                )
                .await;
                match phase {
                    Phase::Written => assert!(outcome.unwrap()),
                    Phase::RejectedBeforeWrite => assert!(!outcome.unwrap()),
                    Phase::Unknown => assert!(outcome.is_err()),
                    _ => unreachable!(),
                }
                drop(delivery);
                account
                    .session_tx
                    .try_send(SessionMessage::Observation(ProtocolObservation::Money {
                        copper: 400,
                    }))
                    .unwrap();
                let unwrap_scope = |msg: SessionMessage| {
                    let msg = if let SessionMessage::Attended { connection, event } = msg {
                        assert!(attended);
                        assert_eq!(connection, 7);
                        *event
                    } else {
                        assert!(!attended);
                        msg
                    };
                    let SessionMessage::Writer {
                        writer: observed,
                        event,
                    } = msg
                    else {
                        panic!("writer scope");
                    };
                    assert_eq!(observed, writer);
                    *event
                };
                let terminal = unwrap_scope(rx.try_recv().unwrap());
                assert!(
                    matches!(terminal,SessionMessage::TrainerAdmission(event) if event.key==key && event.phase==phase)
                );
                assert!(matches!(
                    unwrap_scope(rx.try_recv().unwrap()),
                    SessionMessage::Observation(ProtocolObservation::Money { copper: 400 })
                ));
                assert!(rx.try_recv().is_err(), "one exact terminal only");
            }
        }
    }

    #[tokio::test]
    async fn loot_exact_semantic_proxy_unique_no_primary_and_started_unknown_are_distinct() {
        use crate::configured_session::admission_receipts::{
            AdmissionDelivery, ReceiptAdmissionLedger,
        };
        for started in [false, true] {
            let (account, mut rx, lease, key) =
                exact_semantic_proxy_fixture(wow_control_proto::PhysicalLootKind::Direct);
            let identity = lease.admission.unwrap();
            let ledger = ReceiptAdmissionLedger::default();
            let now = std::time::Instant::now();
            ledger.prepare(identity, now);
            ledger.record_queue(
                identity,
                &wow_control_proto::ActionTransportResult::Accepted,
                now,
            );
            let session = account.session_tx.clone();
            let mut delivery = AdmissionDelivery::new(
                ledger,
                identity,
                DiagnosticLogger::new("exact-test", Vec::new()),
            )
            .with_loot_terminal_sink(move |phase| {
                emit_loot_semantic(
                    &session,
                    wow_control_proto::LootSemanticEvent { key, phase },
                )
            });
            if started {
                assert!(
                    write_primary_after_cleanup(
                        || true,
                        async { Err(anyhow::anyhow!("write uncertain")) },
                        Some(&mut delivery),
                        false
                    )
                    .await
                    .is_err()
                );
            } else {
                assert!(
                    !write_primary_after_cleanup(
                        || false,
                        async { panic!("must not poll") },
                        Some(&mut delivery),
                        false
                    )
                    .await
                    .unwrap()
                );
            }
            drop(delivery);
            let event = exact_semantic_proxy_message(&mut rx);
            assert_eq!(event.key, key);
            assert_eq!(
                event.phase,
                if started {
                    wow_control_proto::LootSemanticPhase::PrimaryUnknown
                } else {
                    wow_control_proto::LootSemanticPhase::RejectedBeforeWrite
                }
            );
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn loot_exact_semantic_proxy_unopened_authority_revocation_once_no_close() {
        let (account, mut rx, lease, key) =
            exact_semantic_proxy_fixture(wow_control_proto::PhysicalLootKind::Direct);
        let mut current = None;
        install_written_bot_loot(
            &account,
            &mut current,
            lease,
            account.writer_sessions.current().unwrap(),
        );
        assert_eq!(exact_semantic_proxy_message(&mut rx).key, key);
        abandon_bot_loot(&account, &mut current).await;
        let event = exact_semantic_proxy_message(&mut rx);
        assert_eq!(event.key, key);
        assert_eq!(
            event.phase,
            wow_control_proto::LootSemanticPhase::AuthorityRevoked
        );
        assert!(current.as_ref().unwrap().authority_retired);
        abandon_bot_loot(&account, &mut current).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn loot_exact_semantic_proxy_no_immutable_key_has_only_physical_effect() {
        let (account, mut rx, lease, _) =
            exact_semantic_proxy_fixture(wow_control_proto::PhysicalLootKind::ObjectUse);
        let mut lease = lease;
        lease.admission = None;
        let mut current = None;
        install_written_bot_loot(
            &account,
            &mut current,
            lease,
            account.writer_sessions.current().unwrap(),
        );
        assert!(
            observe_bot_loot(
                &account,
                8,
                &mut current,
                0x0160,
                &physical_loot_open_body()
            )
            .await
        );
        assert!(current.as_ref().unwrap().opened);
        assert!(
            rx.try_recv().is_err(),
            "no generic Bot open without immutable key"
        );
    }

    fn initial_rejection_fixture(
        indirect: bool,
        action: Option<wow_domain::ActionId>,
    ) -> BotLootLease {
        use crate::{
            configured_session::GameplayDispatch,
            ownership::{AccountOwnership, ControlMode},
        };
        let owner = AccountOwnership::new(ControlMode::Bot).snapshot();
        let command = if indirect {
            GameplayCommand::UseGameObject(EntityId(42))
        } else {
            GameplayCommand::Loot(EntityId(42))
        };
        let dispatch = GameplayDispatch::BotAction {
            writer: crate::configured_session::WriterSessionId(1),
            admission: None,
            command: command.clone(),
            action_id: action,
            owned_stop_scope: None,
            generation: owner.generation,
            movement_epoch: owner.movement_epoch,
            sequence: 1,
            world_generation: 8,
        };
        BotLootLease::for_command(&command, &dispatch).unwrap()
    }

    fn initial_rejection_packet(type_zero: bool) -> (u32, Vec<u8>) {
        let mut body = 42_u64.to_le_bytes().to_vec();
        if type_zero {
            body.extend([0, 6]);
            (0x0160, body)
        } else {
            body.push(1);
            (0x0161, body)
        }
    }

    fn initial_rejection_messages(
        receiver: &mut mpsc::Receiver<SessionMessage>,
    ) -> Vec<ProtocolObservation> {
        let mut messages = Vec::new();
        while let Ok(message) = receiver.try_recv() {
            let SessionMessage::Writer { event, .. } = message else {
                panic!("unexpected unscoped observation");
            };
            let SessionMessage::Observation(observation) = *event else {
                panic!("unexpected session event");
            };
            messages.push(observation);
        }
        messages
    }

    async fn initial_rejection_case(
        type_zero: bool,
        indirect: bool,
        legacy: bool,
        interrupted: bool,
        late: bool,
        written: bool,
    ) -> Vec<ProtocolObservation> {
        let (account, _, mut observations) = physical_loot_account_fixture();
        let action = (!legacy).then_some(wow_domain::ActionId(91));
        let mut lease = initial_rejection_fixture(indirect, action);
        let now = tokio::time::Instant::now();
        if written {
            lease.request_written(if late {
                now - Duration::from_secs(10)
            } else {
                now
            });
        }
        if interrupted {
            lease.interrupt(now);
        }
        let (opcode, body) = initial_rejection_packet(type_zero);
        let mut current = Some(lease);
        observe_bot_loot(&account, 8, &mut current, opcode, &body).await;
        if written {
            assert!(
                current.is_none(),
                "exact unambiguous initial negative settles local physical evidence"
            );
        }
        initial_rejection_messages(&mut observations)
    }

    #[tokio::test]
    async fn initial_rejection_action_without_immutable_key_is_physical_only() {
        let events = initial_rejection_case(false, false, false, false, false, true).await;
        assert!(events.is_empty());
        // The modern keyed equivalent is tested by
        // loot_exact_semantic_proxy_initial_release_and_type_zero_exact_not_dual.
    }

    #[tokio::test]
    async fn initial_rejection_direct_type_zero_cannot_reject_newer_same_target_intent() {
        let (account, _, mut observations) = physical_loot_account_fixture();
        let mut old = initial_rejection_fixture(false, Some(wow_domain::ActionId(91)));
        old.request_written(tokio::time::Instant::now());
        let mut current = Some(old);
        // Model distinct newer worker semantic intent B for the same target.
        // Local admission is not a wire write. The real shared physical gate
        // prevents replacement of A, but the target-only legacy event could
        // still retire B in the worker. This is not a worker integration test.
        let newer = initial_rejection_fixture(false, Some(wow_domain::ActionId(92)));
        assert_eq!(newer.target, current.as_ref().unwrap().target);
        assert_ne!(
            newer.direct_loot_action,
            current.as_ref().unwrap().direct_loot_action
        );
        assert!(!newer.request_written);
        assert!(bot_loot_blocks_admission(current.as_ref(), true, false));
        let (opcode, body) = initial_rejection_packet(true);
        assert!(observe_bot_loot(&account, 8, &mut current, opcode, &body).await);
        assert!(
            current.is_none(),
            "actual exact rejection settles A's physical request"
        );
        assert!(
            initial_rejection_messages(&mut observations).is_empty(),
            "the legacy target-only rejection cannot identify A versus B"
        );
    }

    #[tokio::test]
    async fn initial_rejection_indirect_release_form_has_no_semantic_consumer() {
        assert!(
            initial_rejection_case(false, true, false, false, false, true)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn initial_rejection_indirect_type_zero_has_no_exact_semantic_consumer() {
        assert!(
            initial_rejection_case(true, true, false, false, false, true)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn initial_rejection_legacy_actionless_direct_does_not_claim_semantic_failure() {
        for type_zero in [false, true] {
            assert!(
                initial_rejection_case(type_zero, false, true, false, false, true)
                    .await
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn initial_rejection_interrupted_release_form_does_not_confirm_closed_window() {
        assert!(
            initial_rejection_case(false, false, false, true, false, true)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn initial_rejection_late_release_form_does_not_confirm_closed_window() {
        assert!(
            initial_rejection_case(false, false, false, false, true, true)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn initial_rejection_type_zero_after_interrupt_or_late_unkeyed_does_not_claim_failure() {
        assert!(
            initial_rejection_case(true, false, false, true, false, true)
                .await
                .is_empty()
        );
        assert!(
            initial_rejection_case(true, false, false, false, true, true)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn initial_rejection_unwritten_request_has_no_semantic_failure() {
        for type_zero in [false, true] {
            assert!(
                initial_rejection_case(type_zero, false, false, false, false, false)
                    .await
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn initial_rejection_wrong_guid_shape_and_flag_does_not_settle() {
        let (account, _, mut observations) = physical_loot_account_fixture();
        let mut current = Some(exact_loot_fixture());
        current
            .as_mut()
            .unwrap()
            .request_written(tokio::time::Instant::now());
        for type_zero in [false, true] {
            let (opcode, body) = initial_rejection_packet(type_zero);
            let mut wrong = body.clone();
            wrong[0] ^= 1;
            assert!(!observe_bot_loot(&account, 8, &mut current, opcode, &wrong).await);
            assert!(
                !observe_bot_loot(&account, 8, &mut current, opcode, &body[..body.len() - 1]).await
            );
            let mut trailing = body.clone();
            trailing.push(1);
            assert!(!observe_bot_loot(&account, 8, &mut current, opcode, &trailing).await);
            if !type_zero {
                let mut failed = body;
                failed[8] = 0;
                assert!(!observe_bot_loot(&account, 8, &mut current, opcode, &failed).await);
            }
            assert!(current.is_some());
            assert!(initial_rejection_messages(&mut observations).is_empty());
        }
    }

    #[tokio::test]
    async fn initial_rejection_actual_open_and_written_cleanup_retains_terminal_behavior() {
        let (account, _, mut observations) = physical_loot_account_fixture();
        let mut current = Some(exact_loot_fixture());
        let now = tokio::time::Instant::now();
        current.as_mut().unwrap().request_written(now);
        let mut opened = 42_u64.to_le_bytes().to_vec();
        opened.push(1);
        opened.extend(0_u32.to_le_bytes());
        opened.push(0);
        assert!(observe_bot_loot(&account, 8, &mut current, 0x0160, &opened).await);
        assert!(current.as_ref().unwrap().opened);
        assert!(initial_rejection_messages(&mut observations).is_empty());
        let lease = current.as_mut().unwrap();
        let due = tokio::time::Instant::now();
        assert_eq!(lease.take_due(due).unwrap().opcode, 0x015F);
        lease.release_written(due);
        let (opcode, body) = initial_rejection_packet(false);
        assert!(observe_bot_loot(&account, 8, &mut current, opcode, &body).await);
        assert!(current.is_none());
        assert!(initial_rejection_messages(&mut observations).is_empty());
    }

    async fn delayed_cleanup_primary_fixture(retire: bool) -> (bool, bool, usize) {
        use crate::{
            configured_session::{GameplayDispatch, WorkerLifecycle},
            ownership::{AccountOwnership, ControlMode},
        };
        let owner = AccountOwnership::new(ControlMode::Bot).snapshot();
        let worker = WorkerGeneration(1);
        let (lifecycle, status) = watch::channel(WorkerLifecycle::Ready(worker));
        let (ledger, key, mut delivery) = writer_outcome_fixture();
        let dispatch = GameplayDispatch::BotAction {
            writer: crate::configured_session::WriterSessionId(1),
            admission: Some(Box::new(key)),
            command: GameplayCommand::Attack(EntityId(77)),
            action_id: Some(key.action),
            owned_stop_scope: None,
            generation: owner.generation,
            movement_epoch: owner.movement_epoch,
            sequence: 2,
            world_generation: 8,
        };
        let (started_tx, started) = oneshot::channel();
        let (complete, complete_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            assert!(dispatch.is_current_for_worker(owner, 8, *status.borrow(), Some(worker)));
            let mut lease = exact_loot_fixture();
            let now = tokio::time::Instant::now();
            lease.request_written(now);
            lease.open(
                &LootResponse {
                    guid: 42,
                    loot_type: 1,
                    error: None,
                    gold: 0,
                    slots: vec![3],
                    unavailable_slots: false,
                },
                now,
            );
            lease.interrupt(now);
            let release = lease.take_due(now).expect("actual exact cleanup frame");
            assert_eq!(release.opcode, 0x015F);
            assert_eq!(release.body, 42_u64.to_le_bytes());
            // Mock the awaited upstream cleanup write: no primary write can
            // begin until this one completes successfully.
            started_tx.send(()).unwrap();
            complete_rx.await.unwrap();
            lease.release_written(tokio::time::Instant::now());
            let mut primary_writes = 0;
            let written = write_primary_after_cleanup(
                || dispatch.is_current_for_worker(owner, 8, *status.borrow(), Some(worker)),
                async {
                    primary_writes += 1;
                    Ok(())
                },
                Some(&mut delivery),
                false,
            )
            .await
            .unwrap();
            drop(delivery);
            let record = ledger.get(key).unwrap();
            use crate::configured_session::admission_receipts::{AdmissionState, WriteProgress};
            if written {
                assert_eq!(record.state, AdmissionState::Written);
                assert_eq!(record.progress, WriteProgress::CompleteWritten);
            } else {
                assert_eq!(record.state, AdmissionState::RejectedBeforeWrite);
                assert_eq!(record.progress, WriteProgress::NotObserved);
            }
            (written, lease.release_sent, primary_writes)
        });
        started.await.unwrap();
        if retire {
            lifecycle.send_replace(WorkerLifecycle::Retired(worker));
        }
        complete.send(()).unwrap();
        task.await.unwrap()
    }

    fn writer_outcome_fixture() -> (
        crate::configured_session::admission_receipts::ReceiptAdmissionLedger,
        crate::configured_session::AdmissionIdentity,
        crate::configured_session::admission_receipts::AdmissionDelivery,
    ) {
        use crate::configured_session::{
            WriterSessionId,
            admission_receipts::{AdmissionDelivery, AdmissionScope, ReceiptAdmissionLedger},
        };
        use crate::ownership::{AccountOwnership, ControlMode};
        let owner = AccountOwnership::new(ControlMode::Bot).snapshot();
        let key = crate::configured_session::AdmissionIdentity {
            scope: AdmissionScope {
                account: wow_domain::AccountId(1),
                lane: wow_domain::LaneId(1),
                worker: WorkerGeneration(1),
                writer: WriterSessionId(1),
                world: 8,
                owner: owner.generation,
                epoch: owner.movement_epoch,
            },
            action: wow_domain::ActionId(91),
            sequence: 2,
        };
        let ledger = ReceiptAdmissionLedger::default();
        ledger.prepare(key, tokio::time::Instant::now().into_std());
        ledger.record_queue(
            key,
            &wow_control_proto::ActionTransportResult::Accepted,
            tokio::time::Instant::now().into_std(),
        );
        let delivery = AdmissionDelivery::new(
            ledger.clone(),
            key,
            DiagnosticLogger::new("test-writer", Vec::new()),
        );
        (ledger, key, delivery)
    }

    #[tokio::test]
    async fn exact_writer_zero_poll_rejection_is_not_a_write() {
        use crate::configured_session::admission_receipts::{AdmissionState, WriteProgress};
        let (ledger, key, mut delivery) = writer_outcome_fixture();
        let mut writes = 0;
        assert!(
            !write_primary_after_cleanup(
                || false,
                async {
                    writes += 1;
                    Ok(())
                },
                Some(&mut delivery),
                false
            )
            .await
            .unwrap()
        );
        assert_eq!(writes, 0);
        drop(delivery);
        let record = ledger.get(key).unwrap();
        assert_eq!(record.state, AdmissionState::RejectedBeforeWrite);
        assert_eq!(record.progress, WriteProgress::NotObserved);
    }

    #[tokio::test]
    async fn actual_primary_write_error_after_partial_bytes_is_unknown() {
        use crate::configured_session::admission_receipts::{
            AdmissionState, AdmissionUnknown, WriteProgress,
        };
        struct PartialWriter {
            bytes: usize,
        }
        impl tokio::io::AsyncWrite for PartialWriter {
            fn poll_write(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _buf: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                if self.bytes == 0 {
                    self.bytes = 1;
                    std::task::Poll::Ready(Ok(1))
                } else {
                    std::task::Poll::Ready(Err(std::io::Error::from(
                        std::io::ErrorKind::BrokenPipe,
                    )))
                }
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }
        let (ledger, key, mut delivery) = writer_outcome_fixture();
        let mut writer = PartialWriter { bytes: 0 };
        assert!(
            write_primary_after_cleanup(
                || true,
                async {
                    writer.write_all(&[1, 2, 3]).await?;
                    Ok(())
                },
                Some(&mut delivery),
                false
            )
            .await
            .is_err()
        );
        assert_eq!(writer.bytes, 1);
        drop(delivery);
        let record = ledger.get(key).unwrap();
        assert_eq!(
            record.state,
            AdmissionState::Unknown(AdmissionUnknown::PrimaryWriteUnknown)
        );
        assert_eq!(record.progress, WriteProgress::PrimaryStarted);
    }

    #[tokio::test]
    async fn canceled_started_primary_write_is_unknown() {
        use crate::configured_session::admission_receipts::{
            AdmissionState, AdmissionUnknown, WriteProgress,
        };
        let (ledger, key, mut delivery) = writer_outcome_fixture();
        let (started, observed) = oneshot::channel();
        let task = tokio::spawn(async move {
            write_primary_after_cleanup(
                || true,
                async {
                    started.send(()).unwrap();
                    std::future::pending::<Result<()>>().await
                },
                Some(&mut delivery),
                false,
            )
            .await
        });
        observed.await.unwrap();
        task.abort();
        let _ = task.await;
        let record = ledger.get(key).unwrap();
        assert_eq!(
            record.state,
            AdmissionState::Unknown(AdmissionUnknown::PrimaryWriteUnknown)
        );
        assert_eq!(record.progress, WriteProgress::PrimaryStarted);
    }

    #[tokio::test]
    async fn successful_primary_and_complete_compound_are_written_transport_only() {
        use crate::configured_session::admission_receipts::{AdmissionState, WriteProgress};
        for compound in [false, true] {
            let (ledger, key, mut delivery) = writer_outcome_fixture();
            assert!(
                write_primary_after_cleanup(
                    || true,
                    async { Ok(()) },
                    Some(&mut delivery),
                    compound
                )
                .await
                .unwrap()
            );
            if compound {
                assert_eq!(
                    ledger.get(key).unwrap().state,
                    AdmissionState::PrimaryWritten
                );
                assert!(
                    write_required_auxiliary(|| true, async { Ok(()) }, Some(&mut delivery))
                        .await
                        .unwrap()
                );
            }
            let record = ledger.get(key).unwrap();
            assert_eq!(record.state, AdmissionState::Written);
            assert_eq!(record.progress, WriteProgress::CompleteWritten);
        }
    }

    #[tokio::test]
    async fn incomplete_compound_preserves_primary_written_and_unknown_auxiliary() {
        use crate::configured_session::admission_receipts::{
            AdmissionState, AdmissionUnknown, WriteProgress,
        };
        for failed in [false, true] {
            let (ledger, key, mut delivery) = writer_outcome_fixture();
            assert!(
                write_primary_after_cleanup(|| true, async { Ok(()) }, Some(&mut delivery), true)
                    .await
                    .unwrap()
            );
            if failed {
                assert!(
                    write_required_auxiliary(
                        || true,
                        async { Err(anyhow::anyhow!("aux write failed")) },
                        Some(&mut delivery)
                    )
                    .await
                    .is_err()
                );
            }
            drop(delivery);
            let record = ledger.get(key).unwrap();
            assert_eq!(
                record.state,
                AdmissionState::Unknown(AdmissionUnknown::AuxiliaryWriteUnknown)
            );
            assert_eq!(record.progress, WriteProgress::PrimaryWritten);
        }
    }

    #[tokio::test]
    async fn retired_compound_auxiliary_is_not_polled_after_primary() {
        use crate::configured_session::admission_receipts::{
            AdmissionState, AdmissionUnknown, WriteProgress,
        };
        let (ledger, key, mut delivery) = writer_outcome_fixture();
        assert!(
            write_primary_after_cleanup(|| true, async { Ok(()) }, Some(&mut delivery), true)
                .await
                .unwrap()
        );
        let mut writes = 0;
        assert!(
            !write_required_auxiliary(
                || false,
                async {
                    writes += 1;
                    Ok(())
                },
                Some(&mut delivery)
            )
            .await
            .unwrap()
        );
        assert_eq!(writes, 0);
        drop(delivery);
        let record = ledger.get(key).unwrap();
        assert_eq!(
            record.state,
            AdmissionState::Unknown(AdmissionUnknown::AuxiliaryWriteUnknown)
        );
        assert_eq!(record.progress, WriteProgress::PrimaryWritten);
    }

    #[test]
    fn duplicate_or_missing_delivery_claim_cannot_re_adopt_exact_identity() {
        use crate::configured_session::admission_receipts::{AdmissionDelivery, AdmissionState};
        let (ledger, key, first) = writer_outcome_fixture();
        let duplicate = AdmissionDelivery::new(
            ledger.clone(),
            key,
            DiagnosticLogger::new("duplicate", Vec::new()),
        );
        assert!(first.claimed());
        assert!(!duplicate.claimed(), "only one exact delivery may claim");
        drop(duplicate);
        assert_eq!(ledger.get(key).unwrap().state, AdmissionState::Claimed);
        let missing = crate::configured_session::AdmissionIdentity {
            sequence: key.sequence + 1,
            ..key
        };
        let absent = AdmissionDelivery::new(
            ledger.clone(),
            missing,
            DiagnosticLogger::new("missing", Vec::new()),
        );
        assert!(!absent.claimed());
        drop(absent);
        assert!(ledger.get(missing).is_none());
    }

    #[tokio::test]
    async fn retired_admission_keeps_actual_primary_progress_without_re_adoption() {
        use crate::configured_session::admission_receipts::{
            AdmissionState, AdmissionUnknown, WriteProgress,
        };
        let (ledger, key, mut delivery) = writer_outcome_fixture();
        assert!(
            write_primary_after_cleanup(|| true, async { Ok(()) }, Some(&mut delivery), true)
                .await
                .unwrap()
        );
        ledger.reap(None, std::time::Instant::now());
        drop(delivery);
        let record = ledger.get(key).unwrap();
        assert_eq!(
            record.state,
            AdmissionState::Unknown(AdmissionUnknown::ScopeRetired)
        );
        assert_eq!(record.progress, WriteProgress::PrimaryWritten);
    }

    #[tokio::test]
    async fn retired_worker_during_awaited_cleanup_cannot_start_primary_write() {
        assert_eq!(
            delayed_cleanup_primary_fixture(true).await,
            (false, true, 0)
        );
    }

    #[tokio::test]
    async fn current_worker_after_awaited_cleanup_can_start_primary_write() {
        assert_eq!(
            delayed_cleanup_primary_fixture(false).await,
            (true, true, 1)
        );
    }

    #[tokio::test]
    async fn proxy_manual_primary_write_does_not_depend_on_retired_worker() {
        use crate::{
            configured_session::{GameplayDispatch, WorkerLifecycle},
            ownership::{AccountOwnership, ControlMode},
        };
        let owner = AccountOwnership::new(ControlMode::Manual).snapshot();
        let stop = GameplayDispatch::proxy_handoff_stop(owner, 8, EntityId(1), 1).unwrap();
        let mut writes = 0;
        assert!(
            write_primary_after_cleanup(
                || stop.is_current_for_worker(
                    owner,
                    8,
                    WorkerLifecycle::Retired(WorkerGeneration(1)),
                    Some(WorkerGeneration(1))
                ),
                async {
                    writes += 1;
                    Ok(())
                },
                None,
                false,
            )
            .await
            .unwrap()
        );
        assert_eq!(writes, 1);
    }

    #[test]
    fn initial_exact_type_zero_rejection_never_schedules_a_speculative_release() {
        let mut lease = exact_loot_fixture();
        let now = tokio::time::Instant::now();
        lease.request_written(now);
        lease.open(
            &LootResponse {
                guid: 42,
                loot_type: 0,
                error: Some(6),
                gold: 0,
                slots: vec![],
                unavailable_slots: false,
            },
            now,
        );
        assert!(lease.response_seen && !lease.opened && lease.collect.is_empty());
        assert!(
            !lease.ready_to_write(),
            "initial authoritative rejection is not an opened window"
        );
        assert!(lease.take_due(now).is_none());
        assert!(!lease.release_sent);
    }

    #[test]
    fn matching_open_at_or_after_deadline_cannot_collect_regardless_of_timer_order() {
        let now = tokio::time::Instant::now();
        let response = LootResponse {
            guid: 42,
            loot_type: 1,
            error: None,
            gold: 7,
            slots: vec![3],
            unavailable_slots: false,
        };
        for offset in [Duration::ZERO, Duration::from_millis(1)] {
            for timer_first in [false, true] {
                let mut lease = exact_loot_fixture();
                lease.request_written(now);
                let at = lease.deadline.unwrap() + offset;
                if timer_first {
                    assert!(lease.take_due(at).is_none());
                }
                lease.open(&response, at);
                assert!(lease.quarantined && lease.interrupted && lease.opened);
                assert!(
                    lease.collect.is_empty() && !lease.visibly_looting(),
                    "overdue matching packet must never queue money or items"
                );
                let release = lease
                    .take_due(at)
                    .expect("actual late window allows exact cleanup");
                assert_eq!(release.opcode, 0x015F);
                assert_eq!(release.body, 42_u64.to_le_bytes());
            }
        }
        let mut early = exact_loot_fixture();
        early.request_written(now);
        early.open(
            &response,
            early.deadline.unwrap() - Duration::from_millis(1),
        );
        assert!(early.visibly_looting());
        assert_eq!(early.collect.len(), 2);
    }

    #[test]
    fn premature_release_indication_with_uncollected_slots_cannot_confirm_collection() {
        let mut lease = exact_loot_fixture();
        let now = tokio::time::Instant::now();
        lease.request_written(now);
        lease.open(
            &LootResponse {
                guid: 42,
                loot_type: 1,
                error: None,
                gold: 0,
                slots: vec![3],
                unavailable_slots: false,
            },
            now,
        );
        assert!(!lease.release_sent && !lease.collect.is_empty());
        assert!(!lease.release_indication_is_terminal(now));
        assert!(lease.opened && lease.interrupted && lease.collect.is_empty());
        let release = lease.take_due(now).expect("exact cleanup remains due");
        assert_eq!(release.body, 42_u64.to_le_bytes());
        lease.release_written(now);
        assert!(lease.release_indication_is_terminal(now + Duration::from_millis(1)));
        assert!(
            !matches!(
                lease.close_observation(),
                Some(ProtocolObservation::LootClosed { .. })
            ),
            "a matching release indication before actual collection/cleanup cannot prove completed loot"
        );
    }

    #[test]
    fn delayed_slot_failure_after_written_cleanup_is_not_physical_closure() {
        let mut lease = exact_loot_fixture();
        let now = tokio::time::Instant::now();
        lease.request_written(now);
        lease.open(
            &LootResponse {
                guid: 42,
                loot_type: 1,
                error: None,
                gold: 0,
                slots: vec![3],
                unavailable_slots: false,
            },
            now,
        );
        let due = tokio::time::Instant::now();
        let item = lease.take_due(due).expect("actual slot request due");
        assert_eq!(item.opcode, 0x0108);
        assert_eq!(item.body, [3]);
        lease.collection_written(&item);
        assert_eq!(lease.pending_slots, [3]);

        // The request was written but no slot-removal evidence has arrived.
        // An exact cleanup write cannot identify a later untagged release
        // indication as its ACK rather than the prior slot failure.
        lease.interrupt(due);
        let release = lease.take_due(due).expect("one exact cleanup write");
        assert_eq!(release.opcode, 0x015F);
        assert_eq!(release.body, 42_u64.to_le_bytes());
        lease.release_written(due);
        let at = due + Duration::from_millis(1);
        assert!(
            !lease.release_indication_is_terminal(at),
            "ambiguous same-GUID indication cannot prove physical closure"
        );
        assert!(lease.opened && lease.interrupted);
        assert!(lease.blocks_taxi());
        assert!(lease.take_due(at).is_none());
        // A later exact slot-removal observation does not retroactively
        // identify the earlier untagged release indication.
        lease.collection_observed(0x0162, &[3]);
        assert!(lease.pending_slots.is_empty());
        assert!(!lease.release_indication_is_terminal(at + Duration::from_millis(1)));
        let deadline = due + Duration::from_secs(10);
        assert!(lease.take_due(deadline).is_none());
        assert!(lease.quarantined);
        assert!(!lease.release_indication_is_terminal(deadline));
        assert!(lease.take_due(deadline).is_none());
    }

    #[test]
    fn release_without_loot_response_is_a_failed_open_but_successful_open_is_not() {
        let target = EntityId(42);
        assert_eq!(
            rejected_loot_target_without_response(Some(target), false),
            Some(target)
        );
        assert_eq!(
            rejected_loot_target_without_response(Some(target), true),
            None
        );
        assert_eq!(rejected_loot_target_without_response(None, false), None);
    }
}

#[cfg(test)]
mod gameplay_movement_context_tests {
    use super::*;

    #[test]
    fn attended_manual_movement_uses_current_grant_and_its_own_map_and_pose() {
        let player = EntityId(7);
        let vehicle = EntityId(8);
        let pose = WorldPosition::default();
        let vehicle_pose = WorldPosition {
            point: Vec3::new(1000., 0., 0.),
            ..pose
        };
        let grant = gameplay_movement_context(
            Some(vehicle),
            Some(vehicle_pose),
            0,
            Some(player),
            Some(pose),
            0,
        );
        let manual = (vehicle, 1, 37, vehicle_pose.point, 0.);
        let apply = |ctx: GameplayMovementContext, opcode, motion| {
            ctx.validate_manual(opcode, motion, Some(pose), AttendedTransfer::None)
        };
        assert_eq!(apply(grant, 0xb5, manual), Ok(true));
        assert_eq!(apply(grant, 0xee, manual), Ok(false));
        for bad in [
            (player, 1, 37, vehicle_pose.point, 0.),
            (vehicle, 3, 37, vehicle_pose.point, 0.),
            (vehicle, 1, 37, pose.point, 0.),
        ] {
            assert!(apply(grant, 0xb5, bad).is_err());
        }
        assert!(
            grant
                .validate_manual(0xb5, manual, Some(pose), AttendedTransfer::FarPending)
                .is_err()
        );
        assert!(
            grant
                .validate_manual(
                    0xb5,
                    manual,
                    Some(WorldPosition {
                        map: pose.map + 1,
                        ..pose
                    }),
                    AttendedTransfer::None
                )
                .is_err()
        );
        assert!(
            apply(
                GameplayMovementContext {
                    position: None,
                    ..grant
                },
                0xb5,
                manual
            )
            .is_err()
        );
        let revoked = gameplay_movement_context(None, None, 0, Some(player), Some(pose), 0);
        assert!(apply(revoked, 0xb5, manual).is_err());
        assert_eq!(
            apply(revoked, 0xb5, (player, 1, 40, pose.point, 0.)),
            Ok(true)
        );
    }
    #[test]
    fn controlled_mover_state_never_falls_back_to_player_pose() {
        let player_position = WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 0.5,
        };
        let context = gameplay_movement_context(
            Some(EntityId(2)),
            None,
            0x20,
            Some(EntityId(1)),
            Some(player_position),
            0x10,
        );

        assert_eq!(context.mover, Some(EntityId(2)));
        assert_eq!(context.position, None);
        assert_eq!(context.flags, 0x20);
        for command in [
            GameplayCommand::StopMovement,
            GameplayCommand::FaceDirection { orientation: 0.0 },
            GameplayCommand::MoveTo(Vec3::new(4.0, 5.0, 6.0)),
        ] {
            assert!(
                encode_gameplay_command(
                    command,
                    context.mover,
                    context.position,
                    context.flags,
                    &mut MovementClock::default()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn player_state_is_used_without_a_controlled_mover() {
        let player_position = WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 0.5,
        };
        let context = gameplay_movement_context(
            None,
            None,
            0x20,
            Some(EntityId(1)),
            Some(player_position),
            0x10,
        );

        assert_eq!(context.mover, Some(EntityId(1)));
        assert_eq!(context.position, Some(player_position));
        assert_eq!(context.flags, 0x10);
    }

    #[test]
    fn written_movement_prediction_drives_start_heartbeat_and_stop_for_each_mover() {
        let player_id = EntityId(1);
        let vehicle_id = EntityId(2);
        for controlled_mover in [None, Some(vehicle_id)] {
            let mut player_position = Some(WorldPosition::default());
            let mut controlled_position = Some(WorldPosition::default());
            // Distinct capability flags ensure there is no cross-mover overwrite.
            let mut player_flags = 0x0000_0400;
            let mut controlled_flags = 0x0100_0000;
            let initial_flags = (player_flags, controlled_flags);
            let mut clock = MovementClock::default();
            for (command, expected, written) in [
                (
                    GameplayCommand::MoveTo(Vec3::new(0.7, 0.0, 0.0)),
                    0xB5,
                    false,
                ),
                (
                    GameplayCommand::MoveTo(Vec3::new(0.7, 0.0, 0.0)),
                    0xB5,
                    true,
                ),
                (
                    GameplayCommand::MoveTo(Vec3::new(1.4, 0.0, 0.0)),
                    0xEE,
                    true,
                ),
                (GameplayCommand::StopMovement, 0xB7, false),
                (
                    GameplayCommand::MoveTo(Vec3::new(2.1, 0.0, 0.0)),
                    0xEE,
                    true,
                ),
                (GameplayCommand::StopMovement, 0xB7, true),
                (
                    GameplayCommand::MoveTo(Vec3::new(2.8, 0.0, 0.0)),
                    0xB5,
                    true,
                ),
            ] {
                let context = gameplay_movement_context(
                    controlled_mover,
                    controlled_position,
                    controlled_flags,
                    Some(player_id),
                    player_position,
                    player_flags,
                );
                let (frame, movement) = encode_gameplay_command(
                    command,
                    context.mover,
                    context.position,
                    context.flags,
                    &mut clock,
                )
                .unwrap()
                .unwrap();
                assert_eq!(frame.opcode, expected);
                let before = (
                    player_position,
                    player_flags,
                    controlled_position,
                    controlled_flags,
                );
                let movement = movement.unwrap();
                let accepted = apply_written_movement_prediction(
                    written,
                    controlled_mover,
                    movement,
                    (&mut player_position, &mut player_flags),
                    (&mut controlled_position, &mut controlled_flags),
                );
                assert_eq!(accepted.is_some(), written);
                if !written {
                    assert_eq!(
                        before,
                        (
                            player_position,
                            player_flags,
                            controlled_position,
                            controlled_flags
                        )
                    );
                } else if controlled_mover.is_some() {
                    assert_eq!(controlled_position, Some(movement.0));
                    assert_eq!(controlled_flags, movement.2);
                    assert_eq!(player_flags, initial_flags.0);
                } else {
                    assert_eq!(player_position, Some(movement.0));
                    assert_eq!(player_flags, movement.2);
                    assert_eq!(controlled_flags, initial_flags.1);
                }
                assert_eq!(player_flags & !1, initial_flags.0);
                assert_eq!(controlled_flags & !1, initial_flags.1);
            }

            // Authoritative correction or manual stop replaces the selected
            // local pose/flags, just as the existing receive branches do.
            if controlled_mover.is_some() {
                controlled_flags = initial_flags.1;
            } else {
                player_flags = initial_flags.0;
            }
            let corrected = gameplay_movement_context(
                controlled_mover,
                controlled_position,
                controlled_flags,
                Some(player_id),
                player_position,
                player_flags,
            );
            let (frame, _) = encode_gameplay_command(
                GameplayCommand::MoveTo(Vec3::new(3.5, 0.0, 0.0)),
                corrected.mover,
                corrected.position,
                corrected.flags,
                &mut clock,
            )
            .unwrap()
            .unwrap();
            assert_eq!(frame.opcode, 0xB5);
        }
    }

    #[test]
    fn owned_stop_write_requires_exact_current_scope_and_preserves_residual_flags() {
        use crate::{
            configured_session::GameplayDispatch,
            ownership::{AccountOwnership, ControlMode},
        };
        let owner = AccountOwnership::new(ControlMode::Bot).snapshot();
        let mover = EntityId(3163);
        let action = wow_domain::ActionId(536);
        let pose = WorldPosition::default();
        let dispatch = GameplayDispatch::BotAction {
            writer: crate::configured_session::WriterSessionId(1),
            admission: None,
            command: GameplayCommand::StopMovement,
            action_id: Some(action),
            owned_stop_scope: Some(wow_domain::OwnedStopScope {
                player: mover,
                map: pose.map,
            }),
            generation: owner.generation,
            movement_epoch: owner.movement_epoch,
            sequence: 1,
            world_generation: 7,
        };
        assert!(dispatch.owned_stop_matches(Some(mover), None, Some(pose), 0));
        assert!(!dispatch.owned_stop_matches(Some(mover), Some(EntityId(9)), Some(pose), 0));
        assert!(!dispatch.owned_stop_matches(Some(EntityId(9)), None, Some(pose), 0));
        assert!(!dispatch.owned_stop_matches(
            Some(mover),
            None,
            Some(WorldPosition { map: 1, ..pose }),
            0
        ));
        assert!(!dispatch.owned_stop_matches(Some(mover), None, Some(pose), 0x0200));
        assert!(!dispatch.owned_stop_matches(Some(mover), None, Some(pose), 0x1000));
        assert!(
            matches!(written_player_stop(&dispatch, owner, 7, None, Some(mover), pose, 2, 8),
            Some(ProtocolObservation::StopWritten { action: id, mover: target, flags: 2, client_time: 8, .. })
                if id == action && target == mover)
        );
        assert!(written_player_stop(&dispatch, owner, 8, None, Some(mover), pose, 0, 8).is_none());
        assert!(
            written_player_stop(
                &dispatch,
                owner,
                7,
                Some(EntityId(9)),
                Some(mover),
                pose,
                0,
                8
            )
            .is_none()
        );
        assert!(
            written_player_stop(
                &GameplayDispatch::Unfenced(GameplayCommand::StopMovement),
                owner,
                7,
                None,
                Some(mover),
                pose,
                0,
                8
            )
            .is_none()
        );
    }

    #[test]
    fn written_facing_receipt_requires_a_current_worker_action_and_player_mover() {
        use crate::{
            configured_session::GameplayDispatch,
            ownership::{AccountOwnership, ControlMode},
        };
        use wow_domain::ActionId;
        let mut ownership = AccountOwnership::new(ControlMode::Bot);
        let current = ownership.snapshot();
        let action = ActionId(536);
        let mover = EntityId(3163);
        let position = WorldPosition {
            map: 0,
            point: Vec3::new(1., 2., 3.),
            orientation: 2.417,
        };
        let dispatch = GameplayDispatch::BotAction {
            writer: crate::configured_session::WriterSessionId(1),
            admission: None,
            command: GameplayCommand::FaceDirection {
                orientation: position.orientation,
            },
            action_id: Some(action),
            owned_stop_scope: None,
            generation: current.generation,
            movement_epoch: current.movement_epoch,
            sequence: 1,
            world_generation: 7,
        };
        assert!(
            matches!(written_player_facing(&dispatch, current, 7, None, Some(mover), position),
            Some(ProtocolObservation::FacingWritten { action: id, mover: id_mover, position: pose })
                if id == action && id_mover == mover && pose == position)
        );
        assert!(
            written_player_facing(&dispatch, current, 8, None, Some(mover), position).is_none()
        );
        assert!(
            written_player_facing(&dispatch, current, 7, Some(mover), Some(mover), position)
                .is_none()
        );
        assert!(written_player_facing(&dispatch, current, 7, None, None, position).is_none());
        let unfenced = GameplayDispatch::Unfenced(GameplayCommand::FaceDirection {
            orientation: position.orientation,
        });
        assert!(
            written_player_facing(&unfenced, current, 7, None, Some(mover), position).is_none()
        );
        ownership.player_attached_manual_off();
        assert!(
            written_player_facing(
                &dispatch,
                ownership.snapshot(),
                7,
                None,
                Some(mover),
                position
            )
            .is_none()
        );
    }

    #[test]
    fn facing_request_does_not_publish_a_predicted_position() {
        assert!(!should_publish_movement_prediction(
            &GameplayCommand::FaceDirection { orientation: 1.0 }
        ));
        assert!(should_publish_movement_prediction(
            &GameplayCommand::MoveTo(Vec3::new(1.0, 2.0, 3.0))
        ));
    }
}

fn make_headless_ping(sequence: u32, latency_ms: u32) -> ClientFrame {
    let mut body = Vec::with_capacity(8);
    body.extend_from_slice(&sequence.to_le_bytes());
    body.extend_from_slice(&latency_ms.to_le_bytes());
    ClientFrame {
        opcode: 0x01DC,
        body,
    }
}

fn parse_headless_pong(body: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(body.get(..4)?.try_into().ok()?))
}

async fn forward_protocol_observations(
    account: &AccountRuntime,
    object_observer: &mut ObjectObservationRuntime,
    cast_wire: (&mut PlayerCastWireState, u64),
    (player, attended_world): (Option<EntityId>, Option<u64>),
    account_name: &str,
    opcode: u32,
    body: &[u8],
) {
    if opcode == u32::from(SMSG_FORCE_RUN_SPEED_CHANGE_OPCODE)
        && let Some((mover, _, yards_per_second)) = parse_force_run_speed_change(body)
        && Some(mover) == player
    {
        tracing::info!(
            account = account_name,
            yards_per_second,
            "authoritative player run speed observed"
        );
        let _ = account
            .session_tx
            .send(SessionMessage::Observation(
                ProtocolObservation::RunSpeedChanged { yards_per_second },
            ))
            .await;
    }
    if let Some(observation) = protocol_observations::taxi_observations(opcode, body) {
        let _ = account
            .session_tx
            .send(SessionMessage::Observation(observation))
            .await;
    }
    for observation in quest_observations(opcode, body) {
        tracing::debug!(
            account = account_name,
            ?observation,
            "authoritative quest observation"
        );
        let _ = account
            .session_tx
            .send(SessionMessage::Observation(observation))
            .await;
    }
    if opcode == 0x01DE
        && body.len() == 12
        && wow_domain::binary::u64_le_at(body, 4).map(EntityId) == player
        && player.is_some()
        && let Some(spell) = wow_domain::binary::u32_le_at(body, 0).filter(|spell| *spell != 0)
    {
        let _ = account
            .session_tx
            .send(SessionMessage::Observation(
                ProtocolObservation::SpellCooldown {
                    spell,
                    ready_at_ms: 0,
                },
            ))
            .await;
    }
    // Like CLEAR_COOLDOWN above, a creature cooldown addressed to the owner
    // must never start or replace the player's spell or global cooldown.
    let mut observations = if opcode == 0x0134 {
        parse_spell_cooldowns(body, player)
    } else {
        maintenance_observations(opcode, body)
    };
    cast_wire
        .0
        .observe(cast_wire.1, player, opcode, body, &mut observations);
    for observation in observations {
        if let Some(world) = attended_world
            && let Some(caster) = player
            && let Some(activity) = attended_cast_activity(
                opcode,
                &observation,
                caster,
                wow_domain::time::Millis::wall_clock_now().0,
                std::time::Instant::now(),
            )
        {
            let owner = account.ownership_state.borrow().generation;
            let _ = account
                .session_tx
                .send(SessionMessage::ChannelActivity {
                    caster,
                    world,
                    owner,
                    activity,
                })
                .await;
        }
        object_observer.apply_server_observation(&observation).await;
        tracing::debug!(
            account = account_name,
            ?observation,
            "authoritative maintenance observation"
        );
        let _ = account
            .session_tx
            .send(SessionMessage::Observation(observation))
            .await;
    }
    if let Some(observation) = controlled_abilities_observation(opcode, body) {
        tracing::info!(
            account = account_name,
            ?observation,
            "authoritative controlled-unit abilities observed"
        );
        let _ = account
            .session_tx
            .send(SessionMessage::Observation(observation))
            .await;
    }
}

fn proxy_chat(body: &[u8]) -> Option<(crate::commands::chat::ChatFamily, &str)> {
    use crate::commands::chat::ChatFamily;
    let chat_type = u32::from_le_bytes(body.get(0..4)?.try_into().ok()?);
    let mut offset = 8;
    let family = match chat_type {
        1 => ChatFamily::Say,
        2 | 51 => ChatFamily::Party,
        3 | 39 => ChatFamily::Raid,
        4 | 5 => ChatFamily::Guild,
        6 => ChatFamily::Yell,
        7 => ChatFamily::Whisper,
        10 => ChatFamily::Emote,
        40 => ChatFamily::RaidWarning,
        44 | 45 => ChatFamily::Battleground,
        17 | 23 | 24 => ChatFamily::Say,
        _ => ChatFamily::Other,
    };
    let text = match chat_type {
        1 | 2 | 3 | 4 | 5 | 6 | 10 | 23 | 24 | 39 | 40 | 44 | 45 | 51 => {
            protocol_observations::read_cstring(body, &mut offset)?
        }
        7 | 17 => {
            protocol_observations::read_cstring(body, &mut offset)?;
            protocol_observations::read_cstring(body, &mut offset)?
        }
        _ => return None,
    };
    Some((family, text))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientIdleRequest {
    Afk,
    Sit,
}

fn is_afk_chat_request(frame: &ClientFrame) -> bool {
    if frame.opcode != 0x0095
        || frame.body.len() < 9
        || frame.body.get(..4) != Some(23_u32.to_le_bytes().as_slice())
    {
        return false;
    }
    // CMSG_MESSAGECHAT AFK: subtype, language, exactly one C-string.
    // Preserve malformed/unknown packets for normal protocol handling.
    let mut offset = 8;
    protocol_observations::read_cstring(&frame.body, &mut offset).is_some()
        && offset == frame.body.len()
}

fn client_idle_request(frame: &ClientFrame) -> Option<ClientIdleRequest> {
    if is_afk_chat_request(frame) {
        Some(ClientIdleRequest::Afk)
    } else if frame.opcode == wow_domain::CMSG_STANDSTATECHANGE_OPCODE
        && frame.body.as_slice() == 1_u32.to_le_bytes()
    {
        Some(ClientIdleRequest::Sit)
    } else {
        None
    }
}

fn suppress_attended_client_idle_request(
    observed: crate::ownership::OwnershipSnapshot,
    current: crate::ownership::OwnershipSnapshot,
    writer_current: bool,
    player_ready: bool,
    assistance_armed: bool,
) -> bool {
    use crate::ownership::{AttendedControlState, ClientKind, ControlMode};
    observed == current
        && writer_current
        && player_ready
        && assistance_armed
        && current.player_present()
        && current.mode == ControlMode::Bot
        && current.attended_control == AttendedControlState::PlayerAttachedBotOn
        && current.permits(ClientKind::Bot)
}

async fn execute_terminal_bot_command(
    account: &AccountRuntime,
    text: &str,
) -> Result<Vec<String>, String> {
    let mission_id = MissionId(account.mission_counter.fetch_add(1, Ordering::Relaxed));
    match crate::commands::parse_local(
        text,
        crate::commands::chat::ChatFamily::Say,
        true,
        mission_id,
    )
    .map_err(|error| format!("invalid bot command: {error}"))?
    {
        Some(crate::commands::LocalCommand::Bot(command)) => {
            execute_bot_command(account, command).await
        }
        #[cfg(debug_assertions)]
        Some(crate::commands::LocalCommand::DebugSay(text)) => {
            execute_debug_chat(account, DebugChatKind::Say, &text).await
        }
        #[cfg(debug_assertions)]
        Some(crate::commands::LocalCommand::DebugGm(command)) => {
            execute_debug_chat(account, DebugChatKind::Gm, &command).await
        }
        _ => Err("unknown .bot command".into()),
    }
}

#[cfg(debug_assertions)]
async fn recv_debug_say(rx: &mut broadcast::Receiver<DebugSayRequest>) -> DebugSayRequest {
    loop {
        if let Ok(request) = rx.recv().await {
            return request;
        }
    }
}

#[cfg(not(debug_assertions))]
async fn recv_debug_say(_: &mut ()) {
    std::future::pending().await
}

#[cfg(debug_assertions)]
impl DebugSayRequest {
    fn new(kind: DebugChatKind, text: String) -> (Self, oneshot::Receiver<Result<String, String>>) {
        let (sender, receiver) = oneshot::channel();
        let reply = Arc::new(Mutex::new(Some(sender)));
        (Self { kind, text, reply }, receiver)
    }
}

#[cfg(debug_assertions)]
async fn execute_debug_chat(
    account: &AccountRuntime,
    kind: DebugChatKind,
    text: &str,
) -> Result<Vec<String>, String> {
    if !account.config.debug_enabled {
        return Err("debug_actions_disabled".into());
    }
    let valid = match kind {
        DebugChatKind::Say => crate::commands::debug_chat::valid_text(text),
        DebugChatKind::Gm => crate::commands::debug_chat::valid_gm_command(text),
    };
    if !valid {
        return Err(match kind {
            DebugChatKind::Say => "invalid_debug_chat_text",
            DebugChatKind::Gm => "invalid_debug_gm_command",
        }
        .into());
    }
    if account.debug_say_tx.receiver_count() == 0 {
        return Err("no active world session".into());
    }
    let (request, reply_rx) = DebugSayRequest::new(kind, text.to_owned());
    account
        .debug_say_tx
        .send(request)
        .map_err(|_| "no active world session".to_owned())?;
    let outcome = reply_rx
        .await
        .map_err(|_| "debug chat result was lost".to_owned())??;
    Ok(vec![outcome])
}

#[cfg(debug_assertions)]
async fn handle_debug_say_request<W: tokio::io::AsyncWrite + Unpin>(
    shared: &SharedRuntime,
    account_name: &str,
    in_world: bool,
    race: Option<u8>,
    request: DebugSayRequest,
    writer: &mut W,
    encoder: &mut wow_srp::wrath_header::ClientEncrypterHalf,
) -> Result<()> {
    let Some(reply) = request.reply.lock().ok().and_then(|mut slot| slot.take()) else {
        return Ok(());
    };
    if !in_world {
        let _ = reply.send(Err("character is not in world".into()));
        return Ok(());
    }
    let Some(race) = race else {
        let _ = reply.send(Err("character race unknown for chat language".into()));
        return Ok(());
    };
    let frame = match request.kind {
        DebugChatKind::Say => headless_social::encode_debug_say(&request.text, race),
        DebugChatKind::Gm => headless_social::encode_debug_gm(&request.text, race),
    };
    let Some(frame) = frame else {
        let _ = reply.send(Err(match request.kind {
            DebugChatKind::Say => "invalid_debug_chat_text",
            DebugChatKind::Gm => "invalid_debug_gm_command",
        }
        .into()));
        return Ok(());
    };
    shared
        .action_logs
        .packet(account_name, "debug", "C2S", frame.opcode, &frame.body)
        .await;
    write_client_frame(writer, encoder, &frame).await?;
    let label = match request.kind {
        DebugChatKind::Say => "say",
        DebugChatKind::Gm => "gm",
    };
    tracing::info!(
        account = %account_name,
        kind = label,
        bytes = request.text.len(),
        "debug chat frame transmitted"
    );
    let _ = reply.send(Ok(format!(
        "sent debug {label} ({} bytes)",
        request.text.len()
    )));
    Ok(())
}

async fn execute_bot_command(
    account: &AccountRuntime,
    command: crate::commands::bot::BotCommand,
) -> Result<Vec<String>, String> {
    use crate::commands::bot::BotCommand;

    if account.config.worker.is_none()
        && matches!(&command, BotCommand::On | BotCommand::Mission(_))
    {
        return Err("this account has no enabled bot worker".into());
    }

    match command {
        BotCommand::On => {
            let _ = account.visual_fence.send(());
            let (committed, receiver) = oneshot::channel();
            account
                .session_tx
                .send(SessionMessage::BotOn {
                    committed: Some(committed),
                })
                .await
                .map_err(|error| format!("could not enable bot control: {error}"))?;
            if !receiver
                .await
                .map_err(|error| format!("bot control result was lost: {error}"))?
            {
                return Err("bot control did not start; check the upstream connection".into());
            }
            tracing::info!(account=%account.config.account_name, command=".bot on", "bot automation enabled");
            Ok(vec!["automation enabled".into()])
        }
        BotCommand::Off => {
            let _ = account.visual_fence.send(());
            let (committed, receiver) = oneshot::channel();
            account
                .session_tx
                .send(SessionMessage::BotOff {
                    committed: Some(committed),
                })
                .await
                .map_err(|error| format!("could not disable bot control: {error}"))?;
            let outcome = receiver
                .await
                .map_err(|error| format!("bot control result was lost: {error}"))?;
            if !outcome.manual_committed {
                return Err("bot control did not stop".into());
            }
            tracing::info!(account=%account.config.account_name, command=".bot off", "bot automation disabled");
            Ok(vec![if outcome.stop_queued {
                "automation disabled; movement stop queued (not confirmed)".into()
            } else {
                "automation disabled; movement stop not queued".into()
            }])
        }
        BotCommand::Mission(mission) => {
            let _ = account.visual_fence.send(());
            let description = format!("{:?}", mission.intent);
            account
                .supervisor_tx
                .send(SupervisorCommand::ReplaceMission {
                    lane: account.config.lane,
                    mission,
                })
                .await
                .map_err(|error| format!("failed to route bot mission: {error}"))?;
            let (committed, receiver) = oneshot::channel();
            account
                .session_tx
                .send(SessionMessage::BotOn {
                    committed: Some(committed),
                })
                .await
                .map_err(|error| {
                    format!("mission was installed, but bot control could not start: {error}")
                })?;
            if !receiver.await.map_err(|error| {
                format!("mission was installed, but bot control result was lost: {error}")
            })? {
                return Err("mission was installed, but bot control did not start; check the upstream connection".into());
            }
            tracing::info!(account=%account.config.account_name, mission=%description, "mission installed and bot automation enabled");
            Ok(vec![format!(
                "mission set: {description}; automation enabled"
            )])
        }
        BotCommand::Clear(mission) => {
            let _ = account.visual_fence.send(());
            account
                .supervisor_tx
                .send(SupervisorCommand::ReplaceMission {
                    lane: account.config.lane,
                    mission,
                })
                .await
                .map_err(|error| format!("failed to clear bot mission: {error}"))?;
            let (committed, receiver) = oneshot::channel();
            account
                .session_tx
                .send(SessionMessage::BotOff {
                    committed: Some(committed),
                })
                .await
                .map_err(|error| {
                    format!("mission was cleared, but bot control could not stop: {error}")
                })?;
            let outcome = receiver.await.map_err(|error| {
                format!("mission was cleared, but bot control result was lost: {error}")
            })?;
            if !outcome.manual_committed {
                return Err("mission was cleared, but bot control did not stop".into());
            }
            tracing::info!(account=%account.config.account_name, command=".bot clear", "bot mission cleared and automation disabled");
            Ok(vec![if outcome.stop_queued {
                "mission cleared; automation disabled; movement stop queued (not confirmed)".into()
            } else {
                "mission cleared; automation disabled; movement stop not queued".into()
            }])
        }
        BotCommand::Forget => {
            validate_forget_authorization(
                account.config.worker.is_some(),
                account.config.debug_enabled,
            )?;
            let (committed, receiver) = oneshot::channel();
            use wow_control_proto::MemoryForgetOutcome;
            let outcome = async {
                if account
                    .session_tx
                    .send(SessionMessage::ForgetReconnectMemory { committed })
                    .await
                    .is_err()
                {
                    return MemoryForgetOutcome::NotConfirmed;
                }
                receiver.await.unwrap_or(MemoryForgetOutcome::NotConfirmed)
            }
            .await;
            // Preserve the existing explicit protected legacy clear, separate
            // from the new current-character durable generation transaction.
            let legacy = wow_infra::memory::mysql::clear_bot_memory(
                &account.config.memory_database_url_env,
                &account.config.bot_id,
            )
            .await;
            let message = match outcome {
                MemoryForgetOutcome::DurableCleared => {
                    "local and current-character durable memory cleared"
                }
                MemoryForgetOutcome::LocalOnlyUnavailable => {
                    "local memory cleared; durable backend unavailable"
                }
                MemoryForgetOutcome::LocalOnlyNoCharacter => {
                    "local memory cleared; no confirmed current character for durable clear"
                }
                MemoryForgetOutcome::LocalOnlyFailed => {
                    "local memory cleared; durable clear not confirmed"
                }
                MemoryForgetOutcome::NotConfirmed => "local and durable clear not confirmed",
            };
            match (outcome, legacy) {
                (MemoryForgetOutcome::DurableCleared, Ok(())) => {
                    Ok(vec![format!("{message}; legacy bot memory cleared")])
                }
                (_, Ok(())) => Err(format!("{message}; legacy bot memory cleared")),
                (_, Err(error)) => Err(format!("{message}; legacy memory clear failed: {error}")),
            }
        }
        BotCommand::Status => {
            let owner = *account.ownership_state.borrow();
            let character = account
                .config
                .character
                .as_deref()
                .filter(|name| !name.is_empty())
                .unwrap_or(&account.config.account_name);
            let status = format!(
                "{character}: mode={:?}, requested={:?}, phase={:?}, attendance={:?}, bot_allowed={}",
                owner.mode,
                owner.requested,
                owner.phase,
                owner.attendance,
                owner.bot_allowed(),
            );
            tracing::info!(account=%account.config.account_name, %status, "bot status requested");
            Ok(vec![status])
        }
        BotCommand::Help => Ok(crate::commands::bot::HELP_LINES
            .iter()
            .map(|line| (*line).to_owned())
            .collect()),
    }
}

fn validate_forget_authorization(worker_enabled: bool, debug_enabled: bool) -> Result<(), String> {
    if !worker_enabled {
        return Err("this account has no enabled bot worker".into());
    }
    if !debug_enabled {
        return Err(".bot forget requires debug mode in the protected runtime config".into());
    }
    Ok(())
}

async fn handle_log_command(
    logs: &ActionLogManager,
    account: &str,
    command: crate::commands::log::LogCommand,
) -> Result<String, String> {
    use crate::commands::log::LogCommand;
    match command {
        LogCommand::Start(label) => match logs.start(account, label.as_deref()).await {
            Ok(path) => {
                tracing::info!(account=%account, path=%path.display(), "action logging started");
                Ok(format!(
                    "[wow-bot] action and movement-position logging started: {}",
                    path.display()
                ))
            }
            Err(error) => {
                tracing::error!(account=%account, %error, "failed to start action logging");
                Err(format!("[wow-bot] failed to start action logging: {error}"))
            }
        },
        LogCommand::Stop => match logs.stop(account).await {
            Ok(Some((path, failure))) => {
                tracing::info!(account=%account, path=%path.display(), "action logging stopped");
                match failure {
                    Some(error) => Err(format!(
                        "[wow-bot] action logging stopped INCOMPLETE: {} ({error})",
                        path.display()
                    )),
                    None => Ok(format!(
                        "[wow-bot] action logging stopped: {}",
                        path.display()
                    )),
                }
            }
            Ok(None) => {
                tracing::info!(account=%account, "action logging is not active");
                Ok("[wow-bot] action logging is not active".to_string())
            }
            Err(error) => {
                tracing::error!(account=%account, %error, "failed to stop action logging");
                Err(format!("[wow-bot] failed to stop action logging: {error}"))
            }
        },
        LogCommand::Status => match logs.status(account).await {
            Some((path, Some(error))) => {
                tracing::warn!(account=%account, path=%path.display(), %error, "action logging is incomplete");
                Err(format!(
                    "[wow-bot] action logging is INCOMPLETE: {} ({error})",
                    path.display()
                ))
            }
            Some((path, None)) => {
                tracing::info!(account=%account, path=%path.display(), "action logging is active");
                Ok(format!(
                    "[wow-bot] action logging is active: {}",
                    path.display()
                ))
            }
            None => {
                tracing::info!(account=%account, "action logging is inactive");
                Ok("[wow-bot] action logging is inactive".to_string())
            }
        },
        LogCommand::Mark(label) => match logs.mark(account, label.as_deref()).await {
            Ok(true) => {
                tracing::info!(account=%account, ?label, "action log marker written");
                Ok("[wow-bot] action log marker written".to_string())
            }
            Ok(false) => {
                tracing::info!(account=%account, "action logging is not active; marker ignored");
                Err("[wow-bot] action logging is not active; marker ignored".to_string())
            }
            Err(error) => {
                tracing::error!(account=%account, %error, "failed to write action log marker");
                Err(format!(
                    "[wow-bot] failed to write action log marker: {error}"
                ))
            }
        },
        LogCommand::Help => Ok(crate::commands::bot::HELP_LINES
            .iter()
            .find(|line| line.starts_with(".log"))
            .copied()
            .unwrap_or(
                ".log start [label] | .log mark [label] | .log status | .log stop | .log help",
            )
            .to_owned()),
    }
}

fn port_of(bind: &str) -> Result<u16> {
    Ok(bind.parse::<SocketAddr>()?.port())
}
fn advertised(host: &str, port: u16) -> String {
    wow_domain::endpoint::Endpoint {
        host: host.to_owned(),
        port,
    }
    .authority()
}

#[cfg(test)]
mod runtime_chat_tests {
    use super::*;
    use crate::commands::{self, LocalCommand};

    #[test]
    fn advertised_formats_ipv4_hostname_and_ipv6_authorities() {
        assert_eq!(advertised("192.0.2.1", 3724), "192.0.2.1:3724");
        assert_eq!(
            advertised("world.example.test", 3724),
            "world.example.test:3724"
        );
        assert_eq!(advertised("2001:db8::1", 3724), "[2001:db8::1]:3724");
    }

    #[test]
    fn local_clients_get_local_realm_host_and_remote_clients_get_public_host() {
        let lan_client = IpAddr::from([10, 0, 0, 222]);
        let remote_client = IpAddr::from([68, 44, 101, 193]);

        assert_eq!(
            realm_advertise_host(lan_client, "10.0.0.133", "game.example.test"),
            "10.0.0.133"
        );
        assert_eq!(
            realm_advertise_host(remote_client, "10.0.0.133", "game.example.test"),
            "game.example.test"
        );
        assert_eq!(
            advertised(
                realm_advertise_host(lan_client, "10.0.0.133", "game.example.test"),
                3725
            ),
            "10.0.0.133:3725"
        );
        assert_eq!(
            advertised(
                realm_advertise_host(remote_client, "10.0.0.133", "game.example.test"),
                3725
            ),
            "game.example.test:3725"
        );
    }

    fn chat_body(chat_type: u32, target: Option<&str>, message: &str) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&chat_type.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        if let Some(target) = target {
            body.extend_from_slice(target.as_bytes());
            body.push(0);
        }
        body.extend_from_slice(message.as_bytes());
        body.push(0);
        body
    }

    #[test]
    fn bot_on_and_off_are_extracted_from_say_chat() {
        for text in [".bot on", ".bot off"] {
            let body = chat_body(1, None, text);
            let (family, extracted) = proxy_chat(&body).expect("chat should parse");
            assert_eq!(extracted, text);
            let parsed = commands::parse_local(extracted, family, true, MissionId(1)).unwrap();
            assert!(matches!(parsed, Some(LocalCommand::Bot(_))));
        }
    }

    #[test]
    fn local_commands_are_extracted_from_whisper_and_channel() {
        for (chat_type, target) in [(7, "Target"), (17, "General")] {
            let body = chat_body(chat_type, Some(target), ".log status");
            let (family, extracted) = proxy_chat(&body).expect("chat should parse");
            assert_eq!(extracted, ".log status");
            assert!(matches!(
                commands::parse_local(extracted, family, true, MissionId(1)).unwrap(),
                Some(LocalCommand::Log(_))
            ));
        }
    }

    #[test]
    fn matching_bot_facing_echo_does_not_need_human_takeover() {
        let visual = WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 1.25,
        };
        assert!(movement_matches_bot_visual(
            visual,
            EntityId(7),
            0x0DA,
            ClientMotion {
                mover: EntityId(7),
                point: visual.point,
                orientation: 1.25,
                opcode: 0x0DA
            },
            Duration::ZERO
        ));
        assert!(!movement_matches_bot_visual(
            visual,
            EntityId(7),
            0x0DA,
            ClientMotion {
                mover: EntityId(8),
                point: Vec3::new(4.0, 2.0, 3.0),
                orientation: 1.25,
                opcode: 0x0DA
            },
            Duration::ZERO
        ));
    }

    #[test]
    fn identical_visual_cannot_claim_player_input_at_the_echo_deadline() {
        let visual = WorldPosition {
            map: 1,
            point: Vec3::new(1., 2., 3.),
            orientation: 0.,
        };
        for (age, matches) in [
            (BOT_VISUAL_ECHO_WINDOW - Duration::from_millis(1), true),
            (BOT_VISUAL_ECHO_WINDOW, false),
        ] {
            assert_eq!(
                movement_matches_bot_visual(
                    visual,
                    EntityId(7),
                    0x0DA,
                    ClientMotion {
                        mover: EntityId(7),
                        point: visual.point,
                        orientation: 0.,
                        opcode: 0x0DA,
                    },
                    age
                ),
                matches
            );
        }
    }

    #[test]
    fn mirrored_movement_echo_with_client_adjusted_opcode_does_not_take_over() {
        let visual = WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 1.25,
        };
        assert!(movement_matches_bot_visual(
            visual,
            EntityId(7),
            0x0B5,
            ClientMotion {
                mover: EntityId(7),
                point: Vec3::new(8.5, 2.0, 3.0),
                orientation: 1.55,
                opcode: 0x0BC
            },
            Duration::from_secs(1)
        ));
        assert!(!movement_matches_bot_visual(
            visual,
            EntityId(7),
            0x0B5,
            ClientMotion {
                mover: EntityId(7),
                point: Vec3::new(10.1, 2.0, 3.0),
                orientation: 1.25,
                opcode: 0x0BC
            },
            Duration::from_millis(1250)
        ));
    }

    #[test]
    fn takeover_validation_requires_matching_guid_and_opcode_flags() {
        assert!(validate_player_takeover(0x0B5, EntityId(7), 0x01, Some(EntityId(7))).is_ok());
        assert!(validate_player_takeover(0x0B5, EntityId(8), 0x01, Some(EntityId(7))).is_err());
        assert!(validate_player_takeover(0x0B5, EntityId(7), 0x02, Some(EntityId(7))).is_err());
        assert!(validate_player_takeover(0x0B5, EntityId(7), 0x03, Some(EntityId(7))).is_err());
        assert!(validate_player_takeover(0x0B7, EntityId(7), 0, Some(EntityId(7))).is_err());
    }

    #[test]
    fn movement_mirror_rejects_stale_session_generation_epoch_and_sequence() {
        let stamp = MovementStamp {
            source: MovementVisualSource::Bot,
            session_id: 3,
            sequence: 4,
            ownership_generation: 5,
            movement_epoch: 6,
            route_epoch: 8,
            world_generation: 7,
        };
        let mirror = MovementMirror {
            stamp,
            frame: crate::framing::ServerFrame {
                opcode: 1,
                body: Vec::new(),
            },
        };
        let is_current = |stamp, session, owner, epoch, route, world, last| {
            movement_visual_is_current(
                stamp,
                MovementStamp {
                    source: MovementVisualSource::Bot,
                    session_id: session,
                    sequence: last,
                    ownership_generation: owner,
                    movement_epoch: epoch,
                    route_epoch: route,
                    world_generation: world,
                },
            )
        };
        assert!(is_current(mirror.stamp, 3, 5, 6, 8, 7, 3));
        assert!(!is_current(mirror.stamp, 9, 5, 6, 8, 7, 3));
        assert!(!is_current(mirror.stamp, 3, 8, 6, 8, 7, 3));
        assert!(!is_current(mirror.stamp, 3, 5, 8, 8, 7, 3));
        assert!(!is_current(mirror.stamp, 3, 5, 6, 9, 7, 3));
        assert!(!is_current(mirror.stamp, 3, 5, 6, 8, 8, 3));
        assert!(!is_current(mirror.stamp, 3, 5, 6, 8, 7, 4));
        assert!(!movement_visual_is_current(
            mirror.stamp,
            MovementStamp {
                source: MovementVisualSource::Player,
                session_id: 3,
                sequence: 3,
                ownership_generation: 5,
                movement_epoch: 6,
                route_epoch: 8,
                world_generation: 7
            }
        ));
        assert!(movement_visual_is_current(
            MovementStamp {
                source: MovementVisualSource::Player,
                ..mirror.stamp
            },
            MovementStamp {
                source: MovementVisualSource::Player,
                session_id: 3,
                sequence: 3,
                ownership_generation: 5,
                movement_epoch: 6,
                route_epoch: 8,
                world_generation: 7
            }
        ));
        assert!(movement_visual_is_current(
            MovementStamp {
                source: MovementVisualSource::Server,
                ..mirror.stamp
            },
            MovementStamp {
                source: MovementVisualSource::Server,
                session_id: 3,
                sequence: 3,
                ownership_generation: 5,
                movement_epoch: 6,
                route_epoch: 8,
                world_generation: 7
            }
        ));
        assert!(movement_visual_is_current(
            MovementStamp {
                source: MovementVisualSource::ProxyHandoff,
                ..mirror.stamp
            },
            MovementStamp {
                source: MovementVisualSource::ProxyHandoff,
                session_id: 3,
                sequence: 3,
                ownership_generation: 5,
                movement_epoch: 6,
                route_epoch: 8,
                world_generation: 7
            }
        ));
    }

    #[test]
    fn npc_splines_do_not_interrupt_the_player_mirror() {
        let mut body = Vec::new();
        push_packed_guid(&mut body, EntityId(7));
        for opcode in [0x00DD, 0x02AE] {
            assert!(server_spline_for_mover(opcode, &body, Some(EntityId(7))));
            assert!(!server_spline_for_mover(opcode, &body, Some(EntityId(8))));
            assert!(!server_spline_for_mover(opcode, &[], Some(EntityId(7))));
            assert!(!server_spline_for_mover(opcode, &body, None));
        }
    }

    #[test]
    fn server_updates_survive_control_changes_only_in_the_current_world() {
        let stamp = MovementStamp {
            source: MovementVisualSource::Server,
            session_id: 3,
            sequence: 4,
            ownership_generation: 5,
            movement_epoch: 6,
            route_epoch: 8,
            world_generation: 7,
        };
        let accepts = |session, world, last| {
            movement_visual_is_current(
                stamp,
                MovementStamp {
                    source: MovementVisualSource::Server,
                    session_id: session,
                    sequence: last,
                    ownership_generation: 9,
                    movement_epoch: 10,
                    route_epoch: 11,
                    world_generation: world,
                },
            )
        };
        assert!(accepts(3, 7, 3));
        assert!(!accepts(4, 7, 3));
        assert!(!accepts(3, 8, 3));
        assert!(!accepts(3, 7, 4));
    }

    fn test_mirror() -> MovementMirror {
        let stamp = MovementStamp {
            source: MovementVisualSource::Bot,
            session_id: 3,
            sequence: 4,
            ownership_generation: 5,
            movement_epoch: 6,
            route_epoch: 8,
            world_generation: 7,
        };
        MovementMirror {
            stamp,
            frame: crate::framing::ServerFrame {
                opcode: 1,
                body: Vec::new(),
            },
        }
    }

    #[test]
    fn mirror_only_counts_unread_visuals_across_packet_sequence_gaps() {
        let (updates, mut receiver) = watch::channel(None);
        let mut visual = test_mirror();
        updates.send_replace(Some(visual.clone()));
        assert!(mirror_pending(&receiver));
        receiver.borrow_and_update();
        visual.stamp.sequence += 313;
        assert!(!mirror_pending(&receiver));
        updates.send_replace(Some(visual));
        assert!(mirror_pending(&receiver));
        let mut epoch = 8;
        invalidate_movement_mirror(&mut epoch, &updates);
        assert!(!mirror_pending(&receiver));
    }

    #[test]
    fn takeover_invalidation_removes_queued_movement_visual() {
        let mirror = test_mirror();
        let (updates, mut receiver) = watch::channel(Some(mirror.clone()));
        let mut route_epoch = 8;
        invalidate_movement_mirror(&mut route_epoch, &updates);
        assert!(receiver.borrow_and_update().is_none());
        assert!(!movement_visual_is_current(
            mirror.stamp,
            MovementStamp {
                source: MovementVisualSource::Bot,
                session_id: 3,
                sequence: 3,
                ownership_generation: 5,
                movement_epoch: 6,
                route_epoch,
                world_generation: 7
            }
        ));
    }

    #[test]
    fn movement_sequences_increase_for_each_source_and_server_visuals_are_classified() {
        let mut sequence = 0;
        assert_eq!(next_movement_sequence(&mut sequence), 1);
        assert_eq!(next_movement_sequence(&mut sequence), 2);
        assert_eq!(next_movement_sequence(&mut sequence), 3);
        assert!(is_server_movement_visual_opcode(0x00C7));
        assert!(is_server_movement_visual_opcode(0x00DD));
        assert!(is_server_movement_visual_opcode(0x02AE));
        assert!(!is_server_movement_visual_opcode(0x00A9));
        let position = WorldPosition {
            map: 0,
            point: Vec3::default(),
            orientation: 0.0,
        };
        assert!(is_movement_observation(
            &ProtocolObservation::PlayerPosition {
                position,
                moving: true,
                flags: 1,
                client_time: 2,
            }
        ));
        assert!(is_movement_observation(
            &ProtocolObservation::ControlledMover {
                mover: Some(EntityId(7)),
                position: Some(position),
                flags: 1,
            }
        ));
        assert!(!is_movement_observation(&ProtocolObservation::LeftWorld));
    }

    #[test]
    fn attended_world_port_ack_can_release_only_an_applied_far_transfer() {
        let valid = ClientFrame {
            opcode: 0x00DC,
            body: vec![],
        };
        for state in [
            AttendedTransfer::None,
            AttendedTransfer::Near,
            AttendedTransfer::FarPending,
        ] {
            assert!(!state.can_finish_far(&valid));
        }
        let awaiting = AttendedTransfer::FarAwaitingClientAck;
        assert!(awaiting.holds_bot_actions());
        assert!(!awaiting.can_finish_far(&ClientFrame {
            opcode: 0x00DC,
            body: vec![0]
        }));
        assert!(!awaiting.can_finish_far(&ClientFrame {
            opcode: 0x00C7,
            body: vec![]
        }));
        assert!(awaiting.can_finish_far(&valid));
    }

    #[test]
    fn near_teleport_ack_accepts_independent_client_flags_for_current_mover() {
        // Configured server sends order + server MovementInfo. The realm
        // receives ACK client flags/time independently, not a flags echo.
        let mover = EntityId(7);
        let point = Vec3::new(12.0, 25.0, 3.0);
        let movement = encode_simple_movement(mover, 0, 123, point, 0.5).unwrap();
        let mut request = Vec::new();
        push_packed_guid(&mut request, mover);
        let guid_len = request.len();
        request.extend_from_slice(&33_u32.to_le_bytes());
        request.extend_from_slice(&movement[guid_len..]);
        let NearTeleportRequest {
            mover: expected_mover,
            flags: server_flags,
            point: position,
            orientation,
            order,
        } = parse_server_near_teleport(&request).expect("complete server correction");
        assert_eq!(order, 33);
        assert_eq!(
            (expected_mover, server_flags, position, orientation),
            (mover, 0, point, 0.5)
        );
        let mut ack = Vec::new();
        push_packed_guid(&mut ack, mover);
        ack.extend_from_slice(&7_u32.to_le_bytes());
        ack.extend_from_slice(&999_u32.to_le_bytes());
        assert_eq!(
            validate_near_teleport_ack(&ack, Some(expected_mover), Some(mover), None),
            Ok((mover, 7, 999))
        );
        // The accepted ACK flags cannot replace the server movement flags or destination.
        assert_eq!((server_flags, position), (0, point));
    }

    #[test]
    fn near_teleport_ack_cannot_match_missing_wrong_or_malformed_lease() {
        let mover = EntityId(7);
        let mut ack = Vec::new();
        push_packed_guid(&mut ack, mover);
        ack.extend_from_slice(&0_u32.to_le_bytes());
        ack.extend_from_slice(&999_u32.to_le_bytes());
        let expected = Some(mover);
        assert!(validate_near_teleport_ack(&ack, None, Some(mover), None).is_err());
        assert!(validate_near_teleport_ack(&ack, Some(EntityId(8)), Some(mover), None).is_err());
        assert!(validate_near_teleport_ack(&ack, expected, Some(EntityId(8)), None).is_err());
        assert!(
            validate_near_teleport_ack(&ack[..ack.len() - 1], expected, Some(mover), None).is_err()
        );
        ack.push(0);
        assert!(validate_near_teleport_ack(&ack, expected, Some(mover), None).is_err());
        let zero = [0_u8; 9];
        assert!(validate_near_teleport_ack(&zero, expected, Some(mover), None).is_err());
    }

    #[test]
    fn near_teleport_ack_requires_a_matching_pending_correction() {
        let mut body = Vec::new();
        push_packed_guid(&mut body, EntityId(7));
        body.extend_from_slice(&0x20_u32.to_le_bytes());
        body.extend_from_slice(&99_u32.to_le_bytes());

        assert_eq!(
            validate_near_teleport_ack(&body, Some(EntityId(7)), Some(EntityId(7)), None,),
            Ok((EntityId(7), 0x20, 99)),
        );
        assert!(validate_near_teleport_ack(&body, None, Some(EntityId(7)), None).is_err());
        assert!(
            validate_near_teleport_ack(&body, Some(EntityId(8)), Some(EntityId(7)), None).is_err()
        );
        assert!(
            validate_near_teleport_ack(&body, Some(EntityId(7)), Some(EntityId(8)), None).is_err()
        );
        assert_eq!(
            validate_near_teleport_ack(
                &body,
                Some(EntityId(7)),
                Some(EntityId(8)),
                Some(EntityId(7))
            ),
            Ok((EntityId(7), 0x20, 99)),
        );
        assert!(
            validate_near_teleport_ack(
                &body[..body.len() - 1],
                Some(EntityId(7)),
                Some(EntityId(7)),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn headless_near_teleport_replay_can_finish_its_own_hold_after_skipped_ack() {
        let mover = EntityId(7);
        let request = NearTeleportRequest {
            mover,
            order: 33,
            flags: 0,
            point: Vec3::new(12., 25., 3.),
            orientation: 0.5,
        };
        let origin = WorldPosition {
            map: 1,
            point: Vec3::new(1., 2., 3.),
            orientation: 0.,
        };
        let now = tokio::time::Instant::now();
        assert!(headless_near_transfer_starts(
            Some(mover),
            mover,
            true,
            false
        ));
        assert!(!headless_near_transfer_starts(
            Some(mover),
            mover,
            true,
            true
        ));
        let mut pending = Some(PendingNearTeleport::new(request, Some(origin), 4, 9, now));
        // Skipped ACK retains the original near lease. A repeat of that exact
        // request under the current world may complete it without refencing.
        PendingNearTeleport::register(
            &mut pending,
            PendingNearTeleport::new(request, Some(origin), 4, 9, now + Duration::from_secs(1)),
        );
        assert!(headless_near_transfer_can_finish(pending, request, 4, 9));
        assert!(pending.unwrap().committed_pose(false, 999).is_none());
        assert!(pending.unwrap().committed_pose(true, 999).is_some());
        assert!(!headless_near_transfer_can_finish(pending, request, 4, 10));
        assert!(!headless_near_transfer_can_finish(pending, request, 5, 9));
        assert!(
            !headless_near_transfer_can_finish(None, request, 4, 9),
            "a far hold has no near lease and must not release on a near ACK"
        );
        PendingNearTeleport::register(
            &mut pending,
            PendingNearTeleport::new(
                NearTeleportRequest {
                    order: 34,
                    ..request
                },
                Some(origin),
                4,
                9,
                now,
            ),
        );
        assert!(!headless_near_transfer_can_finish(pending, request, 4, 9));
    }

    #[test]
    fn near_teleport_pending_is_fenced_single_use_and_late_valid_after_diagnostic() {
        let mover = EntityId(7);
        let request = NearTeleportRequest {
            mover,
            order: 33,
            flags: 0,
            point: Vec3::new(12., 25., 3.),
            orientation: 0.5,
        };
        let origin = WorldPosition {
            map: 1,
            point: Vec3::new(1., 2., 3.),
            orientation: 0.,
        };
        let now = tokio::time::Instant::now();
        let mut current = None;
        PendingNearTeleport::register(
            &mut current,
            PendingNearTeleport::new(request, Some(origin), 4, 9, now),
        );
        let original_deadline = current.unwrap().deadline;
        PendingNearTeleport::register(
            &mut current,
            PendingNearTeleport::new(request, Some(origin), 4, 9, now + Duration::from_secs(1)),
        );
        assert_eq!(current.unwrap().deadline, original_deadline);
        let ack = encode_near_teleport_ack(mover, 7, 999);
        assert_eq!(decode_near_teleport_ack(&ack.body), Some((mover, 7, 999)));
        assert!(
            current
                .unwrap()
                .validate(&ack.body, 5, 9, Some(mover), None)
                .is_err()
        );
        assert!(
            current
                .unwrap()
                .validate(&ack.body, 4, 10, Some(mover), None)
                .is_err()
        );
        assert!(
            current
                .unwrap()
                .validate(&ack.body, 4, 9, Some(EntityId(8)), None)
                .is_err()
        );
        let pending = current.as_mut().unwrap();
        assert!(pending.expire(original_deadline));
        assert!(!pending.expire(original_deadline + Duration::from_secs(1)));
        assert!(pending.wait_deadline().is_none());
        assert!(AttendedTransfer::Near.holds_bot_actions());
        assert_eq!(
            pending.validate(&ack.body, 4, 9, Some(mover), None),
            Ok((mover, 7, 999))
        );
        assert!(pending.committed_pose(false, 999).is_none());
        assert_eq!(
            pending.committed_pose(true, 999),
            Some((
                mover,
                WorldPosition {
                    map: 1,
                    point: request.point,
                    orientation: request.orientation
                },
                0,
                999
            ))
        );
        current = None; // consumed only after successful fenced write
        assert!(current.is_none());
        // Different unresolved requests in one world are ambiguous: never
        // guess which server correction the client acknowledged.
        PendingNearTeleport::register(
            &mut current,
            PendingNearTeleport::new(request, Some(origin), 4, 9, now),
        );
        PendingNearTeleport::register(
            &mut current,
            PendingNearTeleport::new(
                NearTeleportRequest {
                    order: 34,
                    ..request
                },
                Some(origin),
                4,
                9,
                now,
            ),
        );
        assert!(
            current
                .unwrap()
                .validate(&ack.body, 4, 9, Some(mover), None)
                .is_err()
        );
        assert!(current.unwrap().committed_pose(true, 999).is_none());
        PendingNearTeleport::register(
            &mut current,
            PendingNearTeleport::new(request, Some(origin), 4, 10, now),
        );
        assert!(
            current
                .unwrap()
                .validate(&ack.body, 4, 10, Some(mover), None)
                .is_ok()
        );
    }

    #[test]
    fn passive_movement_feedback_does_not_count_as_player_intent() {
        for opcode in [
            0x0B7, 0x0BA, 0x0BE, 0x0C1, 0x0C2, 0x0C3, 0x0C9, 0x0CB, 0x0EE, 0x35A,
        ] {
            assert!(is_player_movement_opcode(opcode));
            assert!(
                !is_explicit_player_movement_intent(opcode),
                "opcode {opcode:#x} must remain passive"
            );
        }
        // Server correction acknowledgements use a separate forwarding path.
        for opcode in [0x0C7, 0x0E3, 0x0E5, 0x0F0, 0x2CF, 0x517] {
            assert!(!is_player_movement_opcode(opcode));
            assert!(!is_explicit_player_movement_intent(opcode));
        }
    }

    #[test]
    fn explicit_start_turn_jump_and_facing_packets_take_player_control() {
        for opcode in [
            0x0B5, 0x0B6, 0x0B8, 0x0B9, 0x0BB, 0x0BC, 0x0BD, 0x0BF, 0x0C0, 0x0CA, 0x0DA, 0x0DB,
            0x359, 0x3A7,
        ] {
            assert!(is_player_movement_opcode(opcode));
            assert!(
                is_explicit_player_movement_intent(opcode),
                "opcode {opcode:#x} must count as explicit intent"
            );
        }
    }
}

#[cfg(test)]
mod player_world_handoff_tests {
    use super::*;

    #[test]
    fn missing_warden_image_is_a_non_retryable_configuration_error() {
        let error = anyhow::anyhow!("headless Warden exchange failed")
            .context("Warden checks require proxy.warden_client_image");
        assert!(is_missing_warden_client_image(&error));

        let transient = anyhow::anyhow!("connection reset");
        assert!(!is_missing_warden_client_image(&transient));
    }

    #[test]
    fn headless_waits_for_final_overlapping_player_connection() {
        let worlds = Arc::new(Mutex::new(PlayerWorlds::default()));
        let (enabled, receiver) = watch::channel(true);
        let first = PlayerWorldHandoff::begin(worlds.clone(), enabled.clone());
        let second = PlayerWorldHandoff::begin(worlds.clone(), enabled);
        assert_ne!(first.connection, second.connection);
        assert!(!*receiver.borrow());

        drop(first);
        assert!(!*receiver.borrow());

        drop(second);
        assert!(*receiver.borrow());
    }

    #[tokio::test]
    async fn owned_reader_delivers_ordered_messages_across_local_notifications() {
        async fn read_one(reader: &mut tokio::io::DuplexStream) -> std::io::Result<u8> {
            reader.read_u8().await
        }
        let (mut producer, mut consumer) = tokio::io::duplex(16);
        let (_reader, mut messages) = frame_reader!(read_one(&mut consumer));
        let (notify, notification) = oneshot::channel();
        notify.send(()).unwrap();
        tokio::select! {
            received = messages.recv() => panic!("unexpected message: {received:?}"),
            result = notification => result.unwrap(),
        }
        producer.write_all(&[1, 2]).await.unwrap();
        drop(producer);
        assert_eq!(messages.recv().await.unwrap().unwrap(), 1);
        assert_eq!(messages.recv().await.unwrap().unwrap(), 2);
        assert!(messages.recv().await.unwrap().is_err());
        assert!(messages.recv().await.is_none());
    }

    #[test]
    fn stationary_transfer_posture_flags_are_not_movement() {
        const ROOTED: u32 = 0x0000_0800;
        const MOVING_FORWARD: u32 = 0x0000_0001;
        assert!(!has_movement_flags(ROOTED));
        assert!(has_movement_flags(MOVING_FORWARD));
    }

    #[tokio::test]
    async fn headless_reentry_requires_changed_readiness_after_disconnect() {
        let (enabled_tx, mut enabled) = watch::channel(true);
        let (_worker, mut lifecycle) = watch::channel(
            crate::configured_session::WorkerLifecycle::Ready(WorkerGeneration(1)),
        );
        let work =
            wait_for_headless_reentry(&mut enabled, &mut lifecycle, Some(WorkerGeneration(1)));
        tokio::pin!(work);
        assert!(
            std::future::poll_fn(|cx| {
                use std::future::Future;
                std::task::Poll::Ready(work.as_mut().poll(cx).is_pending())
            })
            .await
        );
        enabled_tx.send_replace(false);
        assert!(
            std::future::poll_fn(|cx| {
                use std::future::Future;
                std::task::Poll::Ready(work.as_mut().poll(cx).is_pending())
            })
            .await
        );
        enabled_tx.send_replace(true);
        assert!(work.await);
    }

    #[test]
    fn reconnect_only_on_positive_transport_unavailability() {
        use std::io::{Error, ErrorKind as K};
        let check =
            |kind, entered| transient_headless_network_failure(&Error::from(kind).into(), entered);
        assert!(check(K::ConnectionRefused, false));
        assert!(check(K::NetworkUnreachable, true));
        for kind in [
            K::UnexpectedEof,
            K::ConnectionReset,
            K::BrokenPipe,
            K::PermissionDenied,
        ] {
            assert!(!check(kind, false));
            assert!(!check(kind, true));
        }
        assert!(!transient_headless_network_failure(
            &anyhow::anyhow!("realm rejected login"),
            false
        ));
    }

    #[tokio::test]
    async fn player_handoff_cancels_a_headless_startup_that_never_completes() {
        let (tx, mut enabled) = watch::channel(true);
        let (_worker, mut lifecycle) = watch::channel(
            crate::configured_session::WorkerLifecycle::Ready(WorkerGeneration(1)),
        );
        let (started, observed_start) = oneshot::channel();
        let task = tokio::spawn(async move {
            while_headless_enabled(
                &mut enabled,
                &mut lifecycle,
                Some(WorkerGeneration(1)),
                async {
                    let _ = started.send(());
                    std::future::pending::<()>().await
                },
            )
            .await
        });
        observed_start.await.unwrap();
        tx.send_replace(false);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn headless_startup_waits_for_exact_worker_ready() {
        let (_player_gate, mut enabled) = watch::channel(true);
        let (worker_ready, mut lifecycle) = watch::channel(
            crate::configured_session::WorkerLifecycle::Starting(WorkerGeneration(1)),
        );
        let (started, mut observed_start) = oneshot::channel();
        let task = tokio::spawn(async move {
            while_headless_enabled(
                &mut enabled,
                &mut lifecycle,
                Some(WorkerGeneration(1)),
                async {
                    let _ = started.send(());
                },
            )
            .await
        });
        assert!(!worker_ready.borrow().ready_for(Some(WorkerGeneration(1))));
        // The player gate is open, but startup must wait for worker Ready.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut observed_start)
                .await
                .is_err()
        );
        worker_ready.send_replace(crate::configured_session::WorkerLifecycle::Ready(
            WorkerGeneration(1),
        ));
        observed_start.await.unwrap();
        assert_eq!(task.await.unwrap(), Some(()));
    }

    #[tokio::test]
    async fn retired_worker_cancels_headless_operation_without_player_handoff() {
        let (_player_gate, mut enabled) = watch::channel(true);
        let (worker, mut lifecycle) = watch::channel(
            crate::configured_session::WorkerLifecycle::Ready(WorkerGeneration(1)),
        );
        let (started, observed_start) = oneshot::channel();
        let mut task = tokio::spawn(async move {
            while_headless_enabled(
                &mut enabled,
                &mut lifecycle,
                Some(WorkerGeneration(1)),
                async {
                    let _ = started.send(());
                    std::future::pending::<()>().await
                },
            )
            .await
        });
        observed_start.await.unwrap();
        worker.send_replace(crate::configured_session::WorkerLifecycle::Retired(
            WorkerGeneration(1),
        ));
        assert!(!worker.borrow().live_for(Some(WorkerGeneration(1))));
        match tokio::time::timeout(Duration::from_millis(100), &mut task).await {
            Ok(result) => assert_eq!(result.unwrap(), None),
            Err(_) => {
                task.abort();
                let _ = task.await;
                panic!(
                    "retired worker cannot leave a headless startup/backoff/active operation pending"
                );
            }
        }
    }

    #[tokio::test]
    async fn player_detach_cannot_restart_headless_for_retired_worker() {
        let worlds = Arc::new(Mutex::new(PlayerWorlds::default()));
        let (enabled, mut receiver) = watch::channel(true);
        let (worker, mut lifecycle) = watch::channel(
            crate::configured_session::WorkerLifecycle::Ready(WorkerGeneration(1)),
        );
        let handoff = PlayerWorldHandoff::begin(worlds, enabled);
        assert!(!*receiver.borrow());
        worker.send_replace(crate::configured_session::WorkerLifecycle::Retired(
            WorkerGeneration(1),
        ));
        drop(handoff);
        assert!(!worker.borrow().live_for(Some(WorkerGeneration(1))));
        // Player presence is no longer a blocker, but retired worker
        // availability is terminal; no new operation may start.
        let started = while_headless_enabled(
            &mut receiver,
            &mut lifecycle,
            Some(WorkerGeneration(1)),
            async {},
        )
        .await;
        assert_eq!(started, None);
    }

    #[tokio::test]
    async fn failed_registered_player_setup_queues_actor_detach_before_headless_restart() {
        let worlds = Arc::new(Mutex::new(PlayerWorlds::default()));
        let (enabled, mut receiver) = watch::channel(true);
        let (actor, mut messages) = mpsc::channel(1);
        // Exercise both registration cleanup and a busy actor mailbox.
        actor
            .send(SessionMessage::WorldTransferReady { world: 1 })
            .await
            .unwrap();
        let mut handoff = PlayerWorldHandoff::begin(worlds, enabled);
        let connection = handoff.connection;
        handoff.register_actor(actor);
        receiver.borrow_and_update();
        drop(handoff);
        assert!(!*receiver.borrow());
        assert!(matches!(
            messages.recv().await,
            Some(SessionMessage::WorldTransferReady { world: 1 })
        ));
        assert!(
            matches!(messages.recv().await, Some(SessionMessage::PlayerDetached { connection: detach }) if detach == connection)
        );
        receiver.changed().await.unwrap_or(());
        assert!(*receiver.borrow());
    }

    #[test]
    fn failed_player_setup_restores_headless_when_no_player_remains() {
        let worlds = Arc::new(Mutex::new(PlayerWorlds::default()));
        let (enabled, receiver) = watch::channel(true);
        {
            let _handoff = PlayerWorldHandoff::begin(worlds, enabled);
            assert!(!*receiver.borrow());
        }
        assert!(*receiver.borrow());
    }
}

#[cfg(test)]
mod quest_protocol_tests {
    use super::*;

    // Local parser fixtures only. Same public Unit CREATE/VALUES fields as
    // the pinned object adapter; no network, remote target or packet send.
    fn kill_cache_unit_create(guid: u8, health: u32) -> Vec<u8> {
        let mut create = 1_u32.to_le_bytes().to_vec();
        create.extend([2, 1, guid, 3]); // CREATE, packed guid, Unit
        create.extend(0_u16.to_le_bytes());
        create.push(2);
        create.extend((0x0d_u32 | (1 << 24)).to_le_bytes()); // guid, type, entry, Health
        create.extend(1_u32.to_le_bytes()); // MaxHealth index32
        for value in [u32::from(guid), 9, 113, health, 100] {
            create.extend(value.to_le_bytes());
        }
        create
    }

    fn kill_cache_values(guid: u8, field: u32, value: u32) -> Vec<u8> {
        let mut values = 1_u32.to_le_bytes().to_vec();
        values.extend([0, 1, guid, 2]);
        values.extend((if field < 32 { 1_u32 << field } else { 0 }).to_le_bytes());
        values.extend(
            (if field >= 32 {
                1_u32 << (field - 32)
            } else {
                0
            })
            .to_le_bytes(),
        );
        values.extend(value.to_le_bytes());
        values
    }

    // Reproduce the common server-frame boundary: independent typed packet
    // observations first, then the actual merged Tentacli object projection.
    async fn kill_cache_frame(
        observer: &mut ObjectObservationRuntime,
        state: &mut wow_state::AuthoritativeState,
        opcode: u16,
        body: &[u8],
    ) -> Vec<ProtocolObservation> {
        let mut observations = maintenance_observations(u32::from(opcode), body);
        for observation in &observations {
            observer.apply_server_observation(observation).await;
        }
        observations.extend(observer.observe(opcode, body).await.unwrap());
        for observation in &observations {
            wow_state::reduce(state, observation.clone());
        }
        observations
    }

    async fn kill_cache_credit(
        observer: &mut ObjectObservationRuntime,
        state: &mut wow_state::AuthoritativeState,
        victim: EntityId,
    ) {
        let mut body = 1_u64.to_le_bytes().to_vec();
        body.extend(victim.0.to_le_bytes());
        let events = kill_cache_frame(observer, state, 0x01f5, &body).await;
        assert!(events.iter().any(|event|matches!(event,ProtocolObservation::CreatureKilled {killer:EntityId(1),victim:id} if *id==victim)));
        assert!(
            state.entities.0[&victim].is_dead(),
            "actual parsed kill evidence marks known victim dead"
        );
    }

    #[tokio::test]
    async fn kill_cache_projection_nonhealth_delta_cannot_revive_credited_unit() {
        let mut observer = ObjectObservationRuntime::new().unwrap();
        observer
            .set_world(WorldPosition::default(), Some(EntityId(1)))
            .unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        let target = EntityId(42);
        kill_cache_frame(
            &mut observer,
            &mut state,
            169,
            &kill_cache_unit_create(42, 1),
        )
        .await;
        assert_eq!(state.entities.0[&target].health, Some((1, 100)));
        kill_cache_credit(&mut observer, &mut state, target).await;
        // Only UNIT_FIELD_FLAGS is present in this VALUES update. Positive
        // health retained inside the adapter is not a new health observation.
        let events = kill_cache_frame(
            &mut observer,
            &mut state,
            169,
            &kill_cache_values(42, 59, 0x0008_0000),
        )
        .await;
        assert!(events.iter().any(|event|matches!(event,ProtocolObservation::EntityUpsert {entity} if entity.id==target && entity.unit_flags==Some(0x0008_0000))));
        assert_eq!(
            state.entities.0[&target].health,
            Some((0, 100)),
            "an actual nonhealth delta cannot replay pre-credit alive health"
        );
        // Even an explicit subsequent positive health value numerically equal
        // to the old cached value is genuinely newer evidence.
        let events = kill_cache_frame(
            &mut observer,
            &mut state,
            169,
            &kill_cache_values(42, 24, 1),
        )
        .await;
        assert!(events.iter().any(|event|matches!(event,ProtocolObservation::EntityUpsert {entity} if entity.id==target && entity.health==Some((1,100)))));
        assert_eq!(state.entities.0[&target].health, Some((1, 100)));
    }

    #[tokio::test]
    async fn kill_cache_projection_explicit_same_positive_health_must_be_observed() {
        let mut observer = ObjectObservationRuntime::new().unwrap();
        observer
            .set_world(WorldPosition::default(), Some(EntityId(1)))
            .unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        let target = EntityId(42);
        kill_cache_frame(
            &mut observer,
            &mut state,
            169,
            &kill_cache_unit_create(42, 1),
        )
        .await;
        kill_cache_credit(&mut observer, &mut state, target).await;
        let events = kill_cache_frame(
            &mut observer,
            &mut state,
            169,
            &kill_cache_values(42, 24, 1),
        )
        .await;
        assert!(events.iter().any(|event|matches!(event,ProtocolObservation::EntityUpsert {entity} if entity.id==target && entity.health==Some((1,100)))),"fresh explicit health must not be hidden by the prekill merged cache");
        assert_eq!(state.entities.0[&target].health, Some((1, 100)));
    }

    #[tokio::test]
    async fn kill_cache_projection_fresh_create_remove_world_and_other_identity_remain_authoritative()
     {
        let mut observer = ObjectObservationRuntime::new().unwrap();
        observer
            .set_world(WorldPosition::default(), Some(EntityId(1)))
            .unwrap();
        let mut state = wow_state::AuthoritativeState::default();
        let target = EntityId(42);
        let other = EntityId(43);
        kill_cache_frame(
            &mut observer,
            &mut state,
            169,
            &kill_cache_unit_create(42, 1),
        )
        .await;
        kill_cache_frame(
            &mut observer,
            &mut state,
            169,
            &kill_cache_unit_create(43, 99),
        )
        .await;
        kill_cache_credit(&mut observer, &mut state, target).await;
        assert_eq!(state.entities.0[&other].health, Some((99, 100)));
        let mut removed = target.0.to_le_bytes().to_vec();
        removed.push(0);
        let events = kill_cache_frame(&mut observer, &mut state, 170, &removed).await;
        assert!(events.iter().any(
            |event| matches!(event,ProtocolObservation::EntityRemoved {entity} if *entity==target)
        ));
        assert!(!state.entities.0.contains_key(&target));
        // A new CREATE of the same GUID is current identity evidence.
        kill_cache_frame(
            &mut observer,
            &mut state,
            169,
            &kill_cache_unit_create(42, 100),
        )
        .await;
        assert_eq!(state.entities.0[&target].health, Some((100, 100)));
        kill_cache_credit(&mut observer, &mut state, target).await;
        observer
            .change_world(
                WorldPosition {
                    map: 1,
                    ..Default::default()
                },
                Some(EntityId(1)),
            )
            .unwrap();
        state = wow_state::AuthoritativeState::default();
        kill_cache_frame(
            &mut observer,
            &mut state,
            169,
            &kill_cache_unit_create(42, 100),
        )
        .await;
        assert_eq!(state.entities.0[&target].health, Some((100, 100)));
        assert!(!state.entities.0.contains_key(&other));
    }

    #[test]
    fn parses_azerothcore_vehicle_action_bar_spells() {
        let mut body = Vec::new();
        body.extend_from_slice(&28511_u64.to_le_bytes());
        body.extend_from_slice(&0_u16.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&0x08000000_u32.to_le_bytes());
        body.extend_from_slice(&(51858_u32 | (8_u32 << 24)).to_le_bytes());
        body.extend_from_slice(&(51858_u32 | (0xc1_u32 << 24)).to_le_bytes());
        for _ in 2..10 {
            body.extend_from_slice(&0_u32.to_le_bytes());
        }
        body.push(0);
        body.push(0);
        let obs = controlled_abilities_observation(0x0179, &body).expect("vehicle spell packet");
        assert!(
            matches!(obs, ProtocolObservation::ControlledAbilities { mover: EntityId(28511), ref spells } if spells == &vec![51858])
        );
        assert!(controlled_abilities_observation(0x0179, &body[..57]).is_none());
        assert!(controlled_abilities_observation(0x0179, &[0; 8]).is_none());
    }

    #[test]
    fn processing_uses_stock_item_cast_and_correlates_loot_type_and_exact_release() {
        use wow_domain::gathering::{ProfessionItemSelection, ProfessionProcess};
        let mut clock = MovementClock::default();
        let guid = EntityId(258);
        for (operation, byte0, byte1, loot) in [
            (ProfessionProcess::Disenchant, 0xCE, 0x33, 4),
            (ProfessionProcess::Milling, 0x3D, 0xC7, 8),
            (ProfessionProcess::Prospecting, 0x14, 0x7A, 7),
        ] {
            let typed = GameplayCommand::ProcessProfessionItem {
                operation,
                selection: ProfessionItemSelection {
                    item: 2447,
                    item_guid: guid,
                    backpack_slot: 23,
                    stack_count: operation.input_count(),
                },
            };
            let (frame, movement) =
                encode_gameplay_command(typed.clone(), None, None, 0, &mut clock)
                    .unwrap()
                    .unwrap();
            assert_eq!(frame.opcode, 0x012E);
            assert_eq!(frame.body, [0, byte0, byte1, 0, 0, 0, 16, 0, 0, 0, 3, 2, 1]);
            assert!(movement.is_none());
            let target = bot_loot_target_for_command(&typed);
            let expected = processing_loot_type(&typed);
            assert_eq!(target, Some(guid));
            let kind = wow_control_proto::PhysicalLootKind::Processing {
                loot_type: expected.unwrap(),
            };
            assert!(expected_bot_loot(target, kind, guid.0, loot));
            assert!(!expected_bot_loot(target, kind, 42, loot));
            assert!(!expected_bot_loot(target, kind, guid.0, 1));
            let mut packet = guid.0.to_le_bytes().to_vec();
            packet.push(1);
            assert!(expected_bot_release(target, &packet));
            packet[0] ^= 1;
            assert!(!expected_bot_release(target, &packet));
        }
    }

    #[test]
    fn skinning_uses_stock_unit_target_and_exact_corpse_loot() {
        let mut clock = MovementClock::default();
        let target = EntityId(0x0102);
        let typed = GameplayCommand::SkinCorpse {
            spell: 8613,
            target,
        };
        let (frame, movement) =
            encode_gameplay_command(typed.clone(), Some(EntityId(9)), None, 0, &mut clock)
                .unwrap()
                .unwrap();
        assert_eq!(frame.opcode, 0x012E);
        assert_eq!(frame.body, [0, 0xA5, 0x21, 0, 0, 0, 2, 0, 0, 0, 3, 2, 1]);
        assert!(movement.is_none());
        assert_eq!(bot_loot_target_for_command(&typed), Some(target));
        assert!(gameobject_report_use_for_command(&typed).is_none());
        assert!(
            encode_gameplay_command(
                GameplayCommand::SkinCorpse {
                    spell: 2366,
                    target
                },
                None,
                None,
                0,
                &mut clock
            )
            .is_err()
        );
    }

    #[test]
    fn reviewed_crafts_use_stock_no_target_cast_and_never_open_bot_loot() {
        let mut clock = MovementClock::default();
        let command = GameplayCommand::CraftRecipe { recipe: 2330 };
        assert_eq!(bot_loot_target_for_command(&command), None);
        let (frame, movement) =
            encode_gameplay_command(command.clone(), Some(EntityId(1)), None, 0, &mut clock)
                .unwrap()
                .unwrap();
        assert_eq!(frame.opcode, 0x012E);
        assert_eq!(frame.body, [0, 0x1a, 0x09, 0, 0, 0, 0, 0, 0, 0]);
        assert!(movement.is_none());
        assert!(encode_gameplay_command(command, None, None, 0, &mut clock).is_err());
        assert!(
            encode_gameplay_command(
                GameplayCommand::CraftRecipe { recipe: 99999999 },
                Some(EntityId(1)),
                None,
                0,
                &mut clock
            )
            .is_err()
        );
    }

    #[test]
    fn gathering_uses_stock_targeted_open_lock_and_matches_only_the_node_for_loot() {
        let mut clock = MovementClock::default();
        let target = EntityId(0x0102);
        let typed = GameplayCommand::GatherResource {
            spell: 2575,
            target,
        };
        let (frame, movement) =
            encode_gameplay_command(typed.clone(), Some(EntityId(9)), None, 0, &mut clock)
                .unwrap()
                .unwrap();
        assert_eq!(frame.opcode, 0x012E);
        assert_eq!(frame.body, [0, 15, 10, 0, 0, 0, 0, 8, 0, 0, 3, 2, 1]);
        assert!(movement.is_none());
        assert_eq!(bot_loot_target_for_command(&typed), Some(target));
        assert!(gameobject_report_use_for_command(&typed).is_none());
        assert!(
            encode_gameplay_command(
                GameplayCommand::GatherResource { spell: 999, target },
                None,
                None,
                0,
                &mut clock
            )
            .is_err()
        );
    }

    #[test]
    fn fishing_uses_the_existing_typed_self_cast_wire_shape() {
        let mut clock = MovementClock::default();
        let player = EntityId(0x0102);
        let (frame, movement) =
            encode_gameplay_command(GameplayCommand::Fish, Some(player), None, 0, &mut clock)
                .unwrap()
                .unwrap();
        assert_eq!(frame.opcode, 0x012E);
        assert!(movement.is_none());
        assert_eq!(frame.body, [0, 0xC4, 0x1D, 0, 0, 0, 2, 0, 0, 0, 3, 2, 1]);
        assert!(encode_gameplay_command(GameplayCommand::Fish, None, None, 0, &mut clock).is_err());
    }

    #[test]
    fn fishing_bobber_uses_stock_object_frame_and_exact_loot_correlation() {
        let mut clock = MovementClock::default();
        let target = EntityId(0xF110008B07000001);
        let typed = GameplayCommand::UseFishingBobber(target);
        let (frame, movement) = encode_gameplay_command(typed.clone(), None, None, 0, &mut clock)
            .unwrap()
            .unwrap();
        assert_eq!(frame.opcode, 0x00B1);
        assert_eq!(frame.body, target.0.to_le_bytes());
        assert!(movement.is_none());
        assert_eq!(bot_loot_target_for_command(&typed), Some(target));
        assert_eq!(bot_loot_target_for_command(&GameplayCommand::Fish), None);
        assert!(
            encode_gameplay_command(GameplayCommand::Gather(target), None, None, 0, &mut clock)
                .is_err()
        );
    }

    #[test]
    fn encodes_gameobject_spell_with_gameobject_target() {
        let mut movement_clock = MovementClock::default();
        let (frame, movement) = encode_gameplay_command(
            GameplayCommand::CastGameObject {
                spell: 6247,
                target: EntityId(191609),
                report_use: true,
            },
            None,
            None,
            0,
            &mut movement_clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(frame.opcode, 0x012E);
        assert!(movement.is_none());
        assert_eq!(frame.body[0], 0);
        assert_eq!(
            u32::from_le_bytes(frame.body[1..5].try_into().unwrap()),
            6247
        );
        assert_eq!(
            u32::from_le_bytes(frame.body[6..10].try_into().unwrap()),
            0x0000_0800
        );
    }

    #[test]
    fn movement_starts_once_then_uses_heartbeats_until_stop() {
        let mut movement_clock = MovementClock::default();
        let position = WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let (start, state) = encode_gameplay_command(
            GameplayCommand::MoveTo(Vec3::new(0.7, 0.0, 0.0)),
            Some(EntityId(1)),
            Some(position),
            0,
            &mut movement_clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(start.opcode, 0x00B5);
        let (position, moving, flags, _) = state.unwrap();
        assert!(moving);
        let (heartbeat, state) = encode_gameplay_command(
            GameplayCommand::MoveTo(Vec3::new(1.4, 0.0, 0.0)),
            Some(EntityId(1)),
            Some(position),
            flags,
            &mut movement_clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(heartbeat.opcode, 0x00EE);
        let (position, _, flags, _) = state.unwrap();
        let (stop, _) = encode_gameplay_command(
            GameplayCommand::StopMovement,
            Some(EntityId(1)),
            Some(position),
            flags,
            &mut movement_clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(stop.opcode, 0x00B7);
    }

    #[test]
    fn face_direction_uses_wrath_set_facing_movement_opcode() {
        let mut movement_clock = MovementClock::default();
        let current = WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 0.0,
        };
        let (frame, movement) = encode_gameplay_command(
            GameplayCommand::FaceDirection {
                orientation: std::f32::consts::PI,
            },
            Some(EntityId(77)),
            Some(current),
            0,
            &mut movement_clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(frame.opcode, 0x00DA);
        let (position, moving, _, _) = movement.expect("facing updates canonical movement state");
        assert!(!moving);
        assert!((position.orientation - std::f32::consts::PI).abs() < 1.0e-5);
    }

    #[test]
    fn targeted_spell_correlation_covers_item_and_controlled_casts() {
        assert_eq!(
            bot_targeted_cast(&GameplayCommand::VehicleCast {
                spell: 51858,
                target: Some(EntityId(2))
            }),
            Some((51858, Some(EntityId(2))))
        );
        assert_eq!(
            bot_targeted_cast(&GameplayCommand::UseItemInstance {
                item: 16114,
                item_guid: EntityId(9),
                backpack_slot: 3,
                spell: 19938,
                target: Some(EntityId(4)),
                cast_count: 0
            }),
            Some((19938, Some(EntityId(4))))
        );
        assert_eq!(
            bot_targeted_cast(&GameplayCommand::CastGameObject {
                spell: 6247,
                target: EntityId(5),
                report_use: true
            }),
            Some((6247, Some(EntityId(5))))
        );
    }

    #[test]
    fn realm_lower_rank_go_correlates_only_one_owned_party_buff_request() {
        use wow_domain::OwnershipGeneration;
        let expected_owner = Some(OwnershipGeneration(3));
        let request = |target, ranked_buff| PendingBotCast {
            caster: Some(EntityId(7)),
            target: Some(EntityId(target)),
            cast_count: 12,
            owner: expected_owner,
            sent_at: std::time::Instant::now(),
            ranked_buff,
        };
        let go = |caster: u8, seq: u8, spell: u32, target: u8| {
            let mut body = vec![1, caster, 1, caster, seq];
            body.extend(spell.to_le_bytes());
            body.extend(0x900_u32.to_le_bytes());
            body.extend(42_u32.to_le_bytes());
            body.push(1);
            body.extend(u64::from(target).to_le_bytes());
            body.push(0);
            body.extend(2_u32.to_le_bytes());
            body.extend([1, target]);
            body.extend(123_u32.to_le_bytes());
            body
        };
        let good = go(7, 12, 1459, 8);
        let observe = |b: &[u8], owner, pending: &mut HashMap<u32, PendingBotCast>| {
            log_bot_cast_progress("test", 0x132, b, Some(EntityId(7)), owner, pending)
        };
        let mut pending = HashMap::from([(1460, request(8, true))]);
        for wrong in [
            go(9, 12, 1459, 8),
            go(7, 11, 1459, 8),
            go(7, 12, 1459, 9),
            go(7, 12, 23028, 8),
            go(7, 12, 1461, 8),
            good[..good.len() - 1].to_vec(),
        ] {
            observe(&wrong, expected_owner, &mut pending);
            assert!(pending.contains_key(&1460));
        }
        observe(&good, Some(OwnershipGeneration(4)), &mut pending);
        assert!(pending.contains_key(&1460));
        pending.insert(1461, request(8, true));
        observe(&good, expected_owner, &mut pending);
        assert_eq!(pending.len(), 2);
        pending.remove(&1461);
        pending.get_mut(&1460).unwrap().ranked_buff = false;
        observe(&good, expected_owner, &mut pending);
        assert!(pending.contains_key(&1460));
        pending.get_mut(&1460).unwrap().ranked_buff = true;
        observe(&good, expected_owner, &mut pending);
        assert!(pending.is_empty());
    }

    #[test]
    fn craft_and_fishing_failures_require_an_exact_matching_bot_cast() {
        for action in [
            GameplayCommand::Fish,
            GameplayCommand::CraftRecipe { recipe: 2330 },
        ] {
            let (spell, target) = bot_targeted_cast(&action).expect("stock bot cast is tracked");
            let mut pending = HashMap::from([(
                spell,
                PendingBotCast {
                    ranked_buff: false,
                    cast_count: 0,
                    target,
                    caster: None,
                    owner: None,
                    sent_at: std::time::Instant::now(),
                },
            )]);
            let failure_body = |id: u32| {
                let mut body = vec![0];
                body.extend_from_slice(&id.to_le_bytes());
                body.push(47);
                body
            };
            assert!(take_bot_cast_failure(&failure_body(spell + 1), &mut pending, None).is_none());
            assert!(
                pending.contains_key(&spell),
                "unrelated result must not discard the current cast"
            );
            assert_eq!(
                take_bot_cast_failure(&failure_body(spell), &mut pending, None),
                Some((0, spell, 47, None))
            );
            assert!(take_bot_cast_failure(&failure_body(spell), &mut pending, None).is_none());
        }
    }

    #[test]
    fn parses_azerothcore_cast_failed_layout() {
        let mut body = Vec::new();
        body.push(3);
        body.extend_from_slice(&51858_u32.to_le_bytes());
        body.push(47);
        assert_eq!(parse_cast_failed(&body), Some((3, 51858, 47)));
    }

    #[test]
    fn parses_initial_spellbook_and_aura_updates_for_maintenance() {
        let mut spells = vec![0_u8];
        spells.extend_from_slice(&2_u16.to_le_bytes());
        spells.extend_from_slice(&1459_u32.to_le_bytes());
        spells.extend_from_slice(&0_u16.to_le_bytes());
        spells.extend_from_slice(&1243_u32.to_le_bytes());
        spells.extend_from_slice(&0_u16.to_le_bytes());
        assert!(
            parse_initial_spells(&spells).is_none(),
            "missing cooldown count"
        );
        spells.extend_from_slice(&0_u16.to_le_bytes());
        assert!(matches!(parse_initial_spells(&spells),
            Some(ProtocolObservation::InitialSpellbook { spells, .. }) if spells == [1243, 1459].into_iter().collect()));
        assert!(matches!(parse_initial_spells(&[0, 0, 0, 0, 0]),
            Some(ProtocolObservation::InitialSpellbook { spells, .. }) if spells.is_empty()));
        assert!(matches!(
            maintenance_observations(0x0203, &1459_u32.to_le_bytes()).as_slice(),
            [ProtocolObservation::SpellForgotten { spell: 1459 }]
        ));

        let mut aura = Vec::new();
        push_packed_guid(&mut aura, EntityId(7));
        aura.push(3);
        aura.extend_from_slice(&1459_u32.to_le_bytes());
        aura.extend_from_slice(&[0x20, 1, 1]); // caster and duration follow
        push_packed_guid(&mut aura, EntityId(9));
        aura.extend_from_slice(&30_000_u32.to_le_bytes());
        aura.extend_from_slice(&12_000_u32.to_le_bytes());
        assert!(matches!(
            parse_aura_update(&aura),
            Some(ProtocolObservation::AuraSlot {
                entity: EntityId(7),
                slot: 3,
                aura: Some(wow_state::auras::AuraInstance {
                    spell: 1459,
                    caster: Some(EntityId(9)),
                    max_duration_ms: Some(30_000),
                    remaining_ms: Some(12_000),
                    observed_at_ms: Some(_),
                    ..
                })
            })
        ));

        let mut ghost_aura = Vec::new();
        push_packed_guid(&mut ghost_aura, EntityId(7));
        ghost_aura.push(0);
        ghost_aura.extend_from_slice(&wow_state::life::GHOST_AURA_SPELL_ID.to_le_bytes());
        ghost_aura.extend_from_slice(&[0x08, 1, 0]); // caster omitted, level, stacks
        assert!(matches!(
            parse_aura_update(&ghost_aura),
            Some(ProtocolObservation::AuraSlot {
                entity: EntityId(7),
                slot: 0,
                aura: Some(wow_state::auras::AuraInstance {
                    spell: wow_state::life::GHOST_AURA_SPELL_ID,
                    ..
                })
            })
        ));

        let mut all_auras = Vec::new();
        push_packed_guid(&mut all_auras, EntityId(7));
        all_auras.push(3);
        all_auras.extend_from_slice(&172_u32.to_le_bytes());
        all_auras.extend_from_slice(&[0x20, 1, 2]);
        push_packed_guid(&mut all_auras, EntityId(9));
        all_auras.extend_from_slice(&18_000_u32.to_le_bytes());
        all_auras.extend_from_slice(&8_000_u32.to_le_bytes());
        assert!(matches!(
            parse_aura_update_all(&all_auras),
            Some(ProtocolObservation::AuraSnapshot { auras, .. })
                if matches!(auras.as_slice(), [wow_state::auras::AuraInstance {
                    slot: 3,
                    spell: 172,
                    positive: Some(false),
                    caster: Some(EntityId(9)),
                    max_duration_ms: Some(18_000),
                    remaining_ms: Some(8_000),
                    observed_at_ms: Some(_),
                }])
        ));

        let mut removed = Vec::new();
        push_packed_guid(&mut removed, EntityId(7));
        removed.push(3);
        removed.extend_from_slice(&0_u32.to_le_bytes());
        assert!(matches!(
            parse_aura_update(&removed),
            Some(ProtocolObservation::AuraSlot {
                entity: EntityId(7),
                slot: 3,
                aura: None
            })
        ));
    }

    #[test]
    fn encodes_controlled_unit_spell_with_unit_target() {
        let mut movement_clock = MovementClock::default();
        let (frame, movement) = encode_gameplay_command(
            GameplayCommand::VehicleCast {
                spell: 51858,
                target: Some(EntityId(28525)),
            },
            Some(EntityId(28511)),
            None,
            0,
            &mut movement_clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(frame.opcode, 0x012E);
        assert!(movement.is_none());
        assert_eq!(frame.body[0], 0);
        assert_eq!(
            u32::from_le_bytes(frame.body[1..5].try_into().unwrap()),
            51858
        );
        assert_eq!(u32::from_le_bytes(frame.body[6..10].try_into().unwrap()), 2);
    }

    #[test]
    fn parses_azerothcore_multiple_quest_status_layout() {
        let mut body = Vec::new();
        body.extend_from_slice(&2_u32.to_le_bytes());
        body.extend_from_slice(&11_u64.to_le_bytes());
        body.push(8);
        body.extend_from_slice(&22_u64.to_le_bytes());
        body.push(5);
        let observations = parse_multiple_quest_status(&body);
        assert!(matches!(
            observations.as_slice(),
            [
                ProtocolObservation::QuestGiverStatus {
                    giver: EntityId(11),
                    status: 8
                },
                ProtocolObservation::QuestGiverStatus {
                    giver: EntityId(22),
                    status: 5
                },
            ]
        ));
    }

    #[test]
    fn parses_azerothcore_quest_list_layout() {
        let mut body = Vec::new();
        body.extend_from_slice(&99_u64.to_le_bytes());
        body.extend_from_slice(b"Greetings\0");
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.push(1);
        body.extend_from_slice(&1234_u32.to_le_bytes());
        body.extend_from_slice(&2_u32.to_le_bytes());
        body.extend_from_slice(&10_i32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.push(0);
        body.extend_from_slice(b"A Test Quest\0");
        let observations = parse_quest_list(&body);
        assert!(matches!(
            observations.as_slice(),
            [
                ProtocolObservation::QuestGiverListReceived {
                    giver: EntityId(99),
                    offer_count: 1
                },
                ProtocolObservation::QuestOffer {
                    giver: EntityId(99),
                    quest: 1234,
                    icon: 2
                }
            ]
        ));
    }

    #[test]
    fn parses_empty_quest_giver_list_as_response_evidence() {
        let mut body = Vec::new();
        body.extend_from_slice(&99_u64.to_le_bytes());
        body.extend_from_slice(b"Greetings\0");
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.push(0);
        assert!(matches!(
            parse_quest_list(&body).as_slice(),
            [ProtocolObservation::QuestGiverListReceived {
                giver: EntityId(99),
                offer_count: 0
            }]
        ));
    }

    #[test]
    fn headless_reply_language_follows_the_actual_selected_character() {
        // Stock SMSG_CHAR_ENUM rows begin with a GUID, a NUL-delimited name,
        // then race; later character fields are irrelevant to chat.
        let mut body = vec![2];
        for (guid, name, race) in [(7_u64, "Aldwyn", 3), (9, "Urza", 2)] {
            body.extend_from_slice(&guid.to_le_bytes());
            body.extend_from_slice(name.as_bytes());
            body.extend_from_slice(&[0, race]);
            body.resize(body.len() + 260, 0);
        }
        let (guid, name, race) = select_wrath_character(&body, Some("urza")).unwrap();
        assert_eq!((guid, name.as_str(), race), (9, "Urza", 2));
        let reply = headless_social::encode_fixed_reply(1, "hey", race).unwrap();
        assert_eq!(reply.body, b"\x01\0\0\0\x01\0\0\0hey\0");
        assert!(select_wrath_character(&body, Some("Missing")).is_none());
    }

    #[test]
    fn headless_keepalive_uses_wrath_ping_fields() {
        let ping = make_headless_ping(0x1234_5678, 42);
        assert_eq!(ping.opcode, 0x01DC);
        assert_eq!(ping.body, [0x78, 0x56, 0x34, 0x12, 42, 0, 0, 0]);
        assert_eq!(
            parse_headless_pong(&0x1234_5678_u32.to_le_bytes()),
            Some(0x1234_5678)
        );
        assert_eq!(parse_headless_pong(&[1, 2]), None);
    }

    #[test]
    fn parses_azerothcore_quest_query_response_objectives() {
        let mut fields = vec![0_u32; 65];
        fields[0] = 1234;
        fields[61] = 0;
        fields[62] = 100.0_f32.to_bits();
        fields[63] = 200.0_f32.to_bits();
        let mut body = Vec::new();
        for value in fields {
            body.extend_from_slice(&value.to_le_bytes());
        }
        for text in ["Quest Title", "Objectives", "Details", "Area", "Complete"] {
            body.extend_from_slice(text.as_bytes());
            body.push(0);
        }
        // Four fixed NPC/GO objective slots. Preserve their original slot indexes.
        body.extend_from_slice(&77_u32.to_le_bytes());
        body.extend_from_slice(&3_u32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&(88_u32 | 0x8000_0000).to_le_bytes());
        body.extend_from_slice(&1_u32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        for _ in 0..2 {
            body.extend_from_slice(&0_u32.to_le_bytes());
            body.extend_from_slice(&0_u32.to_le_bytes());
            body.extend_from_slice(&0_u32.to_le_bytes());
            body.extend_from_slice(&0_u32.to_le_bytes());
        }
        // Six item objective slots.
        body.extend_from_slice(&99_u32.to_le_bytes());
        body.extend_from_slice(&4_u32.to_le_bytes());
        for _ in 0..5 {
            body.extend_from_slice(&0_u32.to_le_bytes());
            body.extend_from_slice(&0_u32.to_le_bytes());
        }
        for text in ["Kill wolves", "Use object", "", ""] {
            body.extend_from_slice(text.as_bytes());
            body.push(0);
        }

        let observation = parse_quest_query_response(&body).expect("quest definition should parse");
        let ProtocolObservation::QuestDefinition { definition } = observation else {
            panic!("wrong observation");
        };
        assert_eq!(definition.quest, 1234);
        assert_eq!(definition.title, "Quest Title");
        assert_eq!(definition.poi_map, Some(0));
        assert_eq!(definition.targets.len(), 2);
        assert_eq!(definition.targets[0].slot, 0);
        assert_eq!(definition.targets[0].entry, 77);
        assert_eq!(definition.targets[1].slot, 1);
        assert!(matches!(
            definition.targets[1].kind,
            wow_state::quests::QuestTargetKind::GameObject
        ));
        assert_eq!(definition.items.len(), 1);
        assert_eq!(definition.items[0].item, 99);
        assert_eq!(definition.items[0].required, 4);
    }

    #[test]
    fn parses_wrath_loot_response_slots() {
        let guid = 0x1122_3344_5566_7788_u64;
        let mut body = Vec::new();
        body.extend_from_slice(&guid.to_le_bytes());
        body.push(1); // loot type
        body.extend_from_slice(&7_u32.to_le_bytes()); // money
        body.push(3); // item count
        for slot in [1_u8, 2, 3] {
            body.push(slot);
            body.extend_from_slice(&100_u32.to_le_bytes()); // item id
            body.extend_from_slice(&1_u32.to_le_bytes()); // count
            body.extend_from_slice(&200_u32.to_le_bytes()); // display id
            body.extend_from_slice(&0_u32.to_le_bytes());
            body.extend_from_slice(&0_u32.to_le_bytes());
            body.push(0);
        }
        assert_eq!(body.len(), 80);
        let parsed = parse_loot_response(&body).expect("loot response should parse");
        assert_eq!(parsed.guid, guid);
        assert_eq!(parsed.loot_type, 1);
        assert_eq!(parsed.error, None);
        assert_eq!(parsed.gold, 7);
        assert_eq!(parsed.slots, vec![1, 2, 3]);
    }

    #[test]
    fn loot_response_requires_exact_shape_and_only_directly_lootable_slot_types() {
        let mut body = 42_u64.to_le_bytes().to_vec();
        body.push(1);
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.push(5);
        for slot_type in 0_u8..=4 {
            let mut record = [0_u8; 22];
            record[0] = slot_type;
            record[1..5].copy_from_slice(&100_u32.to_le_bytes());
            record[5..9].copy_from_slice(&1_u32.to_le_bytes());
            record[21] = slot_type;
            body.extend_from_slice(&record);
        }
        assert_eq!(parse_loot_response(&body).unwrap().slots, vec![0, 4]);
        assert!(parse_loot_response(&body[..body.len() - 1]).is_none());
        let mut extra = body.clone();
        extra.push(0);
        assert!(parse_loot_response(&extra).is_none());
        let mut unknown = body.clone();
        *unknown.last_mut().unwrap() = 5;
        assert!(parse_loot_response(&unknown).is_none());
        let mut duplicate = body;
        duplicate[14 + 22] = 0;
        assert!(parse_loot_response(&duplicate).is_none());
        let mut rejection = 42_u64.to_le_bytes().to_vec();
        rejection.push(0);
        assert!(parse_loot_response(&rejection).is_none());
        rejection.push(6);
        assert_eq!(parse_loot_response(&rejection).unwrap().error, Some(6));
        rejection.push(0);
        assert!(parse_loot_response(&rejection).is_none());
    }

    #[test]
    fn parses_rejected_wrath_loot_response_type() {
        let guid = 0x1122_3344_5566_7788_u64;
        let mut body = Vec::new();
        body.extend_from_slice(&guid.to_le_bytes());
        body.push(0); // server rejected the loot request
        body.push(12); // LOOT_ERROR_MASTER_INV_FULL

        assert_eq!(
            parse_loot_response(&body),
            Some(LootResponse {
                guid,
                loot_type: 0,
                error: Some(12),
                gold: 0,
                slots: Vec::new(),
                unavailable_slots: false,
            })
        );
    }

    #[test]
    fn parses_sanitized_azerothcore_loot_capture_fixtures() {
        let fixtures = [
            (
                include_str!("../testdata/smsg_loot_response_two_items.hex"),
                0xF130_000C_3400_834E,
                vec![0, 1],
            ),
            (
                include_str!("../testdata/smsg_loot_response_three_items.hex"),
                0xF130_000C_3400_AA70,
                vec![0, 1, 2],
            ),
        ];

        for (capture, expected_guid, expected_slots) in fixtures {
            let body = decode_hex_fixture(capture);
            assert_eq!(body.len(), 14 + expected_slots.len() * 22);
            let parsed =
                parse_loot_response(&body).expect("captured Wrath loot response should parse");
            assert_eq!(parsed.guid, expected_guid);
            assert_eq!(parsed.loot_type, 1);
            assert_eq!(parsed.gold, 0);
            assert_eq!(parsed.slots, expected_slots);
        }
    }

    fn decode_hex_fixture(hex: &str) -> Vec<u8> {
        let hex = hex.trim();
        assert_eq!(hex.len() % 2, 0, "hex fixture must contain whole bytes");
        hex.as_bytes()
            .chunks_exact(2)
            .map(|pair| {
                let pair = std::str::from_utf8(pair).expect("hex is ASCII");
                u8::from_str_radix(pair, 16).expect("fixture contains valid hex")
            })
            .collect()
    }

    #[test]
    fn parses_azerothcore_turn_in_dialogs() {
        let giver = 77_u64;
        let quest = 42_u32;

        let mut request = Vec::new();
        request.extend_from_slice(&giver.to_le_bytes());
        request.extend_from_slice(&quest.to_le_bytes());
        request.extend_from_slice(b"Title\0Items\0");
        request.extend_from_slice(&[0_u8; 28]);
        let n = request.len();
        request[n - 16..n - 12].copy_from_slice(&3_u32.to_le_bytes());
        let parsed = parse_quest_request_items(&request).expect("request-items should parse");
        assert!(matches!(
            parsed,
            ProtocolObservation::QuestTurnInDialog {
                quest: 42,
                dialog: wow_state::quests::QuestTurnInDialog {
                    giver: EntityId(77),
                    stage: wow_state::quests::QuestTurnInStage::RequestItems { can_complete: true }
                }
            }
        ));

        let mut offer = Vec::new();
        offer.extend_from_slice(&giver.to_le_bytes());
        offer.extend_from_slice(&quest.to_le_bytes());
        offer.extend_from_slice(b"Title\0Reward\0");
        offer.push(1);
        offer.extend_from_slice(&0_u32.to_le_bytes());
        offer.extend_from_slice(&0_u32.to_le_bytes());
        offer.extend_from_slice(&0_u32.to_le_bytes());
        offer.extend_from_slice(&2_u32.to_le_bytes());
        offer.extend_from_slice(&1001_u32.to_le_bytes());
        offer.extend_from_slice(&1_u32.to_le_bytes());
        offer.extend_from_slice(&501_u32.to_le_bytes());
        offer.extend_from_slice(&1002_u32.to_le_bytes());
        offer.extend_from_slice(&3_u32.to_le_bytes());
        offer.extend_from_slice(&502_u32.to_le_bytes());
        let parsed = parse_quest_offer_reward(&offer).expect("offer-reward should parse");
        let ProtocolObservation::QuestTurnInDialog { quest, dialog } = parsed else {
            panic!("expected quest turn-in offer")
        };
        assert_eq!(quest, 42);
        assert_eq!(dialog.giver, EntityId(77));
        assert_eq!(
            dialog.stage,
            wow_state::quests::QuestTurnInStage::OfferReward {
                reward_items: vec![1001, 1002],
                reward_counts: vec![1, 3],
                fixed_rewards: None,
                itemless: false,
            }
        );
        offer.pop();
        assert!(parse_quest_offer_reward(&offer).is_none());
    }

    #[test]
    fn quest_encoder_matches_azerothcore_handlers() {
        let mut movement_clock = MovementClock::default();
        let (query, _) = encode_gameplay_command(
            GameplayCommand::QueryQuestGivers,
            None,
            None,
            0,
            &mut movement_clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(query.opcode, 0x0417);
        assert!(query.body.is_empty());

        let mut movement_clock = MovementClock::default();
        let (hello, _) = encode_gameplay_command(
            GameplayCommand::Interact(EntityId(77)),
            None,
            None,
            0,
            &mut movement_clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(hello.opcode, 0x0184);
        assert_eq!(hello.body, 77_u64.to_le_bytes());

        let mut movement_clock = MovementClock::default();
        let (accept, _) = encode_gameplay_command(
            GameplayCommand::AcceptQuest {
                quest: 42,
                giver: EntityId(77),
            },
            None,
            None,
            0,
            &mut movement_clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(accept.opcode, 0x0189);
        assert_eq!(accept.body.len(), 16);
        assert_eq!(&accept.body[0..8], &77_u64.to_le_bytes());
        assert_eq!(&accept.body[8..12], &42_u32.to_le_bytes());
        assert_eq!(&accept.body[12..16], &0_u32.to_le_bytes());

        let mut movement_clock = MovementClock::default();
        let (request_reward, _) = encode_gameplay_command(
            GameplayCommand::RequestQuestReward {
                quest: 42,
                giver: EntityId(77),
            },
            None,
            None,
            0,
            &mut movement_clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(request_reward.opcode, 0x018C);
        assert_eq!(&request_reward.body[0..8], &77_u64.to_le_bytes());
        assert_eq!(&request_reward.body[8..12], &42_u32.to_le_bytes());

        let mut movement_clock = MovementClock::default();
        let (choose_reward, _) = encode_gameplay_command(
            GameplayCommand::ChooseQuestReward {
                quest: 42,
                giver: EntityId(77),
                reward: 0,
            },
            None,
            None,
            0,
            &mut movement_clock,
        )
        .unwrap()
        .unwrap();
        assert_eq!(choose_reward.opcode, 0x018E);
        assert_eq!(&choose_reward.body[12..16], &0_u32.to_le_bytes());
    }

    #[test]
    fn afk_filter_matches_only_the_afk_messagechat_subtype() {
        let mut afk_body = 23_u32.to_le_bytes().to_vec();
        afk_body.extend_from_slice(&0_u32.to_le_bytes());
        afk_body.push(0);
        assert!(is_afk_chat_request(&ClientFrame {
            opcode: 0x0095,
            body: afk_body,
        }));
        assert!(!is_afk_chat_request(&ClientFrame {
            opcode: 0x0095,
            body: [
                1_u32.to_le_bytes().as_slice(),
                0_u32.to_le_bytes().as_slice()
            ]
            .concat(),
        }));
        assert!(!is_afk_chat_request(&ClientFrame {
            opcode: 0x0096,
            body: [
                23_u32.to_le_bytes().as_slice(),
                0_u32.to_le_bytes().as_slice()
            ]
            .concat(),
        }));
    }

    #[test]
    fn attended_client_idle_filter_accepts_exact_afk_and_sit_only() {
        let afk = |body: Vec<u8>| ClientFrame {
            opcode: 0x0095,
            body,
        };
        let mut valid = 23_u32.to_le_bytes().to_vec();
        valid.extend_from_slice(&0_u32.to_le_bytes());
        valid.extend_from_slice(b"away\0");
        assert_eq!(
            client_idle_request(&afk(valid.clone())),
            Some(ClientIdleRequest::Afk)
        );
        let mut malformed = valid.clone();
        malformed.pop();
        assert!(client_idle_request(&afk(malformed)).is_none());
        let mut trailing = valid.clone();
        trailing.push(0);
        assert!(client_idle_request(&afk(trailing)).is_none());
        let mut dnd = valid;
        dnd[..4].copy_from_slice(&24_u32.to_le_bytes());
        assert!(client_idle_request(&afk(dnd)).is_none());
        for state in [0_u32, 2, 3, u32::MAX] {
            assert!(
                client_idle_request(&ClientFrame {
                    opcode: wow_domain::CMSG_STANDSTATECHANGE_OPCODE,
                    body: state.to_le_bytes().to_vec(),
                })
                .is_none()
            );
        }
        assert_eq!(
            client_idle_request(&ClientFrame {
                opcode: wow_domain::CMSG_STANDSTATECHANGE_OPCODE,
                body: 1_u32.to_le_bytes().to_vec(),
            }),
            Some(ClientIdleRequest::Sit)
        );
        for body in [vec![1], vec![1, 0, 0, 0, 0]] {
            assert!(
                client_idle_request(&ClientFrame {
                    opcode: wow_domain::CMSG_STANDSTATECHANGE_OPCODE,
                    body,
                })
                .is_none()
            );
        }
        assert!(
            client_idle_request(&ClientFrame {
                opcode: 0x0102,
                body: 1_u32.to_le_bytes().to_vec()
            })
            .is_none()
        );
    }

    #[test]
    fn attended_client_idle_filter_requires_same_live_bot_owner_and_writer() {
        use crate::ownership::AccountOwnership;
        let mut ownership = AccountOwnership::default();
        let unattended = ownership.snapshot();
        assert!(!suppress_attended_client_idle_request(
            unattended, unattended, true, true, true
        ));
        ownership.player_attached_bot_on();
        let bot = ownership.snapshot();
        assert!(suppress_attended_client_idle_request(
            bot, bot, true, true, true
        ));
        assert!(!suppress_attended_client_idle_request(
            bot, bot, false, true, true
        ));
        assert!(!suppress_attended_client_idle_request(
            bot, bot, true, false, true
        ));
        assert!(!suppress_attended_client_idle_request(
            bot, bot, true, true, false
        ));
        ownership.fence_movement();
        let new_epoch = ownership.snapshot();
        assert!(!suppress_attended_client_idle_request(
            bot, new_epoch, true, true, true
        ));
        let mut changed_input = new_epoch;
        changed_input.manual_input_revision += 1;
        assert!(!suppress_attended_client_idle_request(
            new_epoch,
            changed_input,
            true,
            true,
            true
        ));
        ownership.player_movement_takeover();
        let manual = ownership.snapshot();
        assert!(!suppress_attended_client_idle_request(
            new_epoch, manual, true, true, true
        ));
        assert!(!suppress_attended_client_idle_request(
            manual, manual, true, true, true
        ));
        ownership.player_attached_manual_off();
        let manual_off = ownership.snapshot();
        assert!(!suppress_attended_client_idle_request(
            manual_off, manual_off, true, true, true
        ));
    }

    #[test]
    fn persistent_memory_clear_requires_enabled_worker_and_debug_gate() {
        assert!(validate_forget_authorization(true, true).is_ok());
        assert!(
            validate_forget_authorization(false, true)
                .unwrap_err()
                .contains("no enabled bot worker")
        );
        assert!(
            validate_forget_authorization(true, false)
                .unwrap_err()
                .contains("requires debug mode")
        );
    }
}
