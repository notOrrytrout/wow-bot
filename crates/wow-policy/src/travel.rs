use wow_infra::config::runtime_data::RuntimeTuning;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SurfaceSafety {
    Unknown,
    Unsafe,
    Safe,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TravelAbilityKind {
    SpeedForm,
    Mount,
}

/// Classify travel safety from server movement flags and local WotLK navmesh
/// floor flags. Unknown evidence never permits a travel ability.
pub fn surface_safety(
    movement_flags: Option<u32>,
    surface: Option<wow_navigation::detour::SurfaceKind>,
) -> SurfaceSafety {
    const ON_TRANSPORT: u32 = 0x0000_0200;
    const JUMPING: u32 = 0x0000_1000;
    const FALLING_FAR: u32 = 0x0000_2000;
    const DISABLE_GRAVITY: u32 = 0x0000_0400;
    const SWIMMING: u32 = 0x0020_0000;
    const ASCENDING: u32 = 0x0040_0000;
    const DESCENDING: u32 = 0x0080_0000;
    const CAN_FLY: u32 = 0x0100_0000;
    const FLYING: u32 = 0x0200_0000;
    const SPLINE_ELEVATION: u32 = 0x0400_0000;
    const FALLING_SLOW: u32 = 0x2000_0000;
    const HOVER: u32 = 0x4000_0000;
    const UNSAFE_MOVEMENT: u32 = ON_TRANSPORT
        | JUMPING
        | FALLING_FAR
        | DISABLE_GRAVITY
        | SWIMMING
        | ASCENDING
        | DESCENDING
        | CAN_FLY
        | FLYING
        | SPLINE_ELEVATION
        | FALLING_SLOW
        | HOVER;
    let Some(flags) = movement_flags else {
        return SurfaceSafety::Unknown;
    };
    if flags & UNSAFE_MOVEMENT != 0 {
        return SurfaceSafety::Unsafe;
    }
    match surface {
        Some(wow_navigation::detour::SurfaceKind::Ground) => SurfaceSafety::Safe,
        Some(
            wow_navigation::detour::SurfaceKind::Water
            | wow_navigation::detour::SurfaceKind::Magma
            | wow_navigation::detour::SurfaceKind::Slime
            | wow_navigation::detour::SurfaceKind::Mixed,
        ) => SurfaceSafety::Unsafe,
        Some(wow_navigation::detour::SurfaceKind::Unknown) | None => SurfaceSafety::Unknown,
    }
}

/// A travel ability that the caller confirmed as known and ready from the current snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadyTravelAbility {
    kind: TravelAbilityKind,
    spell: u32,
}

/// Check authoritative known-spell and resource state before the lane passes an
/// ability to the shared travel eligibility policy.
pub fn ready_travel_ability(
    snapshot: &wow_state::Snapshot,
    kind: TravelAbilityKind,
    spell: u32,
    now_ms: u64,
) -> Option<ReadyTravelAbility> {
    let metadata = crate::combat::spells::travel_metadata()?;
    let state = &snapshot.state;
    let player = state
        .session
        .character_guid
        .map(wow_domain::EntityId)
        .and_then(|id| state.entities.0.get(&id))?;
    match kind {
        TravelAbilityKind::SpeedForm => {
            let form = metadata.forms.get(&spell)?;
            // The bespoke realm grants the known Travel Form spell 783 to
            // heroes of other classes; level is an acquisition rule, not a
            // minimum mount/riding rule for this explicit grant.
            if spell != 783 && player.level.is_none_or(|level| level < form.level) {
                return None;
            }
        }
        TravelAbilityKind::Mount => {
            let mount = metadata.mounts.get(&spell)?;
            let level = player.level?;
            let rank = state.professions.skills.get(&762)?.0;
            if !mount.requirements.iter().any(|requirement| {
                level >= requirement.level
                    && rank >= requirement.riding_rank
                    && requirement
                        .required_spells
                        .iter()
                        .all(|spell| state.capabilities.spells.contains(spell))
            }) {
                return None;
            }
        }
    }
    crate::combat::readiness::check_travel_spell_readiness(snapshot, spell, now_ms).ok()?;
    Some(ReadyTravelAbility { kind, spell })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TravelAction {
    kind: TravelAbilityKind,
    spell: u32,
}

impl TravelAction {
    pub fn kind(self) -> TravelAbilityKind {
        self.kind
    }

    pub fn spell(self) -> u32 {
        self.spell
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TravelContext {
    pub alive: Option<bool>,
    pub in_combat: Option<bool>,
    pub controlled: bool,
    pub mounted: Option<bool>,
    pub surface: SurfaceSafety,
    pub distance_yards: f32,
    pub ready_ability: Option<ReadyTravelAbility>,
}

/// Select a travel ability only when all safety facts are authoritative and its
/// configured distance threshold is met. The caller must derive `ready_ability`
/// with the shared spell-readiness policy against the current snapshot.
pub fn select_travel_action(
    context: TravelContext,
    tuning: &RuntimeTuning,
) -> Option<TravelAction> {
    if context.alive != Some(true)
        || context.in_combat != Some(false)
        || context.controlled
        || context.mounted != Some(false)
        || context.surface != SurfaceSafety::Safe
        || !context.distance_yards.is_finite()
        || context.distance_yards < 0.0
    {
        return None;
    }

    let ability = context.ready_ability?;
    let minimum_distance = match ability.kind {
        TravelAbilityKind::SpeedForm => tuning.movement.travel_speed_form_min_yards,
        TravelAbilityKind::Mount if tuning.maintenance.auto_mount_enabled => {
            tuning.maintenance.mount_min_travel_yards
        }
        TravelAbilityKind::Mount => return None,
    } as f32;
    (context.distance_yards >= minimum_distance).then_some(TravelAction {
        kind: ability.kind,
        spell: ability.spell,
    })
}

/// Optional service detours may use recent locations as navigation hints, never
/// as authority to interact with an object that is absent from the current snapshot.
pub fn remembered_service_destination(
    snapshot: &wow_state::Snapshot,
    remembered: &std::collections::BTreeMap<u32, (wow_domain::WorldPosition, std::time::Instant)>,
    now: std::time::Instant,
    max_age: std::time::Duration,
    max_distance: f32,
) -> Option<wow_domain::WorldPosition> {
    let from = snapshot
        .state
        .control
        .active_position(snapshot.state.position.player)?;
    let (destination, observed_at) = remembered.get(&from.map)?;
    (destination.map == from.map
        && from.point.is_finite()
        && destination.point.is_finite()
        && now
            .checked_duration_since(*observed_at)
            .is_some_and(|age| age <= max_age)
        && max_distance.is_finite()
        && from.point.distance(destination.point) <= max_distance)
        .then_some(*destination)
}

/// Voluntary service travel never interrupts combat, another cast, a group, a
/// vehicle or transport, a mounted character, or uncertain player health.
pub fn service_travel_safe(snapshot: &wow_state::Snapshot, now_ms: u64) -> bool {
    let state = &snapshot.state;
    let Some(player_id) = state.session.character_guid.map(wow_domain::EntityId) else {
        return false;
    };
    let Some(player) = state.entities.0.get(&player_id) else {
        return false;
    };
    state.session.in_world
        && state.position.player.is_some_and(|p| p.point.is_finite())
        && state.group.lifecycle == wow_state::group::GroupLifecycle::Solo
        && state.control.mover.is_none()
        && state.transport.attached != Some(true)
        && surface_safety(Some(state.position.flags), None) != SurfaceSafety::Unsafe
        && player.health.is_some_and(|(health, _)| health > 0)
        && player.in_combat() == Some(false)
        && player.mounted() == Some(false)
        && !state
            .auras
            .has_any(player_id, &[wow_state::life::GHOST_AURA_SPELL_ID])
        && state.active_cast_at(player_id, now_ms).is_none()
        && crate::combat::engagement::survival_attacker(snapshot).is_none()
        && !state.inventory.trade.open
        && state.inventory.current_loot.is_none()
        && !state.desync.suspect
}

pub fn nearby_bind_inn(
    snapshot: &wow_state::Snapshot,
    now_ms: u64,
) -> Option<wow_domain::EntityId> {
    let state = &snapshot.state;
    if !service_travel_safe(snapshot, now_ms) || state.position.moving {
        return None;
    }
    let from = state.position.player?;
    // The server has the final say; do not overwrite an unknown homebind or
    // repeatedly rebind at nearby inns when the current home is already useful.
    let home = state.session.homebind?;
    if home.map == from.map && home.point.distance(from.point) < 3000.0 {
        return None;
    }
    let mut inns = state.entities.0.values().filter(|entity| {
        entity
            .npc_flags
            .is_some_and(|flags| flags & 0x0001_0000 != 0)
            && !entity.hostile
            && entity.faction_reaction != wow_state::entities::FactionReaction::Hostile
            && crate::interaction::is_nearby_interactable_unit(entity, from, 5.0)
    });
    let inn = inns.next()?.id;
    inns.next().is_none().then_some(inn)
}

pub const HEARTHSTONE_ITEM: u32 = 6948;
pub const HEARTHSTONE_SPELL: u32 = 8690;

/// Choose an owned, authoritative Hearthstone only when the observed bind
/// point substantially cuts a requested same-map service journey.
pub fn hearthstone_for_service(
    snapshot: &wow_state::Snapshot,
    destination: wow_domain::WorldPosition,
    now_ms: u64,
) -> Option<wow_domain::GameplayCommand> {
    let state = &snapshot.state;
    if !service_travel_safe(snapshot, now_ms)
        || state.position.moving
        || !state.inventory.instances_authoritative
    {
        return None;
    }
    let from = state.position.player?;
    let home = state.session.homebind?;
    if home.map != from.map
        || destination.map != from.map
        || !home.point.is_finite()
        || !destination.point.is_finite()
        || from.point.distance(destination.point) < 1200.0
        || home.point.distance(destination.point) > 250.0
        || state
            .capabilities
            .spell_cooldowns
            .get(&HEARTHSTONE_SPELL)
            .is_some_and(|deadline| *deadline > now_ms)
    {
        return None;
    }
    (state
        .inventory
        .item_metadata
        .get(&HEARTHSTONE_ITEM)?
        .use_spell_id
        == HEARTHSTONE_SPELL)
        .then_some(())?;
    let stack = state
        .inventory
        .instances
        .values()
        .filter(|item| {
            item.item == HEARTHSTONE_ITEM
                && item.count > 0
                && crate::economy::bank::BACKPACK_SLOT_RANGE.contains(&item.backpack_slot)
        })
        .min_by_key(|item| (item.backpack_slot, item.guid.0))?;
    Some(wow_domain::GameplayCommand::UseItemInstance {
        item: HEARTHSTONE_ITEM,
        item_guid: stack.guid,
        backpack_slot: stack.backpack_slot,
        spell: HEARTHSTONE_SPELL,
        target: None,
        cast_count: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::EntityId;
    use wow_state::{
        AuthoritativeState, Snapshot,
        entities::{EntityKind, EntityState},
    };

    fn service_fixture() -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(wow_domain::WorldPosition {
            map: 1,
            point: wow_domain::Vec3::new(4000.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.session.homebind = Some(wow_domain::WorldPosition {
            map: 1,
            point: wow_domain::Vec3::default(),
            orientation: 0.0,
        });
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                ..Default::default()
            },
        );
        state
    }

    #[test]
    fn inn_bind_requires_authoritative_nearby_inn_and_distant_home() {
        let mut state = service_fixture();
        let inn = EntityState {
            id: EntityId(9),
            kind: EntityKind::Unit,
            interactable: true,
            npc_flags: Some(0x10000),
            position: state.position.player,
            ..Default::default()
        };
        state.entities.0.insert(inn.id, inn);
        assert_eq!(
            nearby_bind_inn(&Snapshot::from_state(&state), 0),
            Some(EntityId(9))
        );
        state.session.homebind = state.position.player;
        assert_eq!(nearby_bind_inn(&Snapshot::from_state(&state), 0), None);
        state.session.homebind = None;
        assert_eq!(nearby_bind_inn(&Snapshot::from_state(&state), 0), None);
    }

    #[test]
    fn hearthstone_requires_a_ready_owned_instance_and_shorter_same_map_service_trip() {
        let mut state = service_fixture();
        let destination = state.session.homebind.unwrap();
        state.inventory.instances_authoritative = true;
        state.inventory.item_metadata.insert(
            HEARTHSTONE_ITEM,
            wow_state::inventory::ItemTemplateMetadata {
                use_spell_id: HEARTHSTONE_SPELL,
                ..Default::default()
            },
        );
        state.inventory.instances.insert(
            EntityId(8),
            wow_state::inventory::InventoryItemInstance {
                item: HEARTHSTONE_ITEM,
                guid: EntityId(8),
                backpack_slot: 23,
                count: 1,
            },
        );
        assert!(hearthstone_for_service(&Snapshot::from_state(&state), destination, 0).is_some());
        assert!(
            hearthstone_for_service(
                &Snapshot::from_state(&state),
                state.position.player.unwrap(),
                0
            )
            .is_none()
        );
        state
            .capabilities
            .spell_cooldowns
            .insert(HEARTHSTONE_SPELL, 5);
        assert!(hearthstone_for_service(&Snapshot::from_state(&state), destination, 0).is_none());
        state.capabilities.spell_cooldowns.clear();
        state.position.moving = true;
        assert!(hearthstone_for_service(&Snapshot::from_state(&state), destination, 0).is_none());
    }

    fn safe_context(
        distance_yards: f32,
        ready_ability: Option<ReadyTravelAbility>,
    ) -> TravelContext {
        TravelContext {
            alive: Some(true),
            in_combat: Some(false),
            controlled: false,
            mounted: Some(false),
            surface: SurfaceSafety::Safe,
            distance_yards,
            ready_ability,
        }
    }

    fn ready_form() -> ReadyTravelAbility {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.capabilities.class_id = Some(11);
        state.capabilities.spells.insert(783);
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                power_type: Some(0),
                power: Some((100, 100)),
                health: Some((100, 100)),
                base_health: Some(100),
                base_mana: Some(100),
                power_cost_modifiers: Some([0; 7]),
                power_cost_multipliers: Some([0.0; 7]),
                shapeshift_form: Some(0),
                aura_state: Some(0),
                ..Default::default()
            },
        );
        ready_travel_ability(
            &Snapshot::from_state(&state),
            TravelAbilityKind::SpeedForm,
            783,
            u64::MAX,
        )
        .expect("known Travel Form has sufficient resources")
    }

    fn mount() -> ReadyTravelAbility {
        ReadyTravelAbility {
            kind: TravelAbilityKind::Mount,
            spell: 458,
        }
    }

    #[test]
    fn selects_a_ready_speed_form_on_a_safe_surface() {
        let form = ready_form();
        let action =
            select_travel_action(safe_context(30.0, Some(form)), &RuntimeTuning::default());
        assert_eq!(
            action,
            Some(TravelAction {
                kind: TravelAbilityKind::SpeedForm,
                spell: 783,
            })
        );
    }

    #[test]
    fn readiness_check_rejects_a_spell_that_is_not_known() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.capabilities.class_id = Some(11);
        assert_eq!(
            ready_travel_ability(
                &Snapshot::from_state(&state),
                TravelAbilityKind::SpeedForm,
                783,
                u64::MAX,
            ),
            None
        );
    }

    #[test]
    fn speed_form_threshold_is_inclusive_and_configurable() {
        let form = ready_form();
        let tuning = RuntimeTuning {
            movement: wow_infra::config::runtime_data::MovementTuning {
                travel_speed_form_min_yards: 35,
                path_straightness: 1.0,
            },
            ..RuntimeTuning::default()
        };
        assert_eq!(
            select_travel_action(safe_context(34.99, Some(form)), &tuning),
            None
        );
        assert!(select_travel_action(safe_context(35.0, Some(form)), &tuning).is_some());
    }

    #[test]
    fn mount_requires_enabled_setting_and_mount_threshold() {
        let mount = mount();
        let disabled = RuntimeTuning::default();
        assert_eq!(
            select_travel_action(safe_context(100.0, Some(mount)), &disabled),
            None
        );

        let enabled = RuntimeTuning {
            maintenance: wow_infra::config::runtime_data::MaintenanceTuning {
                auto_mount_enabled: true,
                auto_taxi_enabled: false,
                mount_min_travel_yards: 80,
                auto_bank_deposit_enabled: true,
                auto_professions_enabled: true,
                professions: Default::default(),
                bank_keep_item_ids: Vec::new(),
                ..Default::default()
            },
            ..RuntimeTuning::default()
        };
        assert_eq!(
            select_travel_action(safe_context(79.99, Some(mount)), &enabled),
            None
        );
        assert!(select_travel_action(safe_context(80.0, Some(mount)), &enabled).is_some());
    }

    #[test]
    fn deployed_mount_requirements_and_custom_form_are_independent() {
        let mut state = service_fixture();
        let player = EntityId(1);
        state.capabilities.class_id = Some(1);
        state.capabilities.spells.extend([458, 23229, 783]);
        let entity = state.entities.0.get_mut(&player).unwrap();
        entity.level = Some(5);
        entity.power_type = Some(1);
        entity.power = Some((0, 100));
        entity.base_mana = Some(0);
        entity.power_cost_modifiers = Some([0; 7]);
        entity.power_cost_multipliers = Some([0.; 7]);
        entity.shapeshift_form = Some(0);
        entity.aura_state = Some(0);
        assert!(
            ready_travel_ability(
                &Snapshot::from_state(&state),
                TravelAbilityKind::SpeedForm,
                783,
                u64::MAX
            )
            .is_some(),
            "known bespoke 783 does not require druid level or mana pool when final cost is zero"
        );
        assert!(
            crate::combat::readiness::check_spell_readiness(
                &Snapshot::from_state(&state),
                783,
                None,
                u64::MAX
            )
            .is_err(),
            "ordinary spell readiness does not authorize cross-class casts"
        );
        assert!(
            ready_travel_ability(
                &Snapshot::from_state(&state),
                TravelAbilityKind::Mount,
                458,
                u64::MAX
            )
            .is_none()
        );
        state.entities.0.get_mut(&player).unwrap().level = Some(20);
        assert!(
            ready_travel_ability(
                &Snapshot::from_state(&state),
                TravelAbilityKind::Mount,
                458,
                u64::MAX
            )
            .is_none(),
            "unknown riding skill is not eligibility"
        );
        state.professions.skills.insert(762, (75, 75));
        assert!(
            ready_travel_ability(
                &Snapshot::from_state(&state),
                TravelAbilityKind::Mount,
                458,
                u64::MAX
            )
            .is_some()
        );
        assert!(
            ready_travel_ability(
                &Snapshot::from_state(&state),
                TravelAbilityKind::Mount,
                23229,
                u64::MAX
            )
            .is_none()
        );
        state.entities.0.get_mut(&player).unwrap().level = Some(40);
        state.professions.skills.insert(762, (150, 150));
        assert!(
            ready_travel_ability(
                &Snapshot::from_state(&state),
                TravelAbilityKind::Mount,
                23229,
                u64::MAX
            )
            .is_some()
        );
        state.entities.0.get_mut(&player).unwrap().base_mana = None;
        assert!(
            ready_travel_ability(
                &Snapshot::from_state(&state),
                TravelAbilityKind::SpeedForm,
                783,
                u64::MAX
            )
            .is_none()
        );
        state.entities.0.get_mut(&player).unwrap().base_mana = Some(0);
        state
            .entities
            .0
            .get_mut(&player)
            .unwrap()
            .power_cost_modifiers = Some([5; 7]);
        assert!(
            ready_travel_ability(
                &Snapshot::from_state(&state),
                TravelAbilityKind::SpeedForm,
                783,
                u64::MAX
            )
            .is_none(),
            "nonzero final mana cost is never waived"
        );
    }

    #[test]
    #[ignore = "requires local extracted MAPS/VMAP/MMAP and deployed DBC assets"]
    fn local_environment_matches_real_indoor_and_outdoor_on_same_map() {
        use wow_navigation::environment::LocalEnvironment;
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let metadata = crate::combat::spells::travel_metadata().unwrap();
        assert!(
            wow_infra::world_knowledge::generate::verify_hashed_files(
                &root.join("dbc"),
                &metadata.source.sha256
            )
            .unwrap()
            .current()
        );
        let terrain = wow_navigation::TerrainSampler::new(root.join("maps")).unwrap();
        let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
            terrain,
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap();
        let samples = [
            (-6178.96, 131.833, 425.442),
            (-6131.969, 75.54, 417.728),
            (-5671.266, 722.6027, 388.87793),
            (-9159.686, -99.639, 74.899),
            (-8994.61, -107.461, 85.808),
            (-5585.736, -476.40277, 397.6889),
        ];
        let observations = samples.map(|(x, y, z)| {
            let p = wow_domain::WorldPosition {
                map: 0,
                point: wow_domain::Vec3::new(x, y, z),
                orientation: 0.,
            };
            let result = controller.local_environment(p, &metadata.environment);
            println!("{p:?}: {:?} {:?}", result.environment, result.source);
            result.environment
        });
        assert!(observations[..3].contains(&LocalEnvironment::Indoor));
        assert!(observations[3..].contains(&LocalEnvironment::Outdoor));
    }

    #[test]
    fn unsafe_unknown_or_unavailable_states_fail_closed() {
        let form = ready_form();
        let mut context = safe_context(100.0, Some(form));
        for surface in [SurfaceSafety::Unknown, SurfaceSafety::Unsafe] {
            context.surface = surface;
            assert_eq!(
                select_travel_action(context, &RuntimeTuning::default()),
                None
            );
        }

        context = safe_context(100.0, Some(form));
        context.alive = None;
        assert_eq!(
            select_travel_action(context, &RuntimeTuning::default()),
            None
        );
        context.alive = Some(false);
        assert_eq!(
            select_travel_action(context, &RuntimeTuning::default()),
            None
        );
        context.alive = Some(true);
        context.in_combat = None;
        assert_eq!(
            select_travel_action(context, &RuntimeTuning::default()),
            None
        );
        context.in_combat = Some(true);
        assert_eq!(
            select_travel_action(context, &RuntimeTuning::default()),
            None
        );
        context.in_combat = Some(false);
        context.controlled = true;
        assert_eq!(
            select_travel_action(context, &RuntimeTuning::default()),
            None
        );
        context.controlled = false;
        context.mounted = Some(true);
        assert_eq!(
            select_travel_action(context, &RuntimeTuning::default()),
            None
        );
        context.mounted = Some(false);
        context.ready_ability = None;
        assert_eq!(
            select_travel_action(context, &RuntimeTuning::default()),
            None
        );
    }
}
