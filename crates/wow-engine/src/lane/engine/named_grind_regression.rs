//! Code-only regression: named Grind must carry its exact neutral-creature
//! selection through the normal lane scheduler and typed action validation.
use super::tests::test_engine;
use super::*;
use wow_state::{
    entities::{EntityKind, EntityState, FactionReaction},
    inventory::EquipmentCondition,
};

const PLAYER: EntityId = EntityId(1);
const BOAR: EntityId = EntityId(9);
// Normal-rank stock entry/name; all runtime attributes (including level and
// faction reaction) below are synthetic private-game observations.
const BOAR_ENTRY: u32 = 113;
const BOAR_NAME: &str = "Stonetusk Boar";

fn fixture(creature: &str, selected: bool) -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
    let player_position = WorldPosition {
        map: 0,
        point: Vec3::default(),
        orientation: 0.,
    };
    let mut state = wow_state::AuthoritativeState::default();
    state.session.in_world = true;
    state.session.character_guid = Some(PLAYER.0);
    state.position.player = Some(player_position);
    state.position.moving = false;
    state.position.flags = 0;
    state.capabilities.class_id = Some(1);
    state.inventory.free_slots = 16;
    state.inventory.free_slots_authoritative = true;
    state.inventory.equipment_condition = EquipmentCondition {
        observed: true,
        lowest_durability_percent: Some(100),
        broken_items: 0,
    };
    state.entities.0.insert(
        PLAYER,
        EntityState {
            id: PLAYER,
            kind: EntityKind::Player,
            position: Some(player_position),
            health: Some((136, 136)),
            power: Some((0, 100)),
            power_type: Some(1),
            level: Some(5),
            combat_reach_yards: Some(1.5),
            unit_flags: Some(0),
            mount_display_id: Some(0),
            target: selected.then_some(BOAR),
            ..Default::default()
        },
    );
    state.entities.0.insert(
        BOAR,
        EntityState {
            id: BOAR,
            entry: BOAR_ENTRY,
            kind: EntityKind::Unit,
            name: Some(BOAR_NAME.into()),
            position: Some(WorldPosition {
                point: Vec3::new(2., 0., 0.),
                ..player_position
            }),
            health: Some((102, 102)),
            level: Some(5),
            combat_reach_yards: Some(1.5),
            unit_flags: Some(0),
            npc_flags: Some(0),
            faction_reaction: FactionReaction::Neutral,
            hostile: false,
            ..Default::default()
        },
    );
    let (mut engine, output) = test_engine(Mission::idle(), state);
    engine.install_mission(Mission::grind(MissionId(55), creature));
    // Normal scheduler, during its ordinary maintenance cooldown. These
    // tests are about voluntary target selection, not trainer/economy work.
    engine.last_maintenance_tick = Some(Instant::now());
    (engine, output)
}

async fn assert_normal_attack(engine: &mut LaneEngine, output: &mut mpsc::Receiver<WorkerToProxy>) {
    assert!(engine.tick_mission().await);
    let WorkerToProxy::Action(action) = output.try_recv().unwrap_or_else(|error| {
        panic!(
            "expected validated named-grind Attack, got {error:?}; wait={:?}",
            engine.last_wait_reason
        )
    }) else {
        panic!("expected a typed sendable action from the in-process fake channel");
    };
    assert_eq!(action.command(), &GameplayCommand::Attack(BOAR));
    assert_eq!(action.origin(), PlanOrigin::SystemPolicy);
    assert_eq!(action.stamp(), engine.state.stamp());
    assert!(
        output.try_recv().is_err(),
        "no duplicate or unrelated action"
    );
}

async fn assert_no_attack(engine: &mut LaneEngine, output: &mut mpsc::Receiver<WorkerToProxy>) {
    assert!(engine.tick_mission().await);
    while let Ok(message) = output.try_recv() {
        if let WorkerToProxy::Action(action) = message {
            assert!(
                !matches!(
                    action.command(),
                    GameplayCommand::Attack(_) | GameplayCommand::PetAttack { .. }
                ),
                "ineligible neutral target acquired combat authority: {:?}",
                action.command()
            );
        }
    }
    assert!(engine.pending_movement.is_none());
}

#[tokio::test]
async fn named_grind_equal_level_neutral_reaches_normal_typed_action_validation() {
    let (mut engine, mut output) = fixture(BOAR_NAME, true);
    assert_eq!(
        wow_infra::world_knowledge::creature_rank(BOAR_ENTRY),
        Some(wow_infra::world_knowledge::CreatureRank::Normal)
    );
    assert_eq!(
        wow_infra::world_knowledge::embedded_azerothcore_catalog().creature_name(BOAR_ENTRY),
        Some(BOAR_NAME)
    );
    assert_normal_attack(&mut engine, &mut output).await;
}

#[tokio::test]
async fn named_grind_catalog_name_fallback_uses_same_validated_authority() {
    let (mut engine, mut output) = fixture(BOAR_NAME, true);
    engine
        .state
        .authoritative
        .entities
        .0
        .get_mut(&BOAR)
        .unwrap()
        .name = None;
    assert_normal_attack(&mut engine, &mut output).await;
}

#[tokio::test]
async fn named_grind_without_argument_uses_selected_observed_neutral_once() {
    let (mut engine, mut output) = fixture("", true);
    assert_eq!(
        engine.state.mission.intent,
        MissionIntent::Grind {
            creature: BOAR_NAME.into()
        }
    );
    assert_normal_attack(&mut engine, &mut output).await;
}

#[tokio::test]
async fn named_grind_neutral_authority_requires_exact_name_not_generic_grind() {
    for creature in ["Boar", "Other Creature"] {
        let (mut engine, mut output) = fixture(creature, true);
        assert_no_attack(&mut engine, &mut output).await;
    }
    // No selected name and no explicit name means the ordinary grind mode
    // still cannot pick a neutral creature as a voluntary target.
    let (mut engine, mut output) = fixture("", false);
    assert_eq!(
        engine.state.mission.intent,
        MissionIntent::Grind {
            creature: String::new()
        }
    );
    assert_no_attack(&mut engine, &mut output).await;
}

#[tokio::test]
async fn named_grind_does_not_authorize_nonattackable_neutral_or_other_reactions() {
    type AlterTarget = fn(&mut EntityState);
    for (name, mutate) in [
        (
            "nonattackable",
            (|unit: &mut EntityState| unit.unit_flags = Some(0x0000_0002)) as AlterTarget,
        ),
        ("not selectable", |unit| unit.unit_flags = Some(0x0200_0000)),
        ("missing attackability", |unit| unit.unit_flags = None),
        ("friendly", |unit| {
            unit.faction_reaction = FactionReaction::Friendly
        }),
        ("unknown", |unit| {
            unit.faction_reaction = FactionReaction::Unknown
        }),
        ("player", |unit| unit.kind = EntityKind::Player),
        ("lower level", |unit| unit.level = Some(4)),
        ("dead", |unit| unit.health = Some((0, 10))),
        ("wrong map", |unit| unit.position.as_mut().unwrap().map = 1),
    ] {
        let (mut engine, mut output) = fixture(BOAR_NAME, true);
        mutate(
            engine
                .state
                .authoritative
                .entities
                .0
                .get_mut(&BOAR)
                .unwrap(),
        );
        assert_no_attack(&mut engine, &mut output).await;
        assert!(
            engine.last_wait_reason.is_some(),
            "expected hold for {name}"
        );
    }
}
