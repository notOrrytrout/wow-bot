use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

const PLAYER_DIRECTION_PAIRS: [u32; 5] = [0x3, 0xC, 0x30, 0xC0, 0x00C0_0000];

pub(crate) fn conflicting_player_directions(flags: u32) -> bool {
    for pair in PLAYER_DIRECTION_PAIRS {
        if flags & pair == pair {
            return true;
        }
    }
    false
}

/// Continue an already-open manual window. This cannot initiate takeover:
/// only a validated player frame accepted by the bridge calls this helper.
/// A direction held against an obstacle can produce no displacement.
pub(crate) fn refresh_player_movement_grace(
    player_already_controls: bool,
    position_changed: bool,
    heartbeat: bool,
    flags: u32,
) -> bool {
    const ROOTED_OR_UNSUPPORTED: u32 = 0x0000_0800 | 0x8000_0000;
    player_already_controls
        && (position_changed
            || (heartbeat
                && flags & ROOTED_OR_UNSUPPORTED == 0
                && !conflicting_player_directions(flags)
                && PLAYER_DIRECTION_PAIRS.iter().any(|&pair| flags & pair != 0)))
}

#[derive(Clone, Debug)]
pub enum PlayerEvent {
    Attached { connection: u64 },
    Detached { connection: u64 },
    Moved { at: Instant },
    ChannelActivity { until: Instant },
    Command(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelHold {
    Until(Instant),
    UntilRealmEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastActivity {
    CastUntil(Instant),
    Interrupted,
    ChannelStart(ChannelHold),
    ChannelUpdate(Option<ChannelHold>),
}

#[derive(Clone, Debug)]
pub struct PlayerPresence {
    connections: BTreeSet<u64>,
    newest_connection: Option<u64>,
    pub last_movement: Option<Instant>,
    cast_until: Option<Instant>,
    channel: Option<ChannelHold>,
    pub idle_resume_armed: bool,
    pub explicit_manual_off: bool,
    pub operator_manual_off: bool,
    pub idle_window: Duration,
}
impl PlayerPresence {
    pub fn new(idle_window: Duration) -> Self {
        Self {
            connections: BTreeSet::new(),
            newest_connection: None,
            last_movement: None,
            cast_until: None,
            channel: None,
            idle_resume_armed: false,
            explicit_manual_off: false,
            operator_manual_off: false,
            idle_window,
        }
    }
    pub fn attach(&mut self, id: u64) {
        self.connections.insert(id);
        self.newest_connection = Some(self.newest_connection.map_or(id, |current| current.max(id)));
    }
    pub fn detach(&mut self, id: u64) -> bool {
        self.connections.remove(&id) && self.connections.is_empty()
    }
    pub fn is_current(&self, id: u64) -> bool {
        self.newest_connection == Some(id) && self.connections.contains(&id)
    }
    pub fn count(&self) -> usize {
        self.connections.len()
    }
    pub fn moved(&mut self, now: Instant) {
        self.last_movement = Some(now);
        if !self.explicit_manual_off {
            self.idle_resume_armed = true;
        }
    }
    pub fn bot_on(&mut self) {
        self.operator_manual_off = false;
        self.explicit_manual_off = false;
        self.idle_resume_armed = true;
    }
    pub fn bot_off(&mut self) {
        self.operator_manual_off = true;
        self.enter_attended_manual();
    }
    pub fn enter_attended_manual(&mut self) {
        self.clear_cast_holds();
        self.explicit_manual_off = true;
        self.idle_resume_armed = false;
    }
    pub(super) fn observe_cast(&mut self, activity: CastActivity) {
        match activity {
            CastActivity::CastUntil(end) => {
                self.cast_until = Some(self.cast_until.map_or(end, |old| end.max(old)));
            }
            CastActivity::Interrupted => self.cast_until = None,
            CastActivity::ChannelStart(hold) => self.channel = Some(hold),
            // The ordered realm stream reports this caster's one channel.
            // An update cannot start a hold or clear an ordinary cast.
            CastActivity::ChannelUpdate(hold) if self.channel.is_some() => self.channel = hold,
            CastActivity::ChannelUpdate(_) => {}
        }
    }
    pub(super) fn clear_cast_holds(&mut self) {
        self.cast_until = None;
        self.channel = None;
    }
    pub fn resume_deadline(&self) -> Option<Instant> {
        if !self.idle_resume_armed || self.explicit_manual_off {
            return None;
        }
        let input_idle = self.last_movement?.checked_add(self.idle_window)?;
        let deadline = self
            .cast_until
            .map_or(input_idle, |end| end.max(input_idle));
        match self.channel {
            Some(ChannelHold::UntilRealmEnd) => None,
            Some(ChannelHold::Until(end)) => Some(deadline.max(end)),
            None => Some(deadline),
        }
    }
    pub fn should_resume(&self, now: Instant) -> bool {
        self.resume_deadline()
            .is_some_and(|deadline| now >= deadline)
    }
    pub fn resumed(&mut self) {
        self.idle_resume_armed = false;
        self.clear_cast_holds();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicts_require_both_bits_of_the_same_direction_pair() {
        for pair in [0x03_u32, 0x0c, 0x30, 0xc0, 0xc0_0000] {
            let low = 1 << pair.trailing_zeros();
            assert!(!conflicting_player_directions(low));
            assert!(!conflicting_player_directions(pair ^ low));
            assert!(conflicting_player_directions(pair | 0x100));
        }
        assert!(!conflicting_player_directions(0x40_0055));
    }

    #[test]
    fn held_direction_without_displacement_preserves_manual_control_until_idle() {
        let started = Instant::now();
        let idle = Duration::from_secs(2);
        let mut player = PlayerPresence::new(idle);
        player.bot_on();
        player.moved(started); // explicit, separately validated takeover
        let held_at = started + Duration::from_millis(1750);
        if refresh_player_movement_grace(true, false, true, 0x01) {
            player.moved(held_at);
        }
        assert!(!player.should_resume(started + idle));

        // A resting heartbeat doesn't postpone the newly extended deadline.
        assert!(!refresh_player_movement_grace(true, false, true, 0));
        assert!(player.should_resume(held_at + idle));
    }

    #[test]
    fn holding_feedback_does_not_take_control_or_accept_impossible_directions() {
        assert!(!refresh_player_movement_grace(false, true, true, 0x01));
        assert!(!refresh_player_movement_grace(true, false, false, 0x01));
        assert!(!refresh_player_movement_grace(true, false, true, 0x03));
        assert!(!refresh_player_movement_grace(true, false, true, 0x0801));
        assert!(!refresh_player_movement_grace(true, false, true, 0x1000));
        assert!(refresh_player_movement_grace(true, true, false, 0));
    }

    #[test]
    fn ordinary_interrupt_does_not_clear_manual_off_idle_or_channel() {
        let now = Instant::now();
        let mut player = PlayerPresence::new(Duration::from_secs(2));
        player.moved(now);
        player.observe_cast(CastActivity::CastUntil(now + Duration::from_millis(3500)));
        assert!(!player.should_resume(now + Duration::from_millis(3100)));
        player.observe_cast(CastActivity::ChannelStart(ChannelHold::UntilRealmEnd));
        player.observe_cast(CastActivity::Interrupted);
        assert!(!player.should_resume(now + Duration::from_secs(10)));
        player.observe_cast(CastActivity::ChannelUpdate(None));
        assert!(!player.should_resume(now + Duration::from_secs(1)));
        assert!(player.should_resume(now + Duration::from_secs(2)));
        player.bot_off();
        player.observe_cast(CastActivity::Interrupted);
        assert!(!player.should_resume(now + Duration::from_secs(10)));
    }

    #[test]
    fn only_armed_input_can_resume_after_idle_and_channel_end() {
        let now = Instant::now();
        let mut player = PlayerPresence::new(Duration::from_secs(2));
        player.bot_on();
        assert!(!player.should_resume(now + Duration::from_secs(60)));
        player.moved(now);
        let end = now + Duration::from_secs(5);
        player.observe_cast(CastActivity::CastUntil(end));
        player.observe_cast(CastActivity::ChannelStart(ChannelHold::UntilRealmEnd));
        assert!(!player.should_resume(end + Duration::from_secs(60)));
        player.observe_cast(CastActivity::ChannelUpdate(None));
        assert!(!player.should_resume(end - Duration::from_millis(1)));
        assert!(player.should_resume(end));
        player.bot_off();
        player.moved(end);
        assert!(!player.should_resume(end + Duration::from_secs(60)));
    }
}
