use super::state::normalized_role;
pub use wow_domain::GroupRole as Role;
use wow_state::Snapshot;

/// Resolve one effective role for follow, recovery and encounter policy. An
/// explicit operator choice remains the override; contradictory class/spec
/// evidence blocks it. Auto never chooses a hybrid role from class alone.
pub fn resolve_group_role(snapshot: &Snapshot, configured: Role) -> Option<Role> {
    let state = &snapshot.state;
    let class = state.capabilities.class_id;
    let tree = state.capabilities.specialization_tree;
    if configured != Role::Auto {
        return class
            .is_none_or(|class| supports(class, tree, configured))
            .then_some(configured);
    }
    let class = class?;
    if !matches!(class, 1..=9 | 11) || tree.is_some_and(|tree| tree > 2) {
        return None;
    }
    let group = &state.group;
    if super::state::has_authoritative_roster(snapshot)
        && let Some(label) = group.self_role.as_deref()
    {
        // A roster's damage bit does not tell melee from ranged. Resolve the
        // distance only from known class/spec capability, not the label.
        let label = normalized_role(label);
        let role = match label.as_str() {
            "tank" | "main_tank" | "off_tank" => Some(Role::Tank),
            "healer" => Some(Role::Healer),
            "support" => Some(Role::Support),
            "melee" | "melee_dps" => Some(Role::Melee),
            "ranged" | "ranged_dps" => Some(Role::Ranged),
            "damage" | "dps" => damage_role(class, tree),
            _ => None,
        };
        if let Some(role) = role {
            return supports(class, tree, role).then_some(role);
        }
        if matches!(label.as_str(), "damage" | "dps") {
            return None;
        }
    }
    primary_role(class, tree)
}

pub(super) fn role_is_healer(role: &str) -> bool {
    normalized_role(role) == "healer"
}

fn supports(class: u8, tree: Option<u8>, role: Role) -> bool {
    if !matches!(class, 1..=9 | 11) || tree.is_some_and(|tree| tree > 2) {
        return false;
    }
    if role == Role::Support {
        return matches!(class, 2 | 5 | 7 | 11);
    }
    if tree.is_none() {
        // Explicit assignments may choose from a known class's actual role
        // capabilities; missing talent evidence is never an Auto preference.
        return match role {
            Role::Tank => matches!(class, 1 | 2 | 6 | 11),
            Role::Healer => matches!(class, 2 | 5 | 7 | 11),
            Role::Melee => matches!(class, 1 | 2 | 4 | 6 | 7 | 11),
            Role::Ranged => matches!(class, 3 | 5 | 7 | 8 | 9 | 11),
            _ => false,
        };
    }
    if matches!((class, tree), (6, Some(0 | 1)) | (11, Some(1))) {
        return matches!(role, Role::Tank | Role::Melee);
    }
    primary_role(class, tree) == Some(role)
}

fn primary_role(class: u8, tree: Option<u8>) -> Option<Role> {
    match (class, tree) {
        (1, Some(2)) | (2, Some(1)) | (6, Some(0)) => Some(Role::Tank),
        (2, Some(0)) | (5, Some(0 | 1)) | (7, Some(2)) | (11, Some(2)) => Some(Role::Healer),
        (1, Some(0 | 1))
        | (2, Some(2))
        | (4, _)
        | (6, Some(1 | 2))
        | (7, Some(1))
        | (11, Some(1)) => Some(Role::Melee),
        (3 | 8 | 9, _) | (5, Some(2)) | (7 | 11, Some(0)) => Some(Role::Ranged),
        _ => None,
    }
}

fn damage_role(class: u8, tree: Option<u8>) -> Option<Role> {
    // An explicitly assigned tank-capable damage build can still be melee.
    if matches!((class, tree), (6, Some(0 | 1)) | (11, Some(1))) {
        return Some(Role::Melee);
    }
    if tree.is_none() {
        return match class {
            1 | 2 | 4 | 6 => Some(Role::Melee),
            3 | 5 | 8 | 9 => Some(Role::Ranged),
            _ => None,
        };
    }
    primary_role(class, tree).filter(|role| matches!(role, Role::Melee | Role::Ranged))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::EntityId;
    use wow_state::{AuthoritativeState, group::GroupLifecycle};

    fn fixture(class: Option<u8>, tree: Option<u8>) -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.capabilities.class_id = class;
        state.capabilities.specialization_tree = tree;
        state.group.roster_identity = Some((EntityId(100), 1));
        state.group.lifecycle = GroupLifecycle::Active;
        state
    }

    #[test]
    fn explicit_role_overrides_auto_but_known_incompatible_role_is_rejected() {
        let state = fixture(Some(11), Some(1));
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(resolve_group_role(&snapshot, Role::Auto), Some(Role::Melee));
        assert_eq!(resolve_group_role(&snapshot, Role::Tank), Some(Role::Tank));
        assert_eq!(resolve_group_role(&snapshot, Role::Healer), None);
        let snapshot = Snapshot::from_state(&fixture(Some(8), None));
        assert_eq!(resolve_group_role(&snapshot, Role::Tank), None);
        assert_eq!(
            resolve_group_role(&snapshot, Role::Auto),
            Some(Role::Ranged)
        );
    }

    #[test]
    fn unknown_specialization_never_guesses_hybrid_auto_role() {
        for class in [1, 2, 5, 6, 7, 11] {
            let state = fixture(Some(class), None);
            assert_eq!(
                resolve_group_role(&Snapshot::from_state(&state), Role::Auto),
                None
            );
        }
        let state = fixture(None, None);
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(resolve_group_role(&snapshot, Role::Auto), None);
        assert_eq!(
            resolve_group_role(&snapshot, Role::Healer),
            Some(Role::Healer)
        );
    }

    #[test]
    fn only_active_authoritative_roster_assignments_disambiguate_flexible_auto() {
        let mut state = fixture(Some(11), Some(1));
        state.group.self_role = Some("tank".into());
        let resolve = |state: &AuthoritativeState| {
            resolve_group_role(&Snapshot::from_state(state), Role::Auto)
        };
        assert_eq!(resolve(&state), Some(Role::Tank));
        state.group.roster_identity = None;
        assert_eq!(resolve(&state), Some(Role::Melee));
        state.group.roster_identity = Some((EntityId(100), 2));
        state.group.self_role = Some("healer".into());
        assert_eq!(resolve(&state), None);
        state.group.self_role = Some("damage".into());
        assert_eq!(resolve(&state), Some(Role::Melee));
        state.capabilities.specialization_tree = None;
        assert_eq!(resolve(&state), None);
    }
}
