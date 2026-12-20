use super::*;
use wow_domain::DebugGatherProfession;
use wow_infra::world_knowledge::{GatheringKind, embedded_azerothcore_catalog};
use wow_policy::gathering::targets::normalized_name;

pub(super) fn mission(
    action: &DebugGameplayAction,
    id: MissionId,
) -> Option<Result<Mission, &'static str>> {
    let result = match action {
        DebugGameplayAction::GatherProfession {
            profession,
            resource,
        } => {
            gather_resource(*profession, resource.as_deref()).map(|name| Mission::gather(id, name))
        }
        DebugGameplayAction::LevelProfession {
            recipe,
            target_rank,
            max_crafts,
            max_material_copper,
        } => {
            if wow_policy::gathering::crafting::craft_recipe(*recipe).is_none()
                || !wow_domain::valid_profession_level_bounds(*target_rank, *max_crafts)
            {
                Err("invalid_profession_level")
            } else {
                Ok(
                    Mission::profession_level(id, *recipe, *target_rank, *max_crafts)
                        .with_material_budget(*max_material_copper),
                )
            }
        }
        _ => return None,
    };
    Some(result)
}

fn gather_resource(
    profession: DebugGatherProfession,
    resource: Option<&str>,
) -> Result<String, &'static str> {
    let kind = match (profession, resource) {
        (DebugGatherProfession::Fishing, None) => return Ok("Fishing".into()),
        (DebugGatherProfession::Skinning, None) => return Ok("Skinning".into()),
        (DebugGatherProfession::Mining, Some(_)) => GatheringKind::Mining,
        (DebugGatherProfession::Herbalism, Some(_)) => GatheringKind::Herbalism,
        _ => return Err("invalid_profession_resource"),
    };
    let resource = resource
        .filter(|name| !name.trim().is_empty() && name.len() <= 128)
        .ok_or("invalid_profession_resource")?;
    let normalized = normalized_name(resource);
    embedded_azerothcore_catalog()
        .world()
        .gather_nodes
        .iter()
        .find(|node| node.kind == kind && normalized_name(&node.name) == normalized)
        .map(|node| node.name.clone())
        .ok_or("profession_resource_not_in_catalog")
}

pub(super) fn safe_to_install(engine: &LaneEngine, player: EntityId) -> bool {
    let state = &engine.state.authoritative;
    if engine.pending_movement.is_some()
        || engine.pending_dismount.is_some()
        || engine.craft.pending()
        || state.position.moving
        || state.control.mover.is_some()
        || state.transport.attached == Some(true)
        || state.active_casts.contains_key(&player)
        || state.inventory.current_loot.is_some()
    {
        return false;
    }
    let calm = state.entities.0.get(&player).and_then(|p| p.in_combat()) == Some(false);
    calm && wow_policy::combat::engagement::attackers(&Snapshot::from_state(state)).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_profession_rejects_resource_from_wrong_profession() {
        assert!(gather_resource(DebugGatherProfession::Herbalism, Some("Copper Vein")).is_err());
        assert!(gather_resource(DebugGatherProfession::Fishing, Some("anything")).is_err());
        assert_eq!(
            gather_resource(DebugGatherProfession::Skinning, None),
            Ok("Skinning".into())
        );
    }

    #[test]
    fn debug_profession_level_checks_bounds_and_preserves_budget() {
        let configure = |target_rank, max_crafts| DebugGameplayAction::LevelProfession {
            recipe: 2330,
            target_rank,
            max_crafts,
            max_material_copper: 18,
        };
        assert_eq!(
            mission(&configure(451, 5), MissionId(1)),
            Some(Err("invalid_profession_level"))
        );
        assert_eq!(
            mission(&configure(40, 101), MissionId(1)),
            Some(Err("invalid_profession_level"))
        );
        assert_eq!(
            mission(&configure(40, 5), MissionId(1)),
            Some(Ok(
                Mission::profession_level(MissionId(1), 2330, 40, 5).with_material_budget(18)
            ))
        );
    }
}
