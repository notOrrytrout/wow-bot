use super::*;
use wow_policy::dialogue::social::{self, SocialChannel, SocialReplyContext};

const SOCIAL_REPLY_COOLDOWN: Duration = Duration::from_secs(30);

impl LaneEngine {
    pub(super) async fn reply_to_social_chat(
        &mut self,
        sender: EntityId,
        character_name: &str,
        channel: u8,
        text: &str,
    ) -> bool {
        let now = Instant::now();
        let state = &self.state.authoritative;
        let Some(player) = state.session.character_guid.map(EntityId) else {
            return true;
        };
        if sender == player
            || text.len() > 256
            || self.state.activation != ActivationStage::Act
            || !self.state.runnable()
            || !self.state.mission.permissions.contains(PermissionSet::CHAT)
            || self
                .last_social_reply
                .is_some_and(|last| now.saturating_duration_since(last) < SOCIAL_REPLY_COOLDOWN)
        {
            return true;
        }
        let channel = match channel {
            1 => SocialChannel::Say,
            2 | 3
                if state.group.lifecycle == wow_state::group::GroupLifecycle::Active
                    && (channel != 3 || state.group.raid)
                    && state
                        .group
                        .members
                        .iter()
                        .any(|member| member.entity == sender && member.online) =>
            {
                if channel == 2 {
                    SocialChannel::Party
                } else {
                    SocialChannel::Raid
                }
            }
            _ => return true,
        };
        let is_busy = self.pending_movement.is_some()
            || self.pending_facing.is_some()
            || self.pending_dismount.is_some()
            || self.pending_debug.is_some()
            || self.pending_quest_action.is_some()
            || self.pending_accept.is_some()
            || self.pending_turn_in.is_some()
            || self.pending_giver_interaction.is_some()
            || self.active_player_recovery.is_some()
            || !self.post_combat_loot.is_empty()
            || state.active_casts.contains_key(&player)
            || state.control.mover.is_some()
            || state.position.moving
            || self.last_wait_reason.is_none();
        let Some(command) = social::reply(SocialReplyContext {
            channel,
            sender: None,
            message: text,
            bot_name: character_name,
            personality: "",
            owned: true, // PLAYER_CONTROL in runnable() and the dispatch ownership fence.
            logged_in: state.session.in_world,
            alive: self.player_life_status() == PlayerLifeStatus::Alive,
            in_combat: state.entities.0.get(&player).and_then(|e| e.in_combat()) != Some(false)
                || wow_policy::combat::engagement::survival_attacker(&Snapshot::from_state(state))
                    .is_some(),
            idle: !is_busy,
            last_reply_ago: self
                .last_social_reply
                .map(|last| now.saturating_duration_since(last)),
            cooldown: SOCIAL_REPLY_COOLDOWN,
        }) else {
            return true;
        };
        let action = ProposedAction {
            id: ActionId(self.next_action),
            task: TaskId(self.next_task),
            origin: PlanOrigin::Dialogue,
            stamp: self.state.stamp(),
            command,
        };
        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        let running = self.submit(action).await;
        if self.last_dispatch == DispatchOutcome::Sent {
            self.last_social_reply = Some(now);
        }
        running
    }
}
