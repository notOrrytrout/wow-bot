//! Non-authoritative character development intent. File I/O is bounded to
//! one outstanding scope operation, off the movement/scheduler hot path.
use wow_infra::{config::runtime_data::CharacterDevelopmentTuning, development::DevelopmentStore};
use wow_policy::{
    gear::{infer_worn_tree, worn_templates_known},
    talents::{reviewed_build, talent_evidence},
};
use wow_state::AuthoritativeState;

type Identity = (u64, u8);
#[derive(Default)]
pub(super) struct Development {
    pub store: Option<DevelopmentStore>,
    identity: Option<Identity>,
    loaded: Option<Result<Option<u8>, ()>>,
    job: Option<(
        Identity,
        tokio::sync::oneshot::Receiver<std::io::Result<Option<u8>>>,
    )>,
    inferred: Option<u8>,
}

fn empty_identity(state: &AuthoritativeState) -> Option<(Identity, u16, Option<u32>)> {
    let seen = talent_evidence(state)?;
    if seen.group_count != 1 || seen.scope.group != 0 || !seen.ranks?.is_empty() {
        return None;
    }
    let class = seen.scope.class;
    if !(0..3).all(|tree| reviewed_build(class, tree).is_some()) {
        return None;
    }
    Some((
        (seen.scope.character.0, class),
        seen.level,
        seen.free_points,
    ))
}

impl Development {
    pub(super) fn intent(
        &self,
        state: &AuthoritativeState,
        config: CharacterDevelopmentTuning,
    ) -> Option<u8> {
        let (identity, _, _) = empty_identity(state)?;
        config.specialization_tree.or_else(|| {
            if self.identity != Some(identity) {
                return None;
            }
            match self.loaded {
                Some(Ok(Some(tree))) => Some(tree),
                Some(Ok(None)) => self.inferred,
                _ if self.store.is_none() => self.inferred,
                _ => None,
            }
        })
    }

    pub(super) fn gear_intent(
        &self,
        state: &AuthoritativeState,
        config: CharacterDevelopmentTuning,
    ) -> Option<u8> {
        if let Some(intent) = self.intent(state, config) {
            return Some(intent);
        }
        let evidence = talent_evidence(state)?;
        let points = wow_state::talents::tree_points(Some(evidence.scope.class), evidence.ranks?)?;
        let highest = *points.iter().max()?;
        if highest == 0 || points.iter().filter(|p| **p == highest).count() < 2 {
            return None;
        }
        let inferred = infer_worn_tree(state, evidence.scope.class)?;
        (points[usize::from(inferred)] == highest).then_some(inferred)
    }

    pub(super) fn poll(&mut self, state: &AuthoritativeState, config: CharacterDevelopmentTuning) {
        if let Some((identity, receiver)) = self.job.as_mut() {
            match receiver.try_recv() {
                Ok(result) => {
                    if self.identity == Some(*identity) {
                        self.loaded = Some(result.map_err(|error| { tracing::warn!(error_kind = ?error.kind(), "character development store unavailable"); }));
                    }
                    self.job = None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    if self.identity == Some(*identity) {
                        self.loaded = Some(Err(()));
                    }
                    self.job = None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            }
        }
        let Some((identity, level, points)) = empty_identity(state) else {
            // Unknown observations do not invalidate the durable choice; the
            // intent accessor cannot expose it without current evidence.
            return;
        };
        if self.identity != Some(identity) {
            self.identity = Some(identity);
            self.loaded = None;
            self.inferred = None;
        }
        if config.specialization_tree.is_some() {
            return;
        }
        if !matches!(self.loaded, Some(Ok(Some(_)))) {
            self.inferred = infer_worn_tree(state, identity.1);
        }
        if self.job.is_some() {
            return;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        let create = (1..10).contains(&level)
            && points == Some(0)
            && worn_templates_known(state)
            && self.inferred.is_none();
        if !matches!(self.loaded, None | Some(Ok(None))) || self.loaded.is_some() && !create {
            return;
        }
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.job = Some((identity, receiver));
        tokio::task::spawn_blocking(move || {
            let _ = sender.send(store.load(identity.0, identity.1, create));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{EntityId, StateRevision};
    use wow_state::{
        capabilities::{TalentObservationProvenance, TalentRank},
        entities::{EntityKind, EntityState},
    };

    fn hydrated(level: u32, id: u64) -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        let char = EntityId(id);
        state.revision = StateRevision(2);
        state.session.in_world = true;
        state.session.character_guid = Some(id);
        state.session.world_entry_revision = Some(StateRevision(1));
        state.entities.0.insert(
            char,
            EntityState {
                id: char,
                kind: EntityKind::Player,
                level: Some(level),
                ..Default::default()
            },
        );
        state.capabilities.class_id = Some(8);
        state.capabilities.talent_group_count = Some(1);
        state.capabilities.active_talent_group = Some(0);
        state.capabilities.unspent_talent_points = Some(if level < 10 { 0 } else { 1 });
        state.capabilities.talent_observation = Some(TalentObservationProvenance {
            character: char,
            world_entry_revision: StateRevision(1),
            observation_revision: StateRevision(2),
        });
        state.inventory.equipment_slots_authoritative = true;
        state
    }

    async fn settle(flow: &mut Development, state: &AuthoritativeState) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            flow.poll(state, Default::default());
            if flow.job.is_none() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    #[test]
    fn tied_valid_points_can_guide_gear_but_never_automatic_spending() {
        let mut state = hydrated(20, 45);
        state.capabilities.class_id = Some(2);
        state.capabilities.active_talents = vec![
            TalentRank {
                talent_id: 1432,
                rank: 0,
            },
            TalentRank {
                talent_id: 1407,
                rank: 0,
            },
        ];
        for slot in [1, 5] {
            state.inventory.equipped_items.insert(slot, u32::from(slot));
            state.inventory.item_metadata.insert(
                u32::from(slot),
                wow_state::inventory::ItemTemplateMetadata {
                    stats: vec![(4, 10)],
                    ..Default::default()
                },
            );
        }
        let flow = Development::default();
        assert_eq!(flow.gear_intent(&state, Default::default()), Some(2));
        assert_eq!(flow.intent(&state, Default::default()), None);
        assert_eq!(state.capabilities.specialization_tree, None);
        state.capabilities.active_talents[1].talent_id = 0;
        assert_eq!(flow.gear_intent(&state, Default::default()), None);
    }

    #[tokio::test]
    async fn development_under_ten_persists_and_reconnect_never_rerolls() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("wow-spec-flow-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = DevelopmentStore::configured(root.clone(), &Default::default());
        let mut flow = Development {
            store: Some(store.clone()),
            ..Default::default()
        };
        let mut state = hydrated(9, 42);
        state.inventory.equipment_slots_authoritative = false;
        settle(&mut flow, &state).await;
        assert_eq!(flow.intent(&state, Default::default()), None);
        state.inventory.equipment_slots_authoritative = true;
        settle(&mut flow, &state).await;
        let chosen = flow.intent(&state, Default::default()).expect("saved tree");
        assert_eq!(state.capabilities.specialization_tree, None);
        let mut restarted = Development {
            store: Some(store.clone()),
            ..Default::default()
        };
        state = hydrated(10, 42);
        settle(&mut restarted, &state).await;
        assert_eq!(restarted.intent(&state, Default::default()), Some(chosen));
        assert_eq!(
            restarted.intent(
                &state,
                CharacterDevelopmentTuning {
                    auto_talents: false,
                    specialization_tree: Some((chosen + 1) % 3)
                }
            ),
            Some((chosen + 1) % 3)
        );
        state.capabilities.active_talents = vec![TalentRank {
            talent_id: 74,
            rank: 0,
        }];
        state.capabilities.specialization_tree = Some(0);
        assert_eq!(restarted.intent(&state, Default::default()), None);
        state = hydrated(10, 43);
        settle(&mut restarted, &state).await;
        assert_eq!(restarted.intent(&state, Default::default()), None);
        assert_eq!(store.load(43, 8, false).unwrap(), None);
        state = hydrated(1, 44);
        state.capabilities.talent_observation = None;
        settle(&mut restarted, &state).await;
        assert_eq!(store.load(44, 8, false).unwrap(), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
