//! A stock direct flight is a server-owned movement operation, not a bot route.
//! Only an authorized request with its matching accepted, bounded flying spline
//! can produce the ordinary completion. Landing remains server-authoritative.
use super::gameplay::{MovementClock, encode_simple_movement, has_movement_flags};
use crate::{
    configured_session::GameplayDispatch,
    framing::ClientFrame,
    ownership::{AttendedControlState, OwnershipSnapshot},
};
use sha1::{Digest, Sha1};
use std::time::Duration;
use tokio::time::Instant;
use wow_domain::{
    EntityId, GameplayCommand, Vec3, WorldPosition,
    binary::{array_at, read_packed_guid, u32_le_at},
};
use wow_infra::world_knowledge::taxi::direct_taxi_catalog;
use wow_state::{
    ProtocolObservation,
    taxi::{TaxiMenu, TaxiState},
};
use wow_world_messages::Message as _;

const TAXI_UNIT_FLAG: u32 = 0x0010_0000;
const MAX_FLIGHT_MS: u32 = 600_000;
const MAX_POINTS: usize = 4096;
const END_TOLERANCE: f32 = 50.0;
const START_TOLERANCE: f32 = 50.0;
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const SETTLE: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq)]
struct FlightSpline {
    id: u32,
    duration_ms: u32,
    start: Vec3,
    end: Vec3,
    facing: Option<f32>,
    // Include the intermediate points when recognizing a duplicate spline.
    body_digest: [u8; 20],
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum ServerSpline {
    Flight(FlightSpline),
    Stop(Vec3),
}

fn point(body: &[u8], at: usize) -> Option<Vec3> {
    let value = |offset| Some(f32::from_le_bytes(array_at(body, offset)?));
    let p = Vec3::new(value(at)?, value(at + 4)?, value(at + 8)?);
    p.is_finite().then_some(p)
}

/// The stock flying/Catmull-Rom form carries an uncompressed sequence of
/// points. Do not interpret cyclic, compressed, transport or animation paths
/// as a single direct taxi segment. The old handler is the layout reference.
fn parse_spline(body: &[u8], player: EntityId) -> Option<ServerSpline> {
    let mut cursor = 0;
    if EntityId(read_packed_guid(body, &mut cursor)?) != player {
        return None;
    }
    let start = point(body, cursor + 1)?;
    let id = u32_le_at(body, cursor + 13)?;
    let kind = *body.get(cursor + 17)?;
    cursor += 18;
    if kind == 1 {
        return (body.len() == cursor).then_some(ServerSpline::Stop(start));
    }
    // Ordinary taxi movement has no special facing target or cyclic effects.
    if kind != 0 {
        return None;
    }
    let flags = u32_le_at(body, cursor)?;
    const FLYING: u32 = 0x0000_2000;
    const ALLOWED: u32 = FLYING | 0x0004_0000 | 0x0000_4000;
    if flags & FLYING == 0 || flags & !ALLOWED != 0 {
        return None;
    }
    let duration_ms = u32_le_at(body, cursor + 4)?;
    let count = u32_le_at(body, cursor + 8)? as usize;
    cursor += 12;
    if !(1..=MAX_FLIGHT_MS).contains(&duration_ms)
        || !(1..=MAX_POINTS).contains(&count)
        || body.len() != cursor.checked_add(count.checked_mul(12)?)?
    {
        return None;
    }
    let mut previous = start;
    let mut facing = None;
    for i in 0..count {
        let next = point(body, cursor + i * 12)?;
        if !previous.distance(next).is_finite() {
            return None;
        }
        let dx = next.x - previous.x;
        let dy = next.y - previous.y;
        if dx.hypot(dy) > 0.01 {
            facing = Some(dy.atan2(dx));
        }
        previous = next;
    }
    Some(ServerSpline::Flight(FlightSpline {
        id,
        duration_ms,
        start,
        end: previous,
        facing,
        body_digest: Sha1::digest(body).into(),
    }))
}

struct Trip {
    dispatch: GameplayDispatch,
    player: EntityId,
    from: WorldPosition,
    landing: WorldPosition,
    request_deadline: Instant,
    request_expired: bool,
    accepted: bool,
    seen_flight: bool,
    spline: Option<(FlightSpline, Instant)>,
    invalid_spline: bool,
    sent_completion: bool,
    terminal: Option<WorldPosition>,
}

#[derive(Default)]
pub(super) struct HeadlessTaxi {
    server: TaxiState,
    menu_request: Option<EntityId>,
    menu: Option<TaxiMenu>,
    trip: Option<Trip>,
}
impl HeadlessTaxi {
    pub(super) fn blocks_commands(&self) -> bool {
        self.trip.is_some() || self.server.blocks_commands()
    }

    pub(super) fn can_dispatch(
        &self,
        dispatch: &GameplayDispatch,
        player: Option<EntityId>,
        position: Option<WorldPosition>,
        owner: OwnershipSnapshot,
        world: u64,
    ) -> bool {
        if self.blocks_commands()
            || player.is_none()
            || dispatch.bot_stamp().is_none()
            || owner.attended_control != AttendedControlState::Unattended
            || !dispatch.is_current(owner, world)
        {
            return false;
        }
        let Some(pos) = position.filter(|p| p.point.is_finite() && p.orientation.is_finite())
        else {
            return false;
        };
        match dispatch.command() {
            GameplayCommand::TaxiMenu { .. } => true,
            GameplayCommand::TaxiActivate {
                flightmaster,
                source,
                destination,
                goal,
            } => {
                let catalog = direct_taxi_catalog();
                let Some((start, end)) = catalog.node(*source).zip(catalog.node(*destination))
                else {
                    return false;
                };
                self.menu.as_ref().is_some_and(|menu| {
                    menu.flightmaster == *flightmaster
                        && menu.source == *source
                        && menu.known_nodes.contains(source)
                        && menu.known_nodes.contains(destination)
                }) && catalog.fare(*source, *destination).is_some()
                    && source != destination
                    && start.map == pos.map
                    && end.map == pos.map
                    && goal.map == pos.map
                    && pos.point.distance(start.point) <= START_TOLERANCE
            }
            _ => false,
        }
    }
    pub(super) fn dispatched(
        &mut self,
        dispatch: &GameplayDispatch,
        player: Option<EntityId>,
        position: Option<WorldPosition>,
        now: Instant,
    ) {
        match dispatch.command() {
            GameplayCommand::TaxiMenu { flightmaster } => {
                self.menu_request = Some(*flightmaster);
                self.menu = None;
            }
            GameplayCommand::TaxiActivate { destination, .. } => {
                let Some((player, from, landing)) = player
                    .zip(position)
                    .zip(direct_taxi_catalog().node(*destination))
                    .map(|((p, f), l)| (p, f, l))
                else {
                    return;
                };
                self.menu = None;
                self.menu_request = None;
                self.trip = Some(Trip {
                    dispatch: dispatch.clone(),
                    player,
                    from,
                    landing,
                    request_deadline: now + REPLY_TIMEOUT,
                    request_expired: false,
                    accepted: false,
                    seen_flight: false,
                    spline: None,
                    invalid_spline: false,
                    sent_completion: false,
                    terminal: None,
                });
            }
            _ => {}
        }
    }
    pub(super) fn observe(&mut self, observation: &ProtocolObservation, _now: Instant) {
        match observation {
            ProtocolObservation::TaxiMenu(menu)
                if self.menu_request == Some(menu.flightmaster) && !self.blocks_commands() =>
            {
                self.menu = Some(menu.clone());
                self.menu_request = None;
            }
            ProtocolObservation::TaxiActivationReply { accepted } => {
                self.server.observe_reply(*accepted);
                self.menu = None;
                if let Some(trip) = self.trip.as_mut() {
                    if *accepted {
                        trip.accepted = true;
                    } else if !self.server.in_flight && !trip.seen_flight {
                        self.trip = None;
                    }
                }
            }
            _ => {}
        }
    }
    pub(super) fn observe_flags(&mut self, flags: u32, now: Instant) {
        self.server.observe_unit_flags(flags);
        if let Some(trip) = self.trip.as_mut() {
            if flags & TAXI_UNIT_FLAG != 0 {
                trip.seen_flight = true;
            } else if !trip.accepted
                && !trip.seen_flight
                && trip.spline.is_none()
                && now >= trip.request_deadline
            {
                // A fresh explicit ground flag after no reply allows ordinary work.
                self.trip = None;
            }
        }
    }
    pub(super) fn observe_spline(
        &mut self,
        opcode: u32,
        body: &[u8],
        player: Option<EntityId>,
        now: Instant,
    ) {
        let Some(trip) = self.trip.as_mut() else {
            return;
        };
        if !matches!(opcode, 0x00dd | 0x02ae) || player != Some(trip.player) {
            return;
        }
        let mut cursor = 0;
        if read_packed_guid(body, &mut cursor) != Some(trip.player.0) {
            return;
        }
        // Never accept a transport-relative or unsupported spline for this trip.
        let parsed = (opcode == 0x00dd)
            .then(|| parse_spline(body, trip.player))
            .flatten();
        match parsed {
            Some(ServerSpline::Flight(spline))
                if spline.start.distance(trip.from.point) <= START_TOLERANCE
                    && spline.end.distance(trip.landing.point) <= END_TOLERANCE =>
            {
                if trip.sent_completion || trip.invalid_spline {
                    return;
                }
                if let Some((old, _)) = trip.spline {
                    if old == spline {
                        return;
                    }
                    // Direct same-map only: do not reinterpret split/replaced flight geometry.
                    trip.invalid_spline = true;
                    trip.spline = None;
                    return;
                }
                trip.spline = Some((
                    spline,
                    now + Duration::from_millis(u64::from(spline.duration_ms)) + SETTLE,
                ));
            }
            Some(ServerSpline::Stop(point))
                if trip.spline.is_none()
                    && !trip.seen_flight
                    && point.distance(trip.from.point) <= START_TOLERANCE => {}
            Some(ServerSpline::Stop(point))
                if point.distance(trip.landing.point) <= END_TOLERANCE =>
            {
                let orientation = trip
                    .spline
                    .and_then(|(s, _)| s.facing)
                    .unwrap_or(trip.from.orientation);
                trip.terminal = Some(WorldPosition {
                    point,
                    orientation,
                    ..trip.landing
                });
                // A terminal stop is authoritative positional evidence, but is
                // not proof that the server has removed the taxi flag. Keep the
                // bounded timer if the server still expects normal completion.
            }
            _ => {
                trip.invalid_spline = true;
                trip.spline = None;
            }
        }
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        let t = self.trip.as_ref()?;
        if !t.accepted && !t.request_expired && !t.seen_flight {
            return Some(t.request_deadline);
        }
        if t.accepted
            && t.seen_flight
            && self.server.in_flight
            && !t.invalid_spline
            && !t.sent_completion
        {
            return t.spline.map(|(_, at)| at);
        }
        None
    }
    pub(super) fn suspend_completion(&mut self) {
        if let Some(t) = self.trip.as_mut() {
            t.invalid_spline = true;
            t.spline = None;
            t.request_expired = true;
            t.terminal = None;
        }
    }
    pub(super) fn service_deadline(
        &mut self,
        now: Instant,
        player: Option<EntityId>,
        owner: OwnershipSnapshot,
        world: u64,
        clock: &mut MovementClock,
    ) -> Option<ClientFrame> {
        let t = self.trip.as_mut()?;
        if !t.accepted && now >= t.request_deadline {
            t.request_expired = true;
            return None;
        }
        let (spline, deadline) = t.spline?;
        if now < deadline
            || !t.accepted
            || !t.seen_flight
            || !self.server.in_flight
            || t.invalid_spline
            || t.sent_completion
        {
            return None;
        }
        if player != Some(t.player)
            || owner.attended_control != AttendedControlState::Unattended
            || !t.dispatch.is_current(owner, world)
        {
            t.invalid_spline = true;
            t.spline = None;
            return None;
        }
        // Standard completion of the exact server-authored spline, after its full
        // duration. Do not publish this endpoint as an authoritative position.
        let mut body = encode_simple_movement(
            t.player,
            0,
            clock.next_timestamp(),
            spline.end,
            spline.facing.unwrap_or(t.from.orientation),
        );
        body.extend_from_slice(&spline.id.to_le_bytes());
        t.sent_completion = true;
        Some(ClientFrame {
            opcode: wow_world_messages::wrath::CMSG_MOVE_SPLINE_DONE::OPCODE,
            body,
        })
    }
    fn grounded(&self, flags: u32) -> bool {
        !self.server.blocks_commands()
            && !has_movement_flags(flags)
            && wow_policy::travel::surface_safety(Some(flags), None)
                != wow_policy::travel::SurfaceSafety::Unsafe
    }
    pub(super) fn confirmed_terminal(
        &mut self,
        _position: Option<WorldPosition>,
        flags: u32,
    ) -> Option<WorldPosition> {
        if !self.grounded(flags) {
            return None;
        }
        let t = self.trip.as_mut()?;
        if !t.seen_flight {
            return None;
        }
        t.terminal.take()
    }
    pub(super) fn release_if_grounded(
        &mut self,
        position: Option<WorldPosition>,
        flags: u32,
        no_controlled_mover: bool,
    ) {
        if !no_controlled_mover || !self.grounded(flags) {
            return;
        }
        if self.trip.as_ref().is_some_and(|t| {
            t.seen_flight
                && position.is_some_and(|pos| {
                    pos.map == t.landing.map && pos.point.distance(t.landing.point) <= END_TOLERANCE
                })
        }) {
            self.trip = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ownership::{AccountAttendance, ControlMode, SessionPhase};
    use wow_domain::{MovementEpoch, OwnershipGeneration};
    const PLAYER: EntityId = EntityId(10);
    const NPC: EntityId = EntityId(11);
    const WORLD: u64 = 7;

    fn owner() -> OwnershipSnapshot {
        OwnershipSnapshot {
            mode: ControlMode::Bot,
            requested: ControlMode::Bot,
            phase: SessionPhase::Bot,
            attendance: AccountAttendance::Unattended,
            attended_control: AttendedControlState::Unattended,
            generation: OwnershipGeneration(1),
            movement_epoch: MovementEpoch(2),
            manual_input_revision: 0,
        }
    }
    fn dispatch(command: GameplayCommand) -> GameplayDispatch {
        let owner = owner();
        GameplayDispatch::BotAction {
            writer: crate::configured_session::WriterSessionId(1),
            admission: None,
            command,
            action_id: None,
            owned_stop_scope: None,
            generation: owner.generation,
            movement_epoch: owner.movement_epoch,
            sequence: 1,
            world_generation: WORLD,
        }
    }
    fn fixture() -> (HeadlessTaxi, WorldPosition, WorldPosition, Instant) {
        let catalog = direct_taxi_catalog();
        let from = catalog.node(2).unwrap();
        let to = catalog.node(4).unwrap();
        let mut t = HeadlessTaxi::default();
        let now = Instant::now();
        let menu = dispatch(GameplayCommand::TaxiMenu { flightmaster: NPC });
        let activate = dispatch(GameplayCommand::TaxiActivate {
            flightmaster: NPC,
            source: 2,
            destination: 4,
            goal: to,
        });
        assert!(!t.can_dispatch(&activate, Some(PLAYER), Some(from), owner(), WORLD));
        assert!(t.can_dispatch(&menu, Some(PLAYER), Some(from), owner(), WORLD));
        t.dispatched(&menu, Some(PLAYER), Some(from), now);
        t.observe(
            &ProtocolObservation::TaxiMenu(TaxiMenu {
                flightmaster: NPC,
                source: 2,
                known_nodes: vec![2, 4],
            }),
            now,
        );
        assert!(t.can_dispatch(&activate, Some(PLAYER), Some(from), owner(), WORLD));
        t.dispatched(&activate, Some(PLAYER), Some(from), now);
        assert!(t.blocks_commands());
        (t, from, to, now)
    }
    // Synthetic normal server fixture, no socket or server involved.
    fn point_bytes(body: &mut Vec<u8>, point: Vec3) {
        for coordinate in [point.x, point.y, point.z] {
            body.extend_from_slice(&coordinate.to_le_bytes());
        }
    }
    fn packet(player: EntityId, start: Vec3, end: Option<Vec3>, duration: u32) -> Vec<u8> {
        let mut body = Vec::new();
        super::super::gameplay::push_packed_guid(&mut body, player);
        body.push(0);
        point_bytes(&mut body, start);
        body.extend_from_slice(&55_u32.to_le_bytes());
        body.push(if end.is_some() { 0 } else { 1 });
        if let Some(end) = end {
            body.extend_from_slice(&0x2000_u32.to_le_bytes());
            body.extend_from_slice(&duration.to_le_bytes());
            body.extend_from_slice(&1_u32.to_le_bytes());
            point_bytes(&mut body, end);
        }
        body
    }
    #[test]
    fn headless_completion_waits_for_accepted_owned_spline_and_full_duration_once() {
        let (mut t, from, landing, now) = fixture();
        let flight = packet(PLAYER, from.point, Some(landing.point), 2_000);
        let mut clock = MovementClock::default();
        // A terminal stop at the departure point during preparation is not a flight.
        t.observe_spline(
            0xdd,
            &packet(PLAYER, from.point, None, 0),
            Some(PLAYER),
            now,
        );
        t.observe_spline(0xdd, &flight, Some(PLAYER), now);
        assert!(
            t.service_deadline(
                now + Duration::from_secs(3),
                Some(PLAYER),
                owner(),
                WORLD,
                &mut clock
            )
            .is_none()
        );
        t.observe(
            &ProtocolObservation::TaxiActivationReply { accepted: true },
            now,
        );
        assert!(
            t.deadline().is_none(),
            "no completion until server confirms taxi unit flag"
        );
        t.observe_flags(TAXI_UNIT_FLAG, now);
        let when = t.deadline().unwrap();
        assert_eq!(when, now + Duration::from_secs(2) + SETTLE);
        // Repeated same spline cannot restart the server clock or queue duplicate completion.
        t.observe_spline(
            0xdd,
            &flight,
            Some(PLAYER),
            now + Duration::from_millis(500),
        );
        assert_eq!(t.deadline(), Some(when));
        assert!(
            t.service_deadline(
                when - Duration::from_millis(1),
                Some(PLAYER),
                owner(),
                WORLD,
                &mut clock
            )
            .is_none()
        );
        let frame = t
            .service_deadline(when, Some(PLAYER), owner(), WORLD, &mut clock)
            .expect("normal completed spline acknowledgement");
        assert_eq!(
            frame.opcode,
            wow_world_messages::wrath::CMSG_MOVE_SPLINE_DONE::OPCODE
        );
        assert_eq!(&frame.body[frame.body.len() - 4..], &55_u32.to_le_bytes());
        assert!(
            t.service_deadline(
                when + Duration::from_secs(1),
                Some(PLAYER),
                owner(),
                WORLD,
                &mut clock
            )
            .is_none()
        );
        assert!(
            t.blocks_commands(),
            "completion send is not grounded arrival"
        );
    }
    #[test]
    fn headless_completion_rejects_unmatched_or_stale_flight_evidence() {
        for case in [
            "foreign",
            "wrong_landing",
            "transport",
            "truncated",
            "replacement",
            "epoch",
            "world",
        ] {
            let (mut t, from, landing, now) = fixture();
            t.observe(
                &ProtocolObservation::TaxiActivationReply { accepted: true },
                now,
            );
            t.observe_flags(TAXI_UNIT_FLAG, now);
            let mut flight = packet(
                if case == "foreign" {
                    EntityId(99)
                } else {
                    PLAYER
                },
                from.point,
                Some(if case == "wrong_landing" {
                    from.point
                } else {
                    landing.point
                }),
                2_000,
            );
            if case == "truncated" {
                flight.pop();
            }
            t.observe_spline(
                if case == "transport" { 0x02ae } else { 0xdd },
                &flight,
                Some(PLAYER),
                now,
            );
            if case == "replacement" {
                t.observe_spline(
                    0xdd,
                    &packet(PLAYER, from.point, Some(landing.point), 1_000),
                    Some(PLAYER),
                    now,
                );
            }
            let mut owner = owner();
            if case == "epoch" {
                owner.movement_epoch = MovementEpoch(3);
            }
            assert!(
                t.service_deadline(
                    now + Duration::from_secs(4),
                    Some(PLAYER),
                    owner,
                    if case == "world" { WORLD + 1 } else { WORLD },
                    &mut MovementClock::default()
                )
                .is_none(),
                "{case}"
            );
            assert!(
                t.blocks_commands(),
                "{case}: require server-confirmed landing before resuming"
            );
        }
    }
    #[test]
    fn server_stop_and_grounded_landing_release_without_claiming_prediction() {
        let (mut t, from, landing, now) = fixture();
        t.observe(
            &ProtocolObservation::TaxiActivationReply { accepted: true },
            now,
        );
        t.observe_flags(TAXI_UNIT_FLAG, now);
        t.observe_spline(
            0xdd,
            &packet(PLAYER, from.point, Some(landing.point), 2_000),
            Some(PLAYER),
            now,
        );
        t.observe_spline(
            0xdd,
            &packet(PLAYER, landing.point, None, 0),
            Some(PLAYER),
            now + Duration::from_secs(2),
        );
        assert!(t.confirmed_terminal(Some(from), 0).is_none());
        assert!(t.blocks_commands());
        t.observe_flags(0, now + Duration::from_secs(2));
        assert_eq!(
            t.confirmed_terminal(Some(from), 0).unwrap().point,
            landing.point
        );
        t.release_if_grounded(Some(from), 0, true);
        assert!(t.blocks_commands());
        t.release_if_grounded(Some(landing), 0, true);
        assert!(!t.blocks_commands());
    }
    #[test]
    fn terminal_stop_does_not_accelerate_a_still_active_server_flight() {
        let (mut t, from, landing, now) = fixture();
        t.observe(
            &ProtocolObservation::TaxiActivationReply { accepted: true },
            now,
        );
        t.observe_flags(TAXI_UNIT_FLAG, now);
        t.observe_spline(
            0xdd,
            &packet(PLAYER, from.point, Some(landing.point), 2_000),
            Some(PLAYER),
            now,
        );
        let when = t.deadline().unwrap();
        t.observe_spline(
            0xdd,
            &packet(PLAYER, landing.point, None, 0),
            Some(PLAYER),
            now + Duration::from_secs(1),
        );
        assert!(
            t.service_deadline(
                now + Duration::from_secs(1),
                Some(PLAYER),
                owner(),
                WORLD,
                &mut MovementClock::default()
            )
            .is_none()
        );
        assert!(
            t.service_deadline(
                when,
                Some(PLAYER),
                owner(),
                WORLD,
                &mut MovementClock::default()
            )
            .is_some()
        );
        assert!(t.blocks_commands());
    }

    #[test]
    fn rejected_or_unanswered_activation_never_synthesizes_completion() {
        let (mut t, _, _, now) = fixture();
        t.observe(
            &ProtocolObservation::TaxiActivationReply { accepted: false },
            now,
        );
        assert!(!t.blocks_commands());
        let (mut t, _, _, _now) = fixture();
        let deadline = t.deadline().unwrap();
        assert!(
            t.service_deadline(
                deadline,
                Some(PLAYER),
                owner(),
                WORLD,
                &mut MovementClock::default()
            )
            .is_none()
        );
        assert!(
            t.blocks_commands(),
            "request timeout alone is not a ground confirmation"
        );
        t.observe_flags(0, deadline + Duration::from_millis(1));
        assert!(!t.blocks_commands());
        assert!(t.deadline().is_none());
    }
}
