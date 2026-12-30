use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use wow_domain::EntityId;

/// Maximum age for using an observed server threat sample in a decision.
pub const GROUP_THREAT_MAX_AGE_MS: u64 = 2500;

/// Group loot settings received in the authoritative group roster packet.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum GroupLootMethod {
    Unknown(u8),
    FreeForAll,
    RoundRobin,
    MasterLoot,
    GroupLoot,
    NeedBeforeGreed,
}

impl GroupLootMethod {
    pub const fn from_wire(value: u8) -> Self {
        match value {
            0 => Self::FreeForAll,
            1 => Self::RoundRobin,
            2 => Self::MasterLoot,
            3 => Self::GroupLoot,
            4 => Self::NeedBeforeGreed,
            value => Self::Unknown(value),
        }
    }
}

/// A live request from SMSG_LOOT_START_ROLL.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GroupLootRollRequest {
    pub item: EntityId,
    pub map_id: u32,
    pub item_slot: u32,
    pub item_id: u32,
    pub item_count: u32,
    pub countdown_ms: u32,
    pub vote_mask: u8,
}

impl GroupLootRollRequest {
    pub const fn allows(&self, vote: u8) -> bool {
        vote < 8 && self.vote_mask & (1 << vote) != 0
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GroupMember {
    pub entity: EntityId,
    pub name: String,
    pub role: Option<String>,
    pub online: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObservedGroupRoster {
    #[serde(default)]
    pub self_role: Option<String>,
    pub group: EntityId,
    pub counter: u32,
    pub leader: EntityId,
    pub raid: bool,
    pub members: Vec<GroupMember>,
    pub loot_method: GroupLootMethod,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObservedThreatTable {
    pub observed_at_ms: u64,
    pub entries_x100: BTreeMap<EntityId, u32>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum GroupLifecycle {
    #[default]
    Solo,
    Forming,
    Active,
    Leaving,
    /// Roster evidence was invalidated; not confirmed solo.
    Unknown,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GroupState {
    #[serde(default)]
    pub self_role: Option<String>,
    pub generation: u64,
    pub members: Vec<GroupMember>,
    pub leader: Option<EntityId>,
    pub raid: bool,
    pub lifecycle: GroupLifecycle,
    pub encounter_target: Option<EntityId>,
    #[serde(default)]
    pub roster_identity: Option<(EntityId, u32)>,
    /// Last confirmed leave, independent of the currently active roster.
    #[serde(default)]
    pub departed_roster: Option<(EntityId, u32)>,
    #[serde(default)]
    pub observed_threat: BTreeMap<EntityId, ObservedThreatTable>,
    #[serde(default)]
    pub loot_method: Option<GroupLootMethod>,
    #[serde(default)]
    pub loot_rolls: Vec<GroupLootRollRequest>,
}

impl GroupState {
    /// Retain identity-scoped history, but never authorize a decision using
    /// a sample outside its observation window or dated in the future.
    pub fn fresh_threat(&self, target: EntityId, now_ms: u64) -> Option<&ObservedThreatTable> {
        self.observed_threat.get(&target).filter(|table| {
            now_ms
                .checked_sub(table.observed_at_ms)
                .is_some_and(|age| age <= GROUP_THREAT_MAX_AGE_MS)
        })
    }

    /// Only a newer packet may reclaim an old history slot. Use packet
    /// observation times so replay is deterministic; decision reads still
    /// check the current clock independently.
    pub(crate) fn record_threat(&mut self, enemy: EntityId, table: ObservedThreatTable) -> bool {
        const CAPACITY: usize = 64;
        if self.observed_threat.len() >= CAPACITY && !self.observed_threat.contains_key(&enemy) {
            let current = table.observed_at_ms;
            if self
                .observed_threat
                .values()
                .any(|known| known.observed_at_ms.saturating_sub(current) > GROUP_THREAT_MAX_AGE_MS)
            {
                return false;
            }
            let oldest = self
                .observed_threat
                .iter()
                .min_by_key(|(_, known)| known.observed_at_ms)
                .filter(|(_, known)| {
                    current.saturating_sub(known.observed_at_ms) > GROUP_THREAT_MAX_AGE_MS
                })
                .map(|(id, _)| *id);
            let Some(oldest) = oldest else {
                return false;
            };
            self.observed_threat.remove(&oldest);
        }
        self.observed_threat.insert(enemy, table);
        true
    }

    pub fn update_roster(&mut self, mut roster: ObservedGroupRoster) {
        if let Some((group, counter)) = self.roster_identity
            && group == roster.group
        {
            let advance = roster.counter.wrapping_sub(counter);
            if advance == 0 || advance >= 0x8000_0000 {
                return;
            }
        }
        if self.departed_roster.is_some_and(|(group, counter)| {
            group == roster.group && roster.counter.wrapping_sub(counter) >= 0x8000_0000
        }) {
            return;
        }
        roster.members.sort_by_key(|member| member.entity);
        let group_changed = self
            .roster_identity
            .is_none_or(|(group, _)| group != roster.group);
        let changed = group_changed
            || self.leader != Some(roster.leader)
            || self.members != roster.members
            || self.raid != roster.raid
            || self.self_role != roster.self_role;
        if changed {
            self.generation = self.generation.wrapping_add(1);
            self.encounter_target = None;
            self.observed_threat.clear();
            if group_changed {
                self.loot_rolls.clear();
            }
        }
        self.roster_identity = Some((roster.group, roster.counter));
        self.members = roster.members;
        self.self_role = roster.self_role;
        self.leader = Some(roster.leader);
        self.raid = roster.raid;
        self.lifecycle = GroupLifecycle::Active;
        self.loot_method = Some(roster.loot_method);
    }

    pub fn invalidate_observed_roster(&mut self) {
        self.clear_observed_roster();
        self.lifecycle = GroupLifecycle::Unknown;
    }

    pub fn observe_roster_leave(&mut self, group: EntityId, counter: u32) {
        if let Some((current, last_counter)) = self.roster_identity
            && (current != group || counter.wrapping_sub(last_counter) >= 0x8000_0000)
        {
            return;
        }
        if self
            .departed_roster
            .is_some_and(|(previous_group, previous_counter)| {
                previous_group == group && counter.wrapping_sub(previous_counter) >= 0x8000_0000
            })
        {
            return;
        }
        self.clear_observed_roster();
        self.departed_roster = Some((group, counter));
    }

    pub fn clear_observed_roster(&mut self) {
        let generation = self.generation.wrapping_add(1);
        *self = Self {
            generation,
            departed_roster: self.departed_roster,
            ..Self::default()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_roster_cannot_undo_leave_across_counter_wrap() {
        let mut group = GroupState::default();
        let mut roster = ObservedGroupRoster {
            self_role: None,
            group: EntityId(41),
            counter: u32::MAX,
            leader: EntityId(7),
            raid: false,
            members: vec![],
            loot_method: GroupLootMethod::GroupLoot,
        };
        group.update_roster(roster.clone());
        group.observe_roster_leave(roster.group, 0);
        let generation = group.generation;
        group.update_roster(roster.clone());
        assert_eq!(group.lifecycle, GroupLifecycle::Solo);
        assert_eq!(group.generation, generation);

        let mut other = roster.clone();
        other.group = EntityId(42);
        other.counter = 1;
        group.update_roster(other);
        group.update_roster(roster.clone());
        assert_eq!(group.roster_identity, Some((EntityId(42), 1)));

        // Stock server's first legitimately new roster can have the leave counter.
        roster.counter = 0;
        group.update_roster(roster);
        assert_eq!(group.roster_identity, Some((EntityId(41), 0)));
        assert_eq!(group.lifecycle, GroupLifecycle::Active);
    }

    #[test]
    fn invalid_roster_is_unknown_and_only_matching_newer_leave_confirms_solo() {
        let roster = ObservedGroupRoster {
            self_role: None,
            group: EntityId(41),
            counter: 9,
            leader: EntityId(7),
            raid: false,
            members: vec![GroupMember {
                entity: EntityId(7),
                online: true,
                ..Default::default()
            }],
            loot_method: GroupLootMethod::GroupLoot,
        };
        let mut state = crate::AuthoritativeState::default();
        use crate::{ProtocolObservation, reduce};
        reduce(
            &mut state,
            ProtocolObservation::ObservedGroupRoster(Some(roster.clone())),
        );
        for (group, counter) in [(EntityId(42), 10), (EntityId(41), 8)] {
            reduce(
                &mut state,
                ProtocolObservation::GroupRosterLeft { group, counter },
            );
            assert_eq!(state.group.lifecycle, GroupLifecycle::Active);
            assert_eq!(state.group.members.len(), 1);
        }
        reduce(&mut state, ProtocolObservation::GroupRosterUncertain);
        assert_eq!(state.group.lifecycle, GroupLifecycle::Unknown);
        assert!(state.group.members.is_empty());
        assert!(state.group.roster_identity.is_none());
        reduce(
            &mut state,
            ProtocolObservation::ObservedGroupRoster(Some(roster)),
        );
        assert_eq!(state.group.lifecycle, GroupLifecycle::Active);
        // A map change invalidates the local member objects without proving a leave.
        state.session.in_world = true;
        state.session.character_guid = Some(99);
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: 99,
                position: wow_domain::WorldPosition {
                    map: 2,
                    point: wow_domain::Vec3::new(1., 2., 3.),
                    orientation: 0.,
                },
            },
        );
        assert_eq!(state.group.lifecycle, GroupLifecycle::Unknown);
        assert!(state.group.members.is_empty());
        reduce(
            &mut state,
            ProtocolObservation::GroupRosterLeft {
                group: EntityId(41),
                counter: 9,
            },
        );
        assert_eq!(state.group.lifecycle, GroupLifecycle::Solo);
        assert!(state.group.members.is_empty());
    }

    #[test]
    fn roster_refresh_preserves_live_threat_but_membership_change_and_leave_clear_it() {
        use crate::{ProtocolObservation, reduce};
        let player = EntityId(7);
        let enemy = EntityId(9);
        let mut state = crate::AuthoritativeState::default();
        state.entities.0.insert(
            enemy,
            crate::entities::EntityState {
                id: enemy,
                ..Default::default()
            },
        );
        let mut roster = ObservedGroupRoster {
            self_role: None,
            group: EntityId(18),
            counter: 4,
            leader: player,
            raid: false,
            members: vec![GroupMember {
                entity: player,
                online: true,
                ..Default::default()
            }],
            loot_method: GroupLootMethod::NeedBeforeGreed,
        };
        reduce(
            &mut state,
            ProtocolObservation::ObservedGroupRoster(Some(roster.clone())),
        );
        let generation = state.group.generation;
        let table = ObservedThreatTable {
            observed_at_ms: 1000,
            entries_x100: [(player, 100)].into_iter().collect(),
        };
        let observed = || ProtocolObservation::GroupThreatObserved {
            enemy,
            table: table.clone(),
        };
        reduce(&mut state, observed());
        roster.counter = 5;
        reduce(
            &mut state,
            ProtocolObservation::ObservedGroupRoster(Some(roster.clone())),
        );
        assert_eq!(state.group.generation, generation);
        assert_eq!(state.group.observed_threat.get(&enemy), Some(&table));
        roster.counter = 4;
        roster.members[0].online = false;
        reduce(
            &mut state,
            ProtocolObservation::ObservedGroupRoster(Some(roster.clone())),
        );
        assert!(state.group.members[0].online);
        assert!(!state.group.observed_threat.is_empty());
        roster.counter = 6;
        reduce(
            &mut state,
            ProtocolObservation::ObservedGroupRoster(Some(roster)),
        );
        assert!(!state.group.members[0].online);
        assert!(state.group.observed_threat.is_empty());
        reduce(&mut state, observed());
        reduce(&mut state, ProtocolObservation::ObservedGroupRoster(None));
        assert!(state.group.members.is_empty() && state.group.observed_threat.is_empty());
        assert_eq!(state.group.lifecycle, GroupLifecycle::Solo);
    }

    fn threat_test_state(enemies: &[EntityId]) -> crate::AuthoritativeState {
        let mut state = crate::AuthoritativeState::default();
        state.group.roster_identity = Some((EntityId(18), 1));
        for &enemy in enemies {
            state.entities.0.insert(
                enemy,
                crate::entities::EntityState {
                    id: enemy,
                    ..Default::default()
                },
            );
        }
        state
    }

    fn observe_threat(
        state: &mut crate::AuthoritativeState,
        enemy: EntityId,
        observed_at_ms: u64,
    ) -> crate::StateDelta {
        crate::reduce(
            state,
            crate::ProtocolObservation::GroupThreatObserved {
                enemy,
                table: ObservedThreatTable {
                    observed_at_ms,
                    entries_x100: BTreeMap::new(),
                },
            },
        )
    }

    #[test]
    fn out_of_order_threat_sample_preserves_newer_unrelated_enemy() {
        let (first, second) = (EntityId(90), EntityId(91));
        let mut state = threat_test_state(&[first, second]);
        observe_threat(&mut state, first, 2_000);
        observe_threat(&mut state, second, 1_900);

        assert_eq!(
            state
                .group
                .observed_threat
                .get(&first)
                .map(|t| t.observed_at_ms),
            Some(2_000)
        );
        assert_eq!(state.group.observed_threat[&second].observed_at_ms, 1_900);
    }

    #[test]
    fn out_of_order_threat_sample_does_not_replace_same_enemy() {
        let enemy = EntityId(90);
        let mut state = threat_test_state(&[enemy]);
        observe_threat(&mut state, enemy, 2_000);
        let delta = observe_threat(&mut state, enemy, 1_900);

        assert_eq!(state.group.observed_threat[&enemy].observed_at_ms, 2_000);
        assert!(delta.changed.is_empty());
    }

    #[test]
    fn threat_table_is_retained_until_matching_evidence_clears_it() {
        let (older, newer) = (EntityId(90), EntityId(91));
        let mut state = threat_test_state(&[older, newer]);
        observe_threat(&mut state, older, 1_000);
        assert!(state.group.fresh_threat(older, 999).is_none());
        assert!(
            state
                .group
                .fresh_threat(older, 1000 + GROUP_THREAT_MAX_AGE_MS)
                .is_some()
        );
        assert!(
            state
                .group
                .fresh_threat(older, 1001 + GROUP_THREAT_MAX_AGE_MS)
                .is_none()
        );
        observe_threat(&mut state, newer, 100_000);
        assert!(state.group.observed_threat.contains_key(&older));
        crate::reduce(
            &mut state,
            crate::ProtocolObservation::GroupThreatCleared { enemy: older },
        );
        assert!(!state.group.observed_threat.contains_key(&older));
        assert!(state.group.observed_threat.contains_key(&newer));
    }

    #[test]
    fn capacity_only_replaces_an_old_threat_table_with_fresh_evidence() {
        let ids: Vec<_> = (1..=65).map(EntityId).collect();
        let mut state = threat_test_state(&ids);
        observe_threat(&mut state, ids[0], 1000);
        for &id in &ids[1..64] {
            observe_threat(&mut state, id, 3500);
        }
        assert!(observe_threat(&mut state, ids[64], 3500).changed.is_empty());
        assert!(state.group.fresh_threat(ids[0], 3500).is_some());
        observe_threat(&mut state, ids[1], 6020);
        assert!(observe_threat(&mut state, ids[64], 3501).changed.is_empty());
        observe_threat(&mut state, ids[64], 6021);
        assert_eq!(state.group.observed_threat.len(), 64);
        assert!(!state.group.observed_threat.contains_key(&ids[0]));
        assert!(state.group.fresh_threat(ids[1], 6021).is_some());
        assert!(state.group.fresh_threat(ids[64], 6021).is_some());
    }

    #[test]
    fn observed_death_retires_matching_threat_without_aging_other_tables() {
        let (first, second) = (EntityId(90), EntityId(91));
        let mut state = threat_test_state(&[first, second]);
        observe_threat(&mut state, first, 1_000);
        observe_threat(&mut state, second, 1_000);
        crate::reduce(
            &mut state,
            crate::ProtocolObservation::CreatureKilled {
                victim: first,
                killer: second,
            },
        );
        assert!(!state.group.observed_threat.contains_key(&first));
        assert!(state.group.observed_threat.contains_key(&second));
        observe_threat(&mut state, first, 2_000);
        assert!(!state.group.observed_threat.contains_key(&first));
    }

    #[test]
    fn loot_votes_use_the_observed_allowed_choice_mask() {
        let roll = GroupLootRollRequest {
            item: EntityId(1),
            map_id: 571,
            item_slot: 2,
            item_id: 123,
            item_count: 1,
            countdown_ms: 30_000,
            vote_mask: 0b1011,
        };
        assert!(roll.allows(0));
        assert!(roll.allows(1));
        assert!(!roll.allows(2));
        assert!(roll.allows(3));
        assert!(!roll.allows(8));
    }

    #[test]
    fn reducer_tracks_group_method_and_replaces_duplicate_live_rolls() {
        let mut state = crate::AuthoritativeState::default();
        crate::reduce(
            &mut state,
            crate::ProtocolObservation::GroupLootMethod(Some(GroupLootMethod::NeedBeforeGreed)),
        );
        let request = GroupLootRollRequest {
            item: EntityId(9),
            map_id: 571,
            item_slot: 1,
            item_id: 100,
            item_count: 1,
            countdown_ms: 30_000,
            vote_mask: 1,
        };
        crate::reduce(
            &mut state,
            crate::ProtocolObservation::GroupLootRollStarted(request.clone()),
        );
        let mut updated = request.clone();
        updated.item_id = 101;
        crate::reduce(
            &mut state,
            crate::ProtocolObservation::GroupLootRollStarted(updated.clone()),
        );

        assert_eq!(
            state.group.loot_method,
            Some(GroupLootMethod::NeedBeforeGreed)
        );
        assert_eq!(state.group.loot_rolls, vec![updated]);
        crate::reduce(
            &mut state,
            crate::ProtocolObservation::GroupLootMethod(None),
        );
        assert_eq!(state.group.loot_method, None);
    }
}
