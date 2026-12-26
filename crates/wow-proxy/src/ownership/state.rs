use wow_domain::{MovementEpoch, OwnershipGeneration};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlMode {
    Bot,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientKind {
    Bot,
    Player,
}

impl ControlMode {
    pub fn owns(self, source: ClientKind) -> bool {
        matches!(
            (self, source),
            (Self::Bot, ClientKind::Bot) | (Self::Manual, ClientKind::Player)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPhase {
    Bot,
    TakingManual,
    Manual,
    TakingBot,
    ReconnectingBot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountAttendance {
    Unattended,
    PlayerPresent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttendedControlState {
    Unattended,
    PlayerAttachedManualOff,
    PlayerAttachedBotOn,
    PlayerAttachedBotOnUserMoving,
    ReclaimingAfterPlayerLogout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransitionTicket {
    pub generation: OwnershipGeneration,
    pub target: ControlMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnershipSnapshot {
    pub mode: ControlMode,
    pub requested: ControlMode,
    pub phase: SessionPhase,
    pub attendance: AccountAttendance,
    pub attended_control: AttendedControlState,
    pub generation: OwnershipGeneration,
    pub movement_epoch: MovementEpoch,
    pub manual_input_revision: u64,
}

impl OwnershipSnapshot {
    pub fn transitioning(self) -> bool {
        matches!(
            self.phase,
            SessionPhase::TakingManual | SessionPhase::TakingBot | SessionPhase::ReconnectingBot
        )
    }
    pub fn ticket(self) -> TransitionTicket {
        TransitionTicket {
            generation: self.generation,
            target: self.requested,
        }
    }
    pub fn permits(self, source: ClientKind) -> bool {
        if self.transitioning() {
            return false;
        }
        match self.attended_control {
            AttendedControlState::PlayerAttachedManualOff
            | AttendedControlState::PlayerAttachedBotOnUserMoving => source == ClientKind::Player,
            AttendedControlState::PlayerAttachedBotOn => source == ClientKind::Bot,
            AttendedControlState::ReclaimingAfterPlayerLogout => false,
            AttendedControlState::Unattended => self.mode.owns(source),
        }
    }
    pub fn player_present(self) -> bool {
        self.attendance == AccountAttendance::PlayerPresent
    }
    pub fn bot_allowed(self) -> bool {
        self.permits(ClientKind::Bot)
    }

    /// Whether the session still has bot assistance enabled, including while
    /// the player temporarily owns movement after taking control.
    pub fn bot_assistance_armed(self) -> bool {
        self.requested == ControlMode::Bot
            && !self.transitioning()
            && !matches!(
                self.attended_control,
                AttendedControlState::PlayerAttachedManualOff
                    | AttendedControlState::ReclaimingAfterPlayerLogout
            )
    }
}

pub struct AccountOwnership {
    state: OwnershipSnapshot,
}

impl AccountOwnership {
    pub fn new(mode: ControlMode) -> Self {
        Self {
            state: OwnershipSnapshot {
                mode,
                requested: mode,
                phase: if mode == ControlMode::Bot {
                    SessionPhase::Bot
                } else {
                    SessionPhase::Manual
                },
                attendance: AccountAttendance::Unattended,
                attended_control: AttendedControlState::Unattended,
                generation: OwnershipGeneration::ZERO,
                movement_epoch: MovementEpoch(1),
                manual_input_revision: 0,
            },
        }
    }
    pub fn snapshot(&self) -> OwnershipSnapshot {
        self.state
    }
    pub fn fence_movement(&mut self) {
        self.state.movement_epoch = self.state.movement_epoch.next();
    }
    fn advance_generation(&mut self) {
        self.state.generation = self.state.generation.next();
        self.fence_movement();
    }

    pub fn player_attached_manual_off(&mut self) {
        self.advance_generation();
        self.state.mode = ControlMode::Manual;
        self.state.requested = ControlMode::Manual;
        self.state.phase = SessionPhase::Manual;
        self.state.attendance = AccountAttendance::PlayerPresent;
        self.state.attended_control = AttendedControlState::PlayerAttachedManualOff;
    }
    pub fn player_attached_bot_on(&mut self) {
        self.advance_generation();
        self.state.mode = ControlMode::Bot;
        self.state.requested = ControlMode::Bot;
        self.state.phase = SessionPhase::Bot;
        self.state.attendance = AccountAttendance::PlayerPresent;
        self.state.attended_control = AttendedControlState::PlayerAttachedBotOn;
    }
    pub fn player_logout_reclaiming(&mut self, request_reclaim: bool) {
        self.advance_generation();
        self.state.mode = ControlMode::Manual;
        self.state.requested = if request_reclaim {
            ControlMode::Bot
        } else {
            ControlMode::Manual
        };
        self.state.phase = SessionPhase::Manual;
        self.state.attendance = AccountAttendance::PlayerPresent;
        self.state.attended_control = AttendedControlState::ReclaimingAfterPlayerLogout;
    }
    pub fn player_logout_no_bot(&mut self) {
        self.advance_generation();
        self.state.mode = ControlMode::Manual;
        self.state.requested = ControlMode::Manual;
        self.state.phase = SessionPhase::Manual;
        self.state.attendance = AccountAttendance::Unattended;
        self.state.attended_control = AttendedControlState::Unattended;
    }
    pub fn player_movement_takeover(&mut self) {
        self.advance_generation();
        self.state.mode = ControlMode::Manual;
        self.state.requested = ControlMode::Bot;
        self.state.phase = SessionPhase::Manual;
        self.state.attendance = AccountAttendance::PlayerPresent;
        self.state.attended_control = AttendedControlState::PlayerAttachedBotOnUserMoving;
    }
    pub fn begin(&mut self, target: ControlMode) -> TransitionTicket {
        self.advance_generation();
        self.state.requested = target;
        self.state.phase = if target == ControlMode::Manual {
            SessionPhase::TakingManual
        } else {
            SessionPhase::TakingBot
        };
        if self.state.attendance == AccountAttendance::PlayerPresent
            && self.state.attended_control != AttendedControlState::ReclaimingAfterPlayerLogout
        {
            self.state.attended_control = if target == ControlMode::Bot {
                AttendedControlState::PlayerAttachedBotOn
            } else {
                AttendedControlState::PlayerAttachedManualOff
            };
        }
        self.state.ticket()
    }
    pub fn reconnect(&mut self) -> TransitionTicket {
        let t = self.begin(ControlMode::Bot);
        self.state.phase = SessionPhase::ReconnectingBot;
        t
    }
    pub fn is_current(&self, ticket: TransitionTicket) -> bool {
        self.state.transitioning() && self.state.ticket() == ticket
    }
    pub fn commit(&mut self, ticket: TransitionTicket) -> bool {
        if !self.is_current(ticket) {
            return false;
        }
        self.state.mode = ticket.target;
        self.state.phase = if ticket.target == ControlMode::Bot {
            SessionPhase::Bot
        } else {
            SessionPhase::Manual
        };
        if self.state.attended_control == AttendedControlState::ReclaimingAfterPlayerLogout {
            self.state.attendance = AccountAttendance::Unattended;
            self.state.attended_control = AttendedControlState::Unattended;
        } else if self.state.attendance == AccountAttendance::PlayerPresent {
            self.state.attended_control = if ticket.target == ControlMode::Bot {
                AttendedControlState::PlayerAttachedBotOn
            } else {
                AttendedControlState::PlayerAttachedManualOff
            };
        }
        true
    }
    pub fn fail(&mut self, ticket: TransitionTicket) -> bool {
        if !self.is_current(ticket) {
            return false;
        }
        self.force_manual();
        true
    }
    pub fn force_manual(&mut self) {
        let t = self.begin(ControlMode::Manual);
        let _ = self.commit(t);
    }
}

impl Default for AccountOwnership {
    fn default() -> Self {
        Self::new(ControlMode::Bot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transition_fences_both_sources_and_stale_ticket_cannot_commit() {
        let mut o = AccountOwnership::default();
        let a = o.begin(ControlMode::Manual);
        assert!(!o.snapshot().permits(ClientKind::Bot));
        assert!(!o.snapshot().permits(ClientKind::Player));
        assert!(!o.snapshot().bot_allowed());
        let b = o.begin(ControlMode::Manual);
        assert_ne!(a.generation, b.generation);
        let current = o.snapshot();
        assert!(!o.commit(a));
        assert!(!o.fail(a));
        assert_eq!(o.snapshot(), current);
        assert!(o.commit(b));
        let committed = o.snapshot();
        assert!(!o.commit(b));
        assert!(!o.fail(b));
        assert_eq!(o.snapshot(), committed);
        assert!(committed.permits(ClientKind::Player));
    }

    #[test]
    fn reported_bot_authority_stays_fenced_during_handoff_and_reconnect() {
        for attended in [false, true] {
            let mut ownership = AccountOwnership::default();
            if attended {
                ownership.player_attached_bot_on();
            }
            let manual = ownership.begin(ControlMode::Manual);
            let snapshot = ownership.snapshot();
            assert!(snapshot.transitioning());
            assert!(!snapshot.bot_allowed());
            assert!(!snapshot.permits(ClientKind::Player));
            assert!(ownership.commit(manual));

            let bot = ownership.begin(ControlMode::Bot);
            let snapshot = ownership.snapshot();
            assert!(snapshot.transitioning());
            assert!(!snapshot.bot_allowed());
            assert!(!snapshot.permits(ClientKind::Player));
            assert!(ownership.fail(bot));
            assert!(!ownership.snapshot().bot_allowed());

            let reconnect = ownership.reconnect();
            let snapshot = ownership.snapshot();
            assert!(snapshot.transitioning());
            assert!(!snapshot.bot_allowed());
            assert!(!snapshot.permits(ClientKind::Player));
            assert!(ownership.fail(reconnect));
            assert!(!ownership.snapshot().bot_allowed());
        }
    }

    #[test]
    fn bot_assistance_remains_armed_during_player_movement_takeover_until_bot_off() {
        let mut ownership = AccountOwnership::default();
        ownership.player_attached_bot_on();
        assert!(ownership.snapshot().bot_assistance_armed());
        ownership.player_movement_takeover();
        assert!(!ownership.snapshot().bot_allowed());
        assert!(ownership.snapshot().bot_assistance_armed());

        let ticket = ownership.begin(ControlMode::Manual);
        assert!(ownership.commit(ticket));
        assert!(!ownership.snapshot().bot_assistance_armed());
    }
}
