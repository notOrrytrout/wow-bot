mod gift_trade;
mod progress_watchdog;
mod route_turn;
mod scheduler_timing;
mod shaman_totems;
mod social_chat;
mod survival;
use super::{LaneMessage, LaneState};
use crate::action::{ValidationContext, finalize};
use progress_watchdog::{
    Activity as ProgressActivity, Outcome as ProgressOutcome, ProgressWatchdog,
};
use scheduler_timing::WakeSource;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use wow_control_proto::WorkerToProxy;
use wow_domain::*;
use wow_domain::{distance::Yards, percentage::whole_percent, time::Millis};
use wow_infra::logging::structured::{
    DiagnosticLogger, DiagnosticStream, MOVEMENT_ROUTE_REJECTED, MOVEMENT_STEP_REJECTED,
};
use wow_policy::questing::{
    objectives::{
        ObjectiveResolution, resolve as resolve_objective, resolve_for_source,
        resolve_with_exclusions,
    },
    tasks::{QuestWorkId, QuestWorkKey, QuestWorkRuntime},
};
use wow_state::{ProtocolObservation, Snapshot, reduce};

mod battleground_escort;
mod combat_evidence;
mod combat_interrupt;
mod companion_recovery;
mod crafting;
mod death_knight_openers;
mod debug_action;
mod debug_enchant;
mod debug_processing;
mod debug_profession;
mod fishing;
mod frostmane;
mod life_tap;
mod local_search;
mod loot_lifecycle;
mod mana_gem;
mod profession_materials;
mod talent_progression;
mod taming;
mod turn_in_route;
mod warrior_next_swing;
use debug_action::PendingDebugAction;

#[derive(Clone, Copy, Debug)]
struct AirborneGroundHold {
    mover: Option<EntityId>,
    map: u32,
    observed_revision: Option<StateRevision>,
}

#[derive(Clone, Debug, Default)]
struct MovementLifecycleEvidence {
    selected: bool,
    first_dispatched_position: Option<Vec3>,
    dispatched: Option<(ActionId, StateRevision)>,
    transport: Option<bool>,
    observed: Option<StateRevision>,
}
#[derive(Clone, Debug)]
struct PendingMovement {
    runtime: crate::movement::MovementRuntime,
    destination: WorldPosition,
    alternate_destinations: Vec<Vec3>,
    turn_in_danger: Option<turn_in_route::TurnInAttempt>,
    turn_in_safe_anchor: Option<WorldPosition>,
    turn_in_alternate_planned: bool,
    search_detour: SearchDetour,
    destination_map_known: bool,
    acceptable_range: f32,
    resume: Option<GameplayCommand>,
    resume_pending: Option<PendingQuestAction>,
    resume_origin: PlanOrigin,
    work: QuestWorkRuntime,
    route_turn: route_turn::RouteTurn,
    last_step: Option<Instant>,
    awaiting_progress: bool,
    replanned_without_step: bool,
    quest_starter_hint: Option<wow_policy::questing::static_hints::QuestStartLocation>,
    operation_budget: Duration,
    purpose: MovementPurpose,
    started_at: Instant,
    last_progress_at: Instant,
    last_progress_position: Option<Vec3>,
    last_progress_log: Option<Instant>,
    progress_source: Option<&'static str>,
    progress_revision: Option<StateRevision>,
    lifecycle: MovementLifecycleEvidence,
    progress_flags: u32,
    airborne_hold: Option<AirborneGroundHold>,
    last_player_client_time: Option<u32>,
    last_position_update_at: Instant,
    route_failures: u8,
    transport: Option<(
        crate::movement::transport::TransportTraversal,
        crate::movement::transport::TransportProgress,
    )>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlayerLifeStatus {
    Alive,
    Dead,
    Ghost,
    Unknown,
}

impl PlayerLifeStatus {
    fn requires_recovery(self) -> bool {
        matches!(self, Self::Dead | Self::Ghost)
    }
}

fn quest_item_gameobject_open_command(target: EntityId) -> GameplayCommand {
    GameplayCommand::CastGameObject {
        spell: QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID,
        target,
        report_use: true,
    }
}

fn group_follow_stop_distance(intent: &MissionIntent) -> f32 {
    let role = match intent {
        MissionIntent::Party { role } | MissionIntent::Raid { role } => *role,
        _ => GroupRole::Auto,
    };
    wow_policy::group::follow::role_stop_distance(role)
}

fn repair_detour_should_continue(
    condition: wow_state::inventory::EquipmentCondition,
    group: wow_state::group::GroupLifecycle,
) -> bool {
    group != wow_state::group::GroupLifecycle::Active
        && wow_policy::maintenance::equipment_needs_repair(condition)
}

fn nearest_interactable_unit<F>(
    entities: &BTreeMap<EntityId, wow_state::entities::EntityState>,
    from: WorldPosition,
    max_distance: Option<f32>,
    mut eligible: F,
) -> Option<(EntityId, WorldPosition)>
where
    F: FnMut(&wow_state::entities::EntityState) -> bool,
{
    entities
        .values()
        .filter(|entity| {
            entity.kind == wow_state::entities::EntityKind::Unit
                && entity.interactable
                && eligible(entity)
        })
        .filter_map(|entity| entity.position.map(|position| (entity.id, position)))
        .filter(|(_, position)| {
            position.map == from.map
                && max_distance.is_none_or(|limit| position.point.distance(from.point) <= limit)
        })
        .min_by(|(_, left), (_, right)| {
            left.point
                .distance(from.point)
                .total_cmp(&right.point.distance(from.point))
        })
}

#[derive(Default)]
struct MainHandRecovery {
    attempts: BTreeMap<u32, u8>,
}

impl MainHandRecovery {
    fn delay(&mut self, item: u32) -> Duration {
        let attempts = self.attempts.entry(item).or_default();
        *attempts = (*attempts + 1).min(4);
        Duration::from_secs(15 << (*attempts - 1))
    }

    fn observe(&mut self, slots: &BTreeMap<u8, u32>) {
        if slots.get(&15).is_some_and(|&id| id != 0) {
            self.attempts.clear();
        }
    }
}

fn nearby_sell_vendor(snapshot: &Snapshot) -> Option<EntityId> {
    nearby_sell_vendor_if(snapshot, |_| true)
}

fn nearby_sell_vendor_if(
    snapshot: &Snapshot,
    include: impl Fn(EntityId) -> bool,
) -> Option<EntityId> {
    let position = snapshot
        .state
        .control
        .active_position(snapshot.state.position.player)?;
    let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
    nearest_interactable_unit(&snapshot.state.entities.0, position, Some(5.0), |entity| {
        include(entity.id)
            && catalog
                .vendor_offers_service(entity.entry, wow_infra::world_knowledge::VendorKind::Sell)
    })
    .map(|(vendor, _)| vendor)
}

fn nearby_class_trainer(snapshot: &Snapshot) -> Option<EntityId> {
    let position = snapshot
        .state
        .control
        .active_position(snapshot.state.position.player)?;
    nearest_interactable_unit(&snapshot.state.entities.0, position, Some(5.0), |entity| {
        entity
            .npc_flags
            .is_some_and(wow_policy::maintenance::is_class_trainer_flags)
    })
    .map(|(trainer, _)| trainer)
}

fn has_nearby_profession_trainer(
    snapshot: &Snapshot,
    selection: &wow_infra::config::runtime_data::ProfessionTrainingSelection,
) -> bool {
    snapshot.state.entities.0.values().any(|entity| {
        wow_policy::gathering::professions::is_nearby_profession_trainer(
            snapshot, entity.id, selection,
        )
    })
}

fn remembered_class_trainer_destination(
    snapshot: &Snapshot,
    remembered: &BTreeMap<u32, (WorldPosition, Instant)>,
    now: Instant,
) -> Option<WorldPosition> {
    let position = snapshot
        .state
        .control
        .active_position(snapshot.state.position.player)?;
    remembered
        .get(&position.map)
        .filter(|(_, observed_at)| {
            now.saturating_duration_since(*observed_at) <= CLASS_TRAINER_MEMORY_MAX_AGE
        })
        .map(|(trainer, _)| *trainer)
        .filter(|trainer| {
            trainer.point.distance(position.point) <= CLASS_TRAINER_DETOUR_RADIUS_YARDS
        })
}

struct RoutePlanJob {
    token: crate::movement::ReplanToken,
    stamped: crate::runtime::Stamped<WorldPosition>,
    cancellation: crate::runtime::CancellationToken,
    started_at: Instant,
    deadline_exceeded: bool,
    task: JoinHandle<Result<(Vec3, wow_navigation::PlannedRoute), wow_navigation::NavigationError>>,
}

#[derive(Clone, Copy)]
enum QuestLifecycleConfirmation {
    Giver(EntityId),
    Accept(u32, EntityId),
    TurnIn(u32, EntityId, QuestTurnInStep),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuestTurnInStep {
    Open,
    RequestReward,
    ChooseReward,
}

impl QuestTurnInStep {
    fn accepts_dialog(self, stage: &wow_state::quests::QuestTurnInStage) -> bool {
        match self {
            Self::Open => true,
            Self::RequestReward => matches!(
                stage,
                wow_state::quests::QuestTurnInStage::OfferReward { .. }
            ),
            Self::ChooseReward => false,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct FacingSamples {
    total: u32,
    matching_mover: u32,
    other_mover: u32,
    unchanged: u32,
    within_tolerance: u32,
    outside_tolerance: u32,
    invalid_angle: u32,
    last_orientation: Option<f32>,
}

impl FacingSamples {
    fn record(&mut self, matching: bool, orientation: f32, wanted: f32, tolerance: f32) {
        self.total = self.total.saturating_add(1);
        if !matching {
            self.other_mover = self.other_mover.saturating_add(1);
            return;
        }
        self.matching_mover = self.matching_mover.saturating_add(1);
        if !orientation.is_finite() {
            self.invalid_angle = self.invalid_angle.saturating_add(1);
            return;
        }
        if self.last_orientation == Some(orientation) {
            self.unchanged = self.unchanged.saturating_add(1);
        }
        self.last_orientation = Some(orientation);
        if crate::action::spatial::angular_distance(orientation, wanted) <= tolerance {
            self.within_tolerance = self.within_tolerance.saturating_add(1);
        } else {
            self.outside_tolerance = self.outside_tolerance.saturating_add(1);
        }
    }
}

type FacingTrace = (ActionId, GameplayCommand, PlanOrigin, Instant);

#[derive(Clone, Debug)]
struct PendingFacing {
    facing_action_id: ActionId,
    blocked_action_id: ActionId,
    blocked_command: GameplayCommand,
    samples: FacingSamples,
    initial_orientation: Option<f32>,
    origin: PlanOrigin,
    target: Option<EntityId>,
    target_at_dispatch: Option<WorldPosition>,
    needs_living_target: bool,
    mover: Option<EntityId>,
    orientation: f32,
    tolerance: f32,
    started_at: Instant,
    confirmed: bool,
    quest: Option<(GameplayCommand, ValidityStamp, WorldPosition)>,
}

#[derive(Clone, Copy, Debug)]
struct PendingTravelPreparation {
    kind: wow_policy::travel::TravelAbilityKind,
    spell: u32,
    destination: WorldPosition,
    work_id: QuestWorkId,
    deadline: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MovementPurpose {
    SearchArea,
    BattlegroundEscort(EntityId),
    LocalExploration,
    EmptyQuestField(EntityId),
    EmptyQuestHub,
    FrostmaneExploration,
    ApproachGroundedTarget,
    SurvivalApproach,
    TacticalReposition,
    Escape,
    CorpseRun,
    RepairVendor,
    ClassTrainer,
    ClassTrainingVendor,
    ProfessionTrainer,
    Banker,
}

const TURN_IN_SEARCH_RANGE: f32 = 5.0;
const TURN_IN_SEARCH_RETRY_DISTANCE: f32 = 50.0;
const QUEST_START_ARRIVAL_RANGE: f32 = 5.0;
const QUEST_DISCOVERY_STATUS_RADIUS: f32 = 15.0;
const QUEST_DISCOVERY_APPROACH_RADIUS: f32 = 120.0;
const QUEST_DISCOVERY_SWEEP_RADIUS: f32 = 18.0;
const QUEST_DISCOVERY_SWEEP_TIME: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
struct QuestDiscoverySweep {
    from: WorldPosition,
    toward: Vec3,
    since: Instant,
}

impl QuestDiscoverySweep {
    fn rank(self, player: WorldPosition, candidate: Vec3, now: Instant) -> u8 {
        u8::from(!self.prefers(player, candidate, now))
    }

    fn prefers(self, player: WorldPosition, candidate: Vec3, now: Instant) -> bool {
        let heading_x = self.toward.x - self.from.point.x;
        let heading_y = self.toward.y - self.from.point.y;
        player.map == self.from.map
            && now.saturating_duration_since(self.since) < QUEST_DISCOVERY_SWEEP_TIME
            && player.point.distance(self.toward) <= QUEST_DISCOVERY_SWEEP_RADIUS
            && candidate.distance(player.point) <= QUEST_DISCOVERY_SWEEP_RADIUS
            && (candidate.z - player.point.z).abs() <= 3.0
            && heading_x.hypot(heading_y) > 0.5
            && heading_x * (candidate.x - player.point.x)
                + heading_y * (candidate.y - player.point.y)
                >= 0.
    }
}

const QUEST_START_EMPTY_LOG_RADIUS_YARDS: f32 = 200.0;
const EMPTY_QUEST_DISCOVERY_TRIP_LIMIT: u8 = 3;
const QUEST_START_HUB_SWEEP_RADIUS_YARDS: f32 = 40.0;
const BANK_ACTION_TIMEOUT: Duration = Duration::from_secs(8);
const BANK_RETRY_DELAY: Duration = Duration::from_secs(30);
const QUEST_SEARCH_ARRIVAL_RANGE: f32 = 18.0;
const QUEST_LOCAL_SEARCH_RADIUS: f32 = 250.0;
const QUEST_DEFINITION_ATTEMPTS: u8 = 3;
const QUEST_EMPTY_PULL_INTERVAL: Duration = Duration::from_secs(45);
const QUEST_EMPTY_FIELD_INTERVAL: Duration = Duration::from_secs(60);
const QUEST_EMPTY_FIELD_HORIZON: f32 = 90.;
const QUEST_EMPTY_FIELD_ROUTE_LIMIT: f32 = 120.;
const QUEST_EMPTY_SERVICE_RADIUS: f32 = 45.;
const QUEST_GIVER_FALLBACK_INTERVAL: Duration = Duration::from_secs(10);
const QUEST_SEARCH_RETRY_DELAY: Duration = Duration::from_secs(5);
const QUEST_WAYPOINT_RETRY_DELAY: Duration = Duration::from_secs(30);
const OPPORTUNISTIC_TURN_IN_RETRY_DELAY: Duration = Duration::from_secs(30);
const TRANSPORT_LEG_TIMEOUT: Duration = Duration::from_secs(180);
const QUEST_ITEM_SOURCE_SEARCH_RADIUS: f32 = 5_000.0;
const QUEST_TOOL_SEARCH_RANGE: f32 = 12.0;
const MAX_INTERACTION_RETRIES: usize = 512;
const MAX_CORPSE_RECLAIM_ATTEMPTS: u8 = 3;
const LOOT_ERROR_MASTER_INV_FULL: u8 = 12;
const CORPSE_HOSTILE_CLEARANCE_YARDS: f32 = 18.0;
const ENGINE_TICK_INTERVAL: Duration = Duration::from_millis(250);
const MOVEMENT_STEP_INTERVAL: Duration = Duration::from_millis(100);
const MOVEMENT_STALL_TIMEOUT: Duration = Duration::from_secs(5);
const MOVEMENT_OPERATION_TIMEOUT: Duration = Duration::from_secs(90);
const QUEST_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(10);
const RECOVERY_VENDOR_BUY_PENDING_TIMEOUT: Duration = Duration::from_secs(30);
const COMBAT_POTION_FALLBACK_LOCKOUT: Duration = Duration::from_secs(60 * 60);
const COMBAT_HEALTHSTONE_RETRY: Duration = Duration::from_secs(5);
const COMBAT_EMERGENCY_HEALTH_ITEM_RETRY: Duration = Duration::from_secs(30);
const BATTLEGROUND_STATUS_RETRY: Duration = Duration::from_secs(15);
const BATTLEGROUND_ACTIVE_STATUS_RETRY: Duration = Duration::from_secs(30);
const BATTLEGROUND_QUEUE_START_DELAY: Duration = Duration::from_secs(2);
const BATTLEGROUND_QUEUE_RETRY: Duration = Duration::from_secs(30);
const BATTLEGROUND_PORT_RETRY: Duration = Duration::from_secs(15);
const BATTLEGROUND_EXIT_RETRY: Duration = Duration::from_secs(5);
const MOVEMENT_STEP_EARLY_TOLERANCE: Duration = Duration::from_millis(10);
const BASE_RUN_SPEED_YARDS_PER_SECOND: f32 = 7.0;
const ROUTE_PLAN_DEADLINE: Duration = wow_navigation::ROUTE_PLANNING_DEADLINE;
const CLASS_TRAINER_DETOUR_RADIUS_YARDS: f32 = 30.0;
const CLASS_TRAINER_MEMORY_MAX_AGE: Duration = Duration::from_secs(6 * 60 * 60);
const CLASS_TRAINER_TRAVEL_RETRY: Duration = Duration::from_secs(5 * 60);
const CLASS_TRAINING_VENDOR_WINDOW: Duration = Duration::from_secs(60);
const CLASS_TRAINING_VENDOR_RADIUS: f32 = 120.0;
const BANKER_DETOUR_RADIUS_YARDS: f32 = 30.0;
const BANKER_MEMORY_MAX_AGE: Duration = Duration::from_secs(30 * 60);
const BANKER_TRAVEL_RETRY: Duration = Duration::from_secs(5 * 60);
const CLASS_TRAINER_MONEY_RESERVE_COPPER: u64 = 1_000;
const PROFESSION_TRAINER_DETOUR_RADIUS_YARDS: f32 = 30.0;
const PROFESSION_TRAINER_TRAVEL_RETRY: Duration = Duration::from_secs(5 * 60);
const MAILBOX_ACTION_TIMEOUT: Duration = Duration::from_secs(15);
const MAILBOX_RETRY_DELAY: Duration = Duration::from_secs(30);

fn recovery_vendor_buy_pending_done(
    baseline_count: u32,
    current_count: u32,
    deadline: Instant,
    now: Instant,
) -> bool {
    current_count != baseline_count || deadline <= now
}

fn combat_potion_lockout_ready(lockout_until: Option<Instant>, now: Instant) -> bool {
    lockout_until.is_none_or(|deadline| deadline <= now)
}

fn waiting_for_mail_observation(
    pending_generation: u64,
    current_generation: u64,
    deadline: Instant,
    now: Instant,
) -> bool {
    pending_generation == current_generation && deadline > now
}

fn heal_positions_changed(
    previous: (WorldPosition, WorldPosition),
    current: (WorldPosition, WorldPosition),
) -> bool {
    [(previous.0, current.0), (previous.1, current.1)]
        .into_iter()
        .any(|(old, new)| {
            old.map == new.map
                && Yards::between(old.point, new.point).is_some_and(|distance| distance.0 >= 1.)
        })
}

fn combat_item_retry_ready(retry_until: Option<Instant>, now: Instant) -> bool {
    retry_until.is_none_or(|deadline| deadline <= now)
}

fn ordinary_damage_targets(command: &GameplayCommand, enemy: EntityId) -> bool {
    match command {
        GameplayCommand::Attack(target) => *target == enemy,
        GameplayCommand::Cast {
            spell,
            target: Some(target),
        } if *target == enemy => {
            wow_policy::combat::spells::metadata(*spell).is_some_and(|data| data.attack_spell)
        }
        _ => false,
    }
}

fn combat_item_use_authorized(snapshot: &Snapshot, target: EntityId, recovery: bool) -> bool {
    let Some(player) = snapshot.state.session.character_guid.map(EntityId) else {
        return false;
    };
    recovery
        || snapshot
            .state
            .entities
            .0
            .get(&player)
            .and_then(wow_state::entities::EntityState::in_combat)
            == Some(true)
        || snapshot
            .state
            .entities
            .0
            .get(&target)
            .and_then(wow_state::entities::EntityState::in_combat)
            == Some(true)
}

fn combat_item_command(
    selection: wow_policy::combat::consumables::CombatItemUse,
    player: EntityId,
) -> GameplayCommand {
    GameplayCommand::UseItemInstance {
        item: selection.item,
        item_guid: selection.instance.guid,
        backpack_slot: selection.instance.backpack_slot,
        spell: selection.spell,
        target: Some(player),
        cast_count: 0,
    }
}

#[derive(Clone, Debug)]
enum PendingQuestAction {
    Combat {
        target: EntityId,
        target_state: Option<Box<wow_state::entities::EntityState>>,
        started: Instant,
        cycle: Duration,
    },
    CorpseLoot {
        target: EntityId,
        baseline_generation: u64,
        started: Instant,
    },
    CorpseLootDelay {
        target: EntityId,
        arrived_at: Instant,
    },
    Loot {
        item: u32,
        target: EntityId,
        baseline_count: u32,
        baseline_generation: u64,
        started: Instant,
    },
    Interact {
        target: EntityId,
        started: Instant,
    },
    QuestObjectUse {
        quest: u32,
        target: EntityId,
        objective: Option<usize>,
        item: Option<u32>,
        baseline_progress: u32,
        baseline_count: u32,
        started: Instant,
    },
    ControlActivation {
        target: EntityId,
        started: Instant,
    },
    QuestCredit {
        quest: u32,
        objective: usize,
        baseline: u32,
        target: EntityId,
        started: Instant,
        label: &'static str,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DispatchOutcome {
    Sent,
    DeferredMovement,
    DeferredSpatial,
    DeferredDismount,
    Rejected,
    TransportClosed,
}

struct PendingDismount {
    action: Option<ProposedAction>,
    quest_action: Option<PendingQuestAction>,
    mission_revision: MissionRevision,
    player: Option<EntityId>,
    started_at: Instant,
    last_sent_at: Option<Instant>,
    attempts: u8,
}

#[derive(Clone, Copy)]
struct GroupPullDelay {
    target: EntityId,
    group_generation: u64,
    map: Option<u32>,
    started_at: Instant,
}

const TRAVEL_FORM_SPELL_IDS: [u32; 2] = [783, 2645];
const DISMOUNT_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const DISMOUNT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DISMOUNT_ATTEMPTS: u8 = 5;
const PLAYER_RECOVERY_MAX: Duration = Duration::from_secs(32);
const PLAYER_RECOVERY_STALL: Duration = Duration::from_secs(6);
const PLAYER_RECOVERY_START_GRACE: Duration = Duration::from_secs(2);
const PLAYER_RECOVERY_RETRY: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
struct ActivePlayerRecovery {
    selection: wow_policy::maintenance::PlayerRecoveryItem,
    started_at: Instant,
    deadline: Instant,
    last_progress_at: Instant,
    last_resource: u32,
    aura_seen: bool,
}

type SearchKey = (u32, usize, u32);
type SearchWaypoint = (u32, u32, u32, u32);

fn inventory_totals(items: &[wow_state::inventory::InventoryItemInstance]) -> BTreeMap<u32, u32> {
    let mut totals = BTreeMap::<u32, u32>::new();
    for instance in items {
        let count = totals.entry(instance.item).or_default();
        *count = count.saturating_add(instance.count);
    }
    totals
}

fn inventory_increases(
    current: &BTreeMap<u32, u32>,
    previous: &BTreeMap<u32, u32>,
) -> BTreeMap<u32, u32> {
    current
        .iter()
        .filter_map(|(&item, &count)| {
            let increase = count.saturating_sub(previous.get(&item).copied().unwrap_or_default());
            (increase > 0).then_some((item, increase))
        })
        .collect()
}

// One recent, server-confirmed reward can label a subsequent observed offer
// from the same NPC. This is evidence of sequence, not a quest-chain edge.
struct PostRewardOffer {
    giver: EntityId,
    rewarded_quest: u32,
    rewarded_at: Instant,
    offered_quest: Option<u32>,
}

impl PostRewardOffer {
    fn current(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.rewarded_at) <= Duration::from_secs(10)
    }
}

pub struct LaneEngine {
    pub state: LaneState,
    rx: mpsc::Receiver<LaneMessage>,
    proxy: mpsc::Sender<WorkerToProxy>,
    next_action: u64,
    next_task: u64,
    next_work: u64,
    progress_watchdog: ProgressWatchdog,
    gift_trade: gift_trade::GiftTrade,
    last_quest_step: Option<Instant>,
    last_social_reply: Option<Instant>,
    pending_accept: Option<(u32, EntityId, Instant)>,
    follow_up: Option<(EntityId, Instant)>,
    post_reward_offer: Option<PostRewardOffer>,
    acceptance_trace: Option<(ActionId, u32, EntityId, Instant)>,
    quest_definition_retry: BTreeMap<u32, (u8, Instant)>,
    last_quest_giver_fallback: Option<Instant>,
    last_empty_quest_pull: Option<Instant>,
    last_empty_quest_field: Option<Instant>,
    empty_quest_hub_goal: Option<WorldPosition>,
    empty_quest_hub_pull_until: Option<Instant>,
    last_empty_quest_hub_end: Option<Instant>,
    empty_quest_checked_hubs: Vec<WorldPosition>,
    empty_quest_discovery_trips: u8,
    pending_giver_interaction: Option<(EntityId, Instant)>,
    pending_quest_transport: Option<(ActionId, QuestLifecycleConfirmation)>,
    giver_retry_after: BTreeMap<EntityId, (u8, Instant)>,
    empty_quest_givers: BTreeSet<EntityId>,
    pending_turn_in: Option<(u32, EntityId, Instant, QuestTurnInStep)>,
    reward_metadata_waiting: Option<(u32, Instant)>,
    last_turn_in_search_query: Option<(u32, Instant)>,
    turn_in_search_failures: BTreeMap<u32, turn_in_route::TurnInSearchFailure>,
    opportunistic_turn_in_after: BTreeMap<u32, Instant>,
    pending_movement: Option<PendingMovement>,
    next_movement: u64,
    route_job: Option<RoutePlanJob>,
    pending_facing: Option<PendingFacing>,
    facing_trace: Option<FacingTrace>,
    facing_transport_trace: Option<(ActionId, ActionId, Instant)>,
    pending_dismount: Option<PendingDismount>,
    assumed_facing: Option<(EntityId, f32, Instant)>,
    pending_quest_action: Option<PendingQuestAction>,
    interaction_retry_after: BTreeMap<(u32, EntityId), (u8, Instant)>,
    local_search: BTreeMap<SearchKey, local_search::LocalSweep>,
    exhausted_local_search: BTreeMap<SearchKey, local_search::LocalSweep>,
    local_search_focus: Option<SearchKey>,
    taming_lesson_attempts: BTreeSet<u32>,
    frostmane_exploration_sent: bool,
    quest_discovery_sweep: Option<QuestDiscoverySweep>,
    quest_start_search_attempts: BTreeSet<(u32, u32, u32, u32)>,
    quest_search_visited: BTreeMap<SearchKey, BTreeSet<SearchWaypoint>>,
    quest_waypoint_retry_after: BTreeMap<(SearchKey, SearchWaypoint), Instant>,
    search_retry_after: BTreeMap<SearchKey, Instant>,
    combat_target_retry_after: BTreeMap<EntityId, Instant>,
    current_work: Option<QuestWorkRuntime>,
    last_wait_reason: Option<String>,
    combat_evidence: combat_evidence::CombatEvidence,
    talent_flow: talent_progression::TalentFlow,
    training_report: Option<(Instant, serde_json::Value)>,
    last_dispatch: DispatchOutcome,
    wake_source: WakeSource,
    mission_character: Option<u64>,
    debug_receipts: Option<mpsc::Sender<wow_control_proto::DebugReceiptUpdate>>,
    pending_debug: Option<PendingDebugAction>,
    craft: crafting::CraftFlow,
    profession_materials: profession_materials::MaterialFlow,
    debug_vendor_quote: Option<(EntityId, Instant)>,
    debug_request_history: Vec<(u64, u64)>,
    movement_controller: Option<wow_navigation::MovementController>,
    transport_routes: Option<wow_navigation::transports::ValidatedTransportRoutes>,
    runtime_tuning: wow_infra::config::runtime_data::RuntimeTuning,
    pending_travel_preparation: Option<PendingTravelPreparation>,
    travel_preparation_skipped: Option<(QuestWorkId, WorldPosition)>,
    diagnostics: Option<DiagnosticLogger>,
    credited_quest_targets: BTreeSet<(u32, usize, EntityId)>,
    loot_lifecycle: loot_lifecycle::LootLifecycle,
    loot_retry_after: BTreeMap<EntityId, (u8, Option<Instant>)>,
    bag_full_loot_targets: BTreeSet<EntityId>,
    bag_relief_equip_pending: Option<Instant>,
    bag_relief_list_pending: Option<(EntityId, Instant)>,
    bag_relief_sale_pending: Option<(EntityId, u32, Instant, Option<u64>)>,
    bag_relief_rejected_sales: BTreeSet<EntityId>,
    queried_item_templates: BTreeSet<u32>,
    looted_corpses: BTreeSet<EntityId>,
    corpses_ready_to_loot: BTreeSet<EntityId>,
    los_blocked: BTreeSet<EntityId>,
    los_attempts: BTreeMap<EntityId, u8>,
    heal_spatial_failures: BTreeMap<EntityId, (WorldPosition, WorldPosition)>,
    server_range_recovery: BTreeMap<EntityId, (crate::action::spatial::ServerRangeCorrection, u8)>,
    behind_reposition_pending: BTreeSet<(u32, EntityId)>,
    behind_retry_after: BTreeMap<(u32, EntityId), Instant>,
    behind_retry_cast_allowed: BTreeSet<(u32, EntityId)>,
    main_hand_recovery: MainHandRecovery,
    maintenance_retry_after: BTreeMap<(u32, EntityId), Instant>,
    active_player_recovery: Option<ActivePlayerRecovery>,
    combat_potion_lockout_until: Option<Instant>,
    combat_potion_retry_until: Option<Instant>,
    combat_healthstone_retry_until: Option<Instant>,
    combat_emergency_health_item_retry_until: Option<Instant>,
    recovery_vendor_buy_pending: Option<(u32, u32, Instant)>,
    repair_pending: Option<(wow_state::inventory::EquipmentCondition, Instant)>,
    repair_retry_after: Option<Instant>,
    remembered_class_trainers: BTreeMap<u32, (WorldPosition, Instant)>,
    remembered_bankers: BTreeMap<u32, (WorldPosition, Instant)>,
    class_training_character: Option<u64>,
    last_player_level: Option<u32>,
    class_training_due: bool,
    class_training_funding: Option<(u64, Instant)>,
    class_trainer_travel_retry_after: Option<Instant>,
    profession_trainer_travel_retry_after: Option<Instant>,
    mailbox_list_pending: Option<(EntityId, u64, Instant)>,
    mailbox_source: Option<EntityId>,
    mail_action_pending: Option<(u64, Instant)>,
    mail_retry_after: Option<Instant>,
    bank_open_pending: Option<(EntityId, Instant)>,
    bank_deposit_pending: Option<(EntityId, EntityId, u32, Instant)>,
    bank_retry_after: Option<Instant>,
    bank_travel_retry_after: Option<Instant>,
    last_maintenance_tick: Option<Instant>,
    last_life_tap: Option<life_tap::RecoveryEvidence>,
    mage_mana_gem_attempts: BTreeMap<EntityId, mana_gem::Attempt>,
    last_maintenance_status: Option<String>,
    post_combat_loot: Option<(EntityId, Instant, Option<wow_state::entities::EntityState>)>,
    last_battleground_escort: Option<(EntityId, WorldPosition)>,
    battleground_status_retry_after: Option<Instant>,
    battleground_status_requested_at: Option<Instant>,
    battleground_queue_retry_after: Option<Instant>,
    battleground_port_retry_after: Option<Instant>,
    battleground_exit_retry_after: Option<Instant>,
    group_loot_roll_observed_at: BTreeMap<EntityId, Instant>,
    group_loot_votes_sent: std::collections::BTreeSet<EntityId>,
    last_recovery_action: Option<Instant>,
    login_started: Option<Instant>,
    last_logged_player_life_status: Option<PlayerLifeStatus>,
    safety: survival::Safety,
    corpse_reclaim_attempts: u8,
    corpse_recovery_generation: u64,
    last_survival_action: Option<(EntityId, Instant)>,
    pve_interrupts: combat_interrupt::PveInterrupts,
    last_overpower_attempt: Option<(u64, Instant)>,
    shaman_totems: shaman_totems::TotemDispatch,
    death_knight_openers: death_knight_openers::DeathKnightOpeners,
    rogue_cheap_shot_sent: bool,
    warrior_next_swing: warrior_next_swing::WarriorNextSwing,
    fishing: fishing::FishingCycle,
    gather_dispatched_until: Option<Instant>,
    attempted_skinning: BTreeSet<EntityId>,
    group_pull_delay: Option<GroupPullDelay>,
    next_standalone_group_heal: Option<Instant>,
    priest_shield_attempts: BTreeMap<EntityId, (StateRevision, Instant)>,
}

impl LaneEngine {
    pub fn new(
        state: LaneState,
        rx: mpsc::Receiver<LaneMessage>,
        proxy: mpsc::Sender<WorkerToProxy>,
    ) -> Self {
        let corpse_recovery_generation = state.authoritative.life.recovery_generation;
        Self {
            state,
            rx,
            proxy,
            next_action: 1,
            next_task: 1,
            next_work: 1,
            progress_watchdog: ProgressWatchdog::default(),
            gift_trade: Default::default(),
            last_quest_step: None,
            last_social_reply: None,
            pending_accept: None,
            follow_up: None,
            post_reward_offer: None,
            acceptance_trace: None,
            quest_definition_retry: BTreeMap::new(),
            last_quest_giver_fallback: None,
            last_empty_quest_pull: None,
            last_empty_quest_field: None,
            empty_quest_hub_goal: None,
            empty_quest_hub_pull_until: None,
            last_empty_quest_hub_end: None,
            empty_quest_checked_hubs: Vec::new(),
            empty_quest_discovery_trips: 0,
            pending_giver_interaction: None,
            pending_quest_transport: None,
            giver_retry_after: BTreeMap::new(),
            empty_quest_givers: BTreeSet::new(),
            pending_turn_in: None,
            reward_metadata_waiting: None,
            last_turn_in_search_query: None,
            turn_in_search_failures: BTreeMap::new(),
            opportunistic_turn_in_after: BTreeMap::new(),
            pending_movement: None,
            next_movement: 1,
            route_job: None,
            pending_facing: None,
            facing_trace: None,
            facing_transport_trace: None,
            pending_dismount: None,
            assumed_facing: None,
            pending_quest_action: None,
            interaction_retry_after: BTreeMap::new(),
            local_search: BTreeMap::new(),
            exhausted_local_search: BTreeMap::new(),
            local_search_focus: None,
            taming_lesson_attempts: BTreeSet::new(),
            frostmane_exploration_sent: false,
            quest_discovery_sweep: None,
            quest_start_search_attempts: BTreeSet::new(),
            quest_search_visited: BTreeMap::new(),
            quest_waypoint_retry_after: BTreeMap::new(),
            search_retry_after: BTreeMap::new(),
            combat_target_retry_after: BTreeMap::new(),
            current_work: None,
            last_wait_reason: None,
            combat_evidence: Default::default(),
            talent_flow: Default::default(),
            training_report: None,
            last_dispatch: DispatchOutcome::Rejected,
            wake_source: WakeSource::Unknown,
            mission_character: None,
            debug_receipts: None,
            pending_debug: None,
            craft: Default::default(),
            profession_materials: Default::default(),
            debug_vendor_quote: None,
            debug_request_history: Vec::new(),
            movement_controller: None,
            transport_routes: None,
            runtime_tuning: wow_infra::config::runtime_data::RuntimeTuning::default(),
            pending_travel_preparation: None,
            travel_preparation_skipped: None,
            diagnostics: None,
            credited_quest_targets: BTreeSet::new(),
            loot_lifecycle: Default::default(),
            loot_retry_after: BTreeMap::new(),
            bag_full_loot_targets: BTreeSet::new(),
            bag_relief_equip_pending: None,
            bag_relief_list_pending: None,
            bag_relief_sale_pending: None,
            bag_relief_rejected_sales: BTreeSet::new(),
            queried_item_templates: BTreeSet::new(),
            looted_corpses: BTreeSet::new(),
            corpses_ready_to_loot: BTreeSet::new(),
            los_blocked: BTreeSet::new(),
            los_attempts: BTreeMap::new(),
            heal_spatial_failures: BTreeMap::new(),
            server_range_recovery: BTreeMap::new(),
            behind_reposition_pending: BTreeSet::new(),
            behind_retry_after: BTreeMap::new(),
            behind_retry_cast_allowed: BTreeSet::new(),
            main_hand_recovery: MainHandRecovery::default(),
            maintenance_retry_after: BTreeMap::new(),
            active_player_recovery: None,
            combat_potion_lockout_until: None,
            combat_potion_retry_until: None,
            combat_healthstone_retry_until: None,
            combat_emergency_health_item_retry_until: None,
            recovery_vendor_buy_pending: None,
            repair_pending: None,
            repair_retry_after: None,
            remembered_class_trainers: BTreeMap::new(),
            remembered_bankers: BTreeMap::new(),
            class_training_character: None,
            last_player_level: None,
            class_training_due: false,
            class_training_funding: None,
            class_trainer_travel_retry_after: None,
            profession_trainer_travel_retry_after: None,
            mailbox_list_pending: None,
            mailbox_source: None,
            mail_action_pending: None,
            mail_retry_after: None,
            bank_open_pending: None,
            bank_deposit_pending: None,
            bank_retry_after: None,
            bank_travel_retry_after: None,
            last_maintenance_tick: None,
            last_life_tap: None,
            mage_mana_gem_attempts: BTreeMap::new(),
            last_maintenance_status: None,
            post_combat_loot: None,
            last_battleground_escort: None,
            battleground_status_retry_after: None,
            battleground_status_requested_at: None,
            battleground_queue_retry_after: None,
            battleground_port_retry_after: None,
            battleground_exit_retry_after: None,
            group_loot_roll_observed_at: BTreeMap::new(),
            group_loot_votes_sent: std::collections::BTreeSet::new(),
            last_recovery_action: None,
            login_started: None,
            last_logged_player_life_status: None,
            safety: Default::default(),
            corpse_reclaim_attempts: 0,
            corpse_recovery_generation,
            last_survival_action: None,
            pve_interrupts: Default::default(),
            last_overpower_attempt: None,
            shaman_totems: Default::default(),
            death_knight_openers: Default::default(),
            rogue_cheap_shot_sent: false,
            warrior_next_swing: Default::default(),
            fishing: Default::default(),
            gather_dispatched_until: None,
            attempted_skinning: BTreeSet::new(),
            group_pull_delay: None,
            next_standalone_group_heal: None,
            priest_shield_attempts: BTreeMap::new(),
        }
    }

    pub fn with_movement_controller(
        mut self,
        controller: wow_navigation::MovementController,
    ) -> Self {
        self.movement_controller = Some(controller);
        self
    }

    pub fn with_transport_routes(
        mut self,
        routes: wow_navigation::transports::ValidatedTransportRoutes,
    ) -> Self {
        self.transport_routes = Some(routes);
        self
    }

    pub fn with_runtime_tuning(
        mut self,
        tuning: wow_infra::config::runtime_data::RuntimeTuning,
    ) -> Self {
        self.runtime_tuning = tuning;
        self
    }

    pub fn with_diagnostics(mut self, diagnostics: DiagnosticLogger) -> Self {
        self.diagnostics = Some(diagnostics);
        self
    }

    fn diagnostic(&self, stream: DiagnosticStream, record_type: &str, fields: serde_json::Value) {
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics.record(stream, self.state.lane, record_type, fields);
        }
    }

    fn action_requires_on_foot(command: &GameplayCommand) -> bool {
        matches!(
            command,
            GameplayCommand::Attack(_)
                | GameplayCommand::Cast { .. }
                | GameplayCommand::CastOnItem { .. }
                | GameplayCommand::EnchantEquipment { .. }
                | GameplayCommand::AcceptQuest { .. }
                | GameplayCommand::TurnInQuest { .. }
                | GameplayCommand::RequestQuestReward { .. }
                | GameplayCommand::ChooseQuestReward { .. }
                | GameplayCommand::Interact(_)
                | GameplayCommand::UseGameObject(_)
                | GameplayCommand::CastGameObject { .. }
                | GameplayCommand::Gather(_)
                | GameplayCommand::GatherResource { .. }
                | GameplayCommand::SkinCorpse { .. }
                | GameplayCommand::VendorList { .. }
                | GameplayCommand::VendorBuy { .. }
                | GameplayCommand::VendorSell { .. }
                | GameplayCommand::RepairEquipment { .. }
                | GameplayCommand::TrainerList { .. }
                | GameplayCommand::TrainerBuy { .. }
                | GameplayCommand::BankActivate { .. }
                | GameplayCommand::BankDeposit { .. }
                | GameplayCommand::AuctionBuy { .. }
                | GameplayCommand::TradeAccept { .. }
                | GameplayCommand::MailboxList { .. }
                | GameplayCommand::MailTake { .. }
        )
    }

    fn observed_travel_forms(&self) -> Vec<u32> {
        let Some(player) = self.authoritative_player_id() else {
            return Vec::new();
        };
        let auras = self.state.authoritative.auras.spells(player);
        TRAVEL_FORM_SPELL_IDS
            .into_iter()
            .filter(|spell| auras.contains(spell))
            .collect()
    }

    fn authoritative_player_id(&self) -> Option<EntityId> {
        self.state
            .authoritative
            .session
            .character_guid
            .map(EntityId)
    }

    fn observed_mounted(&self) -> Option<bool> {
        self.authoritative_player_id()
            .and_then(|player| self.state.authoritative.entities.0.get(&player))
            .and_then(wow_state::entities::EntityState::mounted)
    }

    fn player_is_on_foot(&self) -> bool {
        self.observed_mounted() == Some(false) && self.observed_travel_forms().is_empty()
    }

    fn travel_cleanup_required(&self) -> bool {
        self.observed_mounted() == Some(true) || !self.observed_travel_forms().is_empty()
    }

    fn begin_travel_cleanup(&mut self) {
        if self.pending_dismount.is_none() {
            self.pending_dismount = Some(PendingDismount {
                action: None,
                quest_action: None,
                mission_revision: self.state.mission_revision,
                player: self.authoritative_player_id(),
                started_at: Instant::now(),
                last_sent_at: None,
                attempts: 0,
            });
        }
    }

    async fn service_pending_dismount(&mut self) -> bool {
        let Some(pending) = self.pending_dismount.as_ref() else {
            return true;
        };
        if !self.state.runnable() || self.state.activation != ActivationStage::Act {
            self.pending_dismount = None;
            return true;
        }
        if pending.mission_revision != self.state.mission_revision
            || pending.player != self.authoritative_player_id()
            || pending
                .action
                .as_ref()
                .is_some_and(|action| action.stamp.mission != self.state.stamp().mission)
        {
            tracing::info!(lane=?self.state.lane, command=?pending.action.as_ref().map(|action| &action.command), "travel-form cleanup canceled because its mission or player changed");
            self.pending_dismount = None;
            return true;
        }
        if self.player_is_on_foot() {
            let Some(mut pending) = self.pending_dismount.take() else {
                return true;
            };
            if let Some(mut action) = pending.action.take() {
                action.stamp = self.state.stamp();
                tracing::info!(lane=?self.state.lane, command=?action.command, attempts=pending.attempts, "authoritative on-foot state confirmed; resuming blocked action");
                if let Some(quest_action) = pending.quest_action.take() {
                    return self
                        .dispatch_quest_semantic(action.command, quest_action)
                        .await;
                }
                let _ = self.submit(action).await;
            }
            return true;
        }
        let now = Instant::now();
        let expired = self.pending_dismount.as_ref().is_some_and(|pending| {
            now.saturating_duration_since(pending.started_at) >= DISMOUNT_TIMEOUT
                || pending.attempts >= MAX_DISMOUNT_ATTEMPTS
        });
        if expired {
            let pending = self
                .pending_dismount
                .take()
                .expect("pending cleanup was checked");
            tracing::warn!(lane=?self.state.lane, command=?pending.action.map(|action| action.command), attempts=pending.attempts, timeout_ms=DISMOUNT_TIMEOUT.as_millis(), "travel-form cleanup stopped without authoritative on-foot confirmation");
            self.waiting(
                "travel-form cleanup was not confirmed; blocked action was canceled".into(),
            );
            return true;
        }
        let due = self.pending_dismount.as_ref().is_some_and(|pending| {
            pending
                .last_sent_at
                .is_none_or(|last| now.saturating_duration_since(last) >= DISMOUNT_RETRY_INTERVAL)
        });
        if due {
            let mounted = self.observed_mounted();
            if mounted == Some(true) {
                let _ = self
                    .propose_command(GameplayCommand::CancelMount, false)
                    .await;
            }
            for spell in self.observed_travel_forms() {
                let _ = self
                    .propose_command(GameplayCommand::CancelAura { spell }, false)
                    .await;
            }
            if let Some(pending) = self.pending_dismount.as_mut() {
                pending.last_sent_at = Some(now);
                pending.attempts = pending.attempts.saturating_add(1);
            }
        }
        self.waiting("travel-form cleanup is waiting for authoritative on-foot state".into());
        true
    }

    fn mission_kind(&self) -> &'static str {
        match &self.state.mission.intent {
            MissionIntent::Idle => "idle",
            MissionIntent::Quest => "quest",
            MissionIntent::Gather { .. } => "gather",
            MissionIntent::Craft { .. } => "craft",
            MissionIntent::ProfessionLevel { .. } => "profession-level",
            MissionIntent::Grind { .. } => "grind",
            MissionIntent::Battleground { .. } => "battleground",
            MissionIntent::Party { .. } => "party",
            MissionIntent::Raid { .. } => "raid",
            MissionIntent::Goal { .. } => "goal",
        }
    }

    fn publish_observation(&self, now: Instant) {
        let Some(logger) = &self.diagnostics else {
            return;
        };
        use serde_json::json;
        let state = &self.state.authoritative;
        let id = self.authoritative_player_id();
        let player = id.and_then(|key| state.entities.0.get(&key));
        const NEARBY_LIMIT: usize = 64;
        const COLLECTION_LIMIT: usize = 128;
        let mut nearby = Vec::with_capacity(NEARBY_LIMIT);
        let mut nearby_total = 0usize;
        if let Some(origin) = state.position.player {
            for entity in state.entities.0.values() {
                let Some(point) = entity.position else {
                    continue;
                };
                if point.map != origin.map || Some(entity.id) == id {
                    continue;
                }
                let Some(distance) = Yards::between(origin.point, point.point) else {
                    continue;
                };
                let distance = distance.0;
                nearby_total += 1;
                let index = nearby.partition_point(
                    |&(prior, other): &(f32, &wow_state::entities::EntityState)| {
                        prior
                            .total_cmp(&distance)
                            .then_with(|| other.id.cmp(&entity.id))
                            .is_le()
                    },
                );
                if index < NEARBY_LIMIT {
                    if nearby.len() == NEARBY_LIMIT {
                        nearby.pop();
                    }
                    nearby.insert(index, (distance, entity));
                }
            }
        }
        let entities = nearby
            .iter()
            .map(|(distance, entity)| {
                json!({
                    "entry": entity.entry, "kind": entity.kind, "position": entity.position,
                    "distance_yards": distance, "health": entity.health, "level": entity.level,
                    "npc_flags": entity.npc_flags,
                })
            })
            .collect::<Vec<_>>();
        let inv = &state.inventory;
        let caps = &state.capabilities;
        let controller = self.movement_controller.as_ref();
        let recent_count = |entries: &BTreeMap<u32, (WorldPosition, Instant)>, max_age| {
            entries
                .values()
                .filter(|(_, observed_at)| now.saturating_duration_since(*observed_at) <= max_age)
                .count()
        };
        let objective_progress = state.quests.active.iter().take(COLLECTION_LIMIT).map(|(quest,progress)|json!({
            "quest":quest,"complete":progress.complete,"objectives":&progress.objectives[..progress.objectives.len().min(COLLECTION_LIMIT)],
        })).collect::<Vec<_>>();
        let search = self.search_diagnostics();
        let mut blockers = Self::search_blockers(&search);
        if let Some(items) = blockers.as_array_mut() {
            for (&quest, &(attempts, until)) in
                self.quest_definition_retry.iter().take(COLLECTION_LIMIT)
            {
                if state
                    .quests
                    .active
                    .get(&quest)
                    .is_some_and(|active| !active.complete)
                    && !state.quests.definitions.contains_key(&quest)
                {
                    items.push(json!({"code":"awaiting_quest_definition","quest":quest,
                        "attempts":attempts,"attempts_exhausted":attempts>=QUEST_DEFINITION_ATTEMPTS,
                        "retry_ms":(attempts<QUEST_DEFINITION_ATTEMPTS).then(||until.saturating_duration_since(now).as_millis())}));
                }
            }
        }
        use wow_infra::config::runtime_data::PrimaryProfession;
        use wow_policy::gathering::professions::{COOKING, FIRST_AID, FISHING};
        let ranks = &state.professions.skills;
        let maintenance = &self.runtime_tuning.maintenance;
        let trained_professions = state.professions.known.then(|| {
            PrimaryProfession::ALL
                .into_iter()
                .map(|profession| (json!(profession), profession.skill()))
                .chain([
                    (json!("cooking"), COOKING),
                    (json!("fishing"), FISHING),
                    (json!("first_aid"), FIRST_AID),
                ])
                .filter_map(|(name, skill)| {
                    let &(rank, max) = ranks.get(&skill)?;
                    (rank > 0).then(|| json!({"name":name,"skill":skill,"rank":rank,"max":max}))
                })
                .collect::<Vec<_>>()
        });
        let mut survival = self.safety.status();
        survival["player_recovery"] = json!({
            "active": self.active_player_recovery.is_some(),
            "kind": self.active_player_recovery.as_ref().map(|recovery| match recovery.selection.kind {
                wow_policy::maintenance::PlayerRecoveryKind::Food => "food",
                wow_policy::maintenance::PlayerRecoveryKind::Drink => "drink",
            }),
            "remaining_ms": self.active_player_recovery.as_ref().map(|recovery| {
                recovery.deadline.saturating_duration_since(now).as_millis()
            }),
        });
        logger.snapshot(self.state.lane,json!({
            "revision":state.revision,"worker":self.state.worker,"activation":format!("{:?}",self.state.activation),
            "authenticated":state.session.authenticated,"in_world":state.session.in_world,"pause":self.state.pause,
            "position":state.position.player,
            "position_evidence":{"source":state.position.player.map(|_| "reduced_player_state"),"age_ms":null,"age_unavailable_reason":"no_position_observation_timestamp"},
            "moving":state.position.moving,"speed_yards_per_second":state.position.run_speed_yards_per_second,
            "mission":{"id":self.state.mission.id,"kind":self.mission_kind(),"revision":self.state.mission_revision},
            "decision":{"last_dispatch":format!("{:?}",self.last_dispatch),"last_wait_recorded":self.last_wait_reason.is_some()},
            "navigation":{"route":controller.and_then(|c|c.route_snapshot()),"geometry":controller.and_then(|c|c.geometry_snapshot()),
                "movement":self.pending_movement.as_ref().map(|m|json!({"id":m.runtime.id.0,"purpose":format!("{:?}",m.purpose),"destination":m.destination,"failures":m.route_failures,"acceptable_range":m.acceptable_range,
                    "position_evidence":{"source":m.progress_source,"revision":m.progress_revision.map(StateRevision::get),
                        "tracked_age_ms":m.progress_revision.map(|_| m.last_position_update_at.elapsed().as_millis())},
                    "last_progress_age_ms":m.last_progress_at.elapsed().as_millis()}))},
            "world":{"nearby":entities,"total":nearby_total,"truncated":nearby_total>NEARBY_LIMIT},
            "character":{"health":player.and_then(|e|e.health),"level":player.and_then(|e|e.level),"power":player.and_then(|e|e.power),"class_id":caps.class_id,
                "inventory":inv.items.iter().take(COLLECTION_LIMIT).collect::<BTreeMap<_,_>>(),
                "owned_item_permanent_enchants": inv.owned_item_permanent_enchants,
                "free_slots":inv.free_slots,"equipment":inv.equipped_items.iter().take(COLLECTION_LIMIT).collect::<BTreeMap<_,_>>(),
                "spells":caps.spells.iter().take(COLLECTION_LIMIT).collect::<Vec<_>>(),
                "talents":&caps.active_talents[..caps.active_talents.len().min(COLLECTION_LIMIT)],
                "skills":state.professions.skills.iter().take(COLLECTION_LIMIT).collect::<BTreeMap<_,_>>(),
                "professions":{"observed":state.professions.known,"trained":trained_professions,
                    "auto_training_enabled":maintenance.auto_professions_enabled,
                    "primary_selection":maintenance.professions.primary,
                    "opportunistic_first_aid":maintenance.professions.first_aid},
                "cooldowns":caps.spell_cooldowns.iter().take(COLLECTION_LIMIT).collect::<BTreeMap<_,_>>(),
                "buffs":id.map(|i|state.auras.spells(i).into_iter().take(COLLECTION_LIMIT).collect::<Vec<_>>()),
                "collection_limit":COLLECTION_LIMIT},
            "death":self.death_status(),
            "equipment_policy":wow_policy::gear::equipment_report(state),
            "survival":survival,
            "memory":{
                "scope":"session",
                "reconnect_scope":"same_worker_same_character",
                "death_risk_count":self.safety.reconnect_death_risk_count(state, now),
                "remembered_class_trainers":recent_count(&self.remembered_class_trainers, CLASS_TRAINER_MEMORY_MAX_AGE),
                "remembered_bankers":recent_count(&self.remembered_bankers, BANKER_MEMORY_MAX_AGE),
            },
            "combat":{"pet":{"guid":state.pet.guid,"active":state.pet.has_active_pet(&state.entities),"attackers":self.safety.encounter.companions},"in_combat":player.and_then(|e|e.in_combat()),"cast":id.and_then(|i|state.active_casts.get(&i)),
                "totem_slots":combat_evidence::observed_totems(state, Millis::wall_clock_now()),
                "rotation":self.combat_evidence.rotation.as_ref(),
                "pending_action":self.combat_evidence.pending(now),
                "last_confirmed_result":self.combat_evidence.last_result.as_ref(),
                "next_swing":self.warrior_next_swing.report(now),
                "target":self.combat_evidence.target,
                "form":player.and_then(|e|e.shapeshift_form),
                "resources":{"power_type":player.and_then(|e|e.power_type),"runes":caps.runes,"combo_points":caps.combo_points},
                "cooldowns":{"global_spell":caps.global_cooldown_spell,"global_started_at_ms":caps.global_cooldown_started_at_ms}},
            "talent_progression": self.talent_flow.report(state, self.runtime_tuning.character_development, now),
            "training":self.training_report.as_ref().filter(|(observed, _)| now.saturating_duration_since(*observed) <= Duration::from_secs(5)).map(|(_, report)| report),
            "quest":{"active":&objective_progress,"objectives":&objective_progress,
                "search":search,"blockers":blockers,
                "available":state.quests.offers.keys().take(COLLECTION_LIMIT).collect::<Vec<_>>(),
                "active_count":state.quests.active.len(),"available_count":state.quests.offers.len(),"completed_count":state.quests.completed.len()}
        }));
    }

    pub async fn run(mut self) {
        if let Some(routes) = &self.transport_routes {
            tracing::info!(lane=?self.state.lane, valid_transport_legs=routes.len(), "authored transport routes loaded");
        }
        let mut observe = tokio::time::interval(Duration::from_millis(500));
        observe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut mission_tick = tokio::time::interval(ENGINE_TICK_INTERVAL);
        mission_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut movement_tick = tokio::time::interval(MOVEMENT_STEP_INTERVAL);
        movement_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = observe.tick() => self.publish_observation(Instant::now()),
                _ = mission_tick.tick() => {
                    self.wake_source = WakeSource::MissionTick;
                    if !self.tick_mission().await { break; }
                }
                _ = movement_tick.tick() => {
                    self.wake_source = WakeSource::MovementTick;
                    if self.pending_movement.is_some() && !self.tick_movement().await { break; }
                }
                msg = self.rx.recv() => {
                    let Some(msg) = msg else { break; };
                    self.wake_source = if matches!(&msg, LaneMessage::Observation(_)) {
                        WakeSource::Observation
                    } else {
                        WakeSource::LaneMessage
                    };
                    if !self.handle(msg).await { break; }
                }
            }
        }
        self.finish_pending_facing("cancelled", "worker_shutdown");
        self.finish_debug_action("cancelled", "worker_shutdown");
    }

    async fn handle(&mut self, msg: LaneMessage) -> bool {
        self.update_debug_action();

        match msg {
            LaneMessage::Observation(ProtocolObservation::SocialChat {
                sender,
                character_name,
                channel,
                text,
            }) => {
                return self
                    .reply_to_social_chat(sender, &character_name, channel, &text)
                    .await;
            }
            LaneMessage::Observation(o) => {
                if let ProtocolObservation::ProjectionPerformance(report) = &o {
                    self.diagnostic(
                        DiagnosticStream::Transition,
                        "world_projection_performance",
                        serde_json::to_value(report).unwrap_or_default(),
                    );
                    return true;
                }
                if let Some(pending) = self.pending_facing.as_ref() {
                    let invalidated = match &o {
                        ProtocolObservation::EntityRemoved { entity }
                            if pending.target == Some(*entity) =>
                        {
                            Some("target_removed")
                        }
                        ProtocolObservation::CreatureKilled { victim, .. }
                            if pending.needs_living_target && pending.target == Some(*victim) =>
                        {
                            Some("target_died")
                        }
                        ProtocolObservation::EntityUpsert { entity }
                            if pending.needs_living_target
                                && pending.target == Some(entity.id)
                                && entity.is_dead() =>
                        {
                            Some("target_died")
                        }
                        _ => None,
                    };
                    if let Some(reason) = invalidated {
                        self.finish_pending_facing("cancelled", reason);
                    }
                }
                self.loot_lifecycle.observe(
                    &self.state.authoritative.inventory,
                    &o,
                    Instant::now(),
                );
                self.observe_debug_action(&o);
                self.warrior_next_swing.observe(&o, Instant::now());
                self.combat_evidence.observe(
                    &o,
                    self.state
                        .authoritative
                        .session
                        .character_guid
                        .map(EntityId),
                    Instant::now(),
                );
                self.craft.observe(&o);
                self.profession_materials.observe(&o);
                if self.fishing.observe(&o, Instant::now()) {
                    self.waiting("fishing_cast_failed_observed".into());
                }
                if let ProtocolObservation::EquippedItems {
                    items: Some(items), ..
                } = &o
                {
                    self.main_hand_recovery.observe(items);
                    let inv = &self.state.authoritative.inventory;
                    if !inv.equipment_slots_authoritative || inv.equipped_items != *items {
                        self.diagnostic(
                            DiagnosticStream::Transition,
                            "equipment_observed",
                            serde_json::json!({"slots":items}),
                        );
                    }
                }
                match &o {
                    ProtocolObservation::InventoryInstances { items } => {
                        let before = &self.state.authoritative.inventory.items;
                        let after = inventory_totals(items);
                        if before != &after {
                            let gained = inventory_increases(&after, before);
                            let lost = inventory_increases(before, &after);
                            tracing::info!(
                                lane=?self.state.lane,
                                stacks=items.len(),
                                free_slots=self.state.authoritative.inventory.free_slots,
                                ?gained,
                                ?lost,
                                "authoritative inventory snapshot changed"
                            );
                        }
                    }
                    ProtocolObservation::InventoryFreeSlots { count } => {
                        tracing::info!(
                            lane=?self.state.lane,
                            previous=self.state.authoritative.inventory.free_slots,
                            current=count,
                            "authoritative inventory free-slot count changed"
                        );
                    }
                    ProtocolObservation::LootOpened { target, ownership } => {
                        tracing::info!(
                            lane=?self.state.lane,
                            ?target,
                            ?ownership,
                            loot_generation=self.state.authoritative.inventory.loot_generation,
                            bot_loot_generation=self.state.authoritative.inventory.bot_loot_generation,
                            "authoritative loot window opened"
                        );
                    }
                    ProtocolObservation::LootClosed { ownership } => {
                        tracing::info!(
                            lane=?self.state.lane,
                            ?ownership,
                            target=?self.state.authoritative.inventory.current_loot,
                            loot_generation=self.state.authoritative.inventory.loot_generation,
                            bot_loot_generation=self.state.authoritative.inventory.bot_loot_generation,
                            "authoritative loot window closed"
                        );
                    }
                    ProtocolObservation::QuestProgress {
                        quest,
                        objectives,
                        complete,
                    } => {
                        let previous = self.state.authoritative.quests.active.get(quest);
                        if self.state.authoritative.quests.active.is_empty() {
                            self.empty_quest_discovery_trips = 0;
                        }
                        if let Some(previous) = previous {
                            let credit_increased = previous
                                .objectives
                                .iter()
                                .zip(objectives)
                                .any(|(before, after)| after > before);
                            let became_complete = !previous.complete && *complete;
                            if credit_increased || became_complete {
                                self.diagnostic(
                                    DiagnosticStream::Transition,
                                    "quest_progress_confirmed",
                                    serde_json::json!({
                                        "quest": quest, "credit_increased": credit_increased,
                                        "became_complete": became_complete,
                                    }),
                                );
                            }
                        }
                        if previous.is_none_or(|before| {
                            before.objectives != *objectives || before.complete != *complete
                        }) {
                            self.clear_quest_search_history(*quest);
                        }
                        tracing::info!(lane=?self.state.lane, quest, ?objectives, complete, "authoritative quest progress updated");
                    }
                    ProtocolObservation::QuestDefinition { definition } => {
                        self.quest_definition_retry.remove(&definition.quest);
                    }
                    ProtocolObservation::QuestCompleted { quest } => {
                        self.quest_definition_retry.remove(quest);
                        if !self.state.authoritative.quests.completed.contains(quest) {
                            self.diagnostic(
                                DiagnosticStream::Transition,
                                "quest_reward_confirmed",
                                serde_json::json!({"quest": quest}),
                            );
                        }
                        self.clear_quest_search_history(*quest);
                        tracing::info!(lane=?self.state.lane, quest, "authoritative quest completion received");
                    }
                    ProtocolObservation::QuestRemoved { quest } => {
                        self.quest_definition_retry.remove(quest);
                        if *quest == FROSTMANE_HOLD_QUEST_ID {
                            self.frostmane_exploration_sent = false;
                        }
                        self.taming_lesson_attempts.remove(quest);
                        self.clear_quest_search_history(*quest);
                        tracing::info!(lane=?self.state.lane, quest, "quest removed from authoritative journal");
                    }
                    ProtocolObservation::QuestTurnInDialog { quest, dialog } => {
                        tracing::info!(lane=?self.state.lane, quest, giver=?dialog.giver, stage=?dialog.stage, "authoritative quest turn-in dialog updated");
                    }
                    _ => {}
                }
                let item_templates_to_query: Vec<u32> = match &o {
                    ProtocolObservation::InventoryInstances { items } => {
                        items.iter().map(|instance| instance.item).collect()
                    }
                    ProtocolObservation::EquippedItems {
                        items: Some(items), ..
                    } => items.values().copied().collect(),
                    ProtocolObservation::GroupLootRollStarted(request) => {
                        wow_policy::questing::rewards::missing_score_metadata(
                            &Snapshot::from_state(&self.state.authoritative),
                            &[request.item_id],
                        )
                    }
                    ProtocolObservation::ItemTemplate { item, .. }
                        if self
                            .state
                            .authoritative
                            .group
                            .loot_rolls
                            .iter()
                            .any(|request| request.item_id == *item) =>
                    {
                        wow_policy::questing::rewards::missing_score_metadata(
                            &Snapshot::from_state(&self.state.authoritative),
                            &[*item],
                        )
                    }
                    _ => Vec::new(),
                };
                if self.pending_debug.is_none() && !item_templates_to_query.is_empty() {
                    let mut seen_in_observation = BTreeSet::new();
                    for item in item_templates_to_query {
                        if item != 0
                            && !self
                                .state
                                .authoritative
                                .inventory
                                .item_metadata
                                .contains_key(&item)
                            && !self.queried_item_templates.contains(&item)
                            && seen_in_observation.insert(item)
                        {
                            self.query_item_template_once(item).await;
                        }
                    }
                }
                if matches!(
                    &o,
                    ProtocolObservation::EnteredWorld { .. }
                        | ProtocolObservation::WorldChanged { .. }
                ) {
                    self.fishing = Default::default();
                    self.group_pull_delay = None;
                    self.empty_quest_givers.clear();
                    self.last_overpower_attempt = None;
                    self.shaman_totems = Default::default();
                }
                if let ProtocolObservation::Trade(trade) = &o
                    && (trade.partner.is_none()
                        || self.state.authoritative.inventory.trade.partner != trade.partner)
                {
                    self.gift_trade = Default::default();
                }
                match &o {
                    ProtocolObservation::LeftWorld => self.reset_session_work(),
                    ProtocolObservation::EnteredWorld { character_guid, .. }
                    | ProtocolObservation::WorldChanged { character_guid, .. } => {
                        if self.state.authoritative.session.in_world
                            && (matches!(&o, ProtocolObservation::EnteredWorld { .. })
                                || self.state.authoritative.session.character_guid
                                    != Some(*character_guid))
                        {
                            self.reset_session_work();
                        }
                        self.safety
                            .confirm_reconnect_character(EntityId(*character_guid));
                        if self
                            .mission_character
                            .is_some_and(|previous| previous != *character_guid)
                        {
                            self.install_mission(Mission::idle());
                            self.mission_character = None;
                        }
                    }
                    _ => {}
                }
                match &o {
                    ProtocolObservation::LootRejected {
                        target,
                        loot_type,
                        error,
                    } => {
                        let full_bag = *error == Some(LOOT_ERROR_MASTER_INV_FULL);
                        if full_bag {
                            self.bag_full_loot_targets.insert(*target);
                            self.loot_retry_after.insert(*target, (u8::MAX, None));
                            self.bag_relief_list_pending = None;
                            self.bag_relief_sale_pending = None;
                            self.bag_relief_rejected_sales.clear();
                        }
                        if !full_bag {
                            self.defer_unconfirmed_bot_loot(*target);
                        }
                        if matches!(
                            self.pending_quest_action,
                            Some(PendingQuestAction::Loot { target: pending, .. }
                                | PendingQuestAction::CorpseLoot { target: pending, .. }
                                | PendingQuestAction::CorpseLootDelay { target: pending, .. })
                                if pending == *target
                        ) {
                            self.pending_quest_action = None;
                        }
                        let (attempts, retry_after) = self
                            .loot_retry_after
                            .get(target)
                            .copied()
                            .unwrap_or_default();
                        if retry_after.is_none()
                            && self
                                .post_combat_loot
                                .as_ref()
                                .is_some_and(|(pending, _, _)| pending == target)
                        {
                            self.post_combat_loot = None;
                        }
                        if full_bag {
                            tracing::warn!(lane=?self.state.lane, ?target, loot_type, ?error, "loot was rejected because the inventory is full");
                        } else if let Some(deadline) = retry_after {
                            tracing::warn!(lane=?self.state.lane, ?target, loot_type, ?error, attempts, ?deadline, "loot request rejected; target will retry after a delay");
                        } else {
                            tracing::warn!(lane=?self.state.lane, ?target, loot_type, ?error, attempts, "loot retry limit reached, skipping corpse");
                        }
                    }
                    ProtocolObservation::LootOpened {
                        target,
                        ownership: wow_state::LootOwnership::Bot,
                    } => {
                        self.loot_retry_after.remove(target);
                    }
                    ProtocolObservation::LootOpened {
                        target,
                        ownership: wow_state::LootOwnership::Player,
                    } => {
                        self.cancel_player_superseded_loot(*target);
                    }
                    ProtocolObservation::EntityUpsert { entity }
                        if entity.health.is_some_and(|(current, _)| current > 0) =>
                    {
                        self.loot_retry_after.remove(&entity.id);
                        self.looted_corpses.remove(&entity.id);
                        self.attempted_skinning.remove(&entity.id);
                    }
                    ProtocolObservation::EntityRemoved { entity } => {
                        self.loot_retry_after.remove(entity);
                        self.los_attempts.remove(entity);
                        self.heal_spatial_failures.remove(entity);
                        self.los_blocked.remove(entity);
                        self.looted_corpses.remove(entity);
                        self.attempted_skinning.remove(entity);
                    }
                    _ => {}
                }
                if let ProtocolObservation::InventoryFreeSlots { count } = &o
                    && *count > 0
                {
                    self.bag_relief_equip_pending = None;
                    for target in std::mem::take(&mut self.bag_full_loot_targets) {
                        self.loot_retry_after.remove(&target);
                    }
                    self.bag_relief_list_pending = None;
                    if self
                        .bag_relief_sale_pending
                        .is_some_and(|(_, _, _, money)| money.is_none())
                    {
                        self.bag_relief_sale_pending = None;
                    }
                    self.bag_relief_rejected_sales.clear();
                }
                let vendor_listed = match &o {
                    ProtocolObservation::VendorOpened { vendor }
                    | ProtocolObservation::VendorInventory { vendor, .. } => Some(*vendor),
                    _ => None,
                };
                if let Some(vendor) = vendor_listed {
                    self.maintenance_retry_after.remove(&(0, vendor));
                    self.bag_relief_list_pending = None;
                }
                if let ProtocolObservation::TrainerList { trainer, .. } = &o {
                    self.maintenance_retry_after.remove(&(0, *trainer));
                }
                if let ProtocolObservation::SpellKnown { spell } = &o
                    && let Some(trainer) = self.state.authoritative.trainer.trainer
                    && self
                        .state
                        .authoritative
                        .trainer
                        .offers
                        .iter()
                        .any(|offer| offer.spell == *spell)
                {
                    self.maintenance_retry_after.remove(&(*spell, trainer));
                    self.maintenance_retry_after.remove(&(u32::MAX, trainer));
                }
                if let ProtocolObservation::CastFailed {
                    spell,
                    reason,
                    target,
                } = &o
                {
                    if let Some(target) = target {
                        let retry = if wow_policy::maintenance::is_persistent_pet_summon(*spell) {
                            Instant::now()
                                + if self.state.authoritative.pet.control_known {
                                    Duration::from_secs(15)
                                } else {
                                    Duration::from_secs(60)
                                }
                        } else {
                            wow_policy::maintenance::retry_deadline(Instant::now())
                        };
                        self.maintenance_retry_after
                            .insert((*spell, *target), retry);
                        if matches!(*reason, 47 | 97 | 128)
                            && matches!(
                                self.state.mission.intent,
                                MissionIntent::Party {
                                    role: GroupRole::Healer
                                } | MissionIntent::Raid {
                                    role: GroupRole::Healer
                                }
                            )
                        {
                            let state = &self.state.authoritative;
                            if let Some(positions) = state.position.player.zip(
                                state
                                    .entities
                                    .0
                                    .get(target)
                                    .and_then(|entity| entity.position),
                            ) {
                                self.heal_spatial_failures.insert(*target, positions);
                            }
                        }
                        match *reason {
                            47 => {
                                self.los_blocked.insert(*target);
                                let attempts = self.los_attempts.entry(*target).or_default();
                                *attempts = attempts.saturating_add(1);
                                tracing::info!(lane=?self.state.lane, spell, ?target, attempts=*attempts, "authoritative line-of-sight failure armed shared reposition recovery");
                                if *attempts >= 4 {
                                    self.defer_combat_target(*target);
                                    self.los_attempts.remove(target);
                                    self.los_blocked.remove(target);
                                    tracing::warn!(
                                        ?target,
                                        "repeated line-of-sight failures, deferring quest target"
                                    );
                                }
                            }
                            97 => {
                                let attempts = self
                                    .server_range_recovery
                                    .get(target)
                                    .map(|(_, n)| n.saturating_add(1))
                                    .unwrap_or(1);
                                self.server_range_recovery.insert(
                                    *target,
                                    (
                                        crate::action::spatial::ServerRangeCorrection::MoveCloser,
                                        attempts,
                                    ),
                                );
                                tracing::info!(lane=?self.state.lane, spell, ?target, attempts, "authoritative out-of-range failure armed shared range recovery");
                            }
                            128 => {
                                let attempts = self
                                    .server_range_recovery
                                    .get(target)
                                    .map(|(_, n)| n.saturating_add(1))
                                    .unwrap_or(1);
                                self.server_range_recovery.insert(
                                    *target,
                                    (
                                        crate::action::spatial::ServerRangeCorrection::MoveFarther,
                                        attempts,
                                    ),
                                );
                                tracing::info!(lane=?self.state.lane, spell, ?target, attempts, "authoritative too-close failure armed shared range recovery");
                            }
                            57 => {
                                let key = (*spell, *target);
                                let now = Instant::now();
                                if self
                                    .behind_retry_after
                                    .get(&key)
                                    .is_none_or(|deadline| *deadline <= now)
                                {
                                    self.behind_retry_after
                                        .insert(key, now + Duration::from_secs(10));
                                    self.behind_reposition_pending.insert(key);
                                    tracing::info!(lane=?self.state.lane, spell, ?target, "server requires a rear-arc position; one reposition and retry are armed");
                                } else {
                                    tracing::info!(lane=?self.state.lane, spell, ?target, "rear-arc retry is cooling down after a failed reposition");
                                }
                            }
                            _ => {}
                        }
                    }
                    if matches!(*reason, 47 | 57 | 95 | 97 | 128) {
                        // The semantic action did not happen. Do not wait for quest credit
                        // or interaction evidence that can never arrive.
                        self.pending_quest_action = None;
                        self.last_quest_step = None;
                    }
                }
                if let ProtocolObservation::QuestGiverStatus { giver, status } = &o {
                    if self
                        .state
                        .authoritative
                        .quests
                        .giver_status
                        .get(giver)
                        .is_some_and(|previous| previous != status)
                    {
                        self.giver_retry_after.remove(giver);
                    }
                    // A changed available marker or a real offer can supersede
                    // an empty list. Repeating the same icon is weaker evidence.
                    if wow_state::quests::quest_giver_has_available_quest(*status)
                        && self.state.authoritative.quests.giver_status.get(giver) != Some(status)
                    {
                        self.empty_quest_givers.remove(giver);
                        self.giver_retry_after.remove(giver);
                    }
                    if self
                        .pending_accept
                        .is_some_and(|(_, pending_giver, _)| pending_giver == *giver)
                        && !wow_state::quests::quest_giver_has_available_quest(*status)
                    {
                        tracing::info!(lane=?self.state.lane, ?giver, status, "server quest-giver status changed after accept attempt");
                        self.pending_accept = None;
                    }
                }
                if let ProtocolObservation::QuestGiverListReceived { giver, offer_count } = &o {
                    self.cancel_follow_up(*giver);
                    self.confirm_quest_giver(*giver, "quest_list_confirmed", *offer_count > 0);
                    if *offer_count == 0 {
                        // A completed empty reply is stronger than its icon.
                        self.empty_quest_givers.insert(*giver);
                        self.defer_quest_giver(*giver);
                    } else {
                        self.empty_quest_givers.remove(giver);
                        self.giver_retry_after
                            .insert(*giver, (1, Instant::now() + giver_retry_delay(1)));
                    }
                    tracing::info!(lane=?self.state.lane, ?giver, offer_count, "authoritative quest-giver list response received");
                }
                match &o {
                    ProtocolObservation::QuestOffer { quest, giver, .. } => {
                        self.empty_quest_givers.remove(giver);
                        if let Some(reward) = self.post_reward_offer.as_mut()
                            && reward.giver == *giver
                            && reward.rewarded_quest != *quest
                            && reward.current(Instant::now())
                        {
                            reward.offered_quest = Some(*quest);
                        }
                        self.cancel_follow_up(*giver);
                        self.confirm_quest_giver(*giver, "quest_direct_offer_confirmed", true);
                    }
                    ProtocolObservation::QuestTurnInDialog { dialog, .. } => {
                        let was_giver_probe = self
                            .pending_giver_interaction
                            .is_some_and(|(giver, _)| giver == dialog.giver);
                        let actionable = !matches!(
                            dialog.stage,
                            wow_state::quests::QuestTurnInStage::RequestItems {
                                can_complete: false
                            }
                        );
                        self.confirm_quest_giver(
                            dialog.giver,
                            "quest_direct_dialog_confirmed",
                            actionable,
                        );
                        if was_giver_probe && !actionable {
                            self.defer_quest_giver(dialog.giver);
                        }
                    }
                    _ => {}
                }
                if let ProtocolObservation::EntityRemoved { entity } = &o {
                    self.empty_quest_givers.remove(entity);
                    self.giver_retry_after.remove(entity);
                    self.cancel_follow_up(*entity);
                    if self
                        .pending_giver_interaction
                        .is_some_and(|(giver, _)| giver == *entity)
                    {
                        self.pending_giver_interaction = None;
                    }
                }
                if let ProtocolObservation::QuestProgress { quest, .. }
                | ProtocolObservation::QuestAccepted { quest } = &o
                {
                    if let Some((_, expected, giver, at)) = self.acceptance_trace
                        && expected == *quest
                    {
                        self.acceptance_trace = None;
                        if self.state.authoritative.session.in_world
                            && !self.state.authoritative.quests.active.contains_key(quest)
                            && quest_confirmation_waiting(at, Instant::now())
                        {
                            let predecessor = self
                                .post_reward_offer
                                .as_ref()
                                .filter(|entry| {
                                    entry.current(Instant::now())
                                        && entry.giver == giver
                                        && entry.offered_quest == Some(*quest)
                                })
                                .map(|entry| entry.rewarded_quest);
                            self.diagnostic(
                                DiagnosticStream::Transition,
                                "quest_acceptance_confirmed",
                                serde_json::json!({"quest":quest,"follow_up":null,
                                    "same_giver_after_reward":predecessor.map(|_| true),
                                    "after_reward_quest":predecessor}),
                            );
                        }
                    }
                    if self
                        .pending_accept
                        .is_some_and(|(expected, _, _)| expected == *quest)
                    {
                        tracing::info!(lane=?self.state.lane, quest, "quest acceptance confirmed by authoritative quest journal");
                        self.pending_accept = None;
                    }
                }
                if let Some((quest, giver, started, step)) = self.pending_turn_in {
                    let terminal = match &o {
                        ProtocolObservation::QuestTurnInDialog { quest: q, dialog }
                            if *q == quest
                                && dialog.giver == giver
                                && step.accepts_dialog(&dialog.stage) =>
                        {
                            Some(true)
                        }
                        ProtocolObservation::QuestCompleted { quest: q }
                            if *q == quest && step == QuestTurnInStep::ChooseReward =>
                        {
                            let now = Instant::now();
                            self.follow_up = Some((giver, now));
                            self.post_reward_offer = Some(PostRewardOffer {
                                giver,
                                rewarded_quest: quest,
                                rewarded_at: now,
                                offered_quest: None,
                            });
                            self.state
                                .authoritative
                                .quests
                                .offers
                                .retain(|_, offer| offer.giver != giver);
                            Some(true)
                        }
                        ProtocolObservation::QuestRemoved { quest: q } if *q == quest => {
                            Some(false)
                        }
                        ProtocolObservation::EntityRemoved { entity } if *entity == giver => {
                            Some(false)
                        }
                        _ => None,
                    };
                    if let Some(confirmed) = terminal {
                        self.pending_turn_in = None;
                        self.diagnostic(DiagnosticStream::Transition, "quest_turn_in_result",
                            serde_json::json!({"quest": quest, "confirmed": confirmed, "wait_ms": started.elapsed().as_millis()}));
                    }
                }
                let facing_observation = match &o {
                    ProtocolObservation::PlayerPosition { position, .. }
                        if self.state.authoritative.control.mover.is_none() =>
                    {
                        Some((
                            self.state
                                .authoritative
                                .session
                                .character_guid
                                .map(EntityId),
                            position.orientation,
                        ))
                    }
                    ProtocolObservation::ControlledMover {
                        mover,
                        position: Some(position),
                        ..
                    } => Some((*mover, position.orientation)),
                    _ => None,
                };
                let movement_position = match &o {
                    ProtocolObservation::PlayerPosition {
                        position,
                        client_time,
                        flags,
                        ..
                    } if self.state.authoritative.control.mover.is_none() => {
                        Some(("player", *position, Some(*client_time), None, *flags))
                    }
                    ProtocolObservation::ControlledMover {
                        mover,
                        position: Some(position),
                        flags,
                    } => Some(("controlled_mover", *position, None, *mover, *flags)),
                    _ => None,
                };
                let owned_kill = match &o {
                    ProtocolObservation::CreatureKilled { killer, victim }
                        if self.state.authoritative.session.character_guid == Some(killer.0)
                            || self.state.authoritative.pet.guid == Some(*killer) =>
                    {
                        Some((*killer, *victim))
                    }
                    _ => None,
                };
                let updated_entity = match &o {
                    ProtocolObservation::EntityUpsert { entity } => Some(entity.id),
                    _ => None,
                };
                // A new, grounded unit targeting a protected entity can wake
                // normal recovery immediately. Routine refreshes of the same
                // target on the same map leave the existing combat pacing intact.
                let newly_targeting_unit = match &o {
                    ProtocolObservation::EntityUpsert { entity }
                        if entity.kind == wow_state::entities::EntityKind::Unit
                            && !entity.is_dead()
                            && entity.target.is_some()
                            && entity.position.is_some_and(|p| p.point.is_finite())
                            && self
                                .state
                                .authoritative
                                .entities
                                .0
                                .get(&entity.id)
                                .is_none_or(|old| {
                                    old.is_dead()
                                        || old.target != entity.target
                                        || (old.in_combat() != Some(true)
                                            && entity.in_combat() == Some(true))
                                        || (old.faction_reaction != entity.faction_reaction
                                            && old.faction_reaction
                                                == wow_state::entities::FactionReaction::Friendly)
                                        || old.position.map(|p| p.map)
                                            != entity.position.map(|p| p.map)
                                }) =>
                    {
                        Some(entity.id)
                    }
                    _ => None,
                };
                let enemy_cast_started = match &o {
                    ProtocolObservation::CastStarted { caster, .. } => Some(*caster),
                    _ => None,
                };
                let listed_trainer = match &o {
                    ProtocolObservation::TrainerList { trainer, .. } => Some(*trainer),
                    _ => None,
                };
                let learned_spell = match &o {
                    ProtocolObservation::SpellKnown { spell } => Some(*spell),
                    _ => None,
                };
                if matches!(o, ProtocolObservation::EnteredWorld { .. }) {
                    self.login_started = Some(Instant::now());
                    self.remembered_bankers.clear();
                    self.bank_travel_retry_after = None;
                }
                let previous_level = self
                    .state
                    .authoritative
                    .session
                    .character_guid
                    .and_then(|guid| self.state.authoritative.entities.0.get(&EntityId(guid)))
                    .and_then(|player| player.level);
                let group_roll_started = match &o {
                    ProtocolObservation::GroupLootRollStarted(request) => Some(request.item),
                    _ => None,
                };
                let new_vendor = match &o {
                    ProtocolObservation::VendorInventory { vendor, .. } => Some(*vendor),
                    _ => None,
                };
                if let ProtocolObservation::PlayerPosition { moving, .. } = &o {
                    self.observe_gift_trade_motion(*moving);
                }
                let manual_talent = matches!(&o, ProtocolObservation::PlayerTalentInput);
                let talent_update =
                    manual_talent || matches!(&o, ProtocolObservation::PlayerTalents { .. });
                if manual_talent {
                    self.cancel_talent_progression("manual_talent_input");
                }
                let own_aura_update = matches!(&o,
                    ProtocolObservation::AuraSnapshot { entity, .. }
                    | ProtocolObservation::AuraSlot { entity, .. }
                    if Some(*entity) == self.authoritative_player_id());
                self.death_knight_openers.observe(&o);
                let delta = reduce(&mut self.state.authoritative, o);
                if self.rogue_cheap_shot_sent
                    && own_aura_update
                    && !wow_policy::combat::spells::player_has_stealth(&self.combat_snapshot())
                {
                    self.rogue_cheap_shot_sent = false;
                }
                let talent_level_update = updated_entity.is_some_and(|entity| {
                    self.authoritative_player_id() == Some(entity)
                        && self
                            .state
                            .authoritative
                            .entities
                            .0
                            .get(&entity)
                            .and_then(|player| player.level)
                            != previous_level
                });
                if talent_update || talent_level_update {
                    self.talent_flow.refresh(
                        &self.state.authoritative,
                        self.runtime_tuning.character_development,
                        Instant::now(),
                    );
                    self.record_talent_progression();
                }
                self.refresh_debug_vendor_quote(new_vendor, Instant::now());
                // Ordinary position/entity updates cannot change the active roll IDs.
                if delta.changed.iter().any(|section| section == "group") {
                    let active_roll_items: std::collections::BTreeSet<_> = self
                        .state
                        .authoritative
                        .group
                        .loot_rolls
                        .iter()
                        .map(|request| request.item)
                        .collect();
                    self.group_loot_roll_observed_at
                        .retain(|item, _| active_roll_items.contains(item));
                    self.group_loot_votes_sent
                        .retain(|item| active_roll_items.contains(item));
                }
                if let Some(item) = group_roll_started {
                    // A repeat start notification for the same live roll does
                    // not reopen voting or start a new countdown.
                    self.group_loot_roll_observed_at
                        .entry(item)
                        .or_insert_with(Instant::now);
                }
                if let Some(id) = updated_entity
                    && let Some(entity) = self.state.authoritative.entities.0.get(&id)
                    && entity.kind == wow_state::entities::EntityKind::Unit
                    && entity.interactable
                    && entity
                        .npc_flags
                        .is_some_and(wow_policy::maintenance::is_class_trainer_flags)
                    && let Some(position) = entity.position
                {
                    self.remembered_class_trainers
                        .insert(position.map, (position, Instant::now()));
                }
                if let Some(id) = updated_entity
                    && let Some(entity) = self.state.authoritative.entities.0.get(&id)
                    && entity.kind == wow_state::entities::EntityKind::Unit
                    && entity.interactable
                    && entity
                        .npc_flags
                        .is_some_and(wow_policy::economy::bank::is_banker_flags)
                    && let Some(position) = entity.position
                {
                    self.remembered_bankers
                        .insert(position.map, (position, Instant::now()));
                }
                let character = self.state.authoritative.session.character_guid;
                if character != self.class_training_character {
                    let character_changed = self.class_training_character.is_some();
                    self.class_training_character = character;
                    self.last_player_level = None;
                    self.class_training_due = false;
                    self.class_training_funding = None;
                    self.class_trainer_travel_retry_after = None;
                    if character_changed {
                        self.remembered_class_trainers.clear();
                        self.remembered_bankers.clear();
                        self.bank_travel_retry_after = None;
                    }
                }
                if let Some(level) = character
                    .map(EntityId)
                    .and_then(|player| self.state.authoritative.entities.0.get(&player))
                    .and_then(|player| player.level)
                {
                    let baseline = if updated_entity == character.map(EntityId) {
                        previous_level.or(self.last_player_level)
                    } else {
                        self.last_player_level
                    };
                    if baseline.is_none_or(|previous| level > previous) {
                        self.class_training_due = true;
                        self.class_trainer_travel_retry_after = None;
                    }
                    if baseline.is_some_and(|previous| level > previous) {
                        self.empty_quest_discovery_trips = 0;
                        self.empty_quest_checked_hubs.clear();
                        self.quest_start_search_attempts.clear();
                        self.quest_discovery_sweep = None;
                    }
                    self.last_player_level = Some(level);
                }
                if let Some(trainer) = listed_trainer {
                    let snapshot = Snapshot::from_state(&self.state.authoritative);
                    if snapshot.state.trainer.trainer == Some(trainer)
                        && snapshot.state.trainer.trainer_type == Some(0)
                    {
                        self.class_training_funding = None;
                        match wow_policy::maintenance::class_training_minimum_budget(&snapshot) {
                            None => {
                                self.class_training_due = false;
                                self.class_trainer_travel_retry_after = None;
                            }
                            Some(budget) if budget <= snapshot.state.inventory.money => {
                                self.class_trainer_travel_retry_after = None;
                            }
                            Some(budget) => {
                                let now = Instant::now();
                                self.class_trainer_travel_retry_after =
                                    Some(now + CLASS_TRAINER_TRAVEL_RETRY);
                                if self.class_training_due {
                                    self.class_training_funding =
                                        Some((budget, now + CLASS_TRAINING_VENDOR_WINDOW));
                                }
                            }
                        }
                    }
                }
                if learned_spell.is_some_and(|spell| {
                    self.state.authoritative.trainer.trainer_type == Some(0)
                        && self
                            .state
                            .authoritative
                            .trainer
                            .offers
                            .iter()
                            .any(|offer| offer.spell == spell)
                }) {
                    let snapshot = Snapshot::from_state(&self.state.authoritative);
                    if !wow_policy::maintenance::class_training_has_eligible_offer(&snapshot) {
                        self.class_training_due = false;
                        self.class_training_funding = None;
                        self.class_trainer_travel_retry_after = None;
                    }
                }
                if let Some((killer, target)) = owned_kill {
                    let mut corpse = self.state.authoritative.entities.0.get(&target).cloned();
                    if let Some(corpse) = &mut corpse
                        && relocate_moved_mob_corpse(&self.state.authoritative, corpse)
                    {
                        if let Some(entity) = self.state.authoritative.entities.0.get_mut(&target) {
                            entity.position = corpse.position;
                        }
                        tracing::info!(lane=?self.state.lane, ?target, ?killer, position=?corpse.position, "using the nearby killer position for a moved mob corpse");
                    }
                    self.post_combat_loot = Some((target, Instant::now(), corpse));
                    tracing::info!(lane=?self.state.lane, ?target, "server kill log credited the player or pet; corpse loot queued before the next target");
                }
                if let Some(target) = updated_entity
                    && let Some(entity) = self.state.authoritative.entities.0.get(&target)
                {
                    let corpse_position = refresh_cached_post_combat_corpse(
                        &mut self.post_combat_loot,
                        target,
                        entity,
                    );
                    if let Some(position) = corpse_position
                        && let Some(entity) = self.state.authoritative.entities.0.get_mut(&target)
                    {
                        entity.position = Some(position);
                    }
                }
                if let Some((source, position, client_time, mover, flags)) = movement_position {
                    let source_is_active = match source {
                        "player" => self.state.authoritative.control.mover.is_none(),
                        _ => self.state.authoritative.control.mover == mover,
                    };
                    if source_is_active {
                        self.observe_movement_position(
                            source,
                            position,
                            client_time,
                            flags,
                            delta.revision,
                        );
                    }
                }
                if let (Some(pending), Some((mover, orientation))) =
                    (self.pending_facing.as_mut(), facing_observation)
                {
                    pending.samples.record(
                        pending.mover == mover,
                        orientation,
                        pending.orientation,
                        pending.tolerance,
                    );
                }
                if let (Some(pending), Some((mover, orientation))) =
                    (self.pending_facing.as_mut(), facing_observation)
                    && pending.mover == mover
                    && crate::action::spatial::angular_distance(orientation, pending.orientation)
                        <= pending.tolerance
                {
                    tracing::info!(lane=?self.state.lane, orientation, "authoritative facing update confirmed; targeted action may be retried");
                    pending.confirmed = true;
                    if pending.quest.is_none() {
                        self.finish_pending_facing("observed", "authoritative_orientation");
                    }
                }
                if facing_observation.is_some_and(|(mover, _)| {
                    self.assumed_facing
                        .is_some_and(|(assumed_mover, _, _)| Some(assumed_mover) == mover)
                }) {
                    self.assumed_facing = None;
                }
                if !delta.changed.is_empty() {
                    tracing::debug!(lane=?self.state.lane, revision=?delta.revision, changed=?delta.changed, "authoritative state updated");
                    self.diagnostic(
                        DiagnosticStream::Transition,
                        "authoritative_state_changed",
                        serde_json::json!({
                            "revision": format!("{:?}", delta.revision),
                            "domains": format!("{:?}", delta.changed),
                        }),
                    );
                }
                if self.login_started.is_some()
                    && (newly_targeting_unit.is_some() || enemy_cast_started.is_some())
                    && self.login_pending()
                {
                    return true;
                }
                if let Some(attacker) = newly_targeting_unit
                    && self.state.runnable()
                    && self.state.activation == ActivationStage::Act
                    && self.state.authoritative.session.in_world
                    && self.player_life_status() == PlayerLifeStatus::Alive
                {
                    let snapshot = Snapshot::from_state(&self.state.authoritative);
                    if wow_policy::combat::engagement::is_attacking_player_or_group(
                        &snapshot, attacker,
                    ) {
                        // Debug requests are optional. Drop a staged request
                        // (or stop waiting for a sent one) before urgent defense.
                        self.finish_debug_action("cancelled", "urgent_combat_takeover");
                        self.diagnostic(
                            DiagnosticStream::Transition,
                            "combat_threat_wakeup",
                            serde_json::json!({"attacker":attacker,"revision":delta.revision.get()}),
                        );
                        return self.tick_mission().await;
                    }
                }
                if let Some(target) = enemy_cast_started
                    && self.state.runnable()
                    && self.state.activation == ActivationStage::Act
                    && self.state.authoritative.session.in_world
                    && self
                        .state
                        .authoritative
                        .entities
                        .0
                        .get(&target)
                        .is_some_and(|entity| {
                            entity.kind == wow_state::entities::EntityKind::Unit
                                && entity.hostile
                                && !entity.is_dead()
                        })
                {
                    let snapshot = Snapshot::from_state(&self.state.authoritative);
                    let recovery = wow_policy::combat::engagement::is_attacking_player_or_group(
                        &snapshot, target,
                    ) && (!self.observed_group_mission()
                        || self
                            .state
                            .authoritative
                            .entities
                            .0
                            .get(&target)
                            .and_then(|enemy| enemy.target)
                            .is_some_and(|victim| {
                                !wow_policy::group::state::observed_member(&snapshot, victim)
                            }));
                    let group_cast = self.observed_group_mission()
                        && wow_policy::group::encounter::observed_group_cast(
                            &snapshot,
                            target,
                            Millis::wall_clock_now().0,
                        );
                    let quest_combat = !matches!(
                        self.state.mission.intent,
                        MissionIntent::Party { .. } | MissionIntent::Raid { .. }
                    ) && matches!(
                        self.pending_quest_action,
                        Some(PendingQuestAction::Combat { target: current, .. }) if current == target
                    );
                    if (recovery || quest_combat || group_cast)
                        && let Some(running) = self.try_pve_interrupt(target, recovery).await
                    {
                        return running;
                    }
                }
            }
            LaneMessage::ReplaceMission(m) => self.install_mission(m),
            LaneMessage::DefaultHeadlessMission {
                character_guid,
                mission_id,
            } => {
                if self.state.authoritative.session.in_world
                    && self.state.authoritative.session.character_guid == Some(character_guid)
                    && self.mission_character != Some(character_guid)
                {
                    self.install_mission(Mission::autonomous(mission_id));
                }
            }
            LaneMessage::SetPause(p) => {
                if self.state.pause != p {
                    self.state.pause = p;
                    if !self.state.runnable() {
                        self.finish_pending_facing("cancelled", "paused");
                    }
                    self.diagnostic(
                        DiagnosticStream::Transition,
                        "pause_reasons_changed",
                        serde_json::json!({"pause_reasons": format!("{p:?}")}),
                    );
                }
            }
            LaneMessage::UpdatePause { set, clear } => {
                let previous = self.state.pause;
                self.state.pause.insert(set);
                self.state.pause.remove(clear);
                if self.state.pause != previous {
                    if !self.state.runnable() {
                        self.finish_pending_facing("cancelled", "paused");
                    }
                    self.diagnostic(
                        DiagnosticStream::Transition,
                        "pause_reasons_changed",
                        serde_json::json!({
                            "previous": format!("{previous:?}"),
                            "current": format!("{:?}", self.state.pause),
                        }),
                    );
                }
            }
            LaneMessage::SetActivation(stage) => {
                if self.state.activation != stage {
                    let previous = self.state.activation;
                    self.state.activation = stage;
                    self.state.permission_revision = self.state.permission_revision.next();
                    self.diagnostic(
                        DiagnosticStream::Transition,
                        "activation_stage_changed",
                        serde_json::json!({
                            "previous": format!("{previous:?}"),
                            "current": format!("{stage:?}"),
                            "permission_revision": format!("{:?}", self.state.permission_revision),
                        }),
                    );
                }
            }
            LaneMessage::Ownership {
                generation,
                movement,
                bot_allowed,
            } => {
                if self.state.ownership != generation || self.state.movement_epoch != movement {
                    self.fishing = Default::default();
                    self.cancel_route_job();
                }
                if self.state.movement_epoch != movement {
                    self.pending_movement = None;
                    self.pending_quest_action = None;
                }
                if self.state.ownership != generation || !bot_allowed {
                    self.combat_evidence.clear_pending();
                    self.warrior_next_swing = Default::default();
                    self.cancel_talent_progression("control_changed");
                    self.gift_trade = Default::default();
                }
                self.state.ownership = generation;
                self.state.movement_epoch = movement;
                if bot_allowed {
                    self.state.pause.remove(PauseReasons::PLAYER_CONTROL)
                } else {
                    self.state.pause.insert(PauseReasons::PLAYER_CONTROL)
                }
                self.diagnostic(
                    DiagnosticStream::Transition,
                    "ownership_changed",
                    serde_json::json!({
                        "generation": generation.get(),
                        "movement_epoch": movement.get(),
                        "bot_allowed": bot_allowed,
                    }),
                );
            }
            LaneMessage::ForgetReconnectMemory(request) => {
                self.safety.forget_death_risks();
                if self
                    .proxy
                    .send(WorkerToProxy::ReconnectMemoryForgotten(request))
                    .await
                    .is_err()
                {
                    return false;
                }
            }
            LaneMessage::MovementFence(epoch) => {
                if self.state.movement_epoch != epoch {
                    self.state.movement_epoch = epoch;
                    self.cancel_route_job();
                    self.pending_movement = None;
                    self.pending_quest_action = None;
                    self.diagnostic(
                        DiagnosticStream::Transition,
                        "movement_fence_changed",
                        serde_json::json!({"movement_epoch": epoch.get()}),
                    );
                }
            }
            LaneMessage::Propose(a) => {
                if !self.submit(a).await {
                    return false;
                }
            }
            LaneMessage::DebugAction(request) => self.start_debug_action(request),
            LaneMessage::DebugTransportResult { action, accepted } => {
                let receipt = self.pending_movement.as_mut().and_then(|movement| {
                    if movement.lifecycle.dispatched.map(|(id, _)| id) != Some(action)
                        || movement.lifecycle.transport.is_some()
                    {
                        return None;
                    }
                    movement.lifecycle.transport = Some(accepted);
                    Some(movement.lifecycle_fields("transport"))
                });
                if let Some(fields) = receipt {
                    self.movement_lifecycle(fields);
                }

                if let Some((expected, facing, started)) = self.facing_transport_trace
                    && expected == action
                {
                    self.facing_transport_trace = None;
                    if started.elapsed() <= Duration::from_secs(2) {
                        self.diagnostic(DiagnosticStream::Transition, "facing_action_transport",
                            serde_json::json!({"facing_action_id": facing, "action_id": action, "transport_accepted": accepted}));
                    }
                }
                self.quest_transport_result(action, accepted);
                self.warrior_next_swing
                    .transport_result(action, accepted, Instant::now());
                self.debug_transport_result(action, accepted);
            }
            LaneMessage::Shutdown => {
                self.finish_debug_action("cancelled", "worker_shutdown");
                return false;
            }
        }
        self.update_debug_action();
        true
    }

    fn install_mission(&mut self, m: Mission) {
        self.combat_evidence = Default::default();
        self.cancel_talent_progression("mission_changed");
        self.quest_discovery_sweep = None;
        self.quest_definition_retry.clear();
        self.progress_watchdog = ProgressWatchdog::default();
        self.gift_trade = Default::default();
        if let Some(character) = self.state.authoritative.session.character_guid {
            self.mission_character = Some(character);
        }
        self.craft = Default::default();
        self.profession_materials.reset_for_new_mission();
        self.fishing = Default::default();
        self.reset_local_searches();
        self.quest_search_visited.clear();
        self.quest_waypoint_retry_after.clear();
        self.search_retry_after.clear();
        self.state.mission = m;
        self.state.mission_revision = self.state.mission_revision.next();
        self.group_pull_delay = None;
        self.next_standalone_group_heal = None;
        self.reset_battleground_timers();
        self.last_quest_step = None;
        self.clear_pending_quest_interactions();
        self.cancel_route_job();
        self.pending_movement = None;
        self.finish_pending_facing("cancelled", "mission_replaced");
        self.facing_trace = None;
        self.assumed_facing = None;
        self.pending_quest_action = None;
        self.current_work = None;
        self.credited_quest_targets.clear();
        self.loot_retry_after.clear();
        self.looted_corpses.clear();
        self.corpses_ready_to_loot.clear();
        self.los_blocked.clear();
        self.los_attempts.clear();
        self.heal_spatial_failures.clear();
        self.server_range_recovery.clear();
        self.behind_reposition_pending.clear();
        self.behind_retry_after.clear();
        self.behind_retry_cast_allowed.clear();
        self.last_wait_reason = None;
        tracing::info!(lane=?self.state.lane, mission=?self.state.mission.intent, revision=?self.state.mission_revision, "mission installed in lane engine");
        self.diagnostic(
            DiagnosticStream::Transition,
            "mission_installed",
            serde_json::json!({
                "mission_id": self.state.mission.id.0,
                "mission_kind": self.mission_kind(),
                "revision": format!("{:?}", self.state.mission_revision),
            }),
        );
    }

    // Login verification supplies a spawn hint before the player object arrives.
    // Time alone cannot establish that the local character has loaded.
    fn login_pending(&mut self) -> bool {
        let Some(started) = self.login_started else {
            return false;
        };
        let state = &self.state.authoritative;
        let player = state
            .session
            .character_guid
            .and_then(|id| state.entities.0.get(&EntityId(id)));
        let reason = if !player.is_some_and(|p| {
            p.kind == wow_state::entities::EntityKind::Player
                && p.health.is_some_and(|(_, max)| max > 0)
        }) {
            "login_player_missing"
        } else if !player
            .and_then(|p| p.position)
            .zip(state.position.player)
            .is_some_and(|(observed, current)| {
                observed.map == current.map
                    && observed.point.is_finite()
                    && current.point.is_finite()
                    && current.orientation.is_finite()
            })
        {
            "login_position_missing"
        } else if started.elapsed() < Duration::from_secs(3) {
            "login_settling"
        } else {
            self.login_started = None;
            self.diagnostic(
                DiagnosticStream::Transition,
                "login_ready",
                serde_json::json!({"wait_ms":started.elapsed().as_millis()}),
            );
            return false;
        };
        self.waiting(reason.to_owned());
        true
    }

    async fn tick_mission(&mut self) -> bool {
        self.expire_bot_loot(Instant::now());
        if !self.state.runnable() {
            self.cancel_talent_progression("paused");
            self.update_debug_action();
            self.finish_pending_facing("cancelled", "paused");
            self.pending_dismount = None;
            self.waiting(format!("lane paused by {:?}", self.state.pause));
            return true;
        }
        if self.state.activation != ActivationStage::Act {
            self.cancel_talent_progression("activation_changed");
            self.finish_debug_action("cancelled", "activation_changed");
            self.finish_pending_facing("cancelled", "activation_changed");
            self.pending_dismount = None;
            self.waiting(format!("activation stage is {:?}", self.state.activation));
            return true;
        }
        if !self.state.authoritative.session.in_world {
            self.finish_debug_action("cancelled", "session_not_in_world");
            self.finish_pending_facing("cancelled", "session_not_in_world");
            self.pending_dismount = None;
            self.waiting("configured world session is not yet authoritative".to_owned());
            return true;
        }
        if self.login_pending() {
            return true;
        }
        let life_status = self.player_life_status();
        if life_status != PlayerLifeStatus::Alive
            || self
                .state
                .authoritative
                .session
                .character_guid
                .and_then(|id| self.state.authoritative.entities.0.get(&EntityId(id)))
                .and_then(|entity| entity.in_combat())
                == Some(true)
        {
            self.cancel_talent_progression("not_alive_or_in_combat");
        }
        if self.last_logged_player_life_status != Some(life_status) {
            if life_status == PlayerLifeStatus::Dead
                && self.last_logged_player_life_status == Some(PlayerLifeStatus::Alive)
            {
                self.safety.record_death(&self.state.authoritative);
            }
            self.safety
                .transition(life_status, self.last_logged_player_life_status);
            self.diagnostic(
                DiagnosticStream::Transition,
                "death_transition",
                self.death_status(),
            );
            match life_status {
                PlayerLifeStatus::Dead => {
                    tracing::warn!(lane=?self.state.lane, "player death detected from authoritative health");
                }
                PlayerLifeStatus::Ghost => {
                    tracing::warn!(lane=?self.state.lane, ghost_aura_spell=wow_state::life::GHOST_AURA_SPELL_ID, "player ghost aura observed; entering death recovery");
                }
                PlayerLifeStatus::Alive
                    if self
                        .last_logged_player_life_status
                        .is_some_and(PlayerLifeStatus::requires_recovery) =>
                {
                    tracing::info!(lane=?self.state.lane, "player resurrection observed; resuming mission work");
                }
                PlayerLifeStatus::Alive | PlayerLifeStatus::Unknown => {}
            }
            self.last_logged_player_life_status = Some(life_status);
        }
        if life_status.requires_recovery() {
            self.cancel_owned_gift_trade().await;
            self.debug_vendor_quote = None;
            self.finish_debug_action("cancelled", "death_recovery");
            self.finish_pending_facing("cancelled", "death_recovery");
            self.clear_pending_quest_interactions();
            self.pending_quest_action = None;
            self.post_combat_loot = None;
            self.fishing = Default::default();
            self.pending_dismount = None;
            self.active_player_recovery = None;
            return self.tick_death_recovery().await;
        }
        self.corpse_reclaim_attempts = 0;
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let trade_urgent = life_status != PlayerLifeStatus::Alive
            || self.authoritative_player_id().and_then(|player| {
                snapshot
                    .state
                    .entities
                    .0
                    .get(&player)
                    .and_then(|entity| entity.in_combat())
            }) == Some(true)
            || !wow_policy::combat::engagement::attackers(&snapshot).is_empty()
            || (matches!(
                self.pending_quest_action,
                Some(PendingQuestAction::Combat { .. })
            ) && !self
                .gift_trade
                .owns_open_window(&snapshot.state.inventory.trade))
            || self.pending_movement.as_ref().is_some_and(|movement| {
                matches!(
                    movement.purpose,
                    MovementPurpose::Escape | MovementPurpose::SurvivalApproach
                )
            });
        if trade_urgent {
            self.cancel_owned_gift_trade().await;
        }
        // An optional debug wait may not keep ownership of a lane already
        // facing a directly observed threat, even without a fresh threat wake.
        if self.pending_debug.is_some()
            && life_status == PlayerLifeStatus::Alive
            && let Some(player) = snapshot.state.session.character_guid.map(EntityId)
            && let Some(attacker) = wow_policy::combat::engagement::survival_attacker(&snapshot)
            && snapshot
                .state
                .entities
                .0
                .get(&attacker)
                .is_some_and(|enemy| enemy.target == Some(player))
        {
            self.finish_debug_action("cancelled", "urgent_combat_takeover");
        }
        self.update_debug_action();
        if self.pending_debug.is_some() {
            return true;
        }
        if self.fishing.waiting_for_bobber()
            && (wow_policy::gathering::fishing::stationary_angling_player(&snapshot).is_none()
                || !wow_policy::combat::engagement::attackers(&snapshot).is_empty())
        {
            self.fishing = Default::default();
        }
        if self.tick_active_player_recovery(&snapshot, Instant::now()) {
            return true;
        }
        if let Some(player) = snapshot.state.session.character_guid.map(EntityId)
            && snapshot
                .state
                .entities
                .0
                .get(&player)
                .and_then(|entity| entity.health)
                .and_then(|(current, maximum)| whole_percent(current, maximum))
                .is_some_and(|health| health < 25)
            && !snapshot.state.position.moving
            && snapshot.state.control.mover.is_none()
            && snapshot.state.transport.attached != Some(true)
            && self.player_is_on_foot()
            && !snapshot
                .state
                .active_casts
                .get(&player)
                .is_some_and(|cast| cast.ends_at_ms > Millis::wall_clock_now().0)
            && let Some(target) = wow_policy::combat::engagement::survival_attacker(&snapshot)
            && snapshot
                .state
                .entities
                .0
                .get(&target)
                .is_some_and(|enemy| enemy.target == Some(player))
            && let Some(running) = self
                .try_combat_emergency_item(&snapshot, target, true, true)
                .await
        {
            // One ready item can save the player before escape takes over.
            // A rejected use does not delay escape or block regular defense.
            self.finish_pending_facing("cancelled", "emergency_item");
            return running;
        }
        if self.tick_safety(&snapshot).await {
            self.finish_pending_facing("cancelled", "survival_took_control");
            return true;
        }
        if let Some(attacker) = self
            .safety
            .encounter
            .attackers
            .iter()
            .find(|a| !self.observed_group_mission() || a.victim != "group")
            .map(|a| a.id)
        {
            if self
                .pending_dismount
                .as_ref()
                .and_then(|pending| pending.action.as_ref())
                .is_some_and(|action| action.origin == PlanOrigin::Recovery)
            {
                return self.service_pending_dismount().await;
            }
            self.pending_dismount = None;
            if self.pending_movement.as_ref().is_some_and(|movement| {
                movement.purpose == MovementPurpose::SurvivalApproach
                    && movement
                        .resume
                        .as_ref()
                        .and_then(crate::action::spatial::profile)
                        .is_some_and(|profile| profile.target == attacker)
            }) {
                return true;
            }
            if self.pending_movement.is_some() {
                tracing::info!(lane=?self.state.lane, ?attacker, "survival attacker preempted voluntary movement");
                self.stop_active_movement_for_handoff("survival combat preemption")
                    .await;
            }
            // Repeated survival ticks must not refresh the deadline for the
            // same recovery turn. A different target or voluntary work yields.
            self.preempt_facing_for_survival(attacker);
            self.pending_quest_action = None;
            return self.tick_survival(attacker).await;
        }
        if self
            .pending_movement
            .as_ref()
            .is_some_and(|movement| movement.purpose == MovementPurpose::SurvivalApproach)
        {
            tracing::info!(lane=?self.state.lane, "survival approach ended because no authoritative attacker remains");
            self.stop_active_movement_for_handoff("survival approach ended")
                .await;
        }
        if self.pending_dismount.is_some() && !self.service_pending_dismount().await {
            return false;
        }
        if self.pending_dismount.is_some() {
            return true;
        }
        if !trade_urgent && let Some(running) = self.tick_gift_trade().await {
            return running;
        }
        if let Some(running) = self.service_quest_facing().await {
            return running;
        }
        if self.tick_group_loot_rolls().await {
            return true;
        }
        if let MissionIntent::Battleground { battleground } = self.state.mission.intent.clone() {
            return self.tick_battleground(true, battleground.as_deref()).await;
        }
        if self.has_battleground_queue_state() {
            return self.tick_battleground(false, None).await;
        }
        if self
            .pending_movement
            .as_ref()
            .is_some_and(|movement| movement.purpose == MovementPurpose::RepairVendor)
            && !repair_detour_should_continue(
                self.state.authoritative.inventory.equipment_condition,
                self.state.authoritative.group.lifecycle,
            )
        {
            self.stop_active_movement_for_handoff("repair detour is no longer safe or needed")
                .await;
        }
        if self
            .pending_movement
            .as_ref()
            .is_some_and(|movement| movement.purpose == MovementPurpose::ClassTrainingVendor)
            && self.class_training_shortfall(&snapshot).is_none()
        {
            self.stop_active_movement_for_handoff("training funding detour is no longer needed")
                .await;
        }
        if self
            .pending_movement
            .as_ref()
            .is_some_and(|movement| movement.purpose == MovementPurpose::ClassTrainer)
            && (!self.class_trainer_travel_allowed(&snapshot)
                || nearby_class_trainer(&snapshot).is_some())
        {
            self.stop_active_movement_for_handoff(
                "class trainer detour is no longer safe or needed",
            )
            .await;
        }
        if self
            .pending_movement
            .as_ref()
            .is_some_and(|movement| movement.purpose == MovementPurpose::ProfessionTrainer)
            && (!self.profession_trainer_travel_allowed(&snapshot)
                || has_nearby_profession_trainer(
                    &snapshot,
                    &self.runtime_tuning.maintenance.professions,
                ))
        {
            self.stop_active_movement_for_handoff(
                "profession trainer detour is no longer safe or needed",
            )
            .await;
        }
        if self
            .pending_movement
            .as_ref()
            .is_some_and(|movement| movement.purpose == MovementPurpose::Banker)
            && (!self.bank_travel_allowed(&snapshot)
                || !wow_policy::economy::bank::trusted_nearby_bankers(&snapshot).is_empty())
        {
            self.stop_active_movement_for_handoff("banker detour is no longer safe or needed")
                .await;
        }
        if self
            .pending_movement
            .as_ref()
            .is_some_and(|movement| movement.purpose == MovementPurpose::EmptyQuestHub)
            && self.nearby_quest_discovery_giver(Instant::now()).is_none()
            && self
                .empty_quest_contact(&snapshot, Instant::now())
                .is_some()
        {
            self.stop_active_movement_for_handoff("safe grind target on the way to a quest hub")
                .await;
            if self.last_dispatch == DispatchOutcome::Sent {
                self.empty_quest_hub_pull_until = Some(Instant::now() + Duration::from_secs(3));
            }
            return true;
        }
        if self.pending_movement.is_some() {
            return true;
        }
        if let MissionIntent::Craft {
            recipe,
            max_material_copper,
        } = self.state.mission.intent
        {
            return self.tick_craft(recipe, max_material_copper).await;
        }
        if let MissionIntent::ProfessionLevel {
            recipe,
            target_rank,
            max_crafts,
            max_material_copper,
        } = self.state.mission.intent
        {
            return self
                .tick_profession_level(recipe, target_rank, max_crafts, max_material_copper)
                .await;
        }
        if let Some(result) = self.tick_safe_warlock_companion_recovery(&snapshot).await {
            return result;
        }
        if let Some(result) = self.tick_bag_relief(&snapshot).await {
            return result;
        }
        if self.maintenance_eligible() {
            self.refresh_training_report(&snapshot, Instant::now());
            if let Some(result) = self.tick_character_development().await {
                return result;
            }
            if let Some(result) = self.tick_equipment_repair(&snapshot).await {
                return result;
            }
            if let Some(result) = self.tick_maintenance().await {
                return result;
            }
            if let Some(result) = self.tick_mailbox(&snapshot).await {
                return result;
            }
            if let Some(result) = self.tick_class_training_funding(&snapshot).await {
                return result;
            }
            if let Some(result) = self.tick_class_trainer_travel(&snapshot) {
                return result;
            }
            if let Some(result) = self.tick_profession_trainer_travel(&snapshot) {
                return result;
            }
        }
        match self.state.mission.intent.clone() {
            MissionIntent::Idle => true,
            MissionIntent::Quest => self.tick_quest().await,
            MissionIntent::Gather { resource } => {
                if resource.eq_ignore_ascii_case("fishing") {
                    self.tick_fishing().await
                } else if resource.trim().eq_ignore_ascii_case("skinning") {
                    self.tick_skinning().await
                } else {
                    self.tick_gather(&resource).await
                }
            }
            MissionIntent::Grind { creature } => self.tick_grind(&creature).await,
            MissionIntent::Craft {
                recipe,
                max_material_copper,
            } => self.tick_craft(recipe, max_material_copper).await,
            MissionIntent::ProfessionLevel {
                recipe,
                target_rank,
                max_crafts,
                max_material_copper,
            } => {
                self.tick_profession_level(recipe, target_rank, max_crafts, max_material_copper)
                    .await
            }
            MissionIntent::Battleground { battleground } => {
                self.tick_battleground(true, battleground.as_deref()).await
            }
            MissionIntent::Goal { text } => self.tick_goal(&text).await,
            MissionIntent::Party { .. } | MissionIntent::Raid { .. } => {
                self.tick_group_encounter().await
            }
        }
    }

    fn class_training_shortfall(&self, snapshot: &Snapshot) -> Option<u64> {
        let (budget, deadline) = self.class_training_funding?;
        let inventory = &snapshot.state.inventory;
        (inventory.money_authoritative
            && !inventory.trade.open
            && Instant::now() < deadline
            && budget > inventory.money
            && self.class_trainer_detour_allowed(snapshot))
        .then(|| budget - inventory.money)
    }

    async fn tick_class_training_funding(&mut self, snapshot: &Snapshot) -> Option<bool> {
        let (budget, deadline) = self.class_training_funding?;
        if snapshot.state.inventory.money_authoritative && snapshot.state.inventory.money >= budget
        {
            self.class_training_funding = None;
            self.class_trainer_travel_retry_after = None;
            return None;
        }
        if Instant::now() >= deadline {
            self.class_training_funding = None;
            return None;
        }
        let shortfall = self.class_training_shortfall(snapshot)?;
        self.tick_vendor_sales(snapshot, Some(shortfall)).await
    }

    fn bag_relief_needed(&self) -> bool {
        let inventory = &self.state.authoritative.inventory;
        // Quest items and rewards can be blocked before any corpse loot error.
        (inventory.free_slots_authoritative && inventory.free_slots == 0)
            || !self.bag_full_loot_targets.is_empty()
    }

    async fn dispatch_maintenance_equip(
        &mut self,
        snapshot: &Snapshot,
        item: u32,
        item_guid: EntityId,
        destination_slot: u8,
        player: EntityId,
        now: Instant,
    ) -> bool {
        self.last_dispatch = DispatchOutcome::Rejected;
        let delay = if destination_slot == 15 && wow_policy::gear::unarmed_warrior(&snapshot.state)
        {
            self.main_hand_recovery.delay(item)
        } else {
            Duration::from_secs(15)
        };
        self.diagnostic(
                    DiagnosticStream::Transition,
                    "equipment_selected",
                    serde_json::json!({"item":item,"slot":destination_slot,"retry_after_secs":delay.as_secs()}),
                );
        let status = format!("equip:{item}:{destination_slot}");
        if self.last_maintenance_status.as_deref() != Some(&status) {
            tracing::info!(lane=?self.state.lane, item, ?item_guid, destination_slot, "gear maintenance selected an inventory upgrade");
            self.last_maintenance_status = Some(status);
        }
        self.maintenance_retry_after
            .insert((item, player), now + delay);
        self.propose_command(
            GameplayCommand::EquipItem {
                item_guid,
                destination_slot,
            },
            false,
        )
        .await
    }

    async fn tick_bag_relief(&mut self, snapshot: &Snapshot) -> Option<bool> {
        if !self.bag_relief_needed()
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::MAINTENANCE)
            || snapshot.state.inventory.trade.open
        {
            return None;
        }
        let now = Instant::now();
        if let Some(deadline) = self.bag_relief_equip_pending {
            if now < deadline {
                self.waiting("waiting for inventory space after equipping a bag".into());
                return Some(true);
            }
            self.bag_relief_equip_pending = None;
        }
        if self.bag_relief_sale_pending.is_none()
            && let Some(wow_policy::maintenance::MaintenanceDecision::EquipItem {
                item,
                item_guid,
                destination_slot,
                player,
            }) = wow_policy::maintenance::empty_bag_slot_upgrade(
                snapshot,
                &self.maintenance_retry_after,
                now,
            )
        {
            let running = self
                .dispatch_maintenance_equip(
                    snapshot,
                    item,
                    item_guid,
                    destination_slot,
                    player,
                    now,
                )
                .await;
            if self.last_dispatch == DispatchOutcome::Sent {
                self.bag_relief_equip_pending = Some(now + Duration::from_secs(3));
            }
            return Some(running);
        }
        self.tick_vendor_sales(snapshot, None).await
    }

    async fn tick_vendor_sales(
        &mut self,
        snapshot: &Snapshot,
        shortfall: Option<u64>,
    ) -> Option<bool> {
        // Unknown quest needs must not authorize sales or starve quest hydration.
        wow_policy::economy::inventory::protected_active_quest_items(&snapshot.state.quests)?;
        if !snapshot.state.inventory.instances_authoritative
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::MAINTENANCE)
            || snapshot.state.inventory.trade.open
        {
            return None;
        }
        let pending = self.bag_relief_sale_pending;
        if let Some((guid, baseline, started, expected_money)) = pending {
            let count = snapshot
                .state
                .inventory
                .instances
                .get(&guid)
                .map_or(0, |instance| instance.count);
            let confirmed_income = expected_money.is_none_or(|expected| {
                snapshot.state.inventory.money_authoritative
                    && snapshot.state.inventory.money >= expected
            });
            if count < baseline && confirmed_income {
                self.bag_relief_sale_pending = None;
            } else if started.elapsed() < Duration::from_secs(5) {
                return Some(true);
            } else {
                self.bag_relief_sale_pending = None;
                self.bag_relief_rejected_sales.insert(guid);
                if expected_money.is_some() {
                    self.class_training_funding = None;
                    return None;
                }
            }
        }
        let candidates = if shortfall.is_none() {
            wow_policy::economy::vendor::safe_bag_relief_sales(snapshot)
        } else {
            wow_policy::economy::vendor::safe_gray_item_sales(snapshot)
        };
        let candidates = || {
            candidates
                .iter()
                .filter(|candidate| !self.bag_relief_rejected_sales.contains(&candidate.guid))
        };
        if shortfall.is_some_and(|shortfall| {
            candidates().fold(0_u64, |total, item| {
                total.saturating_add(u64::from(item.count) * u64::from(item.unit_sell_price))
            }) < shortfall
        }) {
            return None;
        }
        let Some(candidate) = candidates().next().copied() else {
            if shortfall.is_none() {
                self.last_maintenance_status = Some("bag_relief_no_safe_items".into());
            }
            // An empty sale plan must not consume every quest tick or send us
            // to a vendor that can't free a slot.
            return None;
        };
        let Some(position) = self
            .state
            .authoritative
            .control
            .active_position(self.state.authoritative.position.player)
        else {
            self.waiting(
                "inventory is full; waiting for the active mover position before vendor travel"
                    .into(),
            );
            return Some(true);
        };
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let Some((vendor_entry, destination)) = catalog.nearest_vendor(
            wow_infra::world_knowledge::VendorKind::Sell,
            position.map,
            position.point,
        ) else {
            if shortfall.is_some() {
                return None;
            }
            self.waiting(format!(
                "inventory is full; no known sell vendor is available on map {}",
                position.map
            ));
            return Some(true);
        };

        if shortfall.is_some()
            && position.point.distance(destination) > CLASS_TRAINING_VENDOR_RADIUS
        {
            return None;
        }

        if let Some((vendor, _)) =
            nearest_interactable_unit(&snapshot.state.entities.0, position, Some(5.0), |entity| {
                entity.entry == vendor_entry
            })
        {
            if snapshot.state.inventory.vendor != Some(vendor) {
                let now = Instant::now();
                if self
                    .bag_relief_list_pending
                    .is_some_and(|(target, until)| target == vendor && now < until)
                {
                    return Some(true);
                }
                self.last_dispatch = DispatchOutcome::Rejected;
                let running = self
                    .propose_command(GameplayCommand::VendorList { vendor }, false)
                    .await;
                if !running {
                    return Some(false);
                }
                self.bag_relief_list_pending = Some((
                    vendor,
                    now + Duration::from_secs(if self.last_dispatch == DispatchOutcome::Sent {
                        5
                    } else {
                        1
                    }),
                ));
                return Some(true);
            }

            let count = shortfall.map_or(candidate.count, |shortfall| {
                shortfall
                    .div_ceil(u64::from(candidate.unit_sell_price))
                    .min(u64::from(candidate.count)) as u32
            });
            self.last_dispatch = DispatchOutcome::Rejected;
            let sent = self
                .propose_command(
                    GameplayCommand::VendorSell {
                        vendor,
                        item: candidate.item,
                        item_guid: candidate.guid,
                        count,
                    },
                    false,
                )
                .await;
            if shortfall.is_some() && self.last_dispatch == DispatchOutcome::Rejected {
                self.class_training_funding = None;
            }
            return Some(sent);
        }

        if position.point.distance(destination) <= 5.0 {
            if shortfall.is_some() {
                return None;
            }
            self.waiting(format!(
                "inventory is full; waiting for vendor entry {vendor_entry} to become visible"
            ));
            return Some(true);
        }
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination: WorldPosition {
                map: position.map,
                point: destination,
                orientation: 0.0,
            },
        });
        self.queue_world_movement(
            WorldPosition {
                map: position.map,
                point: destination,
                orientation: 0.0,
            },
            5.0,
            None,
            PlanOrigin::SystemPolicy,
            work,
            if shortfall.is_some() {
                MovementPurpose::ClassTrainingVendor
            } else {
                MovementPurpose::SearchArea
            },
        );
        Some(true)
    }

    fn skinning_mission(&self) -> bool {
        matches!(&self.state.mission.intent, MissionIntent::Gather { resource }
            if resource.trim().eq_ignore_ascii_case("skinning"))
            && self
                .state
                .mission
                .permissions
                .contains(PermissionSet::GATHER | PermissionSet::LOOT)
    }

    fn target_route_deferred(&self, target: EntityId) -> bool {
        // Callers prune expired entries once before enumerating candidates.
        self.combat_target_retry_after.contains_key(&target)
    }

    async fn tick_skinning(&mut self) -> bool {
        if !self.skinning_mission()
            || self.attempted_skinning.len() >= 256
            || self
                .gather_dispatched_until
                .is_some_and(|until| Instant::now() < until)
        {
            return true;
        }
        let now = Instant::now();
        self.combat_target_retry_after
            .retain(|_, deadline| *deadline > now);
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let Some((target, spell, _)) = snapshot
            .state
            .entities
            .0
            .keys()
            .copied()
            .filter(|target| {
                !self.attempted_skinning.contains(target) && !self.target_route_deferred(*target)
            })
            .filter_map(|target| {
                let (spell, distance) =
                    wow_policy::gathering::skinning::ready_skinning_spell(&snapshot, target)?;
                Some((target, spell, distance))
            })
            .min_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.0.cmp(&b.0)))
        else {
            self.waiting(
                "skinning is waiting for an eligible ready corpse, known skill and tool".into(),
            );
            return true;
        };
        self.propose_command(GameplayCommand::SkinCorpse { spell, target }, false)
            .await
    }

    async fn tick_gather(&mut self, resource: &str) -> bool {
        if !self
            .state
            .mission
            .permissions
            .contains(PermissionSet::GATHER | PermissionSet::LOOT)
        {
            self.waiting("gather mission is not authorized".into());
            return true;
        }
        if resource.trim().is_empty() {
            self.waiting(
                "gather mission is waiting for an authorized resource and capability".into(),
            );
            return true;
        }
        if self
            .gather_dispatched_until
            .is_some_and(|until| Instant::now() < until)
            || self.state.authoritative.inventory.current_loot.is_some()
        {
            return true;
        }
        use wow_policy::gathering::{resource as policy, targets::stock_nodes};

        let stock_nodes = stock_nodes(resource);
        if stock_nodes.is_empty() {
            self.waiting(format!(
                "gathering resource {resource:?} is waiting for a verified lock"
            ));
            return true;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let eligible: Vec<_> = stock_nodes
            .iter()
            .filter_map(|node| {
                policy::known_resource_spell(&snapshot, node).map(|spell| (*node, spell))
            })
            .collect();
        if eligible.is_empty() {
            self.waiting(format!(
                "gather mission for {resource:?} is waiting for a verified spell, sufficient profession skill and tool"
            ));
            return true;
        }
        let now = Instant::now();
        self.combat_target_retry_after
            .retain(|_, deadline| *deadline > now);
        let target = snapshot
            .state
            .entities
            .0
            .values()
            .filter(|entity| !self.target_route_deferred(entity.id))
            .filter_map(|entity| {
                let (_, spell) = eligible
                    .iter()
                    .find(|(node, _)| node.entry_id == entity.entry)?;
                let distance = policy::ready_node_distance(&snapshot, entity)?;
                Some((entity.id, *spell, distance))
            })
            .min_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        if let Some((target, spell, _)) = target {
            if !policy::ready_to_gather(&snapshot, target, spell) {
                self.waiting("gathering is waiting for a safe stationary on-foot character".into());
                return true;
            }
            return self
                .propose_command(GameplayCommand::GatherResource { spell, target }, false)
                .await;
        }
        if let Some(position) = self.active_mover_position()
            && let Some((node, _)) = eligible
                .iter()
                .find(|(node, _)| node.spawns.iter().any(|spawn| spawn.map_id == position.map))
        {
            let key = (node.entry_id, usize::MAX, 0);
            let spawn_points: Vec<Vec3> = eligible
                .iter()
                .flat_map(|(node, _)| node.spawns.iter())
                .filter(|spawn| spawn.map_id == position.map)
                .map(|spawn| Vec3::new(spawn.x, spawn.y, spawn.z))
                .collect();
            let candidates = bounded_candidates(spawn_points, position.point);
            let reached = candidates
                .iter()
                .copied()
                .find(|point| quest_search_arrived(position.point, *point));
            self.remember_search_anchor(
                key,
                reached.map(|point| WorldPosition { point, ..position }),
                &candidates,
                0,
            );
            if let Some(destination) = self.next_search_destination(key, &candidates, reached) {
                let work = self.set_work(QuestWorkKey::TravelToObjective {
                    quest: 0,
                    objective: node.entry_id as usize,
                    destination: WorldPosition {
                        map: position.map,
                        point: destination,
                        orientation: 0.0,
                    },
                });
                tracing::info!(lane=?self.state.lane, resource, entry=node.entry_id, x=destination.x, y=destination.y, z=destination.z, "gather mission traveling to a trusted local resource search hint");
                self.queue_search_movement(destination, work).await;
                return true;
            }
            if let Some(origin) = self.local_search.get(&key).map(|sweep| sweep.origin)
                && self.static_search_hints_exhausted(key, position.map, &candidates)
            {
                let work = self.set_work(QuestWorkKey::TravelToObjective {
                    quest: 0,
                    objective: node.entry_id as usize,
                    destination: origin,
                });
                if self.try_local_exploration(key, work) {
                    return true;
                }
            }
        }
        self.waiting(format!("waiting for an observed {resource} resource"));
        true
    }

    async fn tick_grind(&mut self, creature: &str) -> bool {
        if !self
            .state
            .mission
            .permissions
            .contains(PermissionSet::COMBAT)
        {
            self.waiting("grind mission is not authorized".into());
            return true;
        }
        if creature.trim().is_empty() || self.player_is_dead() {
            self.waiting("grind mission is waiting for a valid living-player target".into());
            return true;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if let Some(target) =
            wow_policy::missions::grind::select_named_grind_target(&snapshot, creature)
        {
            return self
                .propose_command(GameplayCommand::Attack(target), false)
                .await;
        }
        self.waiting(format!(
            "waiting for a safe nearby observed {creature} target with current position and survival evidence"
        ));
        true
    }

    async fn tick_battleground(&mut self, active: bool, battleground: Option<&str>) -> bool {
        use wow_state::battleground::BattlegroundQueueStatus as Status;

        let now = Instant::now();
        let label = battleground.unwrap_or("random battleground");
        if let Some(requested) = battleground
            && !requested.eq_ignore_ascii_case("random")
        {
            self.waiting(format!(
                "battleground {requested:?} is not supported by the queue command; use random"
            ));
            return true;
        }

        let queues = &self.state.authoritative.battleground.queues;
        if queues
            .values()
            .any(|queue| matches!(queue.status, Status::Unknown(_)))
        {
            self.waiting("battleground queue has an unknown server status; waiting for a known status update".into());
            return true;
        }
        let queue = queues.values().next();
        if queues.len() > 1 {
            self.waiting("multiple battleground queue slots are active; waiting for a single authoritative queue".into());
            return true;
        }

        if !active {
            let Some(queue) = queue else {
                self.reset_battleground_timers();
                return false;
            };
            let Some(type_id) = queue.battleground_type_id else {
                self.waiting(
                    "battleground queue is active without a known battleground type; waiting"
                        .into(),
                );
                return true;
            };
            return match queue.status {
                Status::WaitQueue | Status::WaitJoin => {
                    if self
                        .battleground_port_retry_after
                        .is_some_and(|deadline| now < deadline)
                    {
                        return true;
                    }
                    self.battleground_port_retry_after = Some(now + BATTLEGROUND_EXIT_RETRY);
                    self.propose_command(
                        GameplayCommand::BattlegroundPort {
                            battleground_type_id: type_id,
                            enter: false,
                        },
                        false,
                    )
                    .await
                }
                Status::InProgress | Status::WaitLeave => {
                    if self
                        .battleground_exit_retry_after
                        .is_some_and(|deadline| now < deadline)
                    {
                        return true;
                    }
                    self.battleground_exit_retry_after = Some(now + BATTLEGROUND_EXIT_RETRY);
                    self.propose_command(
                        GameplayCommand::BattlegroundLeave {
                            battleground_type_id: type_id,
                        },
                        false,
                    )
                    .await
                }
                Status::None => false,
                Status::Unknown(_) => unreachable!(),
            };
        }

        if let Some(queue) = queue {
            match queue.status {
                Status::WaitQueue => {
                    self.battleground_status_requested_at = None;
                    if self
                        .battleground_status_retry_after
                        .is_none_or(|deadline| now >= deadline)
                    {
                        self.battleground_status_retry_after =
                            Some(now + BATTLEGROUND_STATUS_RETRY);
                        return self
                            .propose_command(GameplayCommand::BattlegroundStatus, false)
                            .await;
                    }
                    self.waiting(format!("queued for {label}; waiting for an invitation"));
                    return true;
                }
                Status::WaitJoin => {
                    let safe_to_port = self.player_life_status() == PlayerLifeStatus::Alive
                        && self.state.authoritative.transport.attached == Some(false)
                        && self
                            .state
                            .authoritative
                            .session
                            .character_guid
                            .map(EntityId)
                            .and_then(|player| self.state.authoritative.entities.0.get(&player))
                            .is_some_and(|player| player.in_combat() == Some(false));
                    if !safe_to_port {
                        self.waiting("battleground invitation is waiting for a living, out-of-combat player on foot".into());
                        return true;
                    }
                    let Some(type_id) = queue.battleground_type_id else {
                        self.waiting("battleground invitation has no known type; waiting".into());
                        return true;
                    };
                    if self
                        .battleground_port_retry_after
                        .is_some_and(|deadline| now < deadline)
                    {
                        return true;
                    }
                    self.battleground_port_retry_after = Some(now + BATTLEGROUND_PORT_RETRY);
                    return self
                        .propose_command(
                            GameplayCommand::BattlegroundPort {
                                battleground_type_id: type_id,
                                enter: true,
                            },
                            false,
                        )
                        .await;
                }
                Status::InProgress => {
                    if wow_policy::battleground::match_is_ending(queue) {
                        self.waiting(
                            "battleground match ended; waiting for the server leave transition"
                                .into(),
                        );
                        return true;
                    }
                    if self
                        .battleground_status_retry_after
                        .is_none_or(|deadline| now >= deadline)
                    {
                        self.battleground_status_retry_after =
                            Some(now + BATTLEGROUND_ACTIVE_STATUS_RETRY);
                        return self
                            .propose_command(GameplayCommand::BattlegroundStatus, false)
                            .await;
                    }
                    return self.tick_battleground_combat().await;
                }
                Status::WaitLeave => {
                    let Some(type_id) = queue.battleground_type_id else {
                        self.waiting(
                            "battleground is waiting to leave without a known type; waiting".into(),
                        );
                        return true;
                    };
                    if self
                        .battleground_exit_retry_after
                        .is_some_and(|deadline| now < deadline)
                    {
                        return true;
                    }
                    self.battleground_exit_retry_after = Some(now + BATTLEGROUND_EXIT_RETRY);
                    return self
                        .propose_command(
                            GameplayCommand::BattlegroundLeave {
                                battleground_type_id: type_id,
                            },
                            false,
                        )
                        .await;
                }
                Status::None => {}
                Status::Unknown(_) => unreachable!(),
            }
        }

        if self
            .state
            .authoritative
            .position
            .player
            .is_some_and(|position| {
                wow_policy::battleground::is_wotlk_battleground_map(position.map)
            })
        {
            return self.tick_battleground_combat().await;
        }

        if self.battleground_status_requested_at.is_none()
            && self
                .battleground_queue_retry_after
                .is_some_and(|deadline| now < deadline)
        {
            self.waiting(
                "battleground queue request is waiting for the server status update".into(),
            );
            return true;
        }
        if self.battleground_status_requested_at.is_none() {
            self.battleground_status_requested_at = Some(now);
            self.battleground_status_retry_after = Some(now + BATTLEGROUND_STATUS_RETRY);
            return self
                .propose_command(GameplayCommand::BattlegroundStatus, false)
                .await;
        }
        if self
            .battleground_status_requested_at
            .is_some_and(|requested| now.duration_since(requested) < BATTLEGROUND_QUEUE_START_DELAY)
        {
            self.waiting(
                "battleground mission is checking for an existing queue before joining".into(),
            );
            return true;
        }
        self.battleground_queue_retry_after = Some(now + BATTLEGROUND_QUEUE_RETRY);
        self.battleground_status_requested_at = None;
        self.propose_command(GameplayCommand::BattlegroundJoinRandom, false)
            .await
    }

    fn has_battleground_queue_state(&self) -> bool {
        !self.state.authoritative.battleground.queues.is_empty()
    }

    fn reset_battleground_timers(&mut self) {
        self.last_battleground_escort = None;
        self.battleground_status_retry_after = None;
        self.battleground_status_requested_at = None;
        self.battleground_queue_retry_after = None;
        self.battleground_port_retry_after = None;
        self.battleground_exit_retry_after = None;
    }

    fn refresh_training_report(&mut self, snapshot: &Snapshot, now: Instant) {
        if self.diagnostics.is_none()
            || self.training_report.as_ref().is_some_and(|(observed, _)| {
                now.saturating_duration_since(*observed) < Duration::from_secs(2)
            })
        {
            return;
        }
        let report = wow_policy::maintenance::class_training_report(
            snapshot,
            nearby_class_trainer(snapshot),
        );
        let offers = report.offers.as_ref();
        let missing = offers.map(|rows| {
            rows.iter()
                .filter(|offer| {
                    offer.status != wow_policy::maintenance::ClassTrainingOfferStatus::Known
                })
                .take(64)
                .collect::<Vec<_>>()
        });
        let affordable = report.money_copper.and(offers).map(|rows| {
            rows.iter()
                .filter(|offer| offer.affordable_with_reserve == Some(true))
                .take(64)
                .collect::<Vec<_>>()
        });
        self.training_report = Some((
            now,
            serde_json::json!({
                "status":report.status,"trainer":report.trainer,"money_copper":report.money_copper,
                "observed_unix_ms":Millis::wall_clock_now().0,"missing":missing,"affordable":affordable,
                "offer_limit":64,
            }),
        ));
    }

    fn record_talent_progression(&mut self) {
        if let Some(result) = self.talent_flow.take_result_event() {
            self.diagnostic(DiagnosticStream::Transition, "talent_progression", result);
        }
    }

    fn cancel_talent_progression(&mut self, reason: &'static str) {
        self.talent_flow.cancel_pending(reason);
        self.record_talent_progression();
    }

    async fn tick_character_development(&mut self) -> Option<bool> {
        let config = self.runtime_tuning.character_development;
        let now = Instant::now();
        self.talent_flow
            .refresh(&self.state.authoritative, config, now);
        self.record_talent_progression();
        if !self.state.runnable()
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::MAINTENANCE)
        {
            return None;
        }
        let character = EntityId(self.state.authoritative.session.character_guid?);
        if !crate::action::talent_spend_is_idle(&self.state.authoritative, character) {
            return None;
        }
        let pending = self
            .talent_flow
            .prepare(&self.state.authoritative, config, now)?;
        let command = GameplayCommand::LearnTalent {
            character: pending.scope.character,
            talent: pending.point.talent_id,
            rank: pending.point.requested_rank,
            tree: pending.tree,
            active_group: pending.scope.group,
            observation_revision: StateRevision(pending.revision),
        };
        self.talent_flow.authorized_tree = Some(pending.tree);
        self.last_dispatch = DispatchOutcome::Rejected;
        let running = self.propose_command(command, false).await;
        self.talent_flow.authorized_tree = None;
        if !running {
            return Some(false);
        }
        if self.last_dispatch == DispatchOutcome::Sent {
            self.talent_flow.dispatched(pending);
            self.record_talent_progression();
            Some(true)
        } else {
            self.talent_flow.fail("not_dispatched", now);
            self.record_talent_progression();
            None
        }
    }

    fn validation_context(&self) -> ValidationContext {
        let maintenance = &self.runtime_tuning.maintenance;
        ValidationContext {
            current: self.state.stamp(),
            stage: self.state.activation,
            permissions: self.state.mission.permissions,
            bank_keep_item_ids: maintenance.bank_keep_item_ids.clone(),
            auto_professions_enabled: maintenance.auto_professions_enabled,
            professions: maintenance.professions.clone(),
            battleground_pvp_authorized: self.battleground_pvp_authorized(),
            fresh_group_loot_rolls: self.fresh_group_loot_rolls(Instant::now()),
            authorized_talent_tree: self.talent_flow.authorized_tree,
        }
    }

    fn fresh_group_loot_rolls(&self, now: Instant) -> Vec<(EntityId, u32)> {
        self.state
            .authoritative
            .group
            .loot_rolls
            .iter()
            .filter_map(|request| {
                let observed_at = self.group_loot_roll_observed_at.get(&request.item)?;
                (request.countdown_ms > 0
                    && now.saturating_duration_since(*observed_at)
                        < Duration::from_millis(u64::from(request.countdown_ms)))
                .then_some((request.item, request.item_slot))
            })
            .collect()
    }

    async fn tick_group_loot_rolls(&mut self) -> bool {
        use wow_policy::economy::loot::{
            GroupLootMethod, GroupLootPolicy, LootEligibility, LootRollChoices, LootRollRequest,
            LootRollVote,
        };
        use wow_state::group::GroupLootMethod as ObservedMethod;

        if !matches!(
            self.state.mission.intent,
            MissionIntent::Party { .. } | MissionIntent::Raid { .. }
        ) || !self
            .state
            .mission
            .permissions
            .contains(PermissionSet::GROUP)
        {
            return false;
        }
        let Some(method) = self
            .state
            .authoritative
            .group
            .loot_method
            .map(|method| match method {
                ObservedMethod::FreeForAll => GroupLootMethod::FreeForAll,
                ObservedMethod::RoundRobin => GroupLootMethod::RoundRobin,
                ObservedMethod::MasterLoot => GroupLootMethod::MasterLoot,
                ObservedMethod::GroupLoot => GroupLootMethod::GroupLoot,
                ObservedMethod::NeedBeforeGreed => GroupLootMethod::NeedBeforeGreed,
                ObservedMethod::Unknown(_) => GroupLootMethod::Unknown,
            })
        else {
            return false;
        };
        let now = Instant::now();
        let requests = self.state.authoritative.group.loot_rolls.clone();
        for request in &requests {
            if self.group_loot_votes_sent.contains(&request.item) {
                continue;
            }
            let Some(observed_at) = self.group_loot_roll_observed_at.get(&request.item).copied()
            else {
                continue;
            };
            let elapsed = now.saturating_duration_since(observed_at).as_millis() as u64;
            if elapsed >= u64::from(request.countdown_ms) || request.countdown_ms == 0 {
                continue;
            }
            let policy_request = LootRollRequest {
                item: request.item,
                item_id: request.item_id,
                expires_at_ms: u64::from(request.countdown_ms),
                choices: LootRollChoices {
                    pass: request.allows(0),
                    need: request.allows(1),
                    greed: request.allows(2),
                    disenchant: request.allows(3),
                },
            };
            let quality = self
                .state
                .authoritative
                .inventory
                .item_metadata
                .get(&request.item_id)
                .map(|metadata| metadata.quality);
            let loot_tuning = &self.runtime_tuning.group.loot;
            let loot_policy = GroupLootPolicy {
                need_usable_upgrades: loot_tuning.need_usable_upgrades,
                greed_non_upgrades: loot_tuning.greed_non_upgrades,
                disenchant_non_upgrades: loot_tuning.disenchant_non_upgrades,
                max_need_quality: loot_tuning.max_need_quality(),
            };
            let usable_upgrade = wow_policy::gear::usable_equipment_upgrade(
                &Snapshot::from_state(&self.state.authoritative),
                request.item_id,
            );
            let Some(vote) = wow_policy::economy::loot::group_loot_vote(
                method,
                Some(&policy_request),
                elapsed,
                LootEligibility::Eligible,
                usable_upgrade,
                quality,
                loot_policy,
            ) else {
                continue;
            };
            let choice = match vote {
                LootRollVote::Pass => LootRollChoice::Pass,
                LootRollVote::Need => LootRollChoice::Need,
                LootRollVote::Greed => LootRollChoice::Greed,
                LootRollVote::Disenchant => LootRollChoice::Disenchant,
            };
            let command = GameplayCommand::LootRollVote {
                item: request.item,
                item_slot: request.item_slot,
                choice,
            };
            self.last_dispatch = DispatchOutcome::Rejected;
            if !self.propose_command(command, false).await {
                return false;
            }
            if self.last_dispatch == DispatchOutcome::Sent {
                self.group_loot_votes_sent.insert(request.item);
                tracing::info!(lane=?self.state.lane, item_id=request.item_id, item_slot=request.item_slot, ?choice, "submitted a conservative vote for a fresh server loot roll");
                return true;
            }
        }
        false
    }

    fn battleground_pvp_authorized(&self) -> bool {
        matches!(
            &self.state.mission.intent,
            MissionIntent::Battleground { .. }
        ) && self
            .state
            .mission
            .permissions
            .contains(PermissionSet::COMBAT)
    }

    async fn tick_battleground_combat(&mut self) -> bool {
        let snapshot = self.combat_snapshot();
        if !self.battleground_pvp_authorized()
            || self.player_life_status() != PlayerLifeStatus::Alive
        {
            self.waiting(
                "battleground combat is waiting for mission authority and a living player".into(),
            );
            return true;
        }
        let Some(target) =
            wow_policy::battleground::combat::select_hostile_player_target(&snapshot)
        else {
            if self.escorting_battleground_carrier() || self.queue_battleground_escort(&snapshot) {
                return true;
            }
            self.waiting("battleground match is active; waiting for an observed hostile player or eligible flag escort".into());
            return true;
        };
        if self.escorting_battleground_carrier() {
            self.stop_active_movement_for_handoff("battleground combat preempts flag escort")
                .await;
        }
        let selected = match wow_policy::combat::selector::select_action_with_next_swing_guard(
            &snapshot,
            target,
            self.warrior_next_swing.blocks_another_queue(),
        ) {
            Ok(selected) => selected,
            Err(reason) => {
                self.waiting(format!(
                    "battleground combat against {target} deferred: {reason}"
                ));
                return true;
            }
        };
        let pending = self.combat_pending(target, selected.cycle);
        self.last_dispatch = DispatchOutcome::Rejected;
        if !self.propose_command(selected.command, false).await {
            return false;
        }
        match self.last_dispatch {
            DispatchOutcome::Sent => self.pending_quest_action = Some(pending),
            DispatchOutcome::DeferredMovement => {
                if let Some(movement) = self.pending_movement.as_mut() {
                    movement.resume_pending = Some(pending);
                }
            }
            DispatchOutcome::DeferredDismount => {
                if let Some(dismount) = self.pending_dismount.as_mut() {
                    dismount.quest_action = Some(pending);
                }
            }
            _ => {}
        }
        true
    }

    async fn tick_goal(&mut self, text: &str) -> bool {
        if self.state.authoritative.quests.active.is_empty() {
            self.waiting(format!(
                "Goal mission {text:?} is waiting for grounded supported work; no active quest state is available"
            ));
            return true;
        }
        if !self.state.authoritative.quests.offers.is_empty() {
            self.waiting(format!(
                "Goal mission {text:?} is waiting because quest offers are outside its grounded active work"
            ));
            return true;
        }
        // Goal work can safely reuse the supported quest task flow while an
        // authoritative quest is active. Free-form Goal text alone cannot name
        // a target or authorize an action.
        self.tick_quest().await
    }

    fn observed_group_mission(&self) -> bool {
        self.state.authoritative.group.roster_identity.is_some()
            && matches!(
                self.state.mission.intent,
                MissionIntent::Party { .. } | MissionIntent::Raid { .. }
            )
    }

    async fn tick_group_encounter(&mut self) -> bool {
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let player = self
            .state
            .authoritative
            .session
            .character_guid
            .map(EntityId);
        let has_observed_group_member =
            wow_policy::group::state::online_members_except(&snapshot, player)
                .next()
                .is_some();
        if !has_observed_group_member {
            self.group_pull_delay = None;
            self.waiting("group mission is waiting for an observed online group member".into());
            return true;
        }

        if self.observed_group_mission() {
            let now_ms = Millis::wall_clock_now().0;
            let mut casters: Vec<_> = snapshot
                .state
                .active_casts
                .iter()
                .filter(|(enemy, _)| {
                    wow_policy::group::encounter::observed_group_cast(&snapshot, **enemy, now_ms)
                })
                .map(|(enemy, cast)| (cast.ends_at_ms, *enemy))
                .collect();
            casters.sort_unstable();
            for (_, enemy) in casters {
                if let Some(running) = self.try_pve_interrupt(enemy, false).await {
                    return running;
                }
            }
        }

        if self.observed_group_mission()
            && matches!(
                self.state.mission.intent,
                MissionIntent::Party {
                    role: GroupRole::Healer
                } | MissionIntent::Raid {
                    role: GroupRole::Healer
                }
            )
            && let Some(running) = self.tick_standalone_group_heal(&snapshot).await
        {
            return running;
        }

        let Some(target) = wow_policy::group::encounter::from_observed(&snapshot).preferred_target
        else {
            self.group_pull_delay = None;
            return self.tick_group_follow(&snapshot, player).await;
        };
        let Some(target_state) = self.state.authoritative.entities.0.get(&target) else {
            self.group_pull_delay = None;
            self.waiting(
                "observed group encounter target is not present in current entity state".into(),
            );
            return true;
        };
        if !target_state.hostile || target_state.is_dead() {
            self.group_pull_delay = None;
            self.waiting("observed group encounter target is not a live hostile".into());
            return true;
        }

        let role = match &self.state.mission.intent {
            MissionIntent::Party { role } | MissionIntent::Raid { role } => *role,
            _ => GroupRole::Auto,
        };
        let threat_delay_elapsed =
            self.group_pull_delay_elapsed(&snapshot, role, player, target, Instant::now());
        match wow_policy::group::encounter::pull_decision(
            &snapshot,
            role,
            player,
            target,
            threat_delay_elapsed,
        ) {
            wow_policy::group::encounter::PullDecision::WaitForGroupEngagement => {
                self.waiting("group role is waiting for an observed authorized pull".into());
                return true;
            }
            wow_policy::group::encounter::PullDecision::WaitForThreatDelay => {
                self.waiting(
                    "group role is waiting for the configured threat-establishment delay".into(),
                );
                return true;
            }
            wow_policy::group::encounter::PullDecision::Engage => {}
        }

        self.dispatch_combat_target(target, false).await
    }

    async fn tick_standalone_group_heal(&mut self, snapshot: &Snapshot) -> Option<bool> {
        if self
            .next_standalone_group_heal
            .is_some_and(|until| Instant::now() < until)
        {
            // Leave time for the authoritative cast-start/GCD observation.
            return Some(true);
        }
        let state = &snapshot.state;
        if self.player_life_status() != PlayerLifeStatus::Alive
            || state.position.moving
            || state.control.mover.is_some()
            || state.transport.attached == Some(true)
            || !self.player_is_on_foot()
        {
            return None;
        }
        let player = state.position.player?;
        let mut selected = None;
        let now = Instant::now();
        self.priest_shield_attempts
            .retain(|target, _| state.entities.0.contains_key(target));
        let mut accepts = |spell, target| {
            if state.entities.0.get(&target).is_none_or(|member| {
                member.kind != wow_state::entities::EntityKind::Player
                    || member.hostile
                    || member.position.is_none_or(|position| {
                        position.map != player.map || !position.point.is_finite()
                    })
            }) {
                return false;
            }
            let command = GameplayCommand::Cast {
                spell,
                target: Some(target),
            };
            let ally = state
                .entities
                .0
                .get(&target)
                .and_then(|member| member.position);
            let had_spatial_failure = self.los_blocked.contains(&target)
                || self.server_range_recovery.contains_key(&target);
            if (had_spatial_failure
                && !ally.is_some_and(|ally| {
                    self.heal_spatial_failures
                        .get(&target)
                        .is_some_and(|old| heal_positions_changed(*old, (player, ally)))
                }))
                || crate::action::spatial::movement_requirement(snapshot, &command).is_some()
            {
                return false;
            }
            let proposed = ProposedAction {
                id: ActionId(self.next_action),
                task: TaskId(self.next_task),
                origin: PlanOrigin::SystemPolicy,
                stamp: self.state.stamp(),
                command,
            };
            if let ValidationOutcome::Sendable(action) =
                finalize(snapshot, self.validation_context(), proposed)
            {
                selected = ally.map(|ally| {
                    (
                        action,
                        target,
                        had_spatial_failure.then_some((player, ally)),
                    )
                });
                true
            } else {
                false
            }
        };
        let discipline = state.capabilities.class_id == Some(5)
            && state.capabilities.specialization_tree == Some(0);
        // Never trade self-healing or a critical ally heal for prevention.
        let player_id = state.session.character_guid.map(EntityId);
        let urgent = wow_policy::combat::selector::select_heal_where(snapshot, |spell, target| {
            (!discipline
                || Some(target) == player_id
                || state
                    .entities
                    .0
                    .get(&target)
                    .and_then(|entity| entity.health)
                    .is_some_and(|(health, max)| u64::from(health) * 100 <= u64::from(max) * 45))
                && accepts(spell, target)
        });
        let shield_revision = if discipline && urgent.is_none() {
            let shield = wow_policy::combat::priest::select_tank_shield(
                snapshot,
                Millis::wall_clock_now().0,
                |spell, target, revision| {
                    self.priest_shield_attempts
                        .get(&target)
                        .is_none_or(|(previous, sent)| {
                            revision > *previous
                                && now.saturating_duration_since(*sent) >= Duration::from_secs(4)
                        })
                        && accepts(spell, target)
                },
            );
            if shield.is_none() {
                wow_policy::combat::selector::select_heal_where(snapshot, &mut accepts);
            }
            shield.map(|(_, _, revision)| revision)
        } else {
            None
        };
        let (action, target, retry_positions) = selected?;
        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        let running = self.send_validated_action(action).await;
        if running {
            if let Some(revision) = shield_revision {
                self.priest_shield_attempts.insert(target, (revision, now));
            }
            if let Some(positions) = retry_positions {
                self.heal_spatial_failures.insert(target, positions);
            }
            self.next_standalone_group_heal = Some(Instant::now() + Duration::from_millis(1_500));
        }
        Some(running)
    }

    fn group_pull_delay_elapsed(
        &mut self,
        snapshot: &Snapshot,
        role: GroupRole,
        player: Option<EntityId>,
        target: EntityId,
        now: Instant,
    ) -> bool {
        if role == GroupRole::Tank {
            self.group_pull_delay = None;
            return true;
        }
        if !wow_policy::group::encounter::is_group_engaged(snapshot, player, target) {
            self.group_pull_delay = None;
            return false;
        }
        let generation = snapshot.state.group.generation;
        let map = snapshot.state.position.player.map(|position| position.map);
        let started_at = match self.group_pull_delay {
            Some(delay)
                if delay.target == target
                    && delay.group_generation == generation
                    && delay.map == map =>
            {
                delay.started_at
            }
            _ => {
                self.group_pull_delay = Some(GroupPullDelay {
                    target,
                    group_generation: generation,
                    map,
                    started_at: now,
                });
                now
            }
        };
        now.duration_since(started_at)
            >= Duration::from_millis(self.runtime_tuning.group.threat_delay_ms())
    }

    async fn tick_group_follow(&mut self, snapshot: &Snapshot, player: Option<EntityId>) -> bool {
        let Some(player) = player else {
            self.waiting("group follow is waiting for player GUID".into());
            return true;
        };
        let Some(member) = wow_policy::group::follow::target_position(snapshot, player) else {
            self.waiting("group follow is waiting for an observed online member position".into());
            return true;
        };
        let Some(from) = self
            .state
            .authoritative
            .control
            .active_position(self.state.authoritative.position.player)
        else {
            self.waiting("group follow is waiting for authoritative player position".into());
            return true;
        };
        let Some(destination) = wow_policy::group::follow::follow_destination(
            from,
            member,
            group_follow_stop_distance(&self.state.mission.intent),
        ) else {
            return true;
        };
        let Some(controller) = self.movement_controller.as_ref() else {
            self.waiting("group follow requires navigation controller".into());
            return true;
        };
        let controlled_mover = self.state.authoritative.control.mover.is_some();
        let flags = if controlled_mover {
            self.state.authoritative.control.movement_flags
        } else {
            self.state.authoritative.position.flags
        };
        let mode = wow_navigation::LocomotionMode::from_server_flags(controlled_mover, flags);
        match controller.next_step(from, destination, 1.0, mode) {
            Ok(Some(step)) => {
                self.propose_command(GameplayCommand::MoveTo(step.next), false)
                    .await
            }
            Ok(None) => true,
            Err(error) => {
                self.waiting(format!("group follow navigation failed: {error:?}"));
                true
            }
        }
    }

    async fn tick_survival(&mut self, target: EntityId) -> bool {
        self.dispatch_combat_target(target, true).await
    }

    fn player_life_status(&self) -> PlayerLifeStatus {
        let Some(player) = self
            .state
            .authoritative
            .session
            .character_guid
            .map(EntityId)
        else {
            return PlayerLifeStatus::Unknown;
        };
        if self
            .state
            .authoritative
            .auras
            .has_any(player, &[wow_state::life::GHOST_AURA_SPELL_ID])
        {
            return PlayerLifeStatus::Ghost;
        }
        match self
            .state
            .authoritative
            .entities
            .0
            .get(&player)
            .and_then(|entity| entity.health)
        {
            Some((0, _)) => PlayerLifeStatus::Dead,
            Some(_) => PlayerLifeStatus::Alive,
            None => PlayerLifeStatus::Unknown,
        }
    }

    fn player_is_dead(&self) -> bool {
        self.player_life_status().requires_recovery()
    }

    async fn tick_death_recovery(&mut self) -> bool {
        let generation = self.state.authoritative.life.recovery_generation;
        if generation != self.corpse_recovery_generation {
            self.corpse_recovery_generation = generation;
            self.safety.reset_route();
            self.corpse_reclaim_attempts = 0;
        }
        let now = Instant::now();
        if self
            .last_recovery_action
            .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return true;
        }
        self.last_recovery_action = Some(now);
        if self
            .pending_movement
            .as_ref()
            .is_some_and(|m| m.purpose == MovementPurpose::CorpseRun)
        {
            if self.player_life_status() == PlayerLifeStatus::Ghost
                && self.safety.corpse_target == self.state.authoritative.life.corpse
            {
                return true;
            }
        }
        if self
            .stop_active_movement_for_handoff("death recovery took control")
            .await
        {
            return true;
        }
        let Some(player_guid) = self
            .state
            .authoritative
            .session
            .character_guid
            .map(EntityId)
        else {
            self.waiting("death recovery waiting for player GUID".into());
            return true;
        };
        let Some(player_pos) = self
            .state
            .authoritative
            .control
            .active_position(self.state.authoritative.position.player)
        else {
            self.waiting("death recovery waiting for authoritative position".into());
            return true;
        };
        if self.player_life_status() != PlayerLifeStatus::Ghost {
            if self.safety.self_resurrection_waiting(now) {
                self.waiting("waiting for authoritative self-resurrection outcome".into());
                return true;
            }
            if self.safety.self_resurrection_untried()
                && let Some(observed_spell) = wow_state::life::observed_self_resurrection(
                    &self.state.authoritative,
                    player_guid,
                )
                && self.safe_reclaim_position(player_guid, player_pos, player_pos)
            {
                let running = self
                    .propose_recovery(GameplayCommand::SelfResurrect {
                        player: player_guid,
                        observed_spell,
                    })
                    .await;
                if self.last_dispatch == DispatchOutcome::Sent {
                    self.safety.note_self_resurrection(now);
                    self.diagnostic(
                        DiagnosticStream::Transition,
                        "death_self_resurrection_requested",
                        self.death_status(),
                    );
                    return running;
                }
                if !running {
                    return false;
                }
            }
            if self.safety.release_due(now) {
                self.diagnostic(
                    DiagnosticStream::Transition,
                    "death_release",
                    self.death_status(),
                );
                return self.propose_recovery(GameplayCommand::ReleaseSpirit).await;
            }
            self.waiting("waiting for server ghost confirmation".into());
            return true;
        }
        let Some(corpse) = self.state.authoritative.life.corpse else {
            if self.safety.query_due(now) {
                return self.propose_recovery(GameplayCommand::QueryCorpse).await;
            }
            return true;
        };
        if !corpse_route_map_matches(player_pos, corpse) {
            self.waiting("waiting for a confirmed corpse map transition".into());
            return true;
        }
        if !self.safety.settled(now) || self.safety.reclaim_waiting(now) {
            return true;
        }
        if !self.safe_reclaim_position(player_guid, player_pos, corpse) {
            self.route_to_corpse(player_guid, player_pos, corpse);
            return true;
        }
        if Millis::wall_clock_now().0 < self.state.authoritative.life.reclaim_ready_at_ms {
            self.waiting("death recovery waiting for corpse reclaim timer".into());
            return true;
        }
        if !corpse_reclaim_attempt_allowed(self.corpse_reclaim_attempts) {
            if self.safety.retry_closer(now) {
                self.corpse_reclaim_attempts = 0;
                self.diagnostic(
                    DiagnosticStream::Transition,
                    "death_retry_closer",
                    self.death_status(),
                );
                return true;
            }
            self.waiting("death recovery stopped after bounded corpse reclaim attempts; waiting for new corpse state or resurrection".into());
            return true;
        }
        self.diagnostic(
            DiagnosticStream::Transition,
            "death_reclaim",
            self.death_status(),
        );
        tracing::info!(lane=?self.state.lane,?player_guid,"death recovery reclaiming corpse");
        let running = self
            .propose_recovery(GameplayCommand::ReclaimCorpse {
                player: player_guid,
            })
            .await;
        if self.last_dispatch == DispatchOutcome::Sent {
            self.corpse_reclaim_attempts = self.corpse_reclaim_attempts.saturating_add(1);
        }
        running
    }

    async fn stop_active_movement_for_handoff(&mut self, reason: &'static str) -> bool {
        if self.pending_movement.is_none() {
            return false;
        }
        tracing::info!(lane=?self.state.lane, reason, "stopped active movement for control handoff");
        self.cancel_route_job();
        self.pending_movement = None;
        self.finish_pending_facing("cancelled", "movement_handoff");
        self.current_work = None;
        self.propose_recovery(GameplayCommand::StopMovement).await;
        true
    }

    async fn propose_recovery(&mut self, command: GameplayCommand) -> bool {
        let action = ProposedAction {
            id: ActionId(self.next_action),
            task: TaskId(self.next_task),
            origin: PlanOrigin::Recovery,
            stamp: self.state.stamp(),
            command,
        };
        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        self.submit(action).await
    }

    fn maintenance_eligible(&self) -> bool {
        if self.pending_quest_action.is_some()
            || self.pending_accept.is_some()
            || self.pending_turn_in.is_some()
        {
            return false;
        }
        if self.state.authoritative.control.mover.is_some()
            || self.state.authoritative.position.moving
        {
            return false;
        }
        if self
            .last_quest_step
            .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
        {
            return false;
        }
        self.last_maintenance_tick
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(2))
    }

    fn tick_active_player_recovery(&mut self, snapshot: &Snapshot, now: Instant) -> bool {
        let Some(mut active) = self.active_player_recovery.take() else {
            return false;
        };
        let player_state = snapshot.state.entities.0.get(&active.selection.player);
        let current_resource = player_state.and_then(|player| match active.selection.kind {
            wow_policy::maintenance::PlayerRecoveryKind::Food => {
                player.health.map(|(current, _)| current)
            }
            wow_policy::maintenance::PlayerRecoveryKind::Drink => {
                player.power.map(|(current, _)| current)
            }
        });
        // An observed creature can target the player before the player's own
        // combat flag updates. Never let the recovery hold mask that evidence.
        let direct_pressure = snapshot.state.entities.0.values().any(|attacker| {
            attacker.target == Some(active.selection.player)
                && wow_policy::combat::engagement::is_attacking_player_or_group(
                    snapshot,
                    attacker.id,
                )
        });
        let unsafe_state = direct_pressure
            || !snapshot.state.session.in_world
            || snapshot.state.control.mover.is_some()
            || snapshot.state.position.moving
            || snapshot.state.transport.attached == Some(true)
            || self.pending_movement.is_some()
            || player_state
                .is_none_or(|player| player.is_dead() || player.in_combat() != Some(false));
        if unsafe_state {
            self.maintenance_retry_after.insert(
                (active.selection.spell, active.selection.player),
                now + PLAYER_RECOVERY_RETRY,
            );
            self.last_maintenance_status = Some("player_recovery_preempted".into());
            tracing::info!(lane=?self.state.lane, kind=?active.selection.kind, direct_pressure, reason="combat, control, or movement", "player food or drink recovery released its lane lease");
            return false;
        }

        let Some(current_resource) = current_resource else {
            self.maintenance_retry_after.insert(
                (active.selection.spell, active.selection.player),
                now + PLAYER_RECOVERY_RETRY,
            );
            return false;
        };
        let maximum = player_state
            .and_then(|player| match active.selection.kind {
                wow_policy::maintenance::PlayerRecoveryKind::Food => player.health,
                wow_policy::maintenance::PlayerRecoveryKind::Drink => player.power,
            })
            .map(|(_, maximum)| maximum)
            .unwrap_or_default();
        let aura_present = snapshot
            .state
            .auras
            .by_entity
            .get(&active.selection.player)
            .is_some_and(|auras| {
                auras
                    .values()
                    .any(|aura| aura.spell == active.selection.spell)
            });
        active.aura_seen |= aura_present;
        if wow_policy::maintenance::player_recovery_target_reached(
            active.selection.kind,
            current_resource,
            maximum,
        ) {
            self.maintenance_retry_after
                .remove(&(active.selection.spell, active.selection.player));
            self.last_maintenance_status = Some("player_recovery_complete".into());
            tracing::info!(lane=?self.state.lane, kind=?active.selection.kind, "authoritative health or mana reached the player recovery target");
            return false;
        }

        if current_resource > active.last_resource {
            active.last_resource = current_resource;
            active.last_progress_at = now;
        }
        let aura_stopped = active.aura_seen && !aura_present;
        let stalled = now.saturating_duration_since(active.started_at)
            >= PLAYER_RECOVERY_START_GRACE
            && now.saturating_duration_since(active.last_progress_at) >= PLAYER_RECOVERY_STALL;
        if aura_stopped || now >= active.deadline || stalled {
            self.maintenance_retry_after.insert(
                (active.selection.spell, active.selection.player),
                now + PLAYER_RECOVERY_RETRY,
            );
            self.last_maintenance_status = Some("player_recovery_retry_wait".into());
            tracing::info!(lane=?self.state.lane, kind=?active.selection.kind, aura_stopped, stalled, timed_out=now >= active.deadline, "player food or drink recovery stopped before its target; retry delayed");
            return false;
        }

        self.active_player_recovery = Some(active);
        true
    }

    fn class_trainer_travel_allowed(&self, snapshot: &Snapshot) -> bool {
        snapshot.state.inventory.money > CLASS_TRAINER_MONEY_RESERVE_COPPER
            && self.class_trainer_detour_allowed(snapshot)
    }

    fn class_trainer_detour_allowed(&self, snapshot: &Snapshot) -> bool {
        if !self.class_training_due
            || self.state.authoritative.group.lifecycle != wow_state::group::GroupLifecycle::Solo
            || matches!(
                self.state.mission.intent,
                MissionIntent::Party { .. } | MissionIntent::Raid { .. }
            )
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::MAINTENANCE | PermissionSet::MOVE)
            || wow_policy::combat::engagement::survival_attacker(snapshot).is_some()
        {
            return false;
        }
        let Some(position) = snapshot
            .state
            .control
            .active_position(snapshot.state.position.player)
        else {
            return false;
        };
        let player_in_combat = snapshot
            .state
            .session
            .character_guid
            .map(EntityId)
            .and_then(|player| snapshot.state.entities.0.get(&player))
            .and_then(wow_state::entities::EntityState::in_combat)
            .unwrap_or(false);
        !player_in_combat && !wow_policy::maintenance::nearby_quest_offer(snapshot, position)
    }

    fn profession_trainer_travel_allowed(&self, snapshot: &Snapshot) -> bool {
        self.profession_training_service_allowed(snapshot)
            && wow_policy::gathering::professions::bootstrap_due(
                snapshot,
                &self.runtime_tuning.maintenance.professions,
            )
    }

    fn profession_training_service_allowed(&self, snapshot: &Snapshot) -> bool {
        if !self.runtime_tuning.maintenance.auto_professions_enabled
            || matches!(
                self.state.mission.intent,
                MissionIntent::Party { .. } | MissionIntent::Raid { .. }
            )
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::MAINTENANCE | PermissionSet::MOVE)
            || snapshot.state.inventory.money <= CLASS_TRAINER_MONEY_RESERVE_COPPER
            || !wow_policy::gathering::professions::training_state_safe(snapshot)
        {
            return false;
        }
        true
    }

    async fn tick_profession_training(
        &mut self,
        snapshot: &Snapshot,
        now: Instant,
    ) -> Option<bool> {
        if !self.profession_training_service_allowed(snapshot) {
            return None;
        }
        match wow_policy::gathering::professions::nearby_training_decision(
            snapshot,
            &self.maintenance_retry_after,
            now,
            &self.runtime_tuning.maintenance.professions,
        )? {
            wow_policy::maintenance::MaintenanceDecision::TrainerList { trainer } => {
                self.last_maintenance_status =
                    Some(format!("profession_trainer_list:{}", trainer.0));
                self.maintenance_retry_after
                    .insert((0, trainer), now + Duration::from_secs(10));
                Some(
                    self.propose_command(GameplayCommand::TrainerList { trainer }, false)
                        .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::TrainerBuy { trainer, spell } => {
                self.last_maintenance_status =
                    Some(format!("profession_trainer_buy:{spell}:{}", trainer.0));
                self.maintenance_retry_after
                    .insert((spell, trainer), now + Duration::from_secs(10));
                self.maintenance_retry_after
                    .insert((u32::MAX, trainer), now + Duration::from_secs(10));
                Some(
                    self.propose_command(GameplayCommand::TrainerBuy { trainer, spell }, false)
                        .await,
                )
            }
            _ => None,
        }
    }

    fn tick_profession_trainer_travel(&mut self, snapshot: &Snapshot) -> Option<bool> {
        if !self.profession_trainer_travel_allowed(snapshot)
            || has_nearby_profession_trainer(snapshot, &self.runtime_tuning.maintenance.professions)
            || snapshot.state.control.mover.is_some()
            || snapshot.state.position.moving
            || self
                .profession_trainer_travel_retry_after
                .is_some_and(|deadline| deadline > Instant::now())
        {
            return None;
        }
        let position = snapshot
            .state
            .control
            .active_position(snapshot.state.position.player)?;
        let (_, destination) = wow_policy::gathering::professions::trainer_destination(
            snapshot,
            wow_infra::world_knowledge::embedded_azerothcore_catalog(),
            &self.runtime_tuning.maintenance.professions,
        )?;
        if destination.map != position.map
            || destination.point.distance(position.point) > PROFESSION_TRAINER_DETOUR_RADIUS_YARDS
            || destination.point.distance(position.point) <= 5.0
        {
            return None;
        }
        self.profession_trainer_travel_retry_after =
            Some(Instant::now() + PROFESSION_TRAINER_TRAVEL_RETRY);
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        self.queue_world_movement(
            destination,
            5.0,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::ProfessionTrainer,
        );
        Some(true)
    }

    fn tick_class_trainer_travel(&mut self, snapshot: &Snapshot) -> Option<bool> {
        if !self.class_trainer_travel_allowed(snapshot)
            || nearby_class_trainer(snapshot).is_some()
            || self
                .class_trainer_travel_retry_after
                .is_some_and(|deadline| deadline > Instant::now())
        {
            return None;
        }
        let now = Instant::now();
        let position = snapshot
            .state
            .control
            .active_position(snapshot.state.position.player)?;
        let destination =
            remembered_class_trainer_destination(snapshot, &self.remembered_class_trainers, now)
                .or_else(|| {
                    let routes = self.transport_routes.as_ref()?;
                    let player = snapshot.state.session.character_guid.map(EntityId)?;
                    let entity = snapshot.state.entities.0.get(&player)?;
                    if entity.in_combat() != Some(false)
                        || entity.is_dead()
                        || snapshot.state.control.mover.is_some()
                    {
                        return None;
                    }
                    self.remembered_class_trainers
                        .values()
                        .filter(|(trainer, observed_at)| {
                            trainer.map != position.map
                                && now.saturating_duration_since(*observed_at)
                                    <= CLASS_TRAINER_MEMORY_MAX_AGE
                        })
                        .filter_map(|(trainer, _)| {
                            let (legs, walk) = routes.short_detour_cost(
                                position,
                                *trainer,
                                CLASS_TRAINER_DETOUR_RADIUS_YARDS,
                            )?;
                            Some((legs, walk, *trainer))
                        })
                        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)))
                        .map(|(_, _, trainer)| trainer)
                })?;
        if destination.map == position.map && destination.point.distance(position.point) <= 5.0 {
            self.class_trainer_travel_retry_after = Some(now + CLASS_TRAINER_TRAVEL_RETRY);
            return None;
        }
        self.class_trainer_travel_retry_after = Some(now + CLASS_TRAINER_TRAVEL_RETRY);
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        self.queue_world_movement(
            destination,
            5.0,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::ClassTrainer,
        );
        tracing::info!(
            lane=?self.state.lane,
            map=destination.map,
            cross_map=destination.map != position.map,
            same_map_distance_yards=(destination.map == position.map).then(|| position.point.distance(destination.point)),
            "class training selected a recent observed trainer for a bounded detour"
        );
        Some(true)
    }

    async fn tick_mailbox(&mut self, snapshot: &Snapshot) -> Option<bool> {
        let now = Instant::now();
        let generation = snapshot.state.inventory.mailbox.generation;
        if let Some((pending_generation, deadline)) = self.mail_action_pending {
            if !waiting_for_mail_observation(pending_generation, generation, deadline, now) {
                if generation == pending_generation {
                    self.mail_action_pending = None;
                    self.mail_retry_after = Some(now + MAILBOX_RETRY_DELAY);
                    return None;
                }
                self.mail_action_pending = None;
                self.mail_retry_after = None;
            } else {
                self.waiting(
                    "waiting for authoritative mailbox update after mail collection".into(),
                );
                return Some(true);
            }
        }
        if self.mail_retry_after.is_some_and(|deadline| deadline > now) {
            return None;
        }
        let mailbox = crate::trusted::unique_nearby_mailbox(snapshot)?;
        if let Some((requested_mailbox, request_generation, deadline)) = self.mailbox_list_pending {
            if !waiting_for_mail_observation(request_generation, generation, deadline, now) {
                if generation == request_generation {
                    self.mailbox_list_pending = None;
                    self.mail_retry_after = Some(now + MAILBOX_RETRY_DELAY);
                    return None;
                }
                self.mailbox_source = Some(requested_mailbox);
                self.mailbox_list_pending = None;
            } else {
                self.waiting("waiting for authoritative mailbox contents".into());
                return Some(true);
            }
        }
        if !snapshot.state.inventory.mailbox.authoritative || self.mailbox_source != Some(mailbox) {
            self.mailbox_list_pending = Some((mailbox, generation, now + MAILBOX_ACTION_TIMEOUT));
            return Some(
                self.propose_command(GameplayCommand::MailboxList { mailbox }, false)
                    .await,
            );
        }
        for mail in snapshot.state.inventory.mailbox.mails.values() {
            if mail.cod_copper != Some(0) {
                continue;
            }
            let target = if mail.money > 0 {
                Some(MailTakeTarget::Money)
            } else {
                mail.attachments
                    .keys()
                    .next()
                    .copied()
                    .map(|low_guid| MailTakeTarget::Attachment { low_guid })
            };
            let Some(target) = target else { continue };
            if matches!(target, MailTakeTarget::Attachment { .. })
                && snapshot.state.inventory.free_slots == 0
            {
                continue;
            }
            self.mail_action_pending = Some((generation, now + MAILBOX_ACTION_TIMEOUT));
            return Some(
                self.propose_command(
                    GameplayCommand::MailTake {
                        mailbox,
                        mailbox_generation: generation,
                        mail_id: mail.mail_id,
                        target,
                    },
                    false,
                )
                .await,
            );
        }
        None
    }

    async fn tick_bank_deposit(&mut self, snapshot: &Snapshot, now: Instant) -> Option<bool> {
        if let Some((banker, item_guid, baseline_count, deadline)) = self.bank_deposit_pending {
            let current_count = snapshot
                .state
                .inventory
                .instances
                .get(&item_guid)
                .map_or(0, |instance| instance.count);
            if current_count < baseline_count {
                self.bank_deposit_pending = None;
                self.bank_retry_after = None;
                self.last_maintenance_status =
                    Some(format!("bank_deposit_confirmed:{}", item_guid.0));
            } else if now < deadline {
                self.waiting("waiting for authoritative backpack state after bank deposit".into());
                return Some(true);
            } else {
                self.bank_deposit_pending = None;
                self.bank_retry_after = Some(now + BANK_RETRY_DELAY);
                self.waiting("bank deposit has no inventory confirmation; retry is delayed".into());
                return Some(true);
            }
            let _ = banker;
        }
        if let Some((banker, deadline)) = self.bank_open_pending {
            if snapshot.state.inventory.bank.authoritative
                && snapshot.state.inventory.bank.banker == Some(banker)
            {
                self.bank_open_pending = None;
            } else if now < deadline {
                self.waiting("waiting for authoritative bank-open observation".into());
                return Some(true);
            } else {
                self.bank_open_pending = None;
                self.bank_retry_after = Some(now + BANK_RETRY_DELAY);
                self.waiting("bank did not open; retry is delayed".into());
                return Some(true);
            }
        }
        if !self.runtime_tuning.maintenance.auto_bank_deposit_enabled
            || !wow_policy::economy::bank::bag_pressure_requires_bank(snapshot)
            || self.bank_retry_after.is_some_and(|deadline| deadline > now)
        {
            return None;
        }
        let banker = wow_policy::economy::bank::trusted_nearby_bankers(snapshot)
            .into_iter()
            .next()?;
        let candidate = wow_policy::economy::bank::profession_material_deposit_candidates(
            snapshot,
            banker,
            &wow_policy::economy::bank::protected_item_id_set(
                &self.runtime_tuning.maintenance.bank_keep_item_ids,
            ),
        )
        .into_iter()
        .next()?;

        if !snapshot.state.inventory.bank.authoritative
            || snapshot.state.inventory.bank.banker != Some(banker)
        {
            self.bank_open_pending = Some((banker, now + BANK_ACTION_TIMEOUT));
            let sent = self
                .propose_command(GameplayCommand::BankActivate { banker }, false)
                .await;
            if !sent {
                self.bank_open_pending = None;
                self.bank_retry_after = Some(now + BANK_RETRY_DELAY);
            }
            return Some(sent);
        }

        let baseline_count = snapshot
            .state
            .inventory
            .instances
            .get(&candidate.item_guid)
            .map_or(0, |instance| instance.count);
        self.bank_deposit_pending = Some((
            banker,
            candidate.item_guid,
            baseline_count,
            now + BANK_ACTION_TIMEOUT,
        ));
        let sent = self
            .propose_command(
                GameplayCommand::BankDeposit {
                    banker,
                    item: candidate.item,
                    item_guid: candidate.item_guid,
                    backpack_slot: candidate.backpack_slot,
                },
                false,
            )
            .await;
        if !sent {
            self.bank_deposit_pending = None;
            self.bank_retry_after = Some(now + BANK_RETRY_DELAY);
        }
        Some(sent)
    }

    fn bank_travel_allowed(&self, snapshot: &Snapshot) -> bool {
        if !self.runtime_tuning.maintenance.auto_bank_deposit_enabled
            || !snapshot.state.session.in_world
            || !snapshot.state.inventory.instances_authoritative
            || snapshot.state.inventory.free_slots
                > wow_policy::economy::bank::BANK_BAG_PRESSURE_FREE_SLOTS
            || self.state.authoritative.group.lifecycle != wow_state::group::GroupLifecycle::Solo
            || matches!(
                self.state.mission.intent,
                MissionIntent::Party { .. } | MissionIntent::Raid { .. }
            )
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::MAINTENANCE | PermissionSet::MOVE)
            || wow_policy::combat::engagement::survival_attacker(snapshot).is_some()
            || self.state.authoritative.control.mover.is_some()
            || self.state.authoritative.transport.attached == Some(true)
        {
            return false;
        }
        let Some(player) = snapshot
            .state
            .session
            .character_guid
            .map(EntityId)
            .and_then(|player| snapshot.state.entities.0.get(&player))
        else {
            return false;
        };
        if !player.health.is_some_and(|(current, _)| current > 0)
            || player.in_combat() == Some(true)
            || snapshot
                .state
                .active_cast_at(player.id, wow_domain::time::Millis::wall_clock_now().0)
                .is_some()
            || snapshot
                .state
                .auras
                .has_any(player.id, &[wow_state::life::GHOST_AURA_SPELL_ID])
        {
            return false;
        }
        let Some(position) = snapshot
            .state
            .control
            .active_position(snapshot.state.position.player)
        else {
            return false;
        };
        let keep_item_ids = wow_policy::economy::bank::protected_item_id_set(
            &self.runtime_tuning.maintenance.bank_keep_item_ids,
        );
        !wow_policy::maintenance::nearby_quest_offer(snapshot, position)
            && !wow_policy::economy::bank::profession_material_deposit_candidates(
                snapshot,
                EntityId(0),
                &keep_item_ids,
            )
            .is_empty()
    }

    fn tick_bank_travel(&mut self, snapshot: &Snapshot) -> Option<bool> {
        let now = Instant::now();
        if !self.bank_travel_allowed(snapshot)
            || !wow_policy::economy::bank::trusted_nearby_bankers(snapshot).is_empty()
            || self
                .bank_travel_retry_after
                .is_some_and(|deadline| deadline > now)
        {
            return None;
        }
        let destination = wow_policy::economy::bank::remembered_banker_destination(
            snapshot,
            &self.remembered_bankers,
            now,
            BANKER_MEMORY_MAX_AGE,
            BANKER_DETOUR_RADIUS_YARDS,
        )?;
        let position = snapshot
            .state
            .control
            .active_position(snapshot.state.position.player)?;
        if destination.point.distance(position.point)
            <= wow_policy::economy::bank::BANK_INTERACTION_RANGE_YARDS
        {
            self.bank_travel_retry_after = Some(now + BANKER_TRAVEL_RETRY);
            return None;
        }
        self.bank_travel_retry_after = Some(now + BANKER_TRAVEL_RETRY);
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        self.queue_world_movement(
            destination,
            wow_policy::economy::bank::BANK_INTERACTION_RANGE_YARDS,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::Banker,
        );
        tracing::info!(
            lane=?self.state.lane,
            map=destination.map,
            distance_yards=position.point.distance(destination.point),
            "bag pressure selected a recent same-map banker location for a short service detour"
        );
        Some(true)
    }

    async fn tick_maintenance(&mut self) -> Option<bool> {
        self.last_maintenance_tick = Some(Instant::now());
        let now = Instant::now();
        if let Some((item, baseline_count, deadline)) = self.recovery_vendor_buy_pending {
            let current_count = self
                .state
                .authoritative
                .inventory
                .items
                .get(&item)
                .copied()
                .unwrap_or_default();
            if recovery_vendor_buy_pending_done(baseline_count, current_count, deadline, now) {
                self.recovery_vendor_buy_pending = None;
            }
        }
        self.maintenance_retry_after
            .retain(|_, deadline| *deadline > now);
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if let Some(selection) = wow_policy::maintenance::select_player_recovery_item(&snapshot)
            && !self
                .maintenance_retry_after
                .get(&(selection.spell, selection.player))
                .is_some_and(|deadline| *deadline > now)
        {
            let resource = snapshot
                .state
                .entities
                .0
                .get(&selection.player)
                .and_then(|player| match selection.kind {
                    wow_policy::maintenance::PlayerRecoveryKind::Food => player.health,
                    wow_policy::maintenance::PlayerRecoveryKind::Drink => player.power,
                });
            if let Some((current, maximum)) = resource {
                let status = format!(
                    "player_recovery:{:?}:{}:{}",
                    selection.kind, selection.item, selection.spell
                );
                self.last_maintenance_status = Some(status);
                let started_at = now;
                let sent = self
                    .propose_command(
                        GameplayCommand::UseItemInstance {
                            item: selection.item,
                            item_guid: selection.item_guid,
                            backpack_slot: selection.backpack_slot,
                            spell: selection.spell,
                            target: Some(selection.player),
                            cast_count: 0,
                        },
                        false,
                    )
                    .await;
                if sent {
                    self.active_player_recovery = Some(ActivePlayerRecovery {
                        selection: selection.clone(),
                        started_at,
                        deadline: started_at + PLAYER_RECOVERY_MAX,
                        last_progress_at: started_at,
                        last_resource: current,
                        aura_seen: false,
                    });
                    self.maintenance_retry_after.insert(
                        (selection.spell, selection.player),
                        started_at + PLAYER_RECOVERY_RETRY,
                    );
                    tracing::info!(lane=?self.state.lane, kind=?selection.kind, item=selection.item, spell=selection.spell, current, maximum, "player recovery selected authoritative food or drink instance");
                }
                return Some(sent);
            }
        }
        if let Some(result) = self.tick_mage_mana_gem(&snapshot, now).await {
            return Some(result);
        }
        if let Some(result) = self.tick_life_tap_recovery(&snapshot, now).await {
            return Some(result);
        }
        if let Some(result) = self.tick_bank_deposit(&snapshot, now).await {
            return Some(result);
        }
        if let Some(result) = self.tick_bank_travel(&snapshot) {
            return Some(result);
        }
        if let Some(result) = self.tick_profession_training(&snapshot, now).await {
            return Some(result);
        }
        let nearby_sell_vendor = nearby_sell_vendor(&snapshot);
        match wow_policy::maintenance::decide_next_with_nearby_services(
            &snapshot,
            &self.maintenance_retry_after,
            now,
            true,
            nearby_sell_vendor,
            nearby_class_trainer(&snapshot),
        ) {
            wow_policy::maintenance::MaintenanceDecision::Cast {
                family,
                spell,
                target,
            } => {
                let status = format!("cast:{family}:{spell}:{}", target.0);
                if self.last_maintenance_status.as_deref() != Some(&status) {
                    tracing::info!(lane=?self.state.lane, %family, spell, ?target, "buff maintenance selected missing authoritative aura family");
                    self.last_maintenance_status = Some(status);
                }
                let retry = if family == "mage_water" || family == "mage_food" {
                    now + Duration::from_secs(10)
                } else if family.starts_with("warlock_create_") {
                    now + Duration::from_secs(15)
                } else {
                    wow_policy::maintenance::retry_deadline(now)
                };
                self.maintenance_retry_after.insert((spell, target), retry);
                Some(
                    self.propose_command(GameplayCommand::MaintainBuff { spell, target }, false)
                        .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::SummonPet { spell, player } => {
                if snapshot.state.capabilities.class_id == Some(9) {
                    return self
                        .dispatch_ready_companion_summon(&snapshot, spell, player, now)
                        .await;
                }
                let status = format!("summon_pet:{spell}:{}", player.0);
                if self.last_maintenance_status.as_deref() != Some(&status) {
                    tracing::info!(lane=?self.state.lane, spell, ?player, "class pet maintenance selected a summon");
                    self.last_maintenance_status = Some(status);
                }
                let retry = if self.state.authoritative.pet.control_known {
                    Duration::from_secs(15)
                } else {
                    Duration::from_secs(60)
                };
                self.maintenance_retry_after
                    .insert((spell, player), now + retry);
                Some(
                    self.propose_command(GameplayCommand::SummonPet { spell, player }, false)
                        .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::PetReaction { pet, reaction } => {
                self.last_maintenance_status = Some(format!("pet_reaction:{}:{reaction}", pet.0));
                self.maintenance_retry_after
                    .insert((0, pet), now + Duration::from_secs(15));
                Some(
                    self.propose_command(GameplayCommand::PetSetReaction { pet, reaction }, false)
                        .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::PetAutocast {
                pet,
                spell,
                enabled,
            } => {
                self.last_maintenance_status =
                    Some(format!("pet_autocast:{}:{spell}:{enabled}", pet.0));
                self.maintenance_retry_after
                    .insert((spell, pet), now + Duration::from_secs(15));
                Some(
                    self.propose_command(
                        GameplayCommand::PetSetAutocast {
                            pet,
                            spell,
                            enabled,
                        },
                        false,
                    )
                    .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::EquipItem {
                item,
                item_guid,
                destination_slot,
                player,
            } => Some(
                self.dispatch_maintenance_equip(
                    &snapshot,
                    item,
                    item_guid,
                    destination_slot,
                    player,
                    now,
                )
                .await,
            ),
            wow_policy::maintenance::MaintenanceDecision::UseItemInstance {
                item,
                item_guid,
                backpack_slot,
                spell,
                target,
            } => {
                let status = format!("use_item:{item}:{spell}:{}", target.0);
                if self.last_maintenance_status.as_deref() != Some(&status) {
                    tracing::info!(lane=?self.state.lane, item, ?item_guid, spell, ?target, "warlock maintenance selected Soulstone application");
                    self.last_maintenance_status = Some(status);
                }
                self.maintenance_retry_after
                    .insert((spell, target), now + Duration::from_secs(30));
                Some(
                    self.propose_command(
                        GameplayCommand::UseItemInstance {
                            item,
                            item_guid,
                            backpack_slot,
                            spell,
                            target: Some(target),
                            cast_count: 0,
                        },
                        false,
                    )
                    .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::CastOnItem { spell, item_guid } => {
                let status = format!("imbue:{spell}:{}", item_guid.0);
                if self.last_maintenance_status.as_deref() != Some(&status) {
                    tracing::info!(lane=?self.state.lane, spell, ?item_guid, "shaman maintenance selected a weapon imbue");
                    self.last_maintenance_status = Some(status);
                }
                self.maintenance_retry_after
                    .insert((spell, item_guid), now + Duration::from_secs(20));
                Some(
                    self.propose_command(GameplayCommand::CastOnItem { spell, item_guid }, false)
                        .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::UseItemOnItem {
                item,
                item_guid,
                backpack_slot,
                spell,
                target_item_guid,
            } => {
                let status = format!("weapon_poison:{item}:{spell}:{}", target_item_guid.0);
                if self.last_maintenance_status.as_deref() != Some(&status) {
                    tracing::info!(lane=?self.state.lane, item, spell, ?item_guid, ?target_item_guid, "rogue maintenance selected a weapon poison");
                    self.last_maintenance_status = Some(status);
                }
                self.maintenance_retry_after
                    .insert((spell, target_item_guid), now + Duration::from_secs(30));
                Some(
                    self.propose_command(
                        GameplayCommand::UseItemOnItem {
                            item,
                            item_guid,
                            backpack_slot,
                            spell,
                            target_item_guid,
                        },
                        false,
                    )
                    .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::VendorList { vendor } => {
                self.last_maintenance_status = Some(format!("poison_vendor_list:{}", vendor.0));
                self.maintenance_retry_after
                    .insert((0, vendor), now + Duration::from_secs(10));
                Some(
                    self.propose_command(GameplayCommand::VendorList { vendor }, false)
                        .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::VendorBuy {
                vendor,
                item,
                slot,
                lots,
            } => {
                self.last_maintenance_status =
                    Some(format!("poison_vendor_buy:{item}:{slot}:{}", vendor.0));
                self.maintenance_retry_after
                    .insert((u32::MAX, vendor), now + Duration::from_secs(10));
                Some(
                    self.propose_command(
                        GameplayCommand::VendorBuy {
                            vendor,
                            item,
                            slot,
                            count: lots,
                        },
                        false,
                    )
                    .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::GearVendorList { vendor } => {
                self.last_maintenance_status = Some(format!("gear_vendor_list:{}", vendor.0));
                self.maintenance_retry_after
                    .insert((0, vendor), now + Duration::from_secs(10));
                Some(
                    self.propose_command(GameplayCommand::VendorList { vendor }, false)
                        .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::GearVendorBuy { vendor, item, slot } => {
                self.diagnostic(
                    DiagnosticStream::Transition,
                    "equipment_purchase_selected",
                    serde_json::json!({"item":item,"vendor":vendor.0}),
                );
                self.last_maintenance_status =
                    Some(format!("gear_vendor_buy:{item}:{slot}:{}", vendor.0));
                self.maintenance_retry_after
                    .insert((u32::MAX, vendor), now + Duration::from_secs(10));
                Some(
                    self.propose_command(
                        GameplayCommand::VendorBuy {
                            vendor,
                            item,
                            slot,
                            count: wow_domain::MAX_MAINTENANCE_VENDOR_BUY_LOTS,
                        },
                        false,
                    )
                    .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::RecoveryVendorBuy {
                vendor,
                item,
                slot,
                lots,
            } => {
                if self.recovery_vendor_buy_pending.is_some() {
                    return None;
                }
                self.last_maintenance_status =
                    Some(format!("recovery_vendor_buy:{item}:{slot}:{}", vendor.0));
                self.recovery_vendor_buy_pending = Some((
                    item,
                    self.state
                        .authoritative
                        .inventory
                        .items
                        .get(&item)
                        .copied()
                        .unwrap_or_default(),
                    now + RECOVERY_VENDOR_BUY_PENDING_TIMEOUT,
                ));
                self.maintenance_retry_after.insert(
                    (u32::MAX, vendor),
                    now + RECOVERY_VENDOR_BUY_PENDING_TIMEOUT,
                );
                Some(
                    self.propose_command(
                        GameplayCommand::VendorBuy {
                            vendor,
                            item,
                            slot,
                            count: lots,
                        },
                        false,
                    )
                    .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::SetAmmo { item } => {
                self.last_maintenance_status = Some(format!("set_ranged_ammo:{item}"));
                self.maintenance_retry_after.insert(
                    (
                        item,
                        snapshot
                            .state
                            .session
                            .character_guid
                            .map(EntityId)
                            .unwrap_or_default(),
                    ),
                    now + Duration::from_secs(3_600),
                );
                Some(
                    self.propose_command(GameplayCommand::SetAmmo { item }, false)
                        .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::TrainerList { trainer } => {
                self.last_maintenance_status = Some(format!("class_trainer_list:{}", trainer.0));
                self.maintenance_retry_after
                    .insert((0, trainer), now + Duration::from_secs(10));
                Some(
                    self.propose_command(GameplayCommand::TrainerList { trainer }, false)
                        .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::TrainerBuy { trainer, spell } => {
                self.last_maintenance_status =
                    Some(format!("class_trainer_buy:{spell}:{}", trainer.0));
                self.maintenance_retry_after
                    .insert((spell, trainer), now + Duration::from_secs(10));
                self.maintenance_retry_after
                    .insert((u32::MAX, trainer), now + Duration::from_secs(10));
                Some(
                    self.propose_command(GameplayCommand::TrainerBuy { trainer, spell }, false)
                        .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::QueryItem { item } => {
                self.maintenance_retry_after
                    .insert((item, EntityId(0)), now + Duration::from_secs(10));
                Some(
                    self.propose_command(GameplayCommand::QueryItem { item }, false)
                        .await,
                )
            }
            wow_policy::maintenance::MaintenanceDecision::Deferred { family, reason } => {
                let status = format!("deferred:{family}:{reason}");
                if self.last_maintenance_status.as_deref() != Some(&status) {
                    tracing::info!(lane=?self.state.lane, %family, %reason, "buff maintenance deferred");
                    self.last_maintenance_status = Some(status);
                }
                None
            }
            wow_policy::maintenance::MaintenanceDecision::Satisfied => {
                if self.last_maintenance_status.as_deref() != Some("satisfied") {
                    tracing::info!(lane=?self.state.lane, "buff maintenance satisfied for all authoritative families");
                    self.last_maintenance_status = Some("satisfied".into());
                }
                None
            }
        }
    }

    async fn tick_equipment_repair(&mut self, snapshot: &Snapshot) -> Option<bool> {
        let condition = snapshot.state.inventory.equipment_condition;
        if let Some((baseline, started)) = self.repair_pending {
            let improved = condition.observed
                && (condition.broken_items < baseline.broken_items
                    || condition
                        .lowest_durability_percent
                        .zip(baseline.lowest_durability_percent)
                        .is_some_and(|(current, previous)| current > previous));
            if improved {
                self.repair_pending = None;
                self.repair_retry_after = None;
                self.last_maintenance_status = Some("equipment_repaired".into());
                return None;
            } else if !wow_policy::maintenance::equipment_needs_repair(condition) {
                self.repair_pending = None;
                self.repair_retry_after = None;
                return None;
            } else if started.elapsed() < Duration::from_secs(15) {
                self.waiting("waiting for authoritative equipment repair state".into());
                return Some(true);
            } else {
                self.repair_pending = None;
                self.repair_retry_after = Some(Instant::now() + Duration::from_secs(60));
                self.waiting(
                    "repair request has no authoritative durability update; retry is delayed"
                        .into(),
                );
                return Some(true);
            }
        }
        if !repair_detour_should_continue(condition, self.state.authoritative.group.lifecycle)
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::MAINTENANCE)
        {
            return None;
        }
        if self
            .repair_retry_after
            .is_some_and(|deadline| deadline > Instant::now())
        {
            return None;
        }
        self.repair_retry_after = None;
        let Some(position) = snapshot
            .state
            .control
            .active_position(snapshot.state.position.player)
        else {
            self.waiting(
                "equipment needs repair; waiting for authoritative player position".into(),
            );
            return Some(true);
        };
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let Some((vendor_entry, destination)) = catalog.nearest_vendor(
            wow_infra::world_knowledge::VendorKind::Repair,
            position.map,
            position.point,
        ) else {
            self.waiting(format!(
                "equipment needs repair; no known repair vendor is available on map {}",
                position.map
            ));
            return Some(true);
        };
        let vendor =
            nearest_interactable_unit(&snapshot.state.entities.0, position, None, |entity| {
                entity.entry == vendor_entry
            });
        if let Some((vendor, vendor_position)) = vendor {
            if vendor_position.point.distance(position.point) > 5.0
                && !self.state.mission.permissions.contains(PermissionSet::MOVE)
            {
                self.waiting(
                    "equipment needs repair; mission does not allow travel to the repair vendor"
                        .into(),
                );
                return Some(true);
            }
            let command = GameplayCommand::RepairEquipment { vendor };
            let status = format!(
                "repair:{}:{}",
                vendor.0,
                condition.lowest_durability_percent.unwrap_or(0)
            );
            if self.last_maintenance_status.as_deref() != Some(&status) {
                tracing::info!(lane=?self.state.lane, ?vendor, lowest_durability_percent=?condition.lowest_durability_percent, broken_items=condition.broken_items, "equipment repair selected a currently observed repair vendor");
                self.last_maintenance_status = Some(status);
            }
            return Some(self.propose_command(command, false).await);
        }
        if position.point.distance(destination) <= 5.0 {
            self.waiting(format!(
                "equipment needs repair; waiting for repair vendor entry {vendor_entry} to become visible"
            ));
            return Some(true);
        }
        if !self.state.mission.permissions.contains(PermissionSet::MOVE) {
            self.waiting(
                "equipment needs repair; mission does not allow travel to a repair vendor".into(),
            );
            return Some(true);
        }
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination: WorldPosition {
                map: position.map,
                point: destination,
                orientation: 0.0,
            },
        });
        self.queue_world_movement(
            WorldPosition {
                map: position.map,
                point: destination,
                orientation: 0.0,
            },
            5.0,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::RepairVendor,
        );
        tracing::info!(lane=?self.state.lane, entry=vendor_entry, x=destination.x, y=destination.y, z=destination.z, "equipment repair selected a trusted local repair vendor hint");
        Some(true)
    }

    fn queue_movement(
        &mut self,
        destination: Vec3,
        acceptable_range: f32,
        resume: Option<GameplayCommand>,
        resume_origin: PlanOrigin,
        work: QuestWorkRuntime,
        purpose: MovementPurpose,
    ) {
        let map = self
            .state
            .authoritative
            .control
            .active_position(self.state.authoritative.position.player)
            .map(|position| position.map);
        let map_known = map.is_some();
        self.queue_world_movement(
            WorldPosition {
                map: map.unwrap_or_default(),
                point: destination,
                orientation: 0.0,
            },
            acceptable_range,
            resume,
            resume_origin,
            work,
            purpose,
        );
        if !map_known && let Some(movement) = self.pending_movement.as_mut() {
            movement.destination_map_known = false;
        }
    }

    fn queue_world_movement(
        &mut self,
        destination: WorldPosition,
        acceptable_range: f32,
        resume: Option<GameplayCommand>,
        resume_origin: PlanOrigin,
        work: QuestWorkRuntime,
        purpose: MovementPurpose,
    ) {
        let now = Instant::now();
        if let Some(job) = &self.route_job {
            job.cancellation.cancel();
        }
        let movement_id = MovementId(self.next_movement);
        self.next_movement = self.next_movement.wrapping_add(1).max(1);
        let initial_position = self
            .state
            .authoritative
            .control
            .active_position(self.state.authoritative.position.player);
        let initial_source = if self.state.authoritative.control.mover.is_some() {
            Some("controlled_mover")
        } else {
            initial_position.map(|_| "player")
        };
        self.pending_movement = Some(PendingMovement {
            runtime: crate::movement::MovementRuntime {
                id: movement_id,
                owner: TaskId(work.id.0),
                epoch: self.state.movement_epoch,
                destination: WorldPosition {
                    map: destination.map,
                    point: destination.point,
                    orientation: destination.orientation,
                },
                route: None,
                waypoint: 0,
            },
            destination,
            alternate_destinations: Vec::new(),
            turn_in_danger: None,
            turn_in_safe_anchor: None,
            turn_in_alternate_planned: false,
            search_detour: SearchDetour::Direct,
            destination_map_known: true,
            acceptable_range,
            resume,
            resume_pending: None,
            resume_origin,
            work,
            route_turn: Default::default(),
            last_step: None,
            awaiting_progress: false,
            replanned_without_step: false,
            quest_starter_hint: None,
            operation_budget: MOVEMENT_OPERATION_TIMEOUT,
            purpose,
            started_at: now,
            last_progress_at: now,
            last_progress_position: initial_position.map(|position| position.point),
            last_progress_log: None,
            progress_source: initial_source,
            progress_revision: initial_position.map(|_| self.state.authoritative.revision),
            lifecycle: MovementLifecycleEvidence::default(),
            progress_flags: self.active_movement_flags(),
            airborne_hold: None,
            last_player_client_time: initial_position
                .map(|_| self.state.authoritative.position.client_time),
            last_position_update_at: now,
            route_failures: 0,
            transport: None,
        });
        if self.diagnostics.is_some()
            && let Some(movement) = self.pending_movement.as_ref()
        {
            self.movement_lifecycle(movement.lifecycle_fields("planned"));
        }
    }

    fn movement_lifecycle(&self, fields: serde_json::Value) {
        self.diagnostic(DiagnosticStream::Navigation, "movement_lifecycle", fields);
    }

    fn cancel_route_job(&self) {
        if let Some(job) = &self.route_job {
            job.cancellation.cancel();
        }
    }

    async fn queue_search_movement(&mut self, destination: Vec3, work: QuestWorkRuntime) {
        // A repeated policy decision must not cancel the planner, restart the
        // initial turn, or extend the original route's time budget.
        if let Some(active) = &self.pending_movement
            && active.purpose == MovementPurpose::SearchArea
            && active.work.id == work.id
            && active.work.key == work.key
            && active.runtime.epoch == self.state.movement_epoch
            && active.resume_origin == PlanOrigin::SystemPolicy
            && active.resume.is_none()
            && active.resume_pending.is_none()
            && active.acceptable_range == QUEST_SEARCH_ARRIVAL_RANGE
            && active.destination_map_known
            && self
                .active_mover_position()
                .is_some_and(|p| p.map == active.destination.map)
            && active.destination.point == destination
        {
            return;
        }

        if let Some(pending) = self.pending_travel_preparation {
            if pending.destination != self.local_world_position(destination)
                || pending.work_id != work.id
            {
                self.pending_travel_preparation = None;
            } else if self.travel_ability_active(pending.kind, pending.spell) {
                tracing::info!(lane=?self.state.lane, spell=pending.spell, ?pending.kind, "authoritative travel ability activation observed");
                self.pending_travel_preparation = None;
            } else if Instant::now() < pending.deadline {
                self.waiting(format!(
                    "travel spell {} is waiting for authoritative activation",
                    pending.spell
                ));
                return;
            } else {
                tracing::warn!(lane=?self.state.lane, spell=pending.spell, ?pending.kind, "travel ability activation was not observed before timeout");
                self.pending_travel_preparation = None;
                self.travel_preparation_skipped =
                    Some((work.id, self.local_world_position(destination)));
            }
        }

        if self.pending_travel_preparation.is_none()
            && self.travel_preparation_skipped
                != Some((work.id, self.local_world_position(destination)))
            && let Some(action) = self.travel_action_for(destination)
            && self
                .propose_command(
                    GameplayCommand::Cast {
                        spell: action.spell(),
                        target: None,
                    },
                    true,
                )
                .await
        {
            self.pending_travel_preparation = Some(PendingTravelPreparation {
                kind: action.kind(),
                spell: action.spell(),
                destination: self.local_world_position(destination),
                work_id: work.id,
                deadline: Instant::now() + Duration::from_secs(5),
            });
            self.waiting(format!(
                "travel spell {} is waiting for authoritative activation",
                action.spell()
            ));
            return;
        }

        self.queue_world_movement(
            self.local_world_position(destination),
            QUEST_SEARCH_ARRIVAL_RANGE,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
    }

    fn local_world_position(&self, point: Vec3) -> WorldPosition {
        WorldPosition {
            map: self
                .active_mover_position()
                .map_or(0, |position| position.map),
            point,
            orientation: 0.0,
        }
    }

    fn active_mover_position(&self) -> Option<WorldPosition> {
        self.state
            .authoritative
            .control
            .active_position(self.state.authoritative.position.player)
    }

    fn travel_action_for(&self, destination: Vec3) -> Option<wow_policy::travel::TravelAction> {
        use wow_policy::travel::{
            TravelAbilityKind, TravelContext, ready_travel_ability, select_travel_action,
            surface_safety,
        };
        const TRAVEL_FORMS: [u32; 2] = [783, 2645]; // Travel Form, Ghost Wolf
        let player_id = self
            .state
            .authoritative
            .session
            .character_guid
            .map(EntityId)?;
        let player = self.state.authoritative.entities.0.get(&player_id)?;
        let position = player.position?;
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let alive = player.health.map(|(health, _)| health > 0);
        let in_combat = player.in_combat();
        let mounted = player.mounted();
        let nav_surface = self
            .movement_controller
            .as_ref()
            .and_then(|controller| controller.surface_kind_at(position));
        let surface = surface_safety(player.movement_flags, nav_surface);
        let base = TravelContext {
            alive,
            in_combat,
            controlled: self.state.authoritative.control.mover.is_some(),
            mounted,
            surface,
            distance_yards: position.point.distance(destination),
            ready_ability: None,
        };
        let now_ms = Millis::wall_clock_now().0;

        for spell in TRAVEL_FORMS {
            if self
                .state
                .authoritative
                .auras
                .spells(player_id)
                .contains(&spell)
            {
                return None;
            }
            if let Some(ready) =
                ready_travel_ability(&snapshot, TravelAbilityKind::SpeedForm, spell, now_ms)
            {
                let mut context = base;
                context.ready_ability = Some(ready);
                if let Some(action) = select_travel_action(context, &self.runtime_tuning) {
                    return Some(action);
                }
            }
        }

        let mount = wow_policy::combat::spells::mount_spell_ids()
            .iter()
            .copied()
            .filter(|spell| self.state.authoritative.capabilities.spells.contains(spell))
            .find_map(|spell| {
                ready_travel_ability(&snapshot, TravelAbilityKind::Mount, spell, now_ms)
            });
        let mut context = base;
        context.ready_ability = mount;
        select_travel_action(context, &self.runtime_tuning)
    }

    fn travel_ability_active(
        &self,
        kind: wow_policy::travel::TravelAbilityKind,
        spell: u32,
    ) -> bool {
        let Some(player_id) = self
            .state
            .authoritative
            .session
            .character_guid
            .map(EntityId)
        else {
            return false;
        };
        let Some(player) = self.state.authoritative.entities.0.get(&player_id) else {
            return false;
        };
        match kind {
            wow_policy::travel::TravelAbilityKind::SpeedForm => self
                .state
                .authoritative
                .auras
                .spells(player_id)
                .contains(&spell),
            wow_policy::travel::TravelAbilityKind::Mount => {
                player.mount_display_id.is_some_and(|display| display != 0)
            }
        }
    }

    fn active_movement_flags(&self) -> u32 {
        if self.state.authoritative.control.mover.is_some() {
            self.state.authoritative.control.movement_flags
        } else {
            self.state.authoritative.position.flags
        }
    }

    fn observe_movement_position(
        &mut self,
        source: &'static str,
        position: WorldPosition,
        client_time: Option<u32>,
        flags: u32,
        revision: StateRevision,
    ) {
        let Some(movement) = self.pending_movement.as_mut() else {
            return;
        };
        if source == "player"
            && let Some(client_time) = client_time
        {
            let is_newer = movement.last_player_client_time.is_none_or(|previous| {
                let difference = client_time.wrapping_sub(previous);
                difference != 0 && difference < 0x8000_0000
            });
            if !is_newer {
                return;
            }
            movement.last_player_client_time = Some(client_time);
        } else if movement
            .progress_revision
            .is_some_and(|previous| revision <= previous)
        {
            return;
        }
        movement.last_position_update_at = Instant::now();
        if movement
            .last_progress_position
            .is_none_or(|previous| previous.distance(position.point) >= 0.35)
        {
            movement.last_progress_position = Some(position.point);
            movement.last_progress_at = Instant::now();
        }
        movement.progress_source = Some(source);
        movement.progress_revision = Some(revision);
        movement.progress_flags = flags;
        let observation = if movement.lifecycle.observed.is_none()
            && movement
                .lifecycle
                .dispatched
                .is_some_and(|(_, sent_revision)| revision > sent_revision)
        {
            movement.lifecycle.observed = Some(revision);
            self.diagnostics.is_some().then(|| {
                let mut fields = movement.lifecycle_fields("observed");
                fields["observed_position"] = serde_json::json!(position);
                fields
            })
        } else {
            None
        };
        if let Some(fields) = observation {
            self.movement_lifecycle(fields);
        }
    }

    async fn tick_movement(&mut self) -> bool {
        if self.login_pending() || self.pending_debug.is_some() {
            return true;
        }
        if let Some(active) = self.pending_movement.as_ref() {
            let now = Instant::now();
            let exhausted_hint = active.quest_starter_hint.as_ref().is_some_and(|hint| {
                active.destination_map_known
                    && !self.quest_starter_hint_is_eligible(active.destination.map, hint, now)
            });
            let unavailable_giver = matches!(active.work.key, QuestWorkKey::AcquireQuest { .. })
                && matches!(active.resume, Some(GameplayCommand::Interact(giver))
                if self.quest_discovery_giver_has_no_offer(giver));
            if exhausted_hint || unavailable_giver {
                self.stop_active_movement_for_handoff(
                    "quest giver no longer has an available quest",
                )
                .await;
                return true;
            }
            if active.purpose == MovementPurpose::FrostmaneExploration
                && !self.frostmane_movement_is_current()
            {
                self.stop_active_movement_for_handoff(
                    "Frostmane exploration prerequisites changed",
                )
                .await;
                return true;
            }
            if let MovementPurpose::EmptyQuestField(target) = active.purpose
                && (!self.empty_quest_fallback_allowed()
                    || self.nearby_quest_discovery_giver(Instant::now()).is_some()
                    || !self
                        .state
                        .authoritative
                        .entities
                        .0
                        .get(&target)
                        .is_some_and(|unit| {
                            unit.hostile
                                && !unit.is_dead()
                                && unit.position.is_some_and(|position| {
                                    position.map == active.destination.map
                                        && position.point.distance(active.destination.point) <= 12.
                                })
                        }))
            {
                self.stop_active_movement_for_handoff("quest field move evidence changed")
                    .await;
                return true;
            }
            if active.purpose == MovementPurpose::EmptyQuestHub
                && (!self.empty_quest_fallback_allowed()
                    || self.nearby_quest_discovery_giver(Instant::now()).is_some())
            {
                self.stop_active_movement_for_handoff(
                    "quest hub travel yielded to new quest or survival evidence",
                )
                .await;
                return true;
            }
            if !self.battleground_escort_is_current(active) {
                self.stop_active_movement_for_handoff("battleground flag escort evidence changed")
                    .await;
                return true;
            }
            if !active.purpose.recovery() && self.collection_work_no_longer_needed(&active.work.key)
            {
                self.stop_active_movement_for_handoff("collection satisfied or no longer active")
                    .await;
                return true;
            }
            let life = self.player_life_status();
            let stale = if active.purpose == MovementPurpose::CorpseRun {
                life != PlayerLifeStatus::Ghost
                    || self.safety.corpse_target != self.state.authoritative.life.corpse
            } else {
                life.requires_recovery()
            };
            if stale {
                self.stop_active_movement_for_handoff("life state changed")
                    .await;
                return true;
            }
        }
        if self
            .pending_movement
            .as_ref()
            .is_some_and(|movement| movement.purpose == MovementPurpose::TacticalReposition)
            && !self.refresh_tactical_reposition()
        {
            self.stop_active_movement_for_handoff("tactical reposition no longer safe")
                .await;
            return true;
        }
        let Some(mut movement) = self.pending_movement.take() else {
            return true;
        };
        // Pace successful steps from the same phase of successive ticks.
        // Starting the timer after geometry work skips ticks and loses that
        // computation time from the next movement distance budget.
        let step_started_at = Instant::now();
        if !movement_step_due(movement.last_step, step_started_at) {
            self.pending_movement = Some(movement);
            return true;
        }
        let Some(player) = self
            .state
            .authoritative
            .control
            .active_position(self.state.authoritative.position.player)
        else {
            self.waiting(format!(
                "quest work {:?} is waiting for canonical active-mover position",
                movement.work.key
            ));
            self.pending_movement = Some(movement);
            return true;
        };
        let mover = self.state.authoritative.control.mover;
        let movement_flags = self.active_movement_flags();
        let locomotion =
            wow_navigation::LocomotionMode::from_server_flags(mover.is_some(), movement_flags);
        if movement.turn_in_danger.is_some()
            && (locomotion != wow_navigation::LocomotionMode::Ground
                || mover.is_some()
                || self.state.authoritative.transport.attached == Some(true))
        {
            self.pending_movement = Some(movement);
            self.stop_active_movement_for_handoff("turn-in detour requires a grounded player")
                .await;
            return true;
        }
        if self.state.authoritative.transport.attached != Some(true)
            && (locomotion.blocks_ground_steps(movement_flags) || movement.airborne_hold.is_some())
        {
            let hold = *movement.airborne_hold.get_or_insert(AirborneGroundHold {
                mover,
                map: player.map,
                observed_revision: movement.progress_revision,
            });
            if hold.mover != mover
                || hold.map != player.map
                || movement.started_at.elapsed() >= movement.operation_budget
            {
                self.release_failed_route(&movement);
                self.waiting(
                    "ground movement could not safely resume from the airborne observation".into(),
                );
                return true;
            }
            let fresh_ground = !locomotion.blocks_ground_steps(movement_flags)
                && movement.progress_revision.is_some_and(|revision| {
                    hold.observed_revision
                        .is_none_or(|previous| revision > previous)
                })
                && !wow_navigation::LocomotionMode::from_server_flags(
                    mover.is_some(),
                    movement.progress_flags,
                )
                .blocks_ground_steps(movement.progress_flags);
            if !fresh_ground {
                self.cancel_route_job();
                self.waiting(
                    "ground movement is waiting for a newer observed landing position".into(),
                );
                self.pending_movement = Some(movement);
                return true;
            }

            // Plan again from the landing point, not from a pre-fall
            // corridor or its old stall clock. Keep the original time budget.
            self.cancel_route_job();
            if let Some(controller) = &self.movement_controller {
                controller.clear_route();
            }
            movement.runtime.route = None;
            movement.runtime.waypoint = 0;
            movement.last_step = None;
            movement.awaiting_progress = false;
            movement.last_progress_at = step_started_at;
            movement.airborne_hold = None;
            self.last_wait_reason = None;
            self.diagnostic(
                DiagnosticStream::Navigation,
                "ground_movement_resumed_after_landing",
                serde_json::json!({"movement_id":movement.runtime.id.0,"map":player.map}),
            );
        }
        if movement.purpose == MovementPurpose::LocalExploration {
            if self.state.authoritative.transport.attached == Some(true) {
                return self
                    .abandon_transport(&movement, "local exploration cannot use a transport".into())
                    .await;
            }
            let reason = if !wow_policy::combat::engagement::attackers(&Snapshot::from_state(
                &self.state.authoritative,
            ))
            .is_empty()
            {
                Some("survival_combat_preempts_exploration")
            } else if self.state.authoritative.control.mover.is_some()
                || player.map != movement.destination.map
            {
                Some("mover_changed")
            } else {
                self.interrupt_local_exploration(&movement, player)
            };
            if let Some(reason) = reason {
                self.pending_movement = Some(movement);
                self.stop_active_movement_for_handoff(reason).await;
                return true;
            }
        }
        if !movement.destination_map_known {
            movement.destination.map = player.map;
            movement.runtime.destination.map = player.map;
            movement.destination_map_known = true;
        }
        if let Some(GameplayCommand::Loot(target)) = movement.resume.as_ref() {
            let snapshot = self.snapshot_with_post_combat_corpse(
                Snapshot::from_state(&self.state.authoritative),
                *target,
            );
            if let Some((refreshed_destination, acceptable_range)) =
                current_loot_approach(&snapshot, *target)
                && (movement.destination.map != refreshed_destination.map
                    || movement
                        .destination
                        .point
                        .distance(refreshed_destination.point)
                        > 0.5)
            {
                movement.destination = refreshed_destination;
                movement.runtime.destination = refreshed_destination;
                movement.acceptable_range = acceptable_range;
                movement.last_step = None;
                self.cancel_route_job();
                tracing::info!(lane=?self.state.lane, ?target, destination=?refreshed_destination, "refreshed corpse approach from current target position");
            }
        }
        let local_passenger = player.map == movement.destination.map
            && self.state.authoritative.transport.attached == Some(true);
        if player.map != movement.destination.map || movement.transport.is_some() || local_passenger
        {
            if movement.started_at.elapsed() >= TRANSPORT_LEG_TIMEOUT {
                return self
                    .abandon_transport(&movement, "transport leg exceeded its time budget".into())
                    .await;
            }
            let Some(routes) = self.transport_routes.as_ref() else {
                return self.abandon_transport(&movement, format!(
                    "transport travel from map {} to map {} has no validated transport catalog",
                    player.map, movement.destination.map
                )).await;
            };
            if movement.transport.is_none() {
                let state = &self.state.authoritative;
                let attached = state
                    .transport
                    .transport
                    .filter(|&id| {
                        state.control.mover.is_none()
                            && state.transport.has_authoritative_attachment(id)
                    })
                    .and_then(|id| {
                        let entity = state.entities.0.get(&id)?;
                        (entity.kind == wow_state::entities::EntityKind::GameObject)
                            .then_some((id, entity.entry))
                    });
                let selected_leg = if local_passenger {
                    attached.and_then(|(_, entry)| {
                        routes
                            .same_map_exit(entry, movement.destination)
                            .cloned()
                            .map(|leg| (entry, leg))
                    })
                } else {
                    routes
                        .route_for_maps(player.map, movement.destination.map)
                        .and_then(|route| route.into_iter().next())
                };
                let Some((entry, leg)) = selected_leg else {
                    let reason = if local_passenger {
                        "no unique authored exit for the observed same-map passenger; not issuing ground movement".to_owned()
                    } else {
                        format!(
                            "no visible transport and no validated leg route connects map {} to map {}",
                            player.map, movement.destination.map
                        )
                    };
                    return self.abandon_transport(&movement, reason).await;
                };
                let transport = attached
                    .filter(|(_, attached_entry)| *attached_entry == entry)
                    .map(|(id, _)| id)
                    .or_else(|| {
                        nearest_visible_gameobject(
                            &state.entities.0,
                            entry,
                            player.map,
                            player.point,
                        )
                    })
                    // A runtime transport object may enter visibility only near
                    // the authored terminal. Approach the grounded stop first.
                    .unwrap_or(EntityId(0));
                movement.transport = Some((
                    crate::movement::transport::TransportTraversal {
                        transport,
                        boarding_point: leg.boarding,
                        exit_point: leg.exit,
                        proximity: 3.5,
                        max_vertical_delta: 3.0,
                        max_observations: 1200,
                    },
                    crate::movement::transport::TransportProgress::default(),
                ));
            }
            let (mut traversal, progress) = movement
                .transport
                .expect("transport traversal was selected");
            if traversal.transport == EntityId(0) {
                let transport_entry = routes
                    .route_for_maps(player.map, movement.destination.map)
                    .and_then(|route| route.into_iter().next())
                    .map(|(entry, _)| entry);
                let observed_transport = self.state.authoritative.transport.transport;
                let matched_transport = observed_transport.and_then(|id| {
                    self.state
                        .authoritative
                        .entities
                        .0
                        .get(&id)
                        .filter(|entity| {
                            Some(entity.entry) == transport_entry
                                && entity.kind == wow_state::entities::EntityKind::GameObject
                        })
                        .map(|entity| entity.id)
                });
                let visible_transport = transport_entry.and_then(|entry| {
                    nearest_visible_gameobject(
                        &self.state.authoritative.entities.0,
                        entry,
                        player.map,
                        player.point,
                    )
                });
                if let Some(id) = matched_transport.or(visible_transport) {
                    traversal.transport = id;
                }
            }
            let step = crate::movement::transport::advance_transport(
                traversal,
                progress,
                Some(player),
                &self.state.authoritative.transport,
            );
            if progress.phase != step.progress.phase {
                self.diagnostic(
                    DiagnosticStream::Navigation,
                    "transport_phase_changed",
                    serde_json::json!({
                        "movement_id":movement.runtime.id.0,
                        "from":format!("{:?}", progress.phase),
                        "to":format!("{:?}", step.progress.phase),
                        "map":player.map,
                        "destination_map":movement.destination.map,
                    }),
                );
            }
            movement.transport = Some((traversal, step.progress));
            use crate::movement::transport::TransportAction;
            match step.action {
                TransportAction::MoveToBoardingPoint | TransportAction::MoveToExitPoint => {
                    let waypoint = if step.action == TransportAction::MoveToBoardingPoint {
                        traversal.boarding_point
                    } else {
                        traversal.exit_point
                    };
                    let next = self
                        .movement_controller
                        .as_ref()
                        .and_then(|controller| {
                            controller
                                .next_step_with_3d_arrival(
                                    player,
                                    waypoint.point,
                                    1.0,
                                    wow_navigation::LocomotionMode::Ground,
                                    true,
                                )
                                .ok()
                                .flatten()
                        })
                        .map(|step| step.next);
                    if let Some(next) = next {
                        movement.last_step = Some(Instant::now());
                        self.pending_movement = Some(movement);
                        return self
                            .propose_command(GameplayCommand::MoveTo(next), false)
                            .await;
                    }
                    self.waiting("transport waypoint has no safe local navigation step".into());
                }
                TransportAction::WaitForBoarding => self.waiting(
                    "waiting for authoritative attachment to the selected transport".into(),
                ),
                TransportAction::WaitForRide => self.waiting(
                    "riding transport; waiting for authoritative detachment at the authored exit"
                        .into(),
                ),
                TransportAction::Complete => {
                    movement.transport = None;
                    movement.started_at = Instant::now();
                    movement.last_progress_at = Instant::now();
                    if player.map != movement.destination.map {
                        self.waiting("transport leg completed; selecting the next validated leg toward the travel goal".into());
                    }
                }
                TransportAction::Blocked => {
                    return self.abandon_transport(&movement,
                        "transport traversal stopped because authoritative boarding, ride, exit, or waypoint checks failed".into()
                    ).await;
                }
            }
            self.pending_movement = Some(movement);
            return true;
        }
        movement.transport = None;
        let controlled_mover = mover.is_some();
        if movement.purpose == MovementPurpose::LocalExploration
            && locomotion != wow_navigation::LocomotionMode::Ground
        {
            self.pending_movement = Some(movement);
            self.stop_active_movement_for_handoff("local exploration requires a grounded mover")
                .await;
            return true;
        }
        let use_3d_arrival = matches!(&movement.work.key, QuestWorkKey::TurnIn { .. })
            || (movement.purpose == MovementPurpose::SearchArea
                && matches!(
                    movement.work.key,
                    QuestWorkKey::AcquireQuest { quest: None }
                )
                && matches!(
                    movement.resume,
                    Some(GameplayCommand::QueryQuestGivers | GameplayCommand::Interact(_))
                ))
            || matches!(
                movement.purpose,
                MovementPurpose::LocalExploration
                    | MovementPurpose::BattlegroundEscort(_)
                    | MovementPurpose::EmptyQuestField(_)
                    | MovementPurpose::EmptyQuestHub
                    | MovementPurpose::FrostmaneExploration
                    | MovementPurpose::TacticalReposition
            )
            || (movement.purpose == MovementPurpose::SearchArea
                && quest_search_key(&movement.work.key).is_some())
            || matches!(movement.resume.as_ref(), Some(GameplayCommand::Loot(_)));
        let distance = match locomotion {
            wow_navigation::LocomotionMode::Ground if use_3d_arrival => {
                player.point.distance(movement.destination.point)
            }
            wow_navigation::LocomotionMode::Ground => (movement.destination.point.x
                - player.point.x)
                .hypot(movement.destination.point.y - player.point.y),
            wow_navigation::LocomotionMode::Flight => {
                player.point.distance(movement.destination.point)
            }
        };

        // A pending plan cannot produce displacement. Its own deadline applies.
        let route_planning_for_movement = locomotion == wow_navigation::LocomotionMode::Ground
            && self.route_job.as_ref().is_some_and(|job| {
                job.token.movement == movement.runtime.id
                    && job.token.epoch == movement.runtime.epoch
                    && !job.cancellation.is_cancelled()
                    && !job.task.is_finished()
            });
        let movement_failure = movement_failure(
            movement.started_at.elapsed(),
            movement.operation_budget,
            (movement.awaiting_progress
                && !route_planning_for_movement
                && distance > movement.acceptable_range)
                .then(|| movement.last_progress_at.elapsed()),
        );
        if movement_failure == Some(MovementFailure::TimedOut) {
            tracing::warn!(lane=?self.state.lane, work_id=?movement.work.id, key=?movement.work.key, ?locomotion, remaining=distance, "movement operation timed out");
            self.stop_owned_movement(&movement, "timeout").await;
            self.release_failed_route(&movement);
            self.waiting(format!(
                "movement for {:?} timed out; waiting for authoritative state before retry",
                movement.work.key
            ));
            return true;
        }

        if movement_failure == Some(MovementFailure::Stalled) {
            let reason = if movement.last_position_update_at.elapsed() >= Duration::from_secs(5) {
                "no_new_authoritative_position"
            } else {
                "newer_positions_show_no_displacement"
            };
            tracing::warn!(lane=?self.state.lane, work_id=?movement.work.id, movement_id=?movement.runtime.id, key=?movement.work.key, ?locomotion, remaining=distance, source=movement.progress_source, revision=?movement.progress_revision, reason, "movement made no authoritative progress; stopping owned movement for bounded recovery");
            self.diagnostic(
                DiagnosticStream::Navigation,
                "movement_progress_stalled",
                serde_json::json!({
                    "work_id": movement.work.id.0,
                    "movement_id": movement.runtime.id.0,
                    "source": movement.progress_source,
                    "revision": movement.progress_revision.map(StateRevision::get),
                    "reason": reason,
                }),
            );
            self.stop_owned_movement(&movement, reason).await;
            self.release_failed_route(&movement);
            self.waiting(format!(
                "movement for {:?} stalled; scheduler will re-ground before retry",
                movement.work.key
            ));
            return true;
        }
        if movement
            .last_progress_log
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(2))
        {
            tracing::info!(lane=?self.state.lane, work_id=?movement.work.id, movement_id=?movement.runtime.id, key=?movement.work.key, ?locomotion, remaining=distance, mover=?self.state.authoritative.control.mover, source=movement.progress_source, revision=?movement.progress_revision, reason="newer_authoritative_position_tracking", "movement operation progress");
            self.diagnostic(
                DiagnosticStream::MovementHeartbeat,
                "movement_progress",
                serde_json::json!({
                    "work_id": movement.work.id.0,
                    "movement_id": movement.runtime.id.0,
                    "locomotion": format!("{locomotion:?}"),
                    "remaining": distance,
                    "mover_controlled": controlled_mover,
                    "source": movement.progress_source,
                    "revision": movement.progress_revision.map(StateRevision::get),
                    "reason": "newer_authoritative_position_tracking",
                }),
            );
            movement.last_progress_log = Some(Instant::now());
        }
        if distance <= movement.acceptable_range {
            tracing::info!(lane=?self.state.lane, work_id=?movement.work.id, remaining=distance, purpose=?movement.purpose, "owned movement work reached interaction envelope");
            let mounted = self.observed_mounted() == Some(true);
            if mounted || !self.observed_travel_forms().is_empty() {
                self.begin_travel_cleanup();
            }
            if self.diagnostics.is_some() {
                let mut fields = movement.lifecycle_fields("arrival");
                fields["observed_position"] = serde_json::json!(player);
                self.movement_lifecycle(fields);
            }
            if movement.lifecycle.observed.is_some() {
                self.watch_route_progress(&movement, ProgressOutcome::Confirmed);
            }
            self.diagnostic(DiagnosticStream::Navigation,"movement_arrived",serde_json::json!({"movement_id":movement.runtime.id.0,"work_id":movement.work.id.0,"remaining":distance,"position":player,"destination":movement.destination}));
            self.record_search_arrival(&movement);
            self.stop_owned_movement(&movement, "arrival").await;
            // Keep the quest focus after reaching a search point. Reaching a
            // hint is not a reason to abandon that quest: the next scheduler
            // pass must continue searching this objective until it finds a
            // live target or a movement failure clears the work.
            if !is_quest_search_work(&movement) {
                self.current_work = None;
            }
            if let Some(resume) = movement.resume.take() {
                let work_key = movement.work.key.clone();
                tracing::info!(lane=?self.state.lane, work_id=?movement.work.id, command=?resume, work=?work_key, "resuming quest action after movement");
                if movement.resume_origin == PlanOrigin::Recovery {
                    let target = crate::action::spatial::profile(&resume).map(|p| p.target);
                    return self.dispatch_survival_action(resume, target).await;
                }
                if let Some(pending) = movement.resume_pending.take() {
                    return self.dispatch_quest_semantic(resume, pending).await;
                }
                return self.dispatch_resumed_quest_action(resume, &work_key).await;
            }
            return true;
        }
        if locomotion == wow_navigation::LocomotionMode::Ground
            && let Some(controller) = self.movement_controller.clone()
            && controller.has_navigation_data()
            && !controller.route_is_ready(player, movement.route_target())
        {
            if let Some(job) = self.route_job.as_mut() {
                let is_current = job.token
                    == (crate::movement::ReplanToken {
                        movement: movement.runtime.id,
                        epoch: movement.runtime.epoch,
                    });
                if !is_current {
                    job.cancellation.cancel();
                }
                if !job.deadline_exceeded
                    && !job.task.is_finished()
                    && job.started_at.elapsed() >= ROUTE_PLAN_DEADLINE
                {
                    job.deadline_exceeded = true;
                    job.cancellation.cancel();
                }
            }
            if self
                .route_job
                .as_ref()
                .is_some_and(|job| job.task.is_finished())
            {
                let job = self.route_job.take().expect("finished route job exists");
                let result = job.task.await;
                let current_stamp = self.state.stamp();
                let stamp = job.stamped.stamp;
                let token_matches = job.token.movement == movement.runtime.id
                    && job.token.epoch == movement.runtime.epoch
                    && movement.runtime.epoch == self.state.movement_epoch;
                let stale = if job.token.movement != movement.runtime.id {
                    Some("MovementIdChanged")
                } else if !token_matches || stamp.movement != current_stamp.movement {
                    Some("MovementEpochChanged")
                } else if stamp.mission != current_stamp.mission {
                    Some("MissionRevisionChanged")
                } else if stamp.permission != current_stamp.permission {
                    Some("PermissionRevisionChanged")
                } else if stamp.worker != current_stamp.worker {
                    Some("WorkerGenerationChanged")
                } else if stamp.ownership != current_stamp.ownership {
                    Some("OwnershipGenerationChanged")
                } else if job.stamped.value.map != player.map
                    || !job.stamped.value.point.is_finite()
                    || !player.point.is_finite()
                    || job.stamped.value.point.distance(player.point) > 2.5
                {
                    Some("RouteStartPositionChanged")
                } else if job.cancellation.is_cancelled() {
                    Some("RouteCancelled")
                } else {
                    None
                };
                if stale.is_none() {
                    match result {
                        Ok(Ok((destination, plan))) => {
                            if let Some(remembered) = movement.turn_in_danger.as_ref()
                                && !turn_in_route::route_is_clear(
                                    player.point,
                                    plan.points(),
                                    &self.turn_in_danger(&remembered.remembered, player.map),
                                )
                            {
                                self.abandon_unsafe_turn_in_alternate(
                                    &movement,
                                    "route_clearance_changed",
                                )
                                .await;
                                return true;
                            }
                            if (movement.purpose.checks_combat_route_risk()
                                && !combat_movement_route_is_safe(
                                    movement.purpose,
                                    player.point,
                                    plan.points(),
                                    &self.safety.encounter.escape_danger,
                                ))
                                || (movement.purpose == MovementPurpose::TacticalReposition
                                    && !self
                                        .tactical_cast_envelope_contains(player.map, plan.points()))
                            {
                                movement.destination.point = destination;
                                self.diagnostic(
                                    DiagnosticStream::Navigation,
                                    MOVEMENT_ROUTE_REJECTED,
                                    serde_json::json!({
                                        "movement_id": movement.runtime.id.0,
                                        "reason": if movement.purpose == MovementPurpose::TacticalReposition {
                                            "tactical_route_latest_rejected"
                                        } else { "escape_route_latest_threat_exposure" },
                                        "destination": destination,
                                    }),
                                );
                                self.stop_owned_movement(&movement, "route_risk").await;
                                self.release_failed_route(&movement);
                                return true;
                            }
                            if let Some(origin) = self.local_origin(&movement)
                                && let Some(reason) = self.local_exploration_route_rejection(
                                    origin,
                                    player,
                                    plan.points(),
                                )
                            {
                                self.stop_owned_movement(&movement, reason).await;
                                self.complete_local_candidate(&movement, Some(reason));
                                self.waiting("bounded quest exploration rejected a route".into());
                                return true;
                            }
                            if matches!(movement.search_detour, SearchDetour::Requested) {
                                movement.search_detour = SearchDetour::Planned(destination);
                            } else if matches!(movement.search_detour, SearchDetour::Direct) {
                                movement.destination.point = destination;
                                movement.runtime.destination.point = destination;
                            }
                            movement.alternate_destinations.clear();
                            let points = plan.points().to_vec();
                            let cost: f32 = points
                                .windows(2)
                                .map(|pair| pair[0].distance(pair[1]))
                                .sum();
                            let field_move =
                                matches!(movement.purpose, MovementPurpose::EmptyQuestField(_));
                            if field_move
                                && (!cost.is_finite() || cost > QUEST_EMPTY_FIELD_ROUTE_LIMIT)
                            {
                                self.stop_owned_movement(&movement, "field_route_cost")
                                    .await;
                                self.release_failed_route(&movement);
                                self.waiting(
                                    "quest field route exceeded its local travel limit".into(),
                                );
                                return true;
                            }
                            let route = wow_navigation::Route { points, cost };
                            if movement
                                .runtime
                                .replace_route(route, self.state.movement_epoch)
                            {
                                let point_count = plan.points().len();
                                let install_start = Instant::now();
                                controller.install_route(plan, player.point);
                                let installation_us = install_start.elapsed().as_micros();
                                if !field_move && !movement.replanned_without_step {
                                    movement.operation_budget =
                                        movement.operation_budget.max(route_budget(cost));
                                }
                                movement.awaiting_progress = false;
                                if matches!(movement.search_detour, SearchDetour::Direct) {
                                    movement.route_failures = 0;
                                }
                                self.diagnostic(
                                    DiagnosticStream::Navigation,
                                    "movement_route_installed",
                                    serde_json::json!({
                                        "movement_id": movement.runtime.id.0,
                                        "epoch": movement.runtime.epoch.get(),
                                        "source_revision": stamp.state.get(), "installation_us":installation_us,"route_yards":cost,"point_count":point_count,"operation_budget_ms":movement.operation_budget.as_millis(),
                                        "planning_ms": job.started_at.elapsed().as_millis(),
                                        "from": job.stamped.value,
                                        "destination": movement.destination,
                                        "route_target": destination,
                                        "turn_in_alternate": movement.turn_in_danger.is_some(),
                                        "route": controller.route_snapshot(),
                                    }),
                                );
                            }
                        }
                        Ok(Err(error)) => {
                            if movement.turn_in_danger.is_some() {
                                let reason = match error {
                                    wow_navigation::NavigationError::RetryExhausted => {
                                        "candidate_batch_exhausted"
                                    }
                                    wow_navigation::NavigationError::RoutePlanningDeadlineExceeded => {
                                        "route_planning_deadline_exceeded"
                                    }
                                    wow_navigation::NavigationError::RoutePlanningCancelled => {
                                        "route_planning_cancelled"
                                    }
                                    _ => navigation_reason(&error),
                                };
                                self.abandon_unsafe_turn_in_alternate(&movement, reason)
                                    .await;
                                return true;
                            }
                            if movement.purpose == MovementPurpose::LocalExploration {
                                self.complete_local_candidate(
                                    &movement,
                                    Some(navigation_reason(&error)),
                                );
                                self.waiting("bounded quest exploration has no grounded route for this candidate".into());
                                return true;
                            }
                            movement.route_failures = movement.route_failures.saturating_add(1);
                            self.diagnostic(
                                DiagnosticStream::Navigation,
                                MOVEMENT_ROUTE_REJECTED,
                                serde_json::json!({
                                    "movement_id": movement.runtime.id.0,
                                    "epoch": movement.runtime.epoch.get(),
                                    "attempt": movement.route_failures,
                                    "reason": navigation_reason(&error),
                                    "from": job.stamped.value,
                                    "destination": movement.destination,
                                    "planning_ms": job.started_at.elapsed().as_millis(),
                                }),
                            );
                            if movement.purpose == MovementPurpose::TacticalReposition {
                                self.stop_owned_movement(&movement, "tactical_route_failed")
                                    .await;
                                self.release_failed_route(&movement);
                                return true;
                            }
                            if movement.purpose == MovementPurpose::Escape
                                && matches!(error, wow_navigation::NavigationError::RetryExhausted)
                            {
                                // The worker completed every candidate, rather than
                                // being cancelled or timing out before reaching them.
                                for &point in &movement.alternate_destinations {
                                    self.record_failed_escape_exit(WorldPosition {
                                        point,
                                        ..movement.destination
                                    });
                                }
                                self.stop_owned_movement(&movement, "escape_route_failed")
                                    .await;
                                self.release_failed_route(&movement);
                                self.waiting("no safe escape route among available exits".into());
                                return true;
                            }
                            if movement.route_failures >= 3 {
                                let deferred =
                                    self.record_unreachable_combat_approach(&movement, &error);
                                self.release_failed_route(&movement);
                                if deferred {
                                    self.last_wait_reason = None;
                                    return true;
                                }
                                self.waiting("movement route planning failed three times; scheduler will re-ground before retry".into());
                                return true;
                            }
                            movement.last_step = Some(Instant::now());
                            self.pending_movement = Some(movement);
                            return true;
                        }
                        Err(error) => {
                            if movement.turn_in_danger.is_some() {
                                self.abandon_unsafe_turn_in_alternate(
                                    &movement,
                                    "route_worker_failed",
                                )
                                .await;
                                return true;
                            }
                            tracing::warn!(lane=?self.state.lane, ?error, "movement route worker failed");
                            movement.route_failures = movement.route_failures.saturating_add(1);
                            self.diagnostic(
                                DiagnosticStream::Navigation,
                                MOVEMENT_ROUTE_REJECTED,
                                serde_json::json!({
                                    "movement_id": movement.runtime.id.0,
                                    "epoch": movement.runtime.epoch.get(),
                                    "attempt": movement.route_failures,
                                    "reason": "route_worker_failed",
                                    "from": job.stamped.value,
                                    "destination": movement.destination,
                                    "planning_ms": job.started_at.elapsed().as_millis(),
                                }),
                            );
                            if movement.route_failures >= 3 {
                                self.release_failed_route(&movement);
                                self.waiting("movement route worker failed three times; scheduler will re-ground before retry".into());
                                return true;
                            }
                            movement.last_step = Some(Instant::now());
                            self.pending_movement = Some(movement);
                            return true;
                        }
                    }
                } else {
                    if token_matches && job.deadline_exceeded {
                        if movement.turn_in_danger.is_some() && stale == Some("RouteCancelled") {
                            self.abandon_unsafe_turn_in_alternate(
                                &movement,
                                "route_planning_deadline_exceeded",
                            )
                            .await;
                            return true;
                        }
                        movement.route_failures = movement.route_failures.saturating_add(1);
                        self.diagnostic(
                            DiagnosticStream::Navigation,
                            "movement_route_deadline_exceeded",
                            serde_json::json!({
                                "movement_id": movement.runtime.id.0,
                                "epoch": movement.runtime.epoch.get(),
                                "attempt": movement.route_failures,
                                "deadline_ms": ROUTE_PLAN_DEADLINE.as_millis(),
                            }),
                        );
                        if movement.route_failures >= 3 {
                            self.release_failed_route(&movement);
                            self.waiting("movement route planning exceeded its deadline three times; scheduler will re-ground before retry".into());
                            return true;
                        }
                        movement.last_step = Some(Instant::now());
                        self.pending_movement = Some(movement);
                        return true;
                    }
                    self.diagnostic(
                        DiagnosticStream::Navigation,
                        "movement_route_discarded_stale",
                        serde_json::json!({
                            "movement_id": job.token.movement.0,
                            "epoch": job.token.epoch.get(),
                            "reason": stale, "planning_ms":job.started_at.elapsed().as_millis(),
                        }),
                    );
                }
            }
            // A completed job may have installed the route on this tick.
            // Do not submit a duplicate job that outlives its movement.
            if self.route_job.is_some()
                || controller.route_is_ready(player, movement.route_target())
            {
                self.pending_movement = Some(movement);
                return true;
            }
            if movement.turn_in_alternate_planned {
                self.abandon_unsafe_turn_in_alternate(&movement, "installed_route_unavailable")
                    .await;
                return true;
            }
            let permit = match controller.try_acquire_route_planning_slot() {
                Ok(permit) => permit,
                Err(error) => {
                    self.diagnostic(
                        DiagnosticStream::Navigation,
                        "movement_route_admission_deferred",
                        serde_json::json!({
                            "movement_id": movement.runtime.id.0,
                            "reason": format!("{error:?}"),
                        }),
                    );
                    movement.last_step = Some(Instant::now());
                    self.pending_movement = Some(movement);
                    return true;
                }
            };
            let cancellation = crate::runtime::CancellationToken::new();
            let worker_token = cancellation.clone();
            let worker_controller = controller.clone();
            let purpose = movement.purpose;
            let combat_danger = purpose
                .checks_combat_route_risk()
                .then(|| self.safety.encounter.escape_danger.clone());
            let explore = movement.purpose == MovementPurpose::LocalExploration;
            let route_start = player;
            let center = movement.destination.point;
            let mut route_destinations = Vec::new();
            if matches!(movement.search_detour, SearchDetour::Requested) {
                route_destinations.extend(search_detour_candidates(center));
            }
            let detour_count = route_destinations.len();
            route_destinations.push(movement.route_target());
            route_destinations.extend(movement.alternate_destinations.iter().copied());
            let path_straightness = self.runtime_tuning.movement.path_straightness;
            self.diagnostic(
                DiagnosticStream::Navigation,
                "movement_route_requested",
                serde_json::json!({
                    "movement_id": movement.runtime.id.0,
                    "epoch": movement.runtime.epoch.get(),
                    "work_id": movement.work.id.0,
                    "from": route_start,
                    "destination": movement.destination,
                    "destination_count": route_destinations.len(),
                    "path_straightness": path_straightness,
                }),
            );
            let diagnostics = self.diagnostics.clone();
            let lane = self.state.lane;
            let movement_id = movement.runtime.id.0;
            let route_planning_permit = permit;
            let stamped = crate::runtime::Stamped {
                stamp: self.state.stamp(),
                value: route_start,
            };
            movement.turn_in_alternate_planned = movement.turn_in_danger.is_some();
            let turn_in_alternate = movement.turn_in_danger.clone().map(|attempt| {
                let danger = self.turn_in_danger(&attempt.remembered, route_start.map);
                (attempt, danger)
            });
            let task = tokio::task::spawn_blocking(move || {
                let _permit = route_planning_permit;
                if let Some((attempt, danger)) = turn_in_alternate {
                    return turn_in_route::plan_alternate(
                        &worker_controller,
                        route_start,
                        center,
                        &attempt,
                        &danger,
                        &|| worker_token.is_cancelled(),
                    )
                    .map(|plan| (center, plan));
                }
                let mut last_error = None;
                for (index, destination) in route_destinations.into_iter().enumerate() {
                    if worker_token.is_cancelled() {
                        return Err(wow_navigation::NavigationError::RoutePlanningCancelled);
                    }
                    let detour = index < detour_count;
                    let destination = if combat_danger.is_some() || explore || detour {
                        match worker_controller.project_grounded_waypoint(WorldPosition {
                            point: destination,
                            ..route_start
                        }) {
                            Ok(projected)
                                if (projected.point.z - destination.z).abs() <= 5.
                                    && (!detour
                                        || projected.point.distance(center)
                                            <= QUEST_SEARCH_ARRIVAL_RANGE - DETOUR_RANGE) =>
                            {
                                projected.point
                            }
                            Ok(_) if explore => {
                                return Err(wow_navigation::NavigationError::ProjectionTooFar);
                            }
                            Err(error) if explore => return Err(error),
                            _ => continue,
                        }
                    } else {
                        destination
                    };
                    let (result, timings) = wow_navigation::measure_route(|| {
                        worker_controller.plan_route_cancellable_with_straightness(
                            route_start,
                            destination,
                            path_straightness,
                            &|| worker_token.is_cancelled(),
                        )
                    });
                    if let Some(logger) = &diagnostics {
                        logger.record(DiagnosticStream::Navigation,lane,"movement_route_profile",serde_json::json!({"movement_id":movement_id,"timings":timings,"success":result.is_ok()}));
                    }
                    match result {
                        Ok(plan) => {
                            if let Some(danger) = &combat_danger {
                                let points = plan.points();
                                if !combat_movement_route_is_safe(
                                    purpose,
                                    route_start.point,
                                    points,
                                    danger,
                                ) {
                                    if let Some(logger) = &diagnostics {
                                        logger.record(
                                            DiagnosticStream::Navigation,
                                            lane,
                                            MOVEMENT_ROUTE_REJECTED,
                                            serde_json::json!({
                                                "movement_id": movement_id,
                                                "reason": if purpose == MovementPurpose::TacticalReposition {
                                                    "tactical_route_rejected"
                                                } else { "escape_route_threat_exposure" },
                                                "destination": destination,
                                            }),
                                        );
                                    }
                                    continue;
                                }
                            }
                            return Ok((destination, plan));
                        }
                        Err(error) => last_error = Some(error),
                    }
                    if worker_token.is_cancelled() {
                        return Err(wow_navigation::NavigationError::RoutePlanningCancelled);
                    }
                }
                if combat_danger.is_some() {
                    return Err(wow_navigation::NavigationError::RetryExhausted);
                }
                Err(last_error.unwrap_or(wow_navigation::NavigationError::RoutePlanningCancelled))
            });
            movement.awaiting_progress = false;
            self.route_job = Some(RoutePlanJob {
                token: crate::movement::ReplanToken {
                    movement: movement.runtime.id,
                    epoch: movement.runtime.epoch,
                },
                stamped,
                cancellation,
                started_at: Instant::now(),
                deadline_exceeded: false,
                task,
            });
            self.pending_movement = Some(movement);
            return true;
        }
        let run_speed = self
            .state
            .authoritative
            .position
            .run_speed_yards_per_second
            .filter(|speed| speed.is_finite() && (0.1..=100.0).contains(speed))
            .unwrap_or(BASE_RUN_SPEED_YARDS_PER_SECOND);
        let maximum_step = movement_step_distance(run_speed, movement.last_step, step_started_at);
        let step_result = match &self.movement_controller {
            Some(controller) => controller
                .clone()
                .with_maximum_step(maximum_step)
                .next_step_with_3d_arrival(
                    player,
                    movement.route_target(),
                    if movement.route_target() != movement.destination.point {
                        DETOUR_RANGE
                    } else {
                        movement.acceptable_range
                    },
                    locomotion,
                    use_3d_arrival,
                ),
            None => Err(wow_navigation::NavigationError::MissingNavigationData),
        };
        let next = match step_result {
            Ok(Some(step)) => {
                if let Some(remembered) = movement.turn_in_danger.as_ref()
                    && !turn_in_route::route_is_clear(
                        player.point,
                        &[step.next],
                        &self.turn_in_danger(&remembered.remembered, player.map),
                    )
                {
                    self.abandon_unsafe_turn_in_alternate(&movement, "step_clearance_changed")
                        .await;
                    return true;
                }
                if (movement.purpose.checks_combat_route_risk()
                    && !combat_movement_route_is_safe(
                        movement.purpose,
                        player.point,
                        &[step.next],
                        &self.safety.encounter.escape_danger,
                    ))
                    || (movement.purpose == MovementPurpose::TacticalReposition
                        && !self.tactical_cast_envelope_contains(player.map, &[step.next]))
                {
                    self.diagnostic(
                        DiagnosticStream::Navigation,
                        MOVEMENT_STEP_REJECTED,
                        serde_json::json!({
                            "movement_id": movement.runtime.id.0,
                            "reason": if movement.purpose == MovementPurpose::TacticalReposition {
                                "tactical_step_rejected"
                            } else { "escape_step_threat_exposure" },
                            "from": player.point,
                            "to": step.next,
                        }),
                    );
                    self.stop_owned_movement(&movement, "step_risk").await;
                    self.release_failed_route(&movement);
                    return true;
                }

                if locomotion == wow_navigation::LocomotionMode::Ground
                    && mover.is_none()
                    && self.state.authoritative.transport.attached != Some(true)
                    && !self.state.authoritative.position.moving
                    && self.pending_facing.is_none()
                    && let Some(orientation) = movement.next_route_turn(player, step.next)
                {
                    self.diagnostic(
                        DiagnosticStream::Navigation,
                        "movement_turn_selected",
                        serde_json::json!({"movement_id":movement.runtime.id.0,"orientation":orientation}),
                    );
                    movement.last_step = Some(step_started_at);
                    self.pending_movement = Some(movement);
                    return self
                        .propose_command(GameplayCommand::FaceDirection { orientation }, false)
                        .await;
                }

                self.diagnostic(
                    DiagnosticStream::Navigation,
                    "movement_step_selected",
                    serde_json::json!({
                        "work_id": movement.work.id.0,
                        "movement_id": movement.runtime.id.0,
                        "locomotion": format!("{locomotion:?}"),
                        "remaining": distance,
                        "run_speed_yards_per_second": run_speed,
                        "step_interval_ms": MOVEMENT_STEP_INTERVAL.as_millis(),
                        "maximum_step": maximum_step,
                        "purpose": format!("{:?}", movement.purpose),
                        "step_remaining": step.remaining,
                        "route_z": step.ground_heights.map(|h| h.0),
                        "contact_z": step.ground_heights.map(|h| h.1),
                        "from": {
                            "x": player.point.x,
                            "y": player.point.y,
                            "z": player.point.z,
                        },
                        "to": {
                            "x": step.next.x,
                            "y": step.next.y,
                            "z": step.next.z,
                        },
                    }),
                );
                step.next
            }
            Ok(None) if movement.turn_in_danger.is_some() => {
                self.abandon_unsafe_turn_in_alternate(&movement, "grounded_step_unavailable")
                    .await;
                return true;
            }
            Ok(None) => return self.handle_step_free_movement(movement).await,
            Err(error) => {
                let genuine_path_failure = is_terminal_navigation_failure(&error);
                if genuine_path_failure {
                    movement.route_failures = movement.route_failures.saturating_add(1);
                }
                self.diagnostic(
                    DiagnosticStream::Navigation,
                    MOVEMENT_STEP_REJECTED,
                    serde_json::json!({
                        "work_id": movement.work.id.0,
                        "locomotion": format!("{locomotion:?}"),
                        "purpose": format!("{:?}", movement.purpose),
                        "reason": navigation_reason(&error),
                        "attempt": movement.route_failures,
                        "movement_id":movement.runtime.id.0,"from":player,"destination":movement.destination,
                        "maximum_step":maximum_step,"acceptable_range":movement.acceptable_range,"use_3d_arrival":use_3d_arrival,
                        "geometry":self.movement_controller.as_ref().and_then(|c|c.geometry_snapshot()),
                        "route":self.movement_controller.as_ref().and_then(|c|c.route_snapshot()),
                    }),
                );
                if movement.turn_in_danger.is_some() && genuine_path_failure {
                    self.abandon_unsafe_turn_in_alternate(&movement, "grounded_step_failed")
                        .await;
                    return true;
                }
                if movement.request_search_detour(&error, locomotion) {
                    if let Some(controller) = &self.movement_controller {
                        controller.clear_route();
                    }
                    self.diagnostic(DiagnosticStream::Navigation,"quest_search_detour_requested",serde_json::json!({"movement_id":movement.runtime.id.0,"destination":movement.destination}));
                }
                if genuine_path_failure && movement.purpose == MovementPurpose::LocalExploration {
                    self.complete_local_candidate(&movement, Some(navigation_reason(&error)));
                    self.stop_owned_movement(&movement, navigation_reason(&error))
                        .await;
                    return true;
                }
                if genuine_path_failure
                    && movement.purpose == MovementPurpose::Escape
                    && movement.route_failures >= 3
                {
                    self.stop_owned_movement(&movement, navigation_reason(&error))
                        .await;
                    self.release_failed_route(&movement);
                    return true;
                }
                if genuine_path_failure
                    && movement.purpose == MovementPurpose::FrostmaneExploration
                    && movement.route_failures >= 3
                {
                    self.stop_owned_movement(&movement, navigation_reason(&error))
                        .await;
                    self.release_failed_route(&movement);
                    return true;
                }
                if genuine_path_failure
                    && movement.purpose == MovementPurpose::SearchArea
                    && movement.route_failures >= 3
                {
                    self.record_failed_search_destination(&movement);
                    if matches!(&movement.work.key, QuestWorkKey::TurnIn { .. }) {
                        tracing::warn!(lane=?self.state.lane, work_id=?movement.work.id, key=?movement.work.key, x=movement.destination.point.x, y=movement.destination.point.y, attempt=movement.route_failures, reason=?error, "turn-in search hint has no route; waiting for an authoritative giver or a new position");
                    } else {
                        tracing::warn!(lane=?self.state.lane, work_id=?movement.work.id, key=?movement.work.key, x=movement.destination.point.x, y=movement.destination.point.y, attempt=movement.route_failures, reason=?error, "search destination path failed after three step attempts; trying another destination");
                    }
                    self.stop_owned_movement(&movement, navigation_reason(&error))
                        .await;
                    self.clear_quest_search_focus(movement.work.id);
                    return true;
                }
                if genuine_path_failure
                    && movement.route_failures >= 3
                    && self.record_unreachable_combat_approach(&movement, &error)
                {
                    self.watch_route_progress(&movement, ProgressOutcome::Unconfirmed);
                    self.pending_movement = None;
                    self.current_work = None;
                    self.last_wait_reason = None;
                    return true;
                }
                self.waiting(format!("movement step rejected: {error:?}"));
                movement.last_step = Some(Instant::now());
                self.pending_movement = Some(movement);
                return true;
            }
        };
        if let Some(origin) = self.local_origin(&movement)
            && let Some(reason) = self.local_exploration_route_rejection(origin, player, &[next])
        {
            self.complete_local_candidate(&movement, Some(reason));
            self.stop_owned_movement(&movement, reason).await;
            return true;
        }
        if !movement.lifecycle.selected {
            movement.lifecycle.selected = true;
            if self.diagnostics.is_some() {
                let mut fields = movement.lifecycle_fields("selected");
                fields["requested_position"] = serde_json::json!(next);
                self.movement_lifecycle(fields);
            }
        }
        movement.last_step = Some(step_started_at);
        tracing::debug!(lane=?self.state.lane, work_id=?movement.work.id, ?locomotion, remaining=distance, next_x=next.x, next_y=next.y, next_z=next.z, "quest movement progress");
        let survival = movement.purpose.recovery();
        self.pending_movement = Some(movement);
        let running = if survival {
            self.propose_recovery(GameplayCommand::MoveTo(next)).await
        } else {
            self.propose_command(GameplayCommand::MoveTo(next), false)
                .await
        };
        if running
            && self.last_dispatch == DispatchOutcome::Sent
            && let Some(active) = self.pending_movement.as_mut()
            && !active.awaiting_progress
        {
            active.awaiting_progress = true;
            active.last_progress_at = Instant::now();
        }
        if running && self.last_dispatch == DispatchOutcome::Sent {
            return self.maybe_recall_pet_after_escape_step(player).await;
        }
        running
    }

    // The caller already ruled out observed arrival at the owned destination.
    // A cache-matched older endpoint can still report no next step. Do not
    // equate that with arrival or wait out the whole operation without moving.
    async fn handle_step_free_movement(&mut self, mut movement: PendingMovement) -> bool {
        let attack_target = match (
            movement.purpose,
            movement.resume_origin,
            movement.resume.as_ref(),
        ) {
            (
                MovementPurpose::ApproachGroundedTarget,
                PlanOrigin::SystemPolicy,
                Some(GameplayCommand::Attack(target)),
            ) => Some(*target),
            _ => None,
        };
        let reason = if attack_target.is_some() {
            "attack_approach_without_step"
        } else {
            "route_without_step_before_arrival"
        };
        self.cancel_route_job();
        if let Some(controller) = &self.movement_controller {
            controller.clear_route();
        }
        if !movement.replanned_without_step {
            movement.replanned_without_step = true;
            movement.runtime.route = None;
            movement.runtime.waypoint = 0;
            movement.last_step = None;
            movement.awaiting_progress = false;
            movement.route_turn = Default::default();
            // If an intermediate detour ran out of steps, replan to the
            // owned destination, not to the same exhausted detour endpoint.
            if matches!(movement.search_detour, SearchDetour::Planned(_)) {
                movement.search_detour = SearchDetour::Direct;
            }
            self.diagnostic(
                DiagnosticStream::Navigation,
                "movement_recovery",
                serde_json::json!({"movement_id":movement.runtime.id.0,"work_id":movement.work.id.0,
                    "reason":reason,"outcome":"replan"}),
            );
            self.pending_movement = Some(movement);
            return true;
        }

        let (outcome, waiting) = if let Some(target) = attack_target {
            self.defer_combat_target(target);
            (
                "target_deferred",
                "attack approach produced no step after replanning; target deferred",
            )
        } else {
            (
                "route_released",
                "movement route planning produced no next step after replanning; scheduler will re-ground",
            )
        };
        self.diagnostic(
            DiagnosticStream::Navigation,
            "movement_recovery",
            serde_json::json!({"movement_id":movement.runtime.id.0,"work_id":movement.work.id.0,
                "reason":reason,"outcome":outcome}),
        );
        self.stop_owned_movement(&movement, reason).await;
        self.release_failed_route(&movement);
        self.waiting(waiting.into());
        true
    }

    async fn abandon_unsafe_turn_in_alternate(
        &mut self,
        movement: &PendingMovement,
        reason: &'static str,
    ) {
        self.diagnostic(
            DiagnosticStream::Navigation,
            "quest_turn_in_alternate_blocked",
            serde_json::json!({"movement_id":movement.runtime.id.0,"destination":movement.destination,"reason":reason}),
        );
        self.stop_owned_movement(movement, reason).await;
        self.release_failed_route(movement);
        self.waiting(
            match reason {
                "route_planning_deadline_exceeded" => {
                    "quest turn-in detour planning exceeded its deadline"
                }
                "route_planning_cancelled" => "quest turn-in detour planning was cancelled",
                _ => "quest turn-in detour has no clear grounded route around observed hostiles",
            }
            .into(),
        );
    }

    fn release_failed_route(&mut self, movement: &PendingMovement) {
        self.watch_route_progress(movement, ProgressOutcome::Unconfirmed);
        if movement.purpose == MovementPurpose::SearchArea {
            self.record_failed_search_destination(movement);
        } else if movement.purpose == MovementPurpose::EmptyQuestHub {
            self.finish_empty_quest_hub(movement.destination);
        } else if movement.purpose == MovementPurpose::Escape {
            self.record_failed_escape_exit(movement.destination);
        } else if movement.purpose == MovementPurpose::LocalExploration {
            self.complete_local_candidate(movement, Some("movement_failed"));
        } else if movement.purpose == MovementPurpose::FrostmaneExploration {
            self.defer_frostmane_exploration();
        }
        self.cancel_route_job();
        self.pending_movement = None;
        self.clear_quest_search_focus(movement.work.id);
    }

    async fn abandon_transport(&mut self, movement: &PendingMovement, reason: String) -> bool {
        self.release_failed_route(movement);
        // Do not send a stop command to a passenger still attached to a transport.
        if movement.transport.is_some() && self.state.authoritative.transport.attached != Some(true)
        {
            self.stop_owned_movement(movement, "transport_abandoned")
                .await;
        }
        self.waiting(reason);
        true
    }

    async fn stop_owned_movement(&mut self, movement: &PendingMovement, reason: &str) {
        let purpose = movement.purpose;
        self.diagnostic(DiagnosticStream::Navigation, "movement_stop_requested", serde_json::json!({
            "movement_id": movement.runtime.id.0, "reason": reason, "purpose": format!("{purpose:?}")
        }));
        if purpose.recovery() {
            let _ = self.propose_recovery(GameplayCommand::StopMovement).await;
        } else {
            let _ = self
                .propose_command(GameplayCommand::StopMovement, false)
                .await;
        }
    }

    fn defer_combat_target(&mut self, target: EntityId) {
        self.combat_target_retry_after
            .insert(target, Instant::now() + Duration::from_secs(30));
    }

    fn record_unreachable_combat_approach(
        &mut self,
        movement: &PendingMovement,
        error: &wow_navigation::NavigationError,
    ) -> bool {
        if movement.purpose != MovementPurpose::ApproachGroundedTarget || !error.is_path_failure() {
            return false;
        }
        let Some(target) = movement
            .resume
            .as_ref()
            .and_then(crate::action::spatial::profile)
            .map(|profile| profile.target)
        else {
            return false;
        };
        self.defer_combat_target(target);
        self.diagnostic(
            DiagnosticStream::Navigation,
            "movement_recovery",
            serde_json::json!({
                "movement_id": movement.runtime.id.0,
                "work_id": movement.work.id.0,
                "purpose": "ApproachGroundedTarget",
                "reason": navigation_reason(error),
                "outcome": "deferred_target",
                "attempts": movement.route_failures
            }),
        );
        tracing::warn!(
            lane=?self.state.lane,
            ?target,
            ?error,
            "all combat approach routes failed; target deferred while quest search continues"
        );
        true
    }

    #[cfg(test)]
    fn next_incomplete_quest(&self) -> Option<u32> {
        self.select_incomplete_quest().map(|(quest, _)| quest)
    }

    fn select_incomplete_quest(&self) -> Option<(u32, Option<EntityId>)> {
        let now = Instant::now();
        let active = &self.state.authoritative.quests.active;
        let focused_quest = self.current_work.as_ref().and_then(|work| match &work.key {
            QuestWorkKey::TravelToObjective { quest, .. }
            | QuestWorkKey::CollectItem { quest, .. } => active
                .get(quest)
                .filter(|progress| !progress.complete)
                .map(|_| *quest),
            _ => None,
        });
        let ready = |quest| {
            !self.quest_definition_deferred(quest, now)
                && !self
                    .search_retry_after
                    .iter()
                    .any(|(&(retry_quest, _, _), &retry_after)| {
                        retry_quest == quest && retry_after > now
                    })
        };
        if let Some(quest) = focused_quest.filter(|&quest| ready(quest)) {
            return Some((quest, None));
        }
        let mut candidates = active
            .iter()
            .filter_map(|(&quest, progress)| (!progress.complete && ready(quest)).then_some(quest));
        let first = candidates.next()?;
        if let Some(second) = candidates.next()
            && let Some((quest, source)) = wow_policy::questing::objectives::shared_source(
                &self.state.authoritative,
                [first, second]
                    .into_iter()
                    .chain(candidates)
                    .filter(|&q| taming::TamingLesson::for_quest(q).is_none()),
                |quest| self.quest_objective_exclusions(quest, now),
            )
        {
            return Some((quest, Some(source)));
        }
        Some((first, None))
    }

    #[cfg(test)]
    fn ready_quest_turn_in(&self) -> Option<u32> {
        use wow_state::quests::QuestTurnInStage;
        let quests = &self.state.authoritative.quests;
        quests.turn_in.iter().find_map(|(&quest, dialog)| {
            (quests
                .active
                .get(&quest)
                .is_some_and(|progress| progress.complete)
                && matches!(
                    dialog.stage,
                    QuestTurnInStage::RequestItems { can_complete: true }
                        | QuestTurnInStage::OfferReward { .. }
                ))
            .then_some(quest)
        })
    }

    fn nearby_quest_turn_in(
        &self,
        now: Instant,
        competing_walk: Option<f32>,
    ) -> Option<(u32, EntityId, &'static str, f32)> {
        use wow_state::quests::QuestTurnInStage;
        let player = self.active_mover_position()?;
        let state = &self.state.authoritative;
        // A longer estimate is a lower bound only; all actual movement
        // remains subject to the existing asynchronous route and risk checks.
        let snapshot = std::cell::OnceCell::new();
        state
            .quests
            .active
            .iter()
            .filter_map(|(&quest, progress)| {
                if !progress.complete {
                    return None;
                }
                let handoff = self.last_turn_in_search_query.is_some_and(|(q, at)| {
                    q == quest && now.saturating_duration_since(at) <= Duration::from_secs(5)
                });
                let (giver, command, reason, priority) = match state.quests.turn_in.get(&quest) {
                    Some(dialog) => match dialog.stage {
                        QuestTurnInStage::RequestItems {
                            can_complete: false,
                        } => return None,
                        QuestTurnInStage::RequestItems { can_complete: true } => (
                            dialog.giver,
                            GameplayCommand::RequestQuestReward {
                                quest,
                                giver: dialog.giver,
                            },
                            "nearby_ready_dialog",
                            0,
                        ),
                        QuestTurnInStage::OfferReward { .. } => (
                            dialog.giver,
                            GameplayCommand::ChooseQuestReward {
                                quest,
                                giver: dialog.giver,
                                reward: 0,
                            },
                            "nearby_ready_dialog",
                            0,
                        ),
                    },
                    None => {
                        if !handoff
                            && self
                                .opportunistic_turn_in_after
                                .get(&quest)
                                .is_some_and(|&until| until > now)
                        {
                            return None;
                        }
                        let (giver, _) = self.quest_reward_giver(quest, false)?;
                        (
                            giver,
                            GameplayCommand::TurnInQuest { quest, giver },
                            "nearby_verified_giver",
                            1,
                        )
                    }
                };
                if self
                    .interaction_retry_after
                    .get(&(quest, giver))
                    .is_some_and(|(_, until)| *until > now)
                {
                    return None;
                }
                let target = state.entities.0.get(&giver)?;
                let position = target.position?;
                let range = position.point.distance(player.point);
                if position.map != player.map
                    || !range.is_finite()
                    || range > 40.
                    || (position.point.z - player.point.z).abs() > 2.
                    || self.los_blocked.contains(&giver)
                {
                    return None;
                }
                let snapshot = snapshot.get_or_init(|| Snapshot::from_state(state));
                if Self::can_interact_here(snapshot, &command) {
                    Some((
                        quest,
                        giver,
                        if handoff {
                            "turn_in_search_handoff"
                        } else {
                            reason
                        },
                        priority,
                        range,
                        0.,
                    ))
                } else if self
                    .movement_controller
                    .as_ref()
                    .is_some_and(|c| c.has_navigation_data())
                    && ((handoff && range <= 10.)
                        || competing_walk.is_some_and(|other| range + 12.0 < other * 0.5))
                {
                    Some((
                        quest,
                        giver,
                        if handoff {
                            "turn_in_search_handoff"
                        } else {
                            "shorter_verified_giver_approach"
                        },
                        priority + 2,
                        range,
                        range,
                    ))
                } else {
                    None
                }
            })
            .min_by(|left, right| {
                left.3
                    .cmp(&right.3)
                    .then_with(|| left.4.total_cmp(&right.4))
                    .then_with(|| left.1.cmp(&right.1))
                    .then_with(|| left.0.cmp(&right.0))
            })
            .map(|(quest, giver, reason, _, _, walk)| (quest, giver, reason, walk))
    }

    fn quest_work_selection(
        &self,
        quest: u32,
        kind: &'static str,
        reason: &'static str,
        estimated_walk_yards: Option<f32>,
        competing_walk_yards: Option<f32>,
        giver: Option<EntityId>,
    ) {
        let player = self.active_mover_position();
        let state = &self.state.authoritative;
        let now = Instant::now();
        let alternatives = state.quests.active.iter()
            .filter(|(id, progress)| **id != quest && progress.complete)
            .take(8)
            .map(|(&id, _)| {
                let dialog = state.quests.turn_in.get(&id);
                let live = dialog.map(|dialog| dialog.giver)
                    .or_else(|| self.quest_reward_giver(id, false).map(|(giver, _)| giver));
                let live_position = live.and_then(|g| state.entities.0.get(&g)).and_then(|e| e.position);
                let verified = player.zip(live_position).filter(|(p, l)| p.map == l.map);
                let distance = verified.and_then(|(p, l)| Yards::between(p.point,l.point))
                    .or_else(|| player.and_then(|p| wow_policy::questing::static_hints::nearest_turn_in(id,p.map,p.point).and_then(|hint| Yards::between(p.point,hint))));
                let reason = if dialog.is_some_and(|d| matches!(d.stage, wow_state::quests::QuestTurnInStage::RequestItems { can_complete: false })) {
                    "requirements_unmet"
                } else if self.opportunistic_turn_in_after.get(&id).is_some_and(|&until| until > now)
                    || live.is_some_and(|giver| self.interaction_retry_after.get(&(id,giver)).is_some_and(|(_,until)| *until > now)) {
                    "retry_backoff"
                } else if verified.is_none() {
                    "unverified_destination"
                } else if distance.is_some_and(|distance| distance.0 > 40.) {
                    "outside_short_approach_budget"
                } else {
                    "not_selected"
                };
                serde_json::json!({"quest":id,"kind":"turn_in","ready":true,"npc_verified":verified.is_some(),
                    "straight_line_yards":distance.map(|d| d.0),"reason":reason})
            }).collect::<Vec<_>>();
        self.diagnostic(DiagnosticStream::Transition, "quest_work_selected", serde_json::json!({
            "quest": quest, "kind": kind, "reason": reason, "estimated_walk_yards": estimated_walk_yards,
            "competing_walk_yards": competing_walk_yards, "giver": giver, "alternatives": alternatives,
        }));
    }

    async fn tick_quest(&mut self) -> bool {
        let journal = &self.state.authoritative.quests;
        if !journal.active.is_empty() || !journal.offers.is_empty() || !journal.turn_in.is_empty() {
            self.empty_quest_hub_goal = None;
            self.empty_quest_hub_pull_until = None;
        }
        if let Some(PendingQuestAction::Combat { target, .. }) = self.pending_quest_action {
            if let Some(running) = self.try_pve_interrupt(target, false).await {
                return running;
            }
            if let Some(running) = self.try_pending_overpower(target).await {
                return running;
            }
        }
        if self.pending_quest_action_blocks() {
            return true;
        }
        if self.loot_lifecycle.closure_uncertain()
            || self
                .post_combat_loot
                .as_ref()
                .is_some_and(|(target, _, _)| {
                    !self.bag_full_loot_targets.contains(target)
                        && self
                            .loot_retry_after
                            .get(target)
                            .is_some_and(|(_, retry)| retry.is_none())
                })
        {
            self.post_combat_loot = None;
        }
        if let Some((target, completed_at, cached_target)) = self.post_combat_loot.clone() {
            if self.bag_full_loot_targets.contains(&target) {
                self.waiting(format!(
                    "post-combat corpse {target} is waiting for free inventory space"
                ));
                return true;
            }
            if self
                .loot_retry_after
                .get(&target)
                .is_some_and(|(_, retry_after)| {
                    retry_after.is_some_and(|deadline| deadline > Instant::now())
                })
            {
                self.waiting(format!(
                    "post-combat corpse {target} is waiting for its loot retry delay"
                ));
                return true;
            }
            let corpse_present = self
                .state
                .authoritative
                .entities
                .0
                .get(&target)
                .is_some_and(|entity| entity.health.is_none_or(|(current, _)| current == 0));
            if corpse_present {
                let baseline_generation = self.state.authoritative.inventory.bot_loot_generation;
                tracing::info!(lane=?self.state.lane, ?target, baseline_generation, "post-combat corpse loot selected before next quest target");
                return self
                    .dispatch_quest_semantic(
                        GameplayCommand::Loot(target),
                        PendingQuestAction::CorpseLoot {
                            target,
                            baseline_generation,
                            started: Instant::now(),
                        },
                    )
                    .await;
            }
            if completed_at.elapsed() < Duration::from_secs(2) {
                self.waiting(format!("combat target {target} is waiting for authoritative corpse state before the next target"));
                return true;
            }
            if let Some(mut cached_target) = cached_target {
                cached_target.mark_dead();
                self.post_combat_loot = Some((target, completed_at, Some(cached_target)));
                let baseline_generation = self.state.authoritative.inventory.bot_loot_generation;
                tracing::info!(lane=?self.state.lane, ?target, baseline_generation, "post-combat loot attempt using last observed target while corpse update is delayed");
                return self
                    .dispatch_quest_semantic(
                        GameplayCommand::Loot(target),
                        PendingQuestAction::CorpseLoot {
                            target,
                            baseline_generation,
                            started: Instant::now(),
                        },
                    )
                    .await;
            }
            self.post_combat_loot = None;
        }
        if self
            .last_quest_step
            .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return true;
        }
        if let Some((quest, giver, at)) = self.pending_accept {
            if quest_confirmation_waiting(at, Instant::now()) {
                self.waiting(format!(
                    "awaiting server confirmation for quest {quest} from giver {giver}"
                ));
                return true;
            }
            tracing::warn!(lane=?self.state.lane, quest, ?giver, "quest accept confirmation timed out; allowing bounded retry");
            self.pending_accept = None;
        }
        if let Some((quest, giver, at, step)) = self.pending_turn_in {
            if quest_confirmation_waiting(at, Instant::now()) {
                self.waiting(format!("awaiting authoritative server confirmation for quest {quest} turn-in step {step:?}"));
                return true;
            }
            tracing::warn!(lane=?self.state.lane, quest, ?step, "quest turn-in confirmation timed out; allowing bounded retry");
            self.pending_turn_in = None;
            self.defer_quest_interaction(quest, giver);
            self.opportunistic_turn_in_after
                .insert(quest, Instant::now() + OPPORTUNISTIC_TURN_IN_RETRY_DELAY);
        }
        if let Some((giver, at)) = self.pending_giver_interaction {
            if quest_confirmation_waiting(at, Instant::now()) {
                self.waiting(format!(
                    "quest giver {giver} interaction is awaiting an authoritative quest list"
                ));
                return true;
            }
            self.defer_unconfirmed_quest_giver(giver);
            self.diagnostic(
                DiagnosticStream::Transition,
                "quest_list_timeout",
                serde_json::json!({"wait_ms": at.elapsed().as_millis()}),
            );
            tracing::warn!(lane=?self.state.lane, ?giver, "quest giver did not return a quest list; delaying another interaction");
            self.pending_giver_interaction = None;
        }

        if let Some(giver) = self.take_nearby_follow_up() {
            self.defer_quest_giver(giver);
            self.set_work(QuestWorkKey::AcquireQuest { quest: None });
            self.diagnostic(
                DiagnosticStream::Transition,
                "quest_follow_up_probe",
                serde_json::json!({"giver":giver}),
            );
            return self
                .propose_command(GameplayCommand::Interact(giver), true)
                .await;
        }
        let selection = self.select_incomplete_quest();
        let incomplete_quest = selection.map(|(quest, _)| quest);
        let mut competing_walk = self.current_work.as_ref().and_then(|work| match &work.key {
            QuestWorkKey::TravelToObjective {
                quest, destination, ..
            } if Some(*quest) == incomplete_quest => {
                let player = self.active_mover_position()?;
                (player.map == destination.map).then_some(())?;
                Yards::between(player.point, destination.point).map(|distance| distance.0)
            }
            _ => None,
        });
        let now = Instant::now();
        let mut turn_in = self.nearby_quest_turn_in(now, competing_walk);
        if turn_in.is_none()
            && competing_walk.is_none()
            && let Some(quest) = incomplete_quest
            && self.nearby_quest_turn_in(now, Some(f32::MAX)).is_some()
        {
            // Resolve only the competing quest and only when a short giver
            // approach exists that could change the decision.
            let snapshot = Snapshot::from_state(&self.state.authoritative);
            let player = self.active_mover_position();
            let destination = match resolve_objective(&snapshot, quest) {
                ObjectiveResolution::SearchArea {
                    destination,
                    source,
                    ..
                } if source != "server-poi" => Some(destination),
                ObjectiveResolution::QuestToolSearch { destination } => Some(destination),
                ObjectiveResolution::ItemCollection { destinations, .. } => {
                    destinations.into_iter().next()
                }
                _ => None,
            };
            competing_walk = player.zip(destination).and_then(|(player, destination)| {
                (player.map == destination.map).then_some(())?;
                Yards::between(player.point, destination.point).map(|distance| distance.0)
            });
            turn_in = self.nearby_quest_turn_in(now, competing_walk);
        }
        if let Some((quest, giver, reason, walk)) = turn_in {
            if reason == "turn_in_search_handoff" {
                self.last_turn_in_search_query = None;
            }
            if !self
                .current_work
                .as_ref()
                .is_some_and(|work| work.key == (QuestWorkKey::TurnIn { quest }))
            {
                self.quest_work_selection(
                    quest,
                    "turn_in",
                    reason,
                    Some(walk),
                    competing_walk,
                    Some(giver),
                );
            }
            self.opportunistic_turn_in_after
                .insert(quest, Instant::now() + OPPORTUNISTIC_TURN_IN_RETRY_DELAY);
            return self.tick_complete_quest(quest).await;
        }

        let offer = self
            .state
            .authoritative
            .quests
            .offers
            .iter()
            .filter(|(quest, _)| {
                !self.state.authoritative.quests.active.contains_key(quest)
                    && !self.state.authoritative.quests.completed.contains(quest)
            })
            .min_by(|(left, a), (right, b)| {
                self.quest_discovery_giver_distance(a.giver)
                    .unwrap_or(f32::INFINITY)
                    .total_cmp(
                        &self
                            .quest_discovery_giver_distance(b.giver)
                            .unwrap_or(f32::INFINITY),
                    )
                    .then_with(|| left.cmp(right))
            })
            .map(|(&quest, offer)| (quest, offer.giver));
        if let Some((quest, giver)) = offer {
            self.set_work(QuestWorkKey::AcquireQuest { quest: Some(quest) });
            tracing::info!(lane=?self.state.lane, quest, ?giver, "quest scheduler accepting authoritative quest offer");
            return self
                .propose_command(GameplayCommand::AcceptQuest { quest, giver }, true)
                .await;
        }

        // Status icons and static starters are discovery hints. Do not chase
        // them ahead of work already authorized by the active quest journal.
        if let Some((quest, source)) = selection {
            if self.current_work.as_ref().is_none_or(|work| {
                matches!(
                    work.key,
                    QuestWorkKey::TurnIn { .. } | QuestWorkKey::AcquireQuest { .. }
                )
            }) {
                self.quest_work_selection(
                    quest,
                    "objective",
                    if source.is_some() {
                        "shared_objective"
                    } else {
                        "no_verified_turn_in_in_interaction_range"
                    },
                    None,
                    None,
                    None,
                );
            }
            return self.tick_selected_quest(quest, source).await;
        }

        let complete_quest = self.fallback_quest_turn_in(now);
        if let Some(quest) = complete_quest {
            self.quest_work_selection(quest, "turn_in", "no_runnable_objective", None, None, None);
            if !self.can_retry_turn_in_around_danger(quest, now) {
                self.opportunistic_turn_in_after
                    .insert(quest, now + OPPORTUNISTIC_TURN_IN_RETRY_DELAY);
            }
            return self.tick_complete_quest(quest).await;
        }

        let available_giver = self.nearby_quest_discovery_giver(now);
        if let Some((giver, status)) = available_giver {
            self.set_work(QuestWorkKey::AcquireQuest { quest: None });
            tracing::info!(lane=?self.state.lane, ?giver, status, "quest scheduler opening authoritative quest giver");
            return self
                .propose_command(GameplayCommand::Interact(giver), true)
                .await;
        }

        if self.state.mission.permissions.contains(PermissionSet::MOVE)
            && let Some((giver, _)) =
                self.quest_discovery_giver_within(now, QUEST_DISCOVERY_APPROACH_RADIUS)
            && let Some(destination) = self.state.authoritative.entities.0[&giver].position
        {
            let work = self.set_work(QuestWorkKey::AcquireQuest { quest: None });
            self.queue_world_movement(
                destination,
                QUEST_START_ARRIVAL_RANGE,
                Some(GameplayCommand::Interact(giver)),
                PlanOrigin::SystemPolicy,
                work,
                MovementPurpose::SearchArea,
            );
            return true;
        }

        if let Some(player) = self.active_mover_position() {
            let active_quests = &self.state.authoritative.quests.active;
            let radius = if active_quests.is_empty() {
                QUEST_START_EMPTY_LOG_RADIUS_YARDS
            } else {
                QUEST_START_HUB_SWEEP_RADIUS_YARDS
            };
            let class_id = self.state.authoritative.capabilities.class_id;
            if let Some(start) = wow_policy::questing::static_hints::nearby_quest_starts(
                player.map,
                player.point,
                class_id,
                radius,
            )
            .into_iter()
            .filter(|start| {
                !self
                    .quest_start_search_attempts
                    .contains(&quest_start_search_point_key(player.map, start.location))
                    && (!active_quests.is_empty()
                        || (self.empty_quest_discovery_trips < EMPTY_QUEST_DISCOVERY_TRIP_LIMIT
                            && !self.empty_quest_hub_was_checked(player.map, start.location)))
                    && self.quest_starter_hint_is_eligible(player.map, start, now)
            })
            .min_by(|a, b| {
                let prefers = |point| {
                    self.quest_discovery_sweep
                        .map_or(1, |sweep| sweep.rank(player, point, now))
                };
                prefers(a.location)
                    .cmp(&prefers(b.location))
                    .then_with(|| a.distance.total_cmp(&b.distance))
            }) {
                if !self
                    .quest_discovery_sweep
                    .is_some_and(|sweep| sweep.prefers(player, start.location, now))
                {
                    self.quest_discovery_sweep = Some(QuestDiscoverySweep {
                        from: player,
                        toward: start.location,
                        since: now,
                    });
                }
                if active_quests.is_empty() {
                    self.record_empty_quest_discovery_trip();
                }
                let work = self.set_work(QuestWorkKey::AcquireQuest { quest: None });
                tracing::info!(lane=?self.state.lane, work_id=?work.id, quest=start.quest_id, giver_entry=start.giver_entry_id, ?start.giver_kind, ?start.giver_name, x=start.location.x, y=start.location.y, distance=start.distance, radius, "quest scheduler searching static quest starter location");
                self.queue_movement(
                    start.location,
                    QUEST_START_ARRIVAL_RANGE,
                    Some(GameplayCommand::QueryQuestGivers),
                    PlanOrigin::SystemPolicy,
                    work,
                    MovementPurpose::SearchArea,
                );
                if let Some(movement) = &mut self.pending_movement {
                    movement.quest_starter_hint = Some(start);
                }
                return true;
            }
        }

        let now = Instant::now();
        if let Some(until) = self.empty_quest_hub_pull_until {
            if now < until && self.empty_quest_fallback_allowed() {
                if self.state.authoritative.position.moving {
                    return true;
                }
                if let Some(target) = self.empty_quest_pull_target(now) {
                    self.empty_quest_hub_pull_until = None;
                    return self
                        .start_empty_quest_pull(target, now, "quest_hub_travel")
                        .await;
                }
            }
            self.empty_quest_hub_pull_until = None;
            // Do not repeatedly stop the same trip if the target moved away
            // or the stationary handoff timed out before the attack.
            self.last_empty_quest_pull = Some(now);
        }
        if self.empty_quest_hub_goal.is_some() && self.try_empty_quest_hub(now) {
            return true;
        }
        if self
            .last_quest_giver_fallback
            .is_some_and(|last| now.saturating_duration_since(last) < QUEST_GIVER_FALLBACK_INTERVAL)
        {
            if self
                .last_quest_giver_fallback
                .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(3))
            {
                // An empty journal is not proof of a level gate. Exhaust a
                // viable new hub before choosing optional local combat.
                if self.try_empty_quest_hub(now) {
                    return true;
                }
                if let Some(target) = self.empty_quest_pull_target(now) {
                    return self
                        .start_empty_quest_pull(target, now, "safe_melee_contact_after_discovery")
                        .await;
                }
                if self.try_empty_quest_field(now) {
                    return true;
                }
            }
            self.waiting(
                "no viable quest work, quest hub, or safe field target; awaiting fresh evidence"
                    .into(),
            );
            return true;
        }
        self.set_work(QuestWorkKey::AcquireQuest { quest: None });
        tracing::debug!(lane=?self.state.lane, "quest scheduler requesting quest-giver statuses");
        let running = self
            .propose_command(GameplayCommand::QueryQuestGivers, true)
            .await;
        if self.last_dispatch == DispatchOutcome::Sent {
            self.last_quest_giver_fallback = Some(now);
        }
        running
    }

    fn record_empty_quest_discovery_trip(&mut self) {
        self.empty_quest_discovery_trips = self.empty_quest_discovery_trips.saturating_add(1);
        if self.empty_quest_discovery_trips == EMPTY_QUEST_DISCOVERY_TRIP_LIMIT {
            self.diagnostic(
                DiagnosticStream::Transition,
                "quest_empty_journal_discovery_budget_spent",
                serde_json::json!({"trips": self.empty_quest_discovery_trips}),
            );
        }
    }

    fn finish_empty_quest_hub(&mut self, destination: WorldPosition) {
        let goal = self.empty_quest_hub_goal.take().unwrap_or(destination);
        self.quest_start_search_attempts
            .insert(quest_start_search_point_key(goal.map, goal.point));
        self.last_empty_quest_hub_end = Some(Instant::now());
        if !self.empty_quest_hub_was_checked(goal.map, goal.point) {
            const MAX_CHECKED_HUBS: usize = 16;
            if self.empty_quest_checked_hubs.len() == MAX_CHECKED_HUBS {
                self.empty_quest_checked_hubs.remove(0);
            }
            self.empty_quest_checked_hubs.push(goal);
        }
    }

    fn empty_quest_hub_was_checked(&self, map: u32, point: Vec3) -> bool {
        self.empty_quest_checked_hubs.iter().any(|hub| {
            hub.map == map
                && hub.point.distance(point)
                    <= wow_policy::questing::static_hints::QUEST_HUB_RADIUS_YARDS
        })
    }

    fn try_empty_quest_hub(&mut self, now: Instant) -> bool {
        if !self.empty_quest_fallback_allowed() {
            self.empty_quest_hub_goal = None;
            return false;
        }
        if !self.state.mission.permissions.contains(PermissionSet::MOVE)
            || self.state.authoritative.position.moving
            || self
                .last_empty_quest_hub_end
                .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(60))
        {
            return false;
        }
        let Some(player) = self.active_mover_position() else {
            return false;
        };
        let goal = self
            .empty_quest_hub_goal
            .filter(|goal| goal.map == player.map);
        let Some(goal) = goal.or_else(|| {
            if self.empty_quest_discovery_trips >= EMPTY_QUEST_DISCOVERY_TRIP_LIMIT {
                return None;
            }
            let state = &self.state.authoritative;
            let hint = wow_policy::questing::static_hints::nearby_quest_hub(
                player.map, player.point, state.capabilities.class_id, |hint| {
                    self.quest_starter_hint_is_eligible(player.map, hint, now)
                        && !self.empty_quest_hub_was_checked(player.map, hint.location)
                        && !self.quest_start_search_attempts.contains(&quest_start_search_point_key(player.map, hint.location))
                })?;
            tracing::info!(lane=?self.state.lane, giver=?hint.giver_name, distance=hint.distance, "empty quest journal selected a mapped quest hub");
            Some(WorldPosition { point: hint.location, orientation: 0., ..player })
        }) else { return false };
        if self.empty_quest_hub_goal != Some(goal) {
            self.record_empty_quest_discovery_trip();
        }
        self.empty_quest_hub_goal = Some(goal);
        let work = self.set_work(QuestWorkKey::AcquireQuest { quest: None });
        self.queue_world_movement(
            goal,
            QUEST_START_ARRIVAL_RANGE,
            Some(GameplayCommand::QueryQuestGivers),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::EmptyQuestHub,
        );
        true
    }

    async fn start_empty_quest_pull(
        &mut self,
        target: EntityId,
        now: Instant,
        reason: &'static str,
    ) -> bool {
        self.last_empty_quest_pull = Some(now);
        self.diagnostic(DiagnosticStream::Transition, "quest_empty_journal_pull",
            serde_json::json!({"target":target,"reason":reason,"cooldown_ms":QUEST_EMPTY_PULL_INTERVAL.as_millis()}));
        self.dispatch_quest_semantic(
            GameplayCommand::Attack(target),
            self.combat_pending(target, Duration::from_secs(8)),
        )
        .await
    }

    fn empty_quest_fallback_allowed(&self) -> bool {
        let state = &self.state.authoritative;
        if !matches!(self.state.mission.intent, MissionIntent::Quest)
            || !self
                .state
                .mission
                .permissions
                .contains(PermissionSet::COMBAT)
            || !state.session.in_world
            || !state.quests.journal_authoritative
            || !state.quests.active.is_empty()
            || !state.quests.turn_in.is_empty()
            || !state.quests.offers.is_empty()
            || state.group.lifecycle != wow_state::group::GroupLifecycle::Solo
            || state.group.roster_identity.is_some()
            || !state.group.members.is_empty()
            || self.player_life_status() != PlayerLifeStatus::Alive
            || !self.player_is_on_foot()
            || state.control.mover.is_some()
            || state.transport.attached == Some(true)
        {
            return false;
        }
        self.authoritative_player_id()
            .and_then(|id| state.entities.0.get(&id))
            .is_some_and(|entity| entity.in_combat() == Some(false) && entity.level.is_some())
    }

    fn empty_quest_service_near(&self, position: WorldPosition, radius: f32) -> bool {
        use wow_state::entities::EntityKind;
        let state = &self.state.authoritative;
        state.entities.0.values().any(|unit| {
            !unit.hostile
                && unit.kind == EntityKind::Unit
                && (unit.npc_flags != Some(0) || state.quests.giver_status.contains_key(&unit.id))
                && unit.position.is_some_and(|p| {
                    p.map == position.map && position.point.distance(p.point) <= radius
                })
        })
    }

    fn try_empty_quest_field(&mut self, now: Instant) -> bool {
        if !self.empty_quest_fallback_allowed()
            || !self.state.mission.permissions.contains(PermissionSet::MOVE)
            || self.state.authoritative.position.moving
            || self
                .last_empty_quest_field
                .is_some_and(|at| now.saturating_duration_since(at) < QUEST_EMPTY_FIELD_INTERVAL)
        {
            return false;
        }
        let Some(player) = self.active_mover_position() else {
            return false;
        };
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let target = wow_policy::missions::grind::select_grind_target(
            &snapshot,
            QUEST_EMPTY_FIELD_HORIZON,
            |target| {
                target.level.is_some()
                    && target.health.is_some_and(|(health, _)| health > 0)
                    && target.position.is_some_and(|position| {
                        player.point.distance(position.point) > 4.
                            && (position.point.z - player.point.z).abs() <= 12.
                            && !self
                                .empty_quest_service_near(position, QUEST_EMPTY_SERVICE_RADIUS + 4.)
                    })
            },
        );
        let Some((target, position)) = target.and_then(|id| {
            self.state
                .authoritative
                .entities
                .0
                .get(&id)?
                .position
                .map(|p| (id, p))
        }) else {
            return false;
        };
        self.last_empty_quest_field = Some(now);
        let work = self.set_work(QuestWorkKey::AcquireQuest { quest: None });
        self.diagnostic(
            DiagnosticStream::Transition,
            "quest_empty_journal_field_move",
            serde_json::json!({"target":target,"destination":position,"reason":"local_quest_leads_exhausted"}),
        );
        // Only move into observation range. Never resume an attack from an old target snapshot.
        self.queue_world_movement(
            position,
            3.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::EmptyQuestField(target),
        );
        if let Some(movement) = self.pending_movement.as_mut() {
            movement.operation_budget = Duration::from_secs(25);
        }
        true
    }

    fn empty_quest_pull_target(&self, now: Instant) -> Option<EntityId> {
        let state = &self.state.authoritative;
        if state.position.moving {
            return None;
        }
        self.empty_quest_contact(&Snapshot::from_state(state), now)
    }

    fn empty_quest_contact(&self, snapshot: &Snapshot, now: Instant) -> Option<EntityId> {
        if !self.empty_quest_fallback_allowed()
            || self
                .last_empty_quest_pull
                .is_some_and(|at| now.saturating_duration_since(at) < QUEST_EMPTY_PULL_INTERVAL)
        {
            return None;
        }
        let player = self.active_mover_position()?;
        if self.empty_quest_service_near(player, QUEST_EMPTY_SERVICE_RADIUS) {
            return None;
        }

        wow_policy::missions::grind::select_grind_target(snapshot, 4., |target| {
            let action = GameplayCommand::Attack(target.id);
            target.level.is_some()
                && target.health.is_some_and(|(current, _)| current > 0)
                && target
                    .position
                    .is_some_and(|p| (p.point.z - player.point.z).abs() <= 1.5)
                && !self.los_blocked.contains(&target.id)
                && crate::action::spatial::is_in_range(snapshot, &action) == Some(true)
                && crate::action::spatial::movement_requirement(snapshot, &action).is_none()
                && crate::action::spatial::facing_requirement(snapshot, &action).is_none()
        })
    }

    fn quest_discovery_giver_distance(&self, giver: EntityId) -> Option<f32> {
        let player = self.active_mover_position()?;
        let position = self.state.authoritative.entities.0.get(&giver)?.position?;
        let distance = Yards::between(player.point, position.point)?.0;
        (position.map == player.map && (position.point.z - player.point.z).abs() <= 3.)
            .then_some(distance)
    }

    /// A matched live spawn beats a catalog hint. Missing/unknown status
    /// still warrants discovery; it does not establish that there is an offer.
    fn quest_starter_hint_is_eligible(
        &self,
        map: u32,
        hint: &wow_policy::questing::static_hints::QuestStartLocation,
        now: Instant,
    ) -> bool {
        use wow_infra::world_knowledge::KnowledgeEntityKind;
        use wow_state::entities::EntityKind;
        let state = &self.state.authoritative;
        if state.quests.active.contains_key(&hint.quest_id)
            || state.quests.completed.contains(&hint.quest_id)
        {
            return false;
        }
        let kind = match hint.giver_kind {
            KnowledgeEntityKind::Creature => EntityKind::Unit,
            KnowledgeEntityKind::GameObject => EntityKind::GameObject,
        };
        let mut matched = false;
        for entity in state.entities.0.values() {
            if entity.kind != kind
                || entity.entry != hint.giver_entry_id
                || !entity.position.is_some_and(|position| {
                    position.map == map && position.point.distance(hint.location) <= 4.
                })
            {
                continue;
            }
            matched = true;
            if self
                .giver_retry_after
                .get(&entity.id)
                .is_some_and(|(_, until)| *until > now)
            {
                continue;
            }
            if !self.quest_discovery_giver_has_no_offer(entity.id) {
                return true;
            }
        }
        !matched
    }

    fn quest_discovery_giver_has_no_offer(&self, giver: EntityId) -> bool {
        self.empty_quest_givers.contains(&giver)
            || self
                .state
                .authoritative
                .quests
                .giver_status
                .get(&giver)
                .is_some_and(|&status| {
                    status <= 10 && !wow_state::quests::quest_giver_has_available_quest(status)
                })
    }

    fn quest_discovery_giver_is_available(&self, giver: EntityId, now: Instant) -> bool {
        !self.quest_discovery_giver_has_no_offer(giver)
            && self
                .state
                .authoritative
                .quests
                .giver_status
                .get(&giver)
                .is_some_and(|&status| wow_state::quests::quest_giver_has_available_quest(status))
            && !self
                .giver_retry_after
                .get(&giver)
                .is_some_and(|(_, until)| *until > now)
    }

    fn nearby_quest_discovery_giver(&self, now: Instant) -> Option<(EntityId, u8)> {
        self.quest_discovery_giver_within(now, QUEST_DISCOVERY_STATUS_RADIUS)
    }

    fn quest_discovery_giver_within(&self, now: Instant, radius: f32) -> Option<(EntityId, u8)> {
        let player = self.active_mover_position()?;
        self.state
            .authoritative
            .quests
            .giver_status
            .iter()
            .filter_map(|(&giver, &status)| {
                if !self.quest_discovery_giver_is_available(giver, now) {
                    return None;
                }
                let distance = self.quest_discovery_giver_distance(giver)?;
                let position = self.state.authoritative.entities.0.get(&giver)?.position?;
                let rank = self
                    .quest_discovery_sweep
                    .map_or(1, |sweep| sweep.rank(player, position.point, now));
                (distance <= radius).then_some((giver, status, distance, rank))
            })
            .min_by(|a, b| {
                a.3.cmp(&b.3)
                    .then_with(|| a.2.total_cmp(&b.2))
                    .then_with(|| a.0.cmp(&b.0))
            })
            .map(|(giver, status, _, _)| (giver, status))
    }

    fn quest_definition_deferred(&self, quest: u32, now: Instant) -> bool {
        !self
            .state
            .authoritative
            .quests
            .definitions
            .contains_key(&quest)
            && self
                .quest_definition_retry
                .get(&quest)
                .is_some_and(|&(attempts, until)| {
                    attempts >= QUEST_DEFINITION_ATTEMPTS || now < until
                })
    }

    #[cfg(test)]
    async fn tick_incomplete_quest(&mut self, quest: u32) -> bool {
        self.tick_selected_quest(quest, None).await
    }

    async fn tick_selected_quest(&mut self, quest: u32, source: Option<EntityId>) -> bool {
        if !self
            .state
            .authoritative
            .quests
            .definitions
            .contains_key(&quest)
        {
            if self.quest_definition_deferred(quest, Instant::now()) {
                self.waiting(
                    "quest definition deferred pending new authoritative evidence or retry".into(),
                );
                return true;
            }
            self.set_work(QuestWorkKey::QueryDefinition { quest });
            tracing::info!(lane=?self.state.lane, quest, "quest scheduler requesting authoritative quest definition");
            let running = self
                .propose_command(GameplayCommand::QueryQuest { quest }, true)
                .await;
            if self.last_dispatch == DispatchOutcome::Sent {
                let attempts = self
                    .quest_definition_retry
                    .get(&quest)
                    .map_or(1, |(attempts, _)| attempts.saturating_add(1));
                let delay = Duration::from_secs(if attempts == 1 { 5 } else { 20 });
                self.quest_definition_retry
                    .insert(quest, (attempts, Instant::now() + delay));
                self.diagnostic(
                    DiagnosticStream::Transition, "progress_recovery",
                    serde_json::json!({"activity":"quest_definition","quest":quest,"action":"defer_definition",
                        "attempts":attempts,"retry_ms":(attempts<QUEST_DEFINITION_ATTEMPTS).then(||delay.as_millis())}),
                );
            }
            return running;
        }
        if let Some(lesson) = taming::TamingLesson::for_quest(quest) {
            // A lesson is bounded to one check/attempt and may need the player
            // to supply a missing prerequisite. Keep other journal work runnable.
            self.defer_quest_prerequisite(quest);
            return self.tick_hunter_taming(quest, lesson).await;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if quest == FROSTMANE_HOLD_QUEST_ID
            && wow_policy::questing::frostmane::kills_confirmed(&snapshot)
        {
            return self.tick_frostmane_exploration(&snapshot).await;
        }
        let now = Instant::now();
        self.combat_target_retry_after
            .retain(|_, retry_after| *retry_after > now);
        let excluded = self.quest_objective_exclusions(quest, now);
        let mut resolution = resolve_for_source(&snapshot, quest, &excluded, source);
        if let ObjectiveResolution::SearchArea {
            objective,
            destination,
            alternatives,
            source: "server-poi",
        } = &mut resolution
        {
            let grounded = self
                .movement_controller
                .as_ref()
                .and_then(|controller| controller.project_grounded_map_marker(*destination).ok());
            let poi_exhausted = grounded.is_none_or(|point| {
                self.static_search_hints_exhausted(
                    (quest, *objective, 0),
                    point.map,
                    &[point.point],
                )
            });
            if poi_exhausted {
                let fallback = wow_policy::questing::objectives::resolve_without_poi(
                    &snapshot, quest, &excluded,
                );
                if !matches!(fallback, ObjectiveResolution::NoSupportedObjective) {
                    resolution = fallback;
                } else if let Some(grounded) = grounded {
                    *destination = grounded;
                    *alternatives = vec![grounded];
                } else {
                    self.defer_quest_prerequisite(quest);
                    self.waiting(format!(
                        "quest {quest} has no validated ground marker or usable authored hint"
                    ));
                    return true;
                }
            } else if let Some(grounded) = grounded {
                *destination = grounded;
                *alternatives = vec![grounded];
            }
        }
        match resolution {
            ObjectiveResolution::WaitingForDefinition => {
                self.waiting(format!(
                    "quest {quest} is waiting for authoritative definition"
                ));
                true
            }
            ObjectiveResolution::GroundedCreature { objective, target } => {
                self.set_work(QuestWorkKey::CombatObjective {
                    quest,
                    objective,
                    target,
                });
                tracing::info!(lane=?self.state.lane, quest, objective, ?target, "quest scheduler grounded creature objective from live object state");
                return self.dispatch_combat_target(target, false).await;
            }
            ObjectiveResolution::GroundedGameObject { objective, target } => {
                self.set_work(QuestWorkKey::InteractObjective {
                    quest,
                    objective,
                    target,
                });
                if !self.interaction_ready(quest, target) {
                    return true;
                }
                tracing::info!(lane=?self.state.lane, quest, objective, ?target, "quest scheduler grounded game-object objective from live object state");
                let baseline_progress = self.quest_objective_progress(quest, objective);
                return self
                    .dispatch_quest_semantic(
                        GameplayCommand::UseGameObject(target),
                        PendingQuestAction::QuestObjectUse {
                            quest,
                            target,
                            objective: Some(objective),
                            item: None,
                            baseline_progress,
                            baseline_count: 0,
                            started: Instant::now(),
                        },
                    )
                    .await;
            }
            ObjectiveResolution::GroundedScriptedItemUse {
                objective,
                target,
                item,
                spell,
                cast_count,
            } => {
                self.set_work(QuestWorkKey::InteractObjective {
                    quest,
                    objective,
                    target,
                });
                let Some(instance) = self
                    .state
                    .authoritative
                    .inventory
                    .usable_instance(item)
                    .cloned()
                else {
                    self.waiting(format!("quest {quest} needs usable item {item} for scripted objective, but no authoritative backpack slot/GUID is known"));
                    return true;
                };
                match wow_policy::questing::objectives::item_use_metadata_status(
                    &snapshot, item, spell,
                ) {
                    wow_policy::questing::objectives::ItemUseMetadataStatus::Missing => {
                        if !self.queried_item_templates.contains(&item) {
                            tracing::info!(lane=?self.state.lane, quest, item, spell, "requesting item metadata before quest item use");
                            return self.query_item_template_once(item).await;
                        }
                        self.waiting(format!("quest {quest} is waiting for authoritative metadata for item {item} before use"));
                        return true;
                    }
                    wow_policy::questing::objectives::ItemUseMetadataStatus::Mismatch {
                        observed_spell,
                    } => {
                        self.waiting(format!("quest {quest} will not use item {item}: authoritative template spell {observed_spell} does not match grounded quest spell {spell}"));
                        return true;
                    }
                    wow_policy::questing::objectives::ItemUseMetadataStatus::Matches => {}
                }
                tracing::info!(lane=?self.state.lane, quest, objective, ?target, item, spell, slot=instance.backpack_slot, "quest scheduler using scripted targeted quest item");
                return self
                    .dispatch_quest_semantic(
                        GameplayCommand::UseItemInstance {
                            item,
                            item_guid: instance.guid,
                            backpack_slot: instance.backpack_slot,
                            spell,
                            target: Some(target),
                            cast_count,
                        },
                        self.pending_quest_credit(quest, objective, target, "scripted item use"),
                    )
                    .await;
            }
            ObjectiveResolution::GroundedQuestSpell {
                objective,
                target,
                spell,
                name,
            } => {
                self.set_work(QuestWorkKey::InteractObjective {
                    quest,
                    objective,
                    target,
                });
                let now_ms = Millis::wall_clock_now().0;
                if let Err(reason) = wow_policy::combat::readiness::check_spell_readiness(
                    &snapshot,
                    spell,
                    Some(target),
                    now_ms,
                ) {
                    self.waiting(format!(
                        "quest {quest} is waiting for {name} ({spell}): {reason:?}"
                    ));
                    return true;
                }
                tracing::info!(lane=?self.state.lane, quest, objective, ?target, spell, %name, "quest scheduler casting required spell on quest target");
                return self
                    .dispatch_quest_semantic(
                        GameplayCommand::Cast {
                            spell,
                            target: Some(target),
                        },
                        self.pending_quest_credit(quest, objective, target, name),
                    )
                    .await;
            }
            ObjectiveResolution::QuestSpellUnavailable {
                objective,
                target,
                name,
            } => {
                self.set_work(QuestWorkKey::InteractObjective {
                    quest,
                    objective,
                    target,
                });
                self.defer_quest_prerequisite(quest);
                self.waiting(format!("quest {quest} needs {name} for target {target}, but the spell is not in the observed spellbook"));
                true
            }
            ObjectiveResolution::GroundedControlledSpell {
                objective,
                target,
                spell,
            } => {
                self.set_work(QuestWorkKey::InteractObjective {
                    quest,
                    objective,
                    target,
                });
                tracing::info!(lane=?self.state.lane, quest, objective, ?target, spell, mover=?self.state.authoritative.control.mover, "quest scheduler using observed controlled-unit ability for objective");
                return self
                    .dispatch_quest_semantic(
                        GameplayCommand::VehicleCast {
                            spell,
                            target: Some(target),
                        },
                        self.pending_quest_credit(
                            quest,
                            objective,
                            target,
                            "controlled quest ability",
                        ),
                    )
                    .await;
            }
            ObjectiveResolution::GroundedQuestTool {
                target,
                activation_spell,
            } => {
                self.set_work(QuestWorkKey::InteractObjective {
                    quest,
                    objective: usize::MAX,
                    target,
                });
                if !self.interaction_ready(quest, target) {
                    return true;
                }
                tracing::info!(lane=?self.state.lane, quest, ?target, ?activation_spell, "quest scheduler activating live quest-bound control object");
                let command = activation_spell
                    .map(|spell| GameplayCommand::CastGameObject {
                        spell,
                        target,
                        report_use: true,
                    })
                    .unwrap_or(GameplayCommand::UseGameObject(target));
                let pending = PendingQuestAction::ControlActivation {
                    target,
                    started: Instant::now(),
                };
                return self.dispatch_quest_semantic(command, pending).await;
            }
            ObjectiveResolution::QuestToolSearch { destination } => {
                let work = self.set_work(QuestWorkKey::TravelToObjective {
                    quest,
                    objective: usize::MAX,
                    destination,
                });
                if self.active_mover_position().is_some_and(|player| {
                    player.map == destination.map
                        && quest_tool_search_arrived(player.point, destination.point)
                }) {
                    self.waiting(format!("quest {quest} reached quest-control search area; waiting for live authoritative control object"));
                    return true;
                }
                tracing::info!(lane=?self.state.lane, quest, work_id=?work.id, map=destination.map, x=destination.point.x, y=destination.point.y, "quest scheduler traveling to quest-bound control object search area");
                self.queue_movement(
                    destination.point,
                    QUEST_TOOL_SEARCH_RANGE,
                    None,
                    PlanOrigin::SystemPolicy,
                    work,
                    MovementPurpose::SearchArea,
                );
                true
            }
            ObjectiveResolution::GroundedItemCreature { item, target, dead } => {
                self.set_work(QuestWorkKey::CollectItem { quest, item });
                if dead {
                    if self.loot_lifecycle.closure_uncertain() {
                        self.defer_quest_prerequisite(quest);
                        self.waiting("quest loot deferred while a previous bot loot close remains unconfirmed".into());
                        return true;
                    }
                    tracing::info!(lane=?self.state.lane, quest, item, ?target, "quest scheduler looting grounded quest-item source");
                    let baseline_count = self.quest_item_count(item);
                    return self
                        .dispatch_quest_semantic(
                            GameplayCommand::Loot(target),
                            PendingQuestAction::Loot {
                                item,
                                target,
                                baseline_count,
                                baseline_generation: self
                                    .state
                                    .authoritative
                                    .inventory
                                    .bot_loot_generation,
                                started: Instant::now(),
                            },
                        )
                        .await;
                }
                tracing::info!(lane=?self.state.lane, quest, item, ?target, "quest scheduler engaging grounded quest-item source through shared combat selector");
                return self.dispatch_combat_target(target, false).await;
            }
            ObjectiveResolution::GroundedItemGameObject { item, target } => {
                self.set_work(QuestWorkKey::CollectItem { quest, item });
                if !self.interaction_ready(quest, target) {
                    return true;
                }
                tracing::info!(lane=?self.state.lane, quest, item, ?target, "quest scheduler using grounded game-object quest-item source");
                let baseline_count = self.quest_item_count(item);
                return self
                    .dispatch_quest_semantic(
                        quest_item_gameobject_open_command(target),
                        PendingQuestAction::QuestObjectUse {
                            quest,
                            target,
                            objective: None,
                            item: Some(item),
                            baseline_progress: 0,
                            baseline_count,
                            started: Instant::now(),
                        },
                    )
                    .await;
            }
            ObjectiveResolution::SearchArea {
                objective,
                mut destination,
                alternatives,
                source,
            } => {
                let key = (quest, objective, 0);
                let cross_map = self
                    .active_mover_position()
                    .is_some_and(|mover| mover.map != destination.map);
                if cross_map && source != "server-poi" {
                    let Some(controller) = self.movement_controller.as_ref() else {
                        self.search_retry_after
                            .insert(key, Instant::now() + QUEST_SEARCH_RETRY_DELAY);
                        self.waiting(format!("quest {quest} travel goal is on map {}; navigation controller is unavailable", destination.map));
                        return true;
                    };
                    match controller.project_grounded_waypoint(destination) {
                        Ok(projected) => {
                            destination = projected;
                        }
                        Err(error) => {
                            self.search_retry_after
                                .insert(key, Instant::now() + QUEST_WAYPOINT_RETRY_DELAY);
                            self.waiting(format!("quest {quest} destination is not a validated ground point: {error:?}"));
                            return true;
                        }
                    }
                }
                let work = self.set_work(QuestWorkKey::TravelToObjective {
                    quest,
                    objective,
                    destination,
                });
                if cross_map {
                    if self
                        .next_quest_search_destination(
                            key,
                            destination.map,
                            &[destination.point],
                            None,
                        )
                        .is_some()
                    {
                        self.queue_world_movement(
                            destination,
                            QUEST_SEARCH_ARRIVAL_RANGE,
                            None,
                            PlanOrigin::SystemPolicy,
                            work,
                            MovementPurpose::SearchArea,
                        );
                    } else {
                        self.waiting(format!("quest {quest} objective {objective} is waiting to retry its transport route"));
                    }
                    return true;
                }
                let current_pos = self.active_mover_position().map(|position| position.point);
                let arrived = current_pos
                    .is_some_and(|position| quest_search_arrived(position, destination.point));
                let (candidates, travel_only) = objective_search_candidates(
                    alternatives
                        .into_iter()
                        .map(|position| position.point)
                        .collect(),
                    current_pos.unwrap_or(destination.point),
                    destination.point,
                );
                if !travel_only {
                    let reached = current_pos.and_then(|point| {
                        candidates
                            .iter()
                            .copied()
                            .find(|candidate| quest_search_arrived(point, *candidate))
                    });
                    self.remember_search_anchor(
                        key,
                        reached
                            .or_else(|| arrived.then_some(destination.point))
                            .map(|point| WorldPosition {
                                point,
                                ..destination
                            }),
                        &candidates,
                        self.quest_objective_progress(quest, objective),
                    );
                }
                let Some(destination) = self.next_quest_search_destination(
                    key,
                    destination.map,
                    &candidates,
                    arrived.then_some(destination.point),
                ) else {
                    if !travel_only
                        && self.static_search_hints_exhausted(key, destination.map, &candidates)
                        && self.try_local_exploration(key, work)
                    {
                        return true;
                    }
                    let reason = if travel_only {
                        "is waiting to retry its distant waypoint"
                    } else {
                        "has no new usable search hint; waiting for fresh evidence"
                    };
                    self.waiting(format!("quest {quest} objective {objective} {reason}"));
                    return true;
                };
                tracing::info!(lane=?self.state.lane, quest, objective, work_id=?work.id, %source, x=destination.x, y=destination.y, "quest scheduler starting bounded objective-area travel");
                self.queue_search_movement(destination, work).await;
                true
            }
            ObjectiveResolution::ItemCollection {
                item,
                required,
                current,
                destinations,
            } => {
                let work = self.set_work(QuestWorkKey::CollectItem { quest, item });
                let key = (quest, usize::MAX, item);
                self.refresh_item_search_progress(key, current);
                let active_position = self.active_mover_position();
                let current_pos = active_position.map(|position| position.point);
                let candidates = bounded_candidates_within(
                    destinations
                        .into_iter()
                        .filter(|position| {
                            active_position.is_some_and(|active| active.map == position.map)
                        })
                        .map(|position| position.point)
                        .collect(),
                    current_pos.unwrap_or_default(),
                    QUEST_ITEM_SOURCE_SEARCH_RADIUS,
                );
                let reached_destination = current_pos.and_then(|position| {
                    candidates
                        .iter()
                        .copied()
                        .filter(|point| quest_search_arrived(position, *point))
                        .min_by(|a, b| position.distance(*a).total_cmp(&position.distance(*b)))
                });
                self.remember_search_anchor(
                    key,
                    active_position
                        .zip(reached_destination)
                        .map(|(player, point)| WorldPosition { point, ..player }),
                    &candidates,
                    current,
                );
                let Some(destination) = active_position.and_then(|position| {
                    self.next_quest_search_destination(
                        key,
                        position.map,
                        &candidates,
                        reached_destination,
                    )
                }) else {
                    if active_position.is_some_and(|position| {
                        self.static_search_hints_exhausted(key, position.map, &candidates)
                    }) && self.try_local_exploration(key, work)
                    {
                        return true;
                    }
                    self.waiting(format!("quest {quest} item {item} has no new usable source hint; waiting for fresh evidence"));
                    return true;
                };
                if reached_destination != Some(destination) {
                    tracing::info!(lane=?self.state.lane, quest, item, current, required, work_id=?work.id, x=destination.x, y=destination.y, "quest item objective using AzerothCore loot-source search hint");
                    self.queue_search_movement(destination, work).await;
                }
                true
            }
            ObjectiveResolution::NoSupportedObjective => {
                // Let another actionable quest run while this one waits for
                // journal progress or evidence about an unsupported objective.
                self.defer_quest_prerequisite(quest);
                self.waiting(format!("quest {quest} has no remaining supported objective in the authoritative definition"));
                true
            }
        }
    }

    fn quest_objective_exclusions(&self, quest: u32, now: Instant) -> BTreeSet<(usize, EntityId)> {
        let mut excluded: BTreeSet<(usize, EntityId)> = self
            .credited_quest_targets
            .iter()
            .filter_map(|(credited_quest, objective, target)| {
                (*credited_quest == quest).then_some((*objective, *target))
            })
            .collect();
        excluded.extend(
            self.looted_corpses
                .iter()
                .map(|target| (usize::MAX, *target)),
        );
        excluded.extend(
            self.loot_retry_after
                .iter()
                .filter_map(|(target, (_, retry_after))| {
                    retry_after
                        .is_none_or(|deadline| now < deadline)
                        .then_some((usize::MAX, *target))
                }),
        );
        excluded.extend(
            self.combat_target_retry_after
                .iter()
                .filter_map(|(&target, &deadline)| {
                    (deadline > now).then_some((usize::MAX, target))
                }),
        );
        excluded
    }

    fn observed_quest_reward_giver(&self, quest: u32) -> Option<(EntityId, u8)> {
        self.quest_reward_giver(quest, true)
    }

    fn quest_reward_giver(&self, quest: u32, allow_custom_hint: bool) -> Option<(EntityId, u8)> {
        use wow_infra::world_knowledge::KnowledgeEntityKind;
        use wow_state::entities::EntityKind;

        let player = self.active_mover_position()?;
        let quests = &self.state.authoritative.quests;
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let mut known_turn_ins = catalog
            .world()
            .quest_turn_ins
            .iter()
            .filter(|giver| giver.quest_id == quest)
            .peekable();
        let catalog_knows_quest = known_turn_ins.peek().is_some();
        if !catalog_knows_quest && !allow_custom_hint {
            return None;
        }
        let mut nearby = quests.giver_status.iter().filter_map(|(&guid, &status)| {
            if !wow_state::quests::quest_giver_has_reward(status) {
                return None;
            }
            let entity = self.state.authoritative.entities.0.get(&guid)?;
            let position = entity.position?;
            let kind = match entity.kind {
                EntityKind::Unit => KnowledgeEntityKind::Creature,
                EntityKind::GameObject => KnowledgeEntityKind::GameObject,
                _ => return None,
            };
            (position.map == player.map).then_some(())?;
            let distance = Yards::between(player.point, position.point)?;
            if catalog_knows_quest
                && !known_turn_ins
                    .clone()
                    .any(|giver| giver.giver_entry_id == entity.entry && giver.giver_kind == kind)
            {
                return None;
            }
            Some((guid, status, distance.0))
        });
        if catalog_knows_quest {
            nearby
                .min_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.0.cmp(&b.0)))
                .map(|(guid, status, _)| (guid, status))
        } else {
            // Generic reward markers are not quest-specific. Preserve the
            // custom-quest fallback only when neither side is ambiguous.
            let unique_completed = quests
                .active
                .iter()
                .filter(|(_, progress)| progress.complete);
            if unique_completed.count() != 1 {
                return None;
            }
            let (guid, status, _) = nearby.next()?;
            nearby.next().is_none().then_some((guid, status))
        }
    }

    async fn tick_complete_quest(&mut self, quest: u32) -> bool {
        self.set_work(QuestWorkKey::TurnIn { quest });
        if let Some(dialog) = self.state.authoritative.quests.turn_in.get(&quest).cloned() {
            if !self.interaction_ready(quest, dialog.giver) {
                return true;
            }
            match dialog.stage {
                wow_state::quests::QuestTurnInStage::RequestItems { can_complete: true } => {
                    tracing::info!(lane=?self.state.lane, quest, giver=?dialog.giver, "quest turn-in requesting reward after required-items confirmation");
                    return self
                        .propose_command(
                            GameplayCommand::RequestQuestReward {
                                quest,
                                giver: dialog.giver,
                            },
                            true,
                        )
                        .await;
                }
                wow_state::quests::QuestTurnInStage::RequestItems {
                    can_complete: false,
                } => {
                    self.waiting(format!("quest {quest} turn-in dialog reports required items or money are still incomplete"));
                    return true;
                }
                wow_state::quests::QuestTurnInStage::OfferReward { reward_items } => {
                    let snapshot = Snapshot::from_state(&self.state.authoritative);
                    if self
                        .reward_metadata_waiting
                        .is_none_or(|(pending_quest, _)| pending_quest != quest)
                    {
                        self.reward_metadata_waiting = Some((quest, Instant::now()));
                    }
                    let missing = wow_policy::questing::rewards::missing_score_metadata(
                        &snapshot,
                        &reward_items,
                    );
                    let started = self.reward_metadata_waiting.expect("initialized above").1;
                    let within_wait =
                        started.elapsed() < wow_policy::questing::rewards::metadata_wait();
                    if within_wait {
                        if let Some(item) = missing
                            .iter()
                            .copied()
                            .find(|item| !self.queried_item_templates.contains(item))
                        {
                            tracing::debug!(lane=?self.state.lane, quest, item, "requesting item metadata to compare quest rewards");
                            return self.query_item_template_once(item).await;
                        }
                        if !missing.is_empty() {
                            self.waiting(format!(
                                "quest {quest} is waiting for item metadata to compare reward choices"
                            ));
                            return true;
                        }
                    }
                    if !missing.is_empty() {
                        tracing::warn!(lane=?self.state.lane, quest, missing_items=?missing, "quest reward metadata wait expired; selecting from available scores");
                    }
                    let reward =
                        wow_policy::questing::rewards::best_reward_index(&snapshot, &reward_items);
                    tracing::info!(lane=?self.state.lane, quest, giver=?dialog.giver, reward, reward_items=?reward_items, "quest turn-in selected a reward from authoritative offer data");
                    self.reward_metadata_waiting = None;
                    return self
                        .propose_command(
                            GameplayCommand::ChooseQuestReward {
                                quest,
                                giver: dialog.giver,
                                reward,
                            },
                            true,
                        )
                        .await;
                }
            }
        }
        let reward_giver = self.observed_quest_reward_giver(quest);
        if let Some((giver, status)) = reward_giver
            && (!self.active_mover_position().is_some_and(|player| {
                self.turn_in_search_failures
                    .get(&quest)
                    .is_some_and(|failure| {
                        failure.origin.map == player.map && failure.retry.is_some()
                    })
            }) || Self::can_interact_here(
                &Snapshot::from_state(&self.state.authoritative),
                &GameplayCommand::TurnInQuest { quest, giver },
            ))
        {
            if !self.interaction_ready(quest, giver) {
                return true;
            }
            tracing::info!(lane=?self.state.lane, quest, ?giver, status, "quest scheduler opening authoritative turn-in giver");
            return self
                .propose_command(GameplayCommand::TurnInQuest { quest, giver }, true)
                .await;
        }
        if let Some(player) = self.active_mover_position() {
            if self
                .turn_in_search_failures
                .get(&quest)
                .and_then(|failure| failure.retry.as_ref())
                .is_some_and(|retry| {
                    retry.goal.map == player.map
                        && turn_in_search_arrived(player.point, retry.goal.point)
                })
            {
                self.turn_in_search_failures.remove(&quest);
            }
            if self.queue_due_turn_in_retry(quest, player, Instant::now()) {
                return true;
            }
            if self.turn_in_search_hint_blocked(quest, player) {
                self.waiting(format!(
                    "quest {quest} turn-in search hint has no route from this area; waiting for a live reward giver or a new position"
                ));
                if self
                    .last_turn_in_search_query
                    .is_none_or(|(queried_quest, at)| {
                        queried_quest != quest || at.elapsed() >= Duration::from_secs(10)
                    })
                {
                    self.last_turn_in_search_query = Some((quest, Instant::now()));
                    return self
                        .propose_command(GameplayCommand::QueryQuestGivers, true)
                        .await;
                }
                return true;
            }
            if let Some(destination) =
                wow_policy::questing::static_hints::nearest_turn_in(quest, player.map, player.point)
            {
                if turn_in_search_arrived(player.point, destination) {
                    self.waiting(format!("quest {quest} reached turn-in search area; waiting for live authoritative reward giver"));
                    if self
                        .last_turn_in_search_query
                        .is_none_or(|(queried_quest, at)| {
                            queried_quest != quest || at.elapsed() >= Duration::from_secs(10)
                        })
                    {
                        self.last_turn_in_search_query = Some((quest, Instant::now()));
                        return self
                            .propose_command(GameplayCommand::QueryQuestGivers, true)
                            .await;
                    }
                    return true;
                }
                let work = self.current_work.clone().expect("turn-in work exists");
                tracing::info!(lane=?self.state.lane, quest, work_id=?work.id, x=destination.x, y=destination.y, "quest scheduler using AzerothCore turn-in search hint");
                self.queue_movement(
                    destination,
                    TURN_IN_SEARCH_RANGE,
                    Some(GameplayCommand::QueryQuestGivers),
                    PlanOrigin::SystemPolicy,
                    work,
                    MovementPurpose::SearchArea,
                );
                if let Some(movement) = self.pending_movement.as_mut() {
                    movement.turn_in_safe_anchor = Some(player);
                }
                return true;
            }
        }
        tracing::debug!(lane=?self.state.lane, quest, "completed quest has no observed reward giver; refreshing quest-giver statuses");
        return self
            .propose_command(GameplayCommand::QueryQuestGivers, true)
            .await;
    }

    fn set_work(&mut self, key: QuestWorkKey) -> QuestWorkRuntime {
        if let Some(work) = &self.current_work
            && work.key == key
        {
            return work.clone();
        }
        let work = QuestWorkRuntime {
            id: QuestWorkId(self.next_work),
            key,
        };
        self.next_work = self.next_work.wrapping_add(1).max(1);
        tracing::info!(lane=?self.state.lane, work_id=?work.id, key=?work.key, "quest semantic work selected");
        self.current_work = Some(work.clone());
        work
    }

    fn clear_quest_search_focus(&mut self, failed_work_id: QuestWorkId) {
        if self
            .current_work
            .as_ref()
            .is_some_and(|work| work.id == failed_work_id)
        {
            self.current_work = None;
        }
    }

    fn fallback_quest_turn_in(&self, now: Instant) -> Option<u32> {
        let player = self.active_mover_position();
        self.state
            .authoritative
            .quests
            .active
            .iter()
            .find(|(quest, progress)| {
                progress.complete
                    && !self
                        .state
                        .authoritative
                        .quests
                        .turn_in
                        .get(quest)
                        .is_some_and(|dialog| {
                            matches!(
                                dialog.stage,
                                wow_state::quests::QuestTurnInStage::RequestItems {
                                    can_complete: false
                                }
                            )
                        })
                    && self
                        .opportunistic_turn_in_after
                        .get(quest)
                        .is_none_or(|&until| until <= now)
                    && !player.is_some_and(|position| {
                        self.turn_in_search_hint_in_failed_area(**quest, position)
                            && !self.can_retry_turn_in_around_danger(**quest, now)
                    })
            })
            .map(|(&quest, _)| quest)
    }

    fn turn_in_search_hint_in_failed_area(&self, quest: u32, player: WorldPosition) -> bool {
        self.turn_in_search_failures
            .get(&quest)
            .is_some_and(|failure| {
                failure.origin.map == player.map
                    && (failure.retry.is_some()
                        || failure.origin.point.distance(player.point)
                            < TURN_IN_SEARCH_RETRY_DISTANCE)
            })
    }

    fn can_retry_turn_in_around_danger(&self, quest: u32, now: Instant) -> bool {
        self.movement_controller
            .as_ref()
            .is_some_and(|controller| controller.has_navigation_data())
            && self
                .turn_in_search_failures
                .get(&quest)
                .and_then(|failure| failure.retry.as_ref())
                .is_some_and(|retry| now >= retry.next_at)
    }

    fn turn_in_search_hint_blocked(&mut self, quest: u32, player: WorldPosition) -> bool {
        if self.turn_in_search_hint_in_failed_area(quest, player) {
            return true;
        }
        self.turn_in_search_failures.remove(&quest);
        false
    }

    fn defer_interrupted_turn_in_search(&mut self, player: WorldPosition) {
        let Some(movement) = self.pending_movement.as_ref() else {
            return;
        };
        let QuestWorkKey::TurnIn { quest } = movement.work.key else {
            return;
        };
        if movement.purpose != MovementPurpose::SearchArea || movement.destination.map != player.map
        {
            return;
        }
        let remembered = turn_in_route::remembered_danger(&self.safety.encounter);
        if movement.turn_in_danger.is_some() {
            let movement = movement.clone();
            self.note_turn_in_detour_failure(quest, &movement);
            if let Some(retry) = self
                .turn_in_search_failures
                .get_mut(&quest)
                .and_then(|failure| failure.retry.as_mut())
                && let Some(points) = remembered
            {
                retry.add_remembered(&points);
            }
            return;
        }
        let from = movement.turn_in_safe_anchor.unwrap_or(player);
        let retry = remembered.map(|remembered| {
            turn_in_route::TurnInRetry::new(
                movement.destination,
                movement.turn_in_safe_anchor,
                remembered,
                Instant::now(),
            )
        });
        if retry.is_some() {
            // Survival still owns the mover until it finishes the retreat.
            self.opportunistic_turn_in_after.remove(&quest);
        }
        self.turn_in_search_failures.insert(
            quest,
            turn_in_route::TurnInSearchFailure {
                origin: from,
                retry,
            },
        );
        self.diagnostic(
            DiagnosticStream::Navigation,
            "quest_turn_in_search_deferred_for_danger",
            serde_json::json!({"quest":quest,"near":from}),
        );
    }

    fn record_search_arrival(&mut self, movement: &PendingMovement) {
        if movement.purpose == MovementPurpose::EmptyQuestHub {
            self.finish_empty_quest_hub(movement.destination);
            return;
        }
        if movement.purpose == MovementPurpose::LocalExploration {
            self.complete_local_candidate(movement, None);
            return;
        }
        if movement.purpose != MovementPurpose::SearchArea {
            return;
        }
        if let QuestWorkKey::TurnIn { quest } = movement.work.key
            && let Some(attempt) = movement.turn_in_danger.as_ref()
        {
            if attempt.mode == turn_in_route::DetourMode::Backtrack {
                if let Some(retry) = self
                    .turn_in_search_failures
                    .get_mut(&quest)
                    .and_then(|failure| failure.retry.as_mut())
                {
                    retry.after_backtrack(Instant::now());
                }
            } else {
                self.turn_in_search_failures.remove(&quest);
            }
            return;
        }
        if matches!(
            &movement.work.key,
            QuestWorkKey::AcquireQuest { quest: None }
        ) {
            if let Some(player) = self.active_mover_position() {
                self.quest_start_search_attempts
                    .insert(quest_start_search_point_key(
                        player.map,
                        movement
                            .quest_starter_hint
                            .as_ref()
                            .map_or(movement.destination.point, |hint| hint.location),
                    ));
            }
            return;
        }
        if let Some(key) =
            resource_search_key(&movement.work.key).or_else(|| quest_search_key(&movement.work.key))
        {
            self.quest_search_visited
                .entry(key)
                .or_default()
                .insert(quest_start_search_point_key(
                    movement.destination.map,
                    movement
                        .quest_starter_hint
                        .as_ref()
                        .map_or(movement.destination.point, |hint| hint.location),
                ));
        }
    }

    fn record_failed_search_destination(&mut self, movement: &PendingMovement) {
        if let QuestWorkKey::TurnIn { quest } = &movement.work.key {
            if movement.turn_in_danger.is_some() {
                self.note_turn_in_detour_failure(*quest, movement);
            } else if let Some(position) = self.active_mover_position() {
                self.record_turn_in_search_failure(*quest, position);
            }
            return;
        }
        if matches!(
            &movement.work.key,
            QuestWorkKey::AcquireQuest { quest: None }
        ) {
            self.quest_start_search_attempts
                .insert(quest_start_search_point_key(
                    movement.destination.map,
                    movement.destination.point,
                ));
            return;
        }
        if let Some(key) =
            resource_search_key(&movement.work.key).or_else(|| quest_search_key(&movement.work.key))
        {
            let now = Instant::now();
            let waypoint =
                quest_start_search_point_key(movement.destination.map, movement.destination.point);
            self.diagnostic(DiagnosticStream::Navigation,"quest_waypoint_deferred",serde_json::json!({"quest":key.0,"objective":key.1,"destination":movement.destination,"retry_ms":QUEST_WAYPOINT_RETRY_DELAY.as_millis()}));
            self.quest_waypoint_retry_after
                .insert((key, waypoint), now + QUEST_WAYPOINT_RETRY_DELAY);
            self.search_retry_after
                .insert(key, now + QUEST_SEARCH_RETRY_DELAY);
        }
    }

    fn record_turn_in_search_failure(&mut self, quest: u32, player: WorldPosition) {
        self.turn_in_search_failures.insert(
            quest,
            turn_in_route::TurnInSearchFailure {
                origin: player,
                retry: None,
            },
        );
    }

    fn defer_unconfirmed_quest_giver(&mut self, giver: EntityId) {
        self.defer_quest_giver(giver);
        if let Some(progress_watchdog::Recovery::DeferGiver { attempts }) = self.observe_progress(
            ProgressActivity::QuestInteraction,
            giver,
            ProgressOutcome::Unconfirmed,
        ) {
            let delay = giver_retry_delay(u8::MAX);
            if let Some((_, deadline)) = self.giver_retry_after.get_mut(&giver) {
                *deadline = Instant::now() + delay;
            }
            self.diagnostic(
                DiagnosticStream::Transition,
                "progress_recovery",
                serde_json::json!({"activity":"quest_interaction","entity":giver,"action":"defer_giver","attempts":attempts,"retry_ms":delay.as_millis()}),
            );
        }
    }

    fn defer_quest_giver(&mut self, giver: EntityId) {
        let attempts = self
            .giver_retry_after
            .get(&giver)
            .map_or(1, |(attempts, _)| attempts.saturating_add(1));
        self.giver_retry_after.insert(
            giver,
            (attempts, Instant::now() + giver_retry_delay(attempts)),
        );
    }

    fn quest_objective_progress(&self, quest: u32, objective: usize) -> u32 {
        self.state
            .authoritative
            .quests
            .active
            .get(&quest)
            .and_then(|progress| progress.objectives.get(objective))
            .copied()
            .unwrap_or_default()
    }

    fn collection_work_no_longer_needed(&self, work: &QuestWorkKey) -> bool {
        let QuestWorkKey::CollectItem { quest, item } = *work else {
            return false;
        };
        let quests = &self.state.authoritative.quests;
        let Some(progress) = quests.active.get(&quest) else {
            return true;
        };
        progress.complete
            || quests
                .definitions
                .get(&quest)
                .and_then(|definition| {
                    definition
                        .items
                        .iter()
                        .filter(|objective| objective.item == item)
                        .map(|objective| objective.required)
                        .max()
                })
                .is_some_and(|required| self.quest_item_count(item) >= required)
    }

    fn quest_item_count(&self, item: u32) -> u32 {
        self.state.authoritative.inventory.count(item)
    }

    fn pending_quest_credit(
        &self,
        quest: u32,
        objective: usize,
        target: EntityId,
        label: &'static str,
    ) -> PendingQuestAction {
        PendingQuestAction::QuestCredit {
            quest,
            objective,
            baseline: self.quest_objective_progress(quest, objective),
            target,
            started: Instant::now(),
            label,
        }
    }

    fn defer_quest_interaction(&mut self, quest: u32, target: EntityId) -> (u8, Duration) {
        if !self.interaction_retry_after.contains_key(&(quest, target))
            && self.interaction_retry_after.len() >= MAX_INTERACTION_RETRIES
            && let Some(oldest) = self
                .interaction_retry_after
                .iter()
                .min_by_key(|(_, (_, until))| *until)
                .map(|(key, _)| *key)
        {
            self.interaction_retry_after.remove(&oldest);
        }
        let attempts = self
            .interaction_retry_after
            .get(&(quest, target))
            .map_or(1, |(attempts, _)| attempts.saturating_add(1));
        let delay = giver_retry_delay(attempts);
        self.interaction_retry_after
            .insert((quest, target), (attempts, Instant::now() + delay));
        (attempts, delay)
    }

    fn interaction_ready(&mut self, quest: u32, target: EntityId) -> bool {
        match self.interaction_retry_after.get(&(quest, target)).copied() {
            Some((_, until)) if until > Instant::now() => {
                self.waiting(format!("quest {quest} object {target} has no authoritative progress yet; retry allowed after {} seconds", until.duration_since(Instant::now()).as_secs()));
                false
            }
            _ => true,
        }
    }

    fn defer_quest_prerequisite(&mut self, quest: u32) {
        self.search_retry_after.insert(
            (quest, usize::MAX, 0),
            Instant::now() + QUEST_SEARCH_RETRY_DELAY,
        );
    }

    fn clear_quest_search_history(&mut self, quest: u32) {
        self.clear_local_quest_search(quest);
        self.turn_in_search_failures.remove(&quest);
        self.opportunistic_turn_in_after.remove(&quest);
        self.quest_search_visited
            .retain(|&(tracked, _, _), _| tracked != quest);
        self.quest_waypoint_retry_after
            .retain(|&((tracked, _, _), _), _| tracked != quest);
        self.search_retry_after
            .retain(|&(tracked, _, _), _| tracked != quest);
    }

    fn next_quest_search_destination(
        &mut self,
        key: SearchKey,
        map: u32,
        candidates: &[Vec3],
        reached: Option<Vec3>,
    ) -> Option<Vec3> {
        let now = Instant::now();
        let visited = self.quest_search_visited.entry(key).or_default();
        if let Some(point) = reached {
            visited.insert(quest_start_search_point_key(map, point));
        }
        if self
            .search_retry_after
            .get(&key)
            .is_some_and(|deadline| *deadline > now)
        {
            return None;
        }
        self.search_retry_after.remove(&key);
        self.quest_waypoint_retry_after
            .retain(|_, deadline| *deadline > now);
        let next = candidates.iter().take(5).copied().find(|&point| {
            let waypoint = quest_start_search_point_key(map, point);
            !visited.contains(&waypoint)
                && !self
                    .quest_waypoint_retry_after
                    .contains_key(&(key, waypoint))
        });
        if next.is_none() {
            // Keep visited points across retries. The scheduler may recheck live
            // targets or updated hints, but it must not walk the same sweep again.
            self.search_retry_after
                .insert(key, now + QUEST_SEARCH_RETRY_DELAY);
        }
        next
    }

    fn static_search_hints_exhausted(&self, key: SearchKey, map: u32, candidates: &[Vec3]) -> bool {
        let now = Instant::now();
        candidates.iter().take(5).all(|&point| {
            let waypoint = quest_start_search_point_key(map, point);
            self.quest_search_visited
                .get(&key)
                .is_some_and(|visited| visited.contains(&waypoint))
                || self
                    .quest_waypoint_retry_after
                    .get(&(key, waypoint))
                    .is_some_and(|&deadline| deadline > now)
        })
    }

    fn next_search_destination(
        &mut self,
        key: SearchKey,
        candidates: &[Vec3],
        reached: Option<Vec3>,
    ) -> Option<Vec3> {
        let map = self
            .active_mover_position()
            .map_or(0, |position| position.map);
        self.next_quest_search_destination(key, map, candidates, reached)
    }

    fn pending_quest_action_blocks(&mut self) -> bool {
        let Some(pending) = self.pending_quest_action.clone() else {
            return false;
        };
        match pending {
            PendingQuestAction::CorpseLootDelay { target, arrived_at } => {
                if self
                    .post_combat_loot
                    .as_ref()
                    .is_none_or(|(queued, _, _)| *queued != target)
                    && self
                        .current_work
                        .as_ref()
                        .is_some_and(|work| self.collection_work_no_longer_needed(&work.key))
                {
                    self.pending_quest_action = None;
                    self.corpses_ready_to_loot.remove(&target);
                    return false;
                }
                if self.state.authoritative.inventory.current_loot == Some(target)
                    && matches!(
                        self.state.authoritative.inventory.current_loot_owner,
                        Some(wow_state::LootOwnership::Player)
                    )
                {
                    self.pending_quest_action = None;
                    self.post_combat_loot = None;
                    return false;
                }
                if arrived_at.elapsed() < Duration::from_secs(1) {
                    self.waiting(format!(
                        "reached corpse {target}; waiting one second before looting"
                    ));
                    return true;
                }
                self.pending_quest_action = None;
                self.corpses_ready_to_loot.insert(target);
                false
            }
            PendingQuestAction::Combat {
                target,
                target_state,
                started,
                cycle,
            } => {
                let dead_or_gone = self
                    .state
                    .authoritative
                    .entities
                    .0
                    .get(&target)
                    .is_none_or(wow_state::entities::EntityState::is_dead);
                if dead_or_gone {
                    let corpse_present = self
                        .state
                        .authoritative
                        .entities
                        .0
                        .get(&target)
                        .is_some_and(wow_state::entities::EntityState::is_dead);
                    tracing::info!(lane=?self.state.lane, ?target, corpse_present, "authoritative combat completion observed");
                    let mut corpse = self
                        .state
                        .authoritative
                        .entities
                        .0
                        .get(&target)
                        .cloned()
                        .or_else(|| target_state.map(|state| *state));
                    if let Some(corpse) = &mut corpse {
                        corpse.mark_dead();
                        if relocate_moved_mob_corpse(&self.state.authoritative, corpse) {
                            if let Some(entity) =
                                self.state.authoritative.entities.0.get_mut(&target)
                            {
                                entity.position = corpse.position;
                            }
                            tracing::info!(lane=?self.state.lane, ?target, position=?corpse.position, "using the nearby killer position for a moved mob corpse");
                        }
                    }
                    self.post_combat_loot = Some((target, Instant::now(), corpse));
                    self.pending_quest_action = None;
                    return false;
                }
                if started.elapsed() < cycle {
                    self.waiting(format!("combat action against {target} is in progress; waiting for authoritative death/despawn or next combat cycle"));
                    return true;
                }
                self.record_scheduler_deadline(
                    "quest_combat_cycle",
                    Some(cycle),
                    started + cycle,
                    Instant::now(),
                );
                tracing::debug!(lane=?self.state.lane, ?target, cycle_ms=cycle.as_millis(), "combat cycle elapsed; re-running shared combat selector");
                self.pending_quest_action = None;
                false
            }
            PendingQuestAction::CorpseLoot {
                target,
                baseline_generation,
                started,
            } => {
                let generation = self.state.authoritative.inventory.bot_loot_generation;
                if self.state.authoritative.inventory.current_loot == Some(target)
                    && matches!(
                        self.state.authoritative.inventory.current_loot_owner,
                        Some(wow_state::LootOwnership::Player)
                    )
                {
                    tracing::info!(lane=?self.state.lane, ?target, "pending bot corpse loot was superseded by player loot; cancelling without bot-success credit");
                    self.pending_quest_action = None;
                    self.post_combat_loot = None;
                    return false;
                }
                if self.loot_lifecycle.completed(target, baseline_generation) {
                    self.watch_progress(ProgressActivity::Loot, target, ProgressOutcome::Confirmed);
                    tracing::info!(lane=?self.state.lane, ?target, baseline_generation, generation, "authoritative bot-owned post-combat loot transaction completed");
                    self.looted_corpses.insert(target);
                    self.pending_quest_action = None;
                    self.post_combat_loot = None;
                    return false;
                }
                if !self.state.authoritative.entities.0.contains_key(&target)
                    && generation > baseline_generation
                {
                    self.pending_quest_action = None;
                    self.post_combat_loot = None;
                    return false;
                }
                if self
                    .loot_lifecycle
                    .awaits_close(target, baseline_generation)
                    || started.elapsed() < Duration::from_secs(6)
                {
                    self.waiting(format!(
                        "post-combat loot on {target} is awaiting authoritative loot transaction"
                    ));
                    return true;
                }
                let wait = Duration::from_secs(6);
                self.record_scheduler_deadline(
                    "corpse_loot_open",
                    Some(wait),
                    started + wait,
                    Instant::now(),
                );
                tracing::warn!(lane=?self.state.lane, ?target, baseline_generation, generation, "post-combat loot timed out; allowing quest scheduler to continue");
                self.defer_unconfirmed_bot_loot(target);
                self.pending_quest_action = None;
                self.post_combat_loot = None;
                false
            }
            PendingQuestAction::Loot {
                item,
                target,
                baseline_count,
                baseline_generation,
                started,
            } => {
                let current = self.quest_item_count(item);
                let generation = self.state.authoritative.inventory.bot_loot_generation;
                let player_superseded = self.state.authoritative.inventory.current_loot
                    == Some(target)
                    && matches!(
                        self.state.authoritative.inventory.current_loot_owner,
                        Some(wow_state::LootOwnership::Player)
                    );
                let gone = !self.state.authoritative.entities.0.contains_key(&target);
                if player_superseded {
                    tracing::info!(lane=?self.state.lane, item, ?target, "pending bot loot was superseded by player loot; cancelling without bot-success credit");
                    self.pending_quest_action = None;
                    return false;
                }
                let transaction_completed =
                    self.loot_lifecycle.completed(target, baseline_generation);
                if current > baseline_count {
                    tracing::info!(lane=?self.state.lane, item, ?target, baseline_count, current, baseline_generation, generation, "authoritative quest item count increased after looting");
                    self.watch_progress(ProgressActivity::Loot, target, ProgressOutcome::Confirmed);
                    self.looted_corpses.insert(target);
                    self.pending_quest_action = None;
                    return false;
                }
                if transaction_completed {
                    tracing::info!(lane=?self.state.lane, item, ?target, baseline_count, current, baseline_generation, generation, "loot transaction closed without increasing the required quest item count");
                    self.looted_corpses.insert(target);
                    self.pending_quest_action = None;
                    return false;
                }
                if gone {
                    tracing::warn!(lane=?self.state.lane, item, ?target, baseline_count, current, "corpse disappeared before the required quest item count increased");
                    self.pending_quest_action = None;
                    return false;
                }
                if self
                    .loot_lifecycle
                    .awaits_close(target, baseline_generation)
                    || started.elapsed() < Duration::from_secs(6)
                {
                    self.waiting(format!("loot action for item {item} on {target} is in progress; waiting for inventory/despawn evidence"));
                    return true;
                }
                let wait = Duration::from_secs(6);
                self.record_scheduler_deadline(
                    "quest_loot_open",
                    Some(wait),
                    started + wait,
                    Instant::now(),
                );
                tracing::warn!(lane=?self.state.lane, item, ?target, "loot action timed out without authoritative inventory progress; allowing bounded retry");
                self.defer_unconfirmed_bot_loot(target);
                self.pending_quest_action = None;
                false
            }
            PendingQuestAction::Interact { target, started } => {
                if !self.state.authoritative.entities.0.contains_key(&target) {
                    self.pending_quest_action = None;
                    return false;
                }
                if started.elapsed() < Duration::from_secs(3) {
                    self.waiting(format!(
                        "interaction with {target} is awaiting authoritative state change"
                    ));
                    return true;
                }
                self.pending_quest_action = None;
                false
            }
            PendingQuestAction::QuestObjectUse {
                quest,
                target,
                objective,
                item,
                baseline_progress,
                baseline_count,
                started,
            } => {
                let progress = objective
                    .and_then(|slot| {
                        self.state
                            .authoritative
                            .quests
                            .active
                            .get(&quest)
                            .and_then(|state| state.objectives.get(slot))
                            .copied()
                    })
                    .unwrap_or(baseline_progress);
                let count = item
                    .map(|id| self.state.authoritative.inventory.count(id))
                    .unwrap_or(baseline_count);
                let gone = !self.state.authoritative.entities.0.contains_key(&target);
                if progress > baseline_progress || count > baseline_count || gone {
                    self.interaction_retry_after.remove(&(quest, target));
                    tracing::info!(lane=?self.state.lane, quest, ?objective, ?item, ?target, baseline_progress, progress, baseline_count, count, gone, "authoritative quest object-use progress observed");
                    self.pending_quest_action = None;
                    return false;
                }
                if started.elapsed() < Duration::from_secs(4) {
                    self.waiting(format!("quest {quest} object use on {target} is awaiting objective, inventory, or despawn evidence"));
                    return true;
                }
                let (attempts, delay) = self.defer_quest_interaction(quest, target);
                tracing::warn!(lane=?self.state.lane, quest, ?objective, ?item, ?target, attempts, retry_after_ms=delay.as_millis(), baseline_progress, progress, baseline_count, count, "quest object use produced no authoritative progress; applying bounded retry delay");
                self.pending_quest_action = None;
                false
            }
            PendingQuestAction::ControlActivation { target, started } => {
                let quest = self
                    .current_work
                    .as_ref()
                    .and_then(|work| match work.key {
                        QuestWorkKey::InteractObjective { quest, .. } => Some(quest),
                        _ => None,
                    })
                    .unwrap_or_default();
                let item_target_ready = quest != 0
                    && matches!(
                        resolve_objective(&Snapshot::from_state(&self.state.authoritative), quest),
                        ObjectiveResolution::GroundedScriptedItemUse { .. }
                    );
                if self.state.authoritative.control.mover.is_some() || item_target_ready {
                    tracing::info!(lane=?self.state.lane, quest, ?target, mover=?self.state.authoritative.control.mover, item_target_ready, "authoritative quest state advanced after quest-tool activation");
                    self.pending_quest_action = None;
                    return false;
                }
                if started.elapsed() < Duration::from_secs(12) {
                    self.waiting(format!("quest control activation on {target} is waiting for authoritative controlled mover"));
                    return true;
                }
                let (attempts, delay) = self.defer_quest_interaction(quest, target);
                tracing::warn!(lane=?self.state.lane, quest, ?target, attempts, retry_after_ms=delay.as_millis(), "quest control activation timed out without authoritative mover; applying bounded retry delay");
                self.pending_quest_action = None;
                false
            }
            PendingQuestAction::QuestCredit {
                quest,
                objective,
                baseline,
                target,
                started,
                label,
            } => {
                let current = self
                    .state
                    .authoritative
                    .quests
                    .active
                    .get(&quest)
                    .and_then(|progress| progress.objectives.get(objective))
                    .copied()
                    .unwrap_or(baseline);
                if current > baseline {
                    tracing::info!(lane=?self.state.lane, quest, objective, baseline, current, ?target, %label, "authoritative quest credit observed");
                    self.credited_quest_targets
                        .insert((quest, objective, target));
                    self.pending_quest_action = None;
                    return false;
                }
                if started.elapsed() < Duration::from_secs(12) {
                    self.waiting(format!("{label} on {target} is awaiting authoritative quest credit for quest {quest} objective {objective}"));
                    return true;
                }
                tracing::warn!(lane=?self.state.lane, quest, objective, baseline, current, ?target, %label, "quest-credit action timed out; allowing bounded retry");
                self.pending_quest_action = None;
                false
            }
        }
    }

    fn cancel_player_superseded_loot(&mut self, target: EntityId) {
        if matches!(
            self.pending_quest_action,
            Some(PendingQuestAction::Loot { target: pending, .. }
                | PendingQuestAction::CorpseLoot { target: pending, .. }
                | PendingQuestAction::CorpseLootDelay { target: pending, .. })
                if pending == target
        ) {
            self.pending_quest_action = None;
        }
        if self
            .post_combat_loot
            .as_ref()
            .is_some_and(|(pending, _, _)| *pending == target)
        {
            self.post_combat_loot = None;
        }
    }

    fn snapshot_with_post_combat_corpse(
        &self,
        mut snapshot: Snapshot,
        target: EntityId,
    ) -> Snapshot {
        if let Some((queued_target, _, Some(cached_target))) = &self.post_combat_loot
            && *queued_target == target
        {
            // The cached corpse can contain a kill-site correction. It must
            // replace a stale spawn position that is still in authoritative state.
            snapshot
                .state
                .entities
                .0
                .insert(target, cached_target.clone());
        }
        snapshot
    }

    async fn try_combat_emergency_item(
        &mut self,
        snapshot: &Snapshot,
        target: EntityId,
        recovery: bool,
        health_only: bool,
    ) -> Option<bool> {
        if let Some(command) = self.select_combat_healthstone(snapshot, target, recovery) {
            tracing::info!(lane=?self.state.lane, ?target, ?command, "emergency healthstone selected");
            self.finish_pending_facing("cancelled", "emergency_item");
            let running = self.propose_combat_item(command, recovery).await;
            self.combat_healthstone_retry_until = Some(Instant::now() + COMBAT_HEALTHSTONE_RETRY);
            if !running || self.last_dispatch != DispatchOutcome::Rejected {
                return Some(running);
            }
        }
        if let Some(command) = self.select_combat_potion(snapshot, target, recovery, health_only) {
            tracing::info!(lane=?self.state.lane, ?target, ?command, "critical combat potion selected");
            self.finish_pending_facing("cancelled", "emergency_item");
            let running = self.propose_combat_item(command, recovery).await;
            if self.last_dispatch == DispatchOutcome::Sent {
                self.combat_potion_lockout_until =
                    Some(Instant::now() + COMBAT_POTION_FALLBACK_LOCKOUT);
            } else {
                self.combat_potion_retry_until = Some(Instant::now() + Duration::from_secs(5));
            }
            if !running || self.last_dispatch != DispatchOutcome::Rejected {
                return Some(running);
            }
        }
        if let Some(command) = self.select_combat_emergency_health_item(snapshot, target, recovery)
        {
            tracing::info!(lane=?self.state.lane, ?target, ?command, "emergency health item selected");
            self.finish_pending_facing("cancelled", "emergency_item");
            let running = self.propose_combat_item(command, recovery).await;
            self.combat_emergency_health_item_retry_until =
                Some(Instant::now() + COMBAT_EMERGENCY_HEALTH_ITEM_RETRY);
            if !running || self.last_dispatch != DispatchOutcome::Rejected {
                return Some(running);
            }
        }
        None
    }

    async fn dispatch_survival_action(
        &mut self,
        command: GameplayCommand,
        target: Option<EntityId>,
    ) -> bool {
        let running = self.propose_recovery(command).await;
        if let Some(target) = target
            && self.last_dispatch == DispatchOutcome::Sent
        {
            self.last_survival_action = Some((target, Instant::now()));
        }
        running
    }

    async fn dispatch_combat_target(&mut self, target: EntityId, recovery: bool) -> bool {
        let snapshot = self.combat_snapshot();
        if let Some(running) = self
            .try_combat_emergency_item(&snapshot, target, recovery, false)
            .await
        {
            return running;
        }
        if let Some(running) = self.try_pve_interrupt(target, recovery).await {
            return running;
        }
        if recovery
            && self.last_survival_action.is_some_and(|(previous, at)| {
                previous == target && at.elapsed() < Duration::from_millis(2750)
            })
        {
            return true;
        }
        let allow_quest_combat_tactics = self.state.runnable()
            && self.state.activation == ActivationStage::Act
            && matches!(
                self.state.mission.intent,
                MissionIntent::Quest | MissionIntent::Goal { .. }
            )
            && self.pending_movement.is_none()
            && self.pending_facing.is_none()
            && self.pending_dismount.is_none()
            && self.pending_debug.is_none()
            && !self.los_blocked.contains(&target)
            && !self.server_range_recovery.contains_key(&target);
        let allow_rogue_opener = !recovery
            && !self.rogue_cheap_shot_sent
            && !snapshot.state.position.moving
            && allow_quest_combat_tactics
            && snapshot.state.capabilities.class_id == Some(4)
            && self.player_is_on_foot()
            && {
                let command = GameplayCommand::Cast {
                    spell: wow_policy::combat::selector::ROGUE_CHEAP_SHOT,
                    target: Some(target),
                };
                Self::can_interact_here(&snapshot, &command)
                    && crate::action::spatial::facing_requirement(&snapshot, &command).is_none()
            };
        let next_swing_blocked = self.warrior_next_swing.blocks_another_queue();
        let decision = wow_policy::combat::selector::select_action_with_combat_history(
            &snapshot,
            target,
            allow_rogue_opener,
            next_swing_blocked,
            |disease| {
                allow_quest_combat_tactics && self.death_knight_openers.permits(target, disease)
            },
        );
        if self.diagnostics.is_some() {
            self.combat_evidence
                .record_selection(&snapshot, target, &decision, next_swing_blocked);
        }
        let selected = match decision {
            Ok(selected) => selected,
            Err(reason) => {
                let source = if recovery { "survival" } else { "quest" };
                let details = if reason == "no_safe_offensive_fallback" {
                    format!(
                        "; combat diagnostics: {}",
                        wow_policy::combat::selector::deferred_diagnostics(&snapshot, target)
                    )
                } else {
                    String::new()
                };
                self.waiting(format!(
                    "{source} combat against {target} deferred: {reason}{details}"
                ));
                return true;
            }
        };
        if recovery && self.try_caster_reposition(&snapshot, target, &selected.command) {
            return true;
        }
        if allow_quest_combat_tactics
            && ordinary_damage_targets(&selected.command, target)
            && let Some(running) = self.try_pestilence(&snapshot, target, recovery).await
        {
            return running;
        }
        if let Some(running) = self
            .try_shaman_support_totem(&snapshot, target, &selected.command, recovery)
            .await
        {
            return running;
        }
        tracing::info!(lane=?self.state.lane, ?target, recovery, command=?selected.command, "shared combat selector chose action");
        if recovery {
            self.dispatch_survival_action(selected.command, Some(target))
                .await
        } else {
            self.dispatch_quest_semantic(
                selected.command,
                self.combat_pending(target, selected.cycle),
            )
            .await
        }
    }

    async fn propose_combat_item(&mut self, command: GameplayCommand, recovery: bool) -> bool {
        if recovery {
            self.propose_recovery(command).await
        } else {
            self.propose_command(command, false).await
        }
    }

    fn select_combat_healthstone(
        &self,
        snapshot: &Snapshot,
        target: EntityId,
        recovery: bool,
    ) -> Option<GameplayCommand> {
        if !combat_item_use_authorized(snapshot, target, recovery)
            || !combat_item_retry_ready(self.combat_healthstone_retry_until, Instant::now())
        {
            return None;
        }
        let selection =
            wow_policy::combat::consumables::select_emergency_healthstone(snapshot, target)?;
        Some(combat_item_command(
            selection,
            EntityId(snapshot.state.session.character_guid?),
        ))
    }

    fn select_combat_emergency_health_item(
        &self,
        snapshot: &Snapshot,
        target: EntityId,
        recovery: bool,
    ) -> Option<GameplayCommand> {
        if !combat_item_use_authorized(snapshot, target, recovery)
            || !combat_item_retry_ready(
                self.combat_emergency_health_item_retry_until,
                Instant::now(),
            )
        {
            return None;
        }
        let self_heal_available = wow_policy::combat::selector::has_legal_self_heal(snapshot);
        let selection = wow_policy::combat::consumables::select_emergency_health_item(
            snapshot,
            target,
            self_heal_available,
        )?;
        Some(combat_item_command(
            selection,
            EntityId(snapshot.state.session.character_guid?),
        ))
    }

    fn select_combat_potion(
        &self,
        snapshot: &Snapshot,
        target: EntityId,
        recovery: bool,
        health_only: bool,
    ) -> Option<GameplayCommand> {
        let player = EntityId(snapshot.state.session.character_guid?);
        let confirmed_in_combat = recovery
            || snapshot
                .state
                .entities
                .0
                .get(&player)
                .and_then(wow_state::entities::EntityState::in_combat)
                == Some(true)
            || snapshot
                .state
                .entities
                .0
                .get(&target)
                .and_then(wow_state::entities::EntityState::in_combat)
                == Some(true);
        if !confirmed_in_combat {
            return None;
        }
        let health_percent = snapshot
            .state
            .entities
            .0
            .get(&player)
            .and_then(|entity| entity.health)
            .and_then(|(health, maximum)| whole_percent(health, maximum));
        let self_heal_available = wow_policy::combat::selector::has_legal_self_heal(snapshot);
        let healer = matches!(
            &self.state.mission.intent,
            wow_domain::MissionIntent::Party {
                role: wow_domain::GroupRole::Healer
            } | wow_domain::MissionIntent::Raid {
                role: wow_domain::GroupRole::Healer
            }
        ) || matches!(
            (
                snapshot.state.capabilities.class_id,
                snapshot.state.capabilities.specialization_tree,
            ),
            (Some(2), Some(0)) | (Some(5), Some(0 | 1)) | (Some(7), Some(2)) | (Some(11), Some(2))
        );
        let target_health = snapshot
            .state
            .entities
            .0
            .get(&target)
            .and_then(|entity| entity.health)
            .and_then(|(health, maximum)| whole_percent(health, maximum));
        let active_mana_work = healer || target_health.is_some_and(|health| health > 20);
        let now = Instant::now();
        let shared_lockout_ready =
            combat_potion_lockout_ready(self.combat_potion_lockout_until, now)
                && self
                    .combat_potion_retry_until
                    .is_none_or(|deadline| deadline <= now);
        let selection = wow_policy::combat::consumables::select_combat_potion(
            snapshot,
            target,
            health_percent.map(|_| (25, self_heal_available)),
            (!health_only).then_some((if healer { 20 } else { 15 }, active_mana_work)),
            shared_lockout_ready,
        )?;
        Some(combat_item_command(selection, player))
    }

    fn combat_pending(&self, target: EntityId, cycle: Duration) -> PendingQuestAction {
        PendingQuestAction::Combat {
            target,
            target_state: self
                .state
                .authoritative
                .entities
                .0
                .get(&target)
                .cloned()
                .map(Box::new),
            started: Instant::now(),
            cycle,
        }
    }

    async fn dispatch_resumed_quest_action(
        &mut self,
        command: GameplayCommand,
        work: &QuestWorkKey,
    ) -> bool {
        if self.collection_work_no_longer_needed(work) {
            return true;
        }
        if let GameplayCommand::Interact(giver) = command
            && matches!(work, QuestWorkKey::AcquireQuest { .. })
        {
            if self.quest_discovery_giver_has_no_offer(giver) {
                return true;
            }
            // Arrival releases the old movement work. Restore its narrow
            // acquisition context so the actual send owns the giver response.
            self.set_work(work.clone());
            return self.propose_command(command, true).await;
        }
        if matches!(command, GameplayCommand::QueryQuestGivers)
            && let QuestWorkKey::TurnIn { quest } = work
        {
            let running = self.propose_command(command, true).await;
            if self.last_dispatch == DispatchOutcome::Sent {
                self.last_turn_in_search_query = Some((*quest, Instant::now()));
            }
            return running;
        }
        let pending = match command.clone() {
            GameplayCommand::Attack(target) => {
                Some(self.combat_pending(target, Duration::from_secs(12)))
            }
            GameplayCommand::Cast {
                target: Some(target),
                ..
            } if matches!(
                work,
                QuestWorkKey::CombatObjective { .. } | QuestWorkKey::CollectItem { .. }
            ) =>
            {
                Some(self.combat_pending(target, Duration::from_secs(3)))
            }
            GameplayCommand::Loot(target) => {
                let item = match work {
                    QuestWorkKey::CollectItem { item, .. } => *item,
                    _ => 0,
                };
                let baseline_count = self.quest_item_count(item);
                Some(PendingQuestAction::Loot {
                    item,
                    target,
                    baseline_count,
                    baseline_generation: self.state.authoritative.inventory.bot_loot_generation,
                    started: Instant::now(),
                })
            }
            GameplayCommand::UseGameObject(target) | GameplayCommand::Interact(target) => {
                Some(PendingQuestAction::Interact {
                    target,
                    started: Instant::now(),
                })
            }
            GameplayCommand::CastGameObject {
                target,
                report_use: true,
                ..
            } => Some(PendingQuestAction::ControlActivation {
                target,
                started: Instant::now(),
            }),
            GameplayCommand::CastGameObject { target, .. } => Some(PendingQuestAction::Interact {
                target,
                started: Instant::now(),
            }),
            GameplayCommand::UseItemInstance {
                target: Some(target),
                ..
            } => match work {
                QuestWorkKey::InteractObjective {
                    quest, objective, ..
                } if *objective != usize::MAX => {
                    Some(self.pending_quest_credit(*quest, *objective, target, "scripted item use"))
                }
                _ => Some(PendingQuestAction::Interact {
                    target,
                    started: Instant::now(),
                }),
            },
            GameplayCommand::VehicleCast {
                target: Some(target),
                ..
            } => match work {
                QuestWorkKey::InteractObjective {
                    quest, objective, ..
                } if *objective != usize::MAX => Some(self.pending_quest_credit(
                    *quest,
                    *objective,
                    target,
                    "controlled quest ability",
                )),
                _ => Some(PendingQuestAction::Interact {
                    target,
                    started: Instant::now(),
                }),
            },
            _ => None,
        };
        if let Some(pending) = pending {
            self.dispatch_quest_semantic(command, pending).await
        } else {
            self.propose_command(command, true).await
        }
    }

    async fn dispatch_quest_semantic(
        &mut self,
        command: GameplayCommand,
        pending: PendingQuestAction,
    ) -> bool {
        if let PendingQuestAction::Combat { target, .. } = &pending
            && let MissionIntent::Party { role } | MissionIntent::Raid { role } =
                self.state.mission.intent
        {
            let snapshot = Snapshot::from_state(&self.state.authoritative);
            if !wow_policy::group::encounter::observed_group_enemy(&snapshot, *target) {
                self.last_dispatch = DispatchOutcome::Rejected;
                self.waiting(
                    "group combat target is no longer an observed threat to the roster".into(),
                );
                return true;
            }
            let damage = matches!(command, GameplayCommand::Attack(_))
                || matches!(command, GameplayCommand::Cast { spell, .. }
                    if wow_policy::combat::spells::metadata(spell).is_some_and(|s| s.attack_spell));
            if damage
                && wow_policy::group::encounter::holds_for_observed_threat(
                    &snapshot,
                    role,
                    *target,
                    Millis::wall_clock_now().0,
                )
            {
                self.last_dispatch = DispatchOutcome::Rejected;
                self.waiting("holding group damage near the observed tank threat".into());
                return true;
            }
        }
        if matches!(
            self.state.mission.intent,
            MissionIntent::Quest | MissionIntent::Goal { .. }
        ) && let PendingQuestAction::Combat { target, .. } = &pending
        {
            // Recheck before dispatch as well as after any queued approach,
            // facing change, or dismount. The existing validator still owns
            // authority; an already observed attacker is not an optional pull.
            let snapshot = Snapshot::from_state(&self.state.authoritative);
            if !wow_policy::combat::engagement::is_attacking_player_or_group(&snapshot, *target)
                && !wow_policy::combat::pull::voluntary_pull_is_safe(&snapshot, *target)
            {
                self.last_dispatch = DispatchOutcome::Rejected;
                self.waiting(format!(
                    "quest combat against {target} is waiting for safe voluntary pull evidence"
                ));
                return true;
            }
        }

        if let Some(work) = self.current_work.as_ref()
            && let QuestWorkKey::CollectItem { quest, item } = work.key
            && self.collection_work_no_longer_needed(&work.key)
            && match &pending {
                PendingQuestAction::Loot {
                    item: pending_item, ..
                } => *pending_item == item,
                PendingQuestAction::QuestObjectUse {
                    quest: pending_quest,
                    item: Some(pending_item),
                    ..
                } => *pending_quest == quest && *pending_item == item,
                _ => false,
            }
        {
            self.last_dispatch = DispatchOutcome::Rejected;
            return true;
        }
        if let (GameplayCommand::Loot(target), PendingQuestAction::CorpseLoot { .. }) =
            (&command, &pending)
        {
            let corpse_was_ready_to_loot = self.corpses_ready_to_loot.remove(target);
            if !corpse_was_ready_to_loot {
                let snapshot = self.snapshot_with_post_combat_corpse(
                    Snapshot::from_state(&self.state.authoritative),
                    *target,
                );
                match crate::action::spatial::is_in_range(&snapshot, &command) {
                    Some(true) => {
                        let _ = self
                            .propose_command(GameplayCommand::StopMovement, false)
                            .await;
                        self.pending_quest_action = Some(PendingQuestAction::CorpseLootDelay {
                            target: *target,
                            arrived_at: Instant::now(),
                        });
                        self.waiting(format!(
                            "reached corpse {target}; waiting one second before looting"
                        ));
                        return true;
                    }
                    None => {
                        self.waiting(format!("corpse {target} loot is waiting for authoritative mover and target positions"));
                        return true;
                    }
                    Some(false) => {}
                }
            }
            if corpse_was_ready_to_loot && self.state.authoritative.position.moving {
                let _ = self
                    .propose_command(GameplayCommand::StopMovement, false)
                    .await;
                self.pending_quest_action = Some(PendingQuestAction::CorpseLootDelay {
                    target: *target,
                    arrived_at: Instant::now(),
                });
                self.waiting(format!(
                    "reached corpse {target}; waiting for movement to stop before looting"
                ));
                return true;
            }

            if corpse_was_ready_to_loot {
                let snapshot = Snapshot::from_state(&self.state.authoritative);
                let check = crate::action::spatial::check_corpse_loot(&snapshot, *target);
                if check != crate::action::spatial::CorpseLootCheck::Ready {
                    let target_is_alive = self
                        .state
                        .authoritative
                        .entities
                        .0
                        .get(target)
                        .is_some_and(|entity| entity.health.is_some_and(|(health, _)| health > 0));
                    if matches!(
                        check,
                        crate::action::spatial::CorpseLootCheck::MissingTarget
                            | crate::action::spatial::CorpseLootCheck::NotCreature
                    ) || target_is_alive
                    {
                        self.post_combat_loot = None;
                        self.pending_quest_action = None;
                        self.corpses_ready_to_loot.remove(target);
                    }
                    if check == crate::action::spatial::CorpseLootCheck::OutOfRange {
                        self.corpses_ready_to_loot.remove(target);
                        if crate::action::spatial::movement_requirement(&snapshot, &command)
                            .is_some()
                        {
                            tracing::info!(
                                lane=?self.state.lane,
                                ?target,
                                "corpse is outside loot range; handing it to shared movement"
                            );
                        } else {
                            tracing::warn!(lane=?self.state.lane, ?target, ?check, "corpse loot request blocked by authoritative precondition check");
                            self.waiting(format!(
                                "corpse {target} is not ready to loot: {check:?}"
                            ));
                            return true;
                        }
                    } else {
                        tracing::warn!(lane=?self.state.lane, ?target, ?check, "corpse loot request blocked by authoritative precondition check");
                        self.waiting(format!("corpse {target} is not ready to loot: {check:?}"));
                        return true;
                    }
                }
            }
        }
        self.last_dispatch = DispatchOutcome::Rejected;
        if !self.propose_command(command, true).await {
            return false;
        }
        match self.last_dispatch {
            DispatchOutcome::Sent => self.pending_quest_action = Some(pending),
            DispatchOutcome::DeferredMovement => {
                if let Some(movement) = self.pending_movement.as_mut() {
                    movement.resume_pending = Some(pending);
                }
            }
            DispatchOutcome::DeferredDismount => {
                if let Some(dismount) = self.pending_dismount.as_mut() {
                    dismount.quest_action = Some(pending);
                }
            }
            _ => {}
        }
        true
    }

    async fn query_item_template_once(&mut self, item: u32) -> bool {
        if self.queried_item_templates.contains(&item) {
            return true;
        }
        let running = self
            .propose_command(GameplayCommand::QueryItem { item }, false)
            .await;
        // Worker liveness does not mean the query passed action validation.
        if running && self.last_dispatch == DispatchOutcome::Sent {
            self.queried_item_templates.insert(item);
        }
        running
    }

    async fn propose_command(&mut self, command: GameplayCommand, quest_step: bool) -> bool {
        let pet_attack = match &command {
            GameplayCommand::Attack(target) => self
                .state
                .authoritative
                .pet
                .guid
                .filter(|_| {
                    self.state
                        .authoritative
                        .pet
                        .has_active_pet(&self.state.authoritative.entities)
                        == Some(true)
                })
                .map(|pet| (pet, *target)),
            _ => None,
        };
        let action = ProposedAction {
            id: ActionId(self.next_action),
            task: TaskId(self.next_task),
            origin: PlanOrigin::SystemPolicy,
            stamp: self.state.stamp(),
            command,
        };
        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);
        if quest_step {
            self.last_quest_step = Some(Instant::now());
        }
        let running = self.submit(action).await;
        // The submit result is worker liveness, not dispatch success. Do not
        // pull the target with the pet while the player is stopping or facing.
        if running
            && self.last_dispatch == DispatchOutcome::Sent
            && let Some((pet, target)) = pet_attack
        {
            let pet_action = ProposedAction {
                id: ActionId(self.next_action),
                task: TaskId(self.next_task),
                origin: PlanOrigin::SystemPolicy,
                stamp: self.state.stamp(),
                command: GameplayCommand::PetAttack { pet, target },
            };
            self.next_action = self.next_action.wrapping_add(1).max(1);
            self.next_task = self.next_task.wrapping_add(1).max(1);
            let running = self.submit(pet_action).await;
            // Callers track the primary command via last_dispatch.
            if running {
                self.last_dispatch = DispatchOutcome::Sent;
            }
            return running;
        }
        running
    }

    fn safe_npc_approach_destination(
        &self,
        snapshot: &Snapshot,
        command: &GameplayCommand,
        fallback: Vec3,
    ) -> Option<Vec3> {
        let Some(target_id) = crate::action::spatial::npc_front_approach_target(command) else {
            return Some(fallback);
        };
        let target = crate::action::spatial::target_position(snapshot, target_id)?;
        let controller = self.movement_controller.as_ref()?;
        crate::action::spatial::first_safe_npc_approach_point(
            target,
            crate::action::spatial::NPC_FRONT_STANDOFF,
            |point| {
                controller
                    .project_grounded_waypoint(WorldPosition {
                        map: target.map,
                        point,
                        orientation: target.orientation,
                    })
                    .ok()
                    .map(|projected| projected.point)
            },
        )
    }

    fn defer_spatial_movement(
        &mut self,
        destination: Vec3,
        acceptable_range: f32,
        resume: GameplayCommand,
        origin: PlanOrigin,
        label: &'static str,
    ) {
        let work = self.current_work.clone().unwrap_or_else(|| {
            self.set_work(QuestWorkKey::TravelToObjective {
                quest: 0,
                objective: 0,
                destination: WorldPosition {
                    map: self
                        .state
                        .authoritative
                        .position
                        .player
                        .map_or(0, |position| position.map),
                    point: destination,
                    orientation: 0.0,
                },
            })
        });
        tracing::info!(lane=?self.state.lane, work_id=?work.id, ?destination, acceptable_range, resume=?resume, %label, "shared spatial precondition handed off to owned movement");
        let purpose = if origin == PlanOrigin::Recovery {
            MovementPurpose::SurvivalApproach
        } else {
            MovementPurpose::ApproachGroundedTarget
        };
        let combat_approach = crate::action::spatial::combat_approach_candidates(
            &Snapshot::from_state(&self.state.authoritative),
            &resume,
        );
        self.queue_movement(
            destination,
            acceptable_range,
            Some(resume),
            origin,
            work,
            purpose,
        );
        if let Some((candidates, combat_acceptable_range)) = combat_approach
            && let Some(movement) = self.pending_movement.as_mut()
        {
            movement.destination.point = candidates[0];
            movement.runtime.destination.point = candidates[0];
            movement.alternate_destinations = candidates.into_iter().skip(1).collect();
            movement.acceptable_range = combat_acceptable_range;
            tracing::info!(
                lane=?self.state.lane,
                work_id=?movement.work.id,
                candidates=movement.alternate_destinations.len() + 1,
                "combat approach will try bounded reachable endpoints"
            );
        }
        self.last_dispatch = DispatchOutcome::DeferredMovement;
    }

    async fn submit(&mut self, action: ProposedAction) -> bool {
        if self.pending_debug.is_some() {
            self.last_dispatch = DispatchOutcome::Rejected;
            return true;
        }
        let id = action.id;
        let origin = action.origin;
        let task = action.task;
        let (kind, spell) = match &action.command {
            GameplayCommand::Attack(_) => ("attack", None),
            GameplayCommand::PetFollow { .. } => ("pet_follow", None),
            GameplayCommand::Cast { spell, .. } => ("cast", Some(*spell)),
            GameplayCommand::MoveTo(_) => ("move_to", None),
            GameplayCommand::FaceDirection { .. } => ("face_direction", None),
            GameplayCommand::StopMovement => ("stop_movement", None),
            GameplayCommand::Loot(_) => ("loot", None),
            GameplayCommand::Interact(_) => ("interact", None),
            GameplayCommand::Gather(_) => ("gather", None),
            GameplayCommand::Fish => ("fish", None),
            GameplayCommand::UseFishingBobber(_) => ("use_fishing_bobber", None),
            GameplayCommand::UseItem { .. } => ("use_item", None),
            _ => ("other", None),
        };
        let trace_command = (self.facing_trace.is_some() || self.pending_facing.is_some())
            .then(|| action.command.clone());
        let start = Instant::now();
        let keep_running = self.submit_inner(action).await;
        let facing_action_id =
            self.facing_trace
                .as_ref()
                .and_then(|(id, command, trace_origin, at)| {
                    (at.elapsed() <= Duration::from_secs(2)
                        && trace_command.as_ref() == Some(command)
                        && origin == *trace_origin)
                        .then_some(*id)
                });
        if let Some(facing) = facing_action_id
            && self.last_dispatch == DispatchOutcome::Sent
        {
            self.facing_transport_trace = Some((id, facing, Instant::now()));
        }
        if facing_action_id.is_some()
            || self
                .facing_trace
                .as_ref()
                .is_some_and(|(_, _, _, at)| at.elapsed() > Duration::from_secs(2))
        {
            self.facing_trace = None;
        }
        self.diagnostic(
            DiagnosticStream::Transition,
            "action_decision",
            serde_json::json!({
                "action_id":id,"task_id":task,"origin":origin,"kind":kind,"spell":spell,
                "facing_action_id":facing_action_id,
                "mission_id":self.state.mission.id,"result":format!("{:?}",self.last_dispatch),
                "duration_us":start.elapsed().as_micros() as u64
            }),
        );
        keep_running
    }

    async fn submit_inner(&mut self, action: ProposedAction) -> bool {
        if matches!(
            action.command,
            GameplayCommand::Loot(_)
                | GameplayCommand::Gather(_)
                | GameplayCommand::GatherResource { .. }
                | GameplayCommand::SkinCorpse { .. }
                | GameplayCommand::UseFishingBobber(_)
                | GameplayCommand::ProcessProfessionItem { .. }
        ) && self
            .loot_lifecycle
            .blocks_open(&self.state.authoritative.inventory)
        {
            self.last_dispatch = DispatchOutcome::Rejected;
            self.waiting("loot_window_busy_or_closure_unconfirmed".into());
            return true;
        }
        if !self.state.runnable() {
            self.last_dispatch = DispatchOutcome::Rejected;
            return true;
        }
        let original_command = action.command.clone();
        if let GameplayCommand::SkinCorpse { target, .. } = original_command
            && (!self.skinning_mission() || self.attempted_skinning.contains(&target))
        {
            self.last_dispatch = DispatchOutcome::Rejected;
            return true;
        }
        let action_origin = action.origin;
        if Self::action_requires_on_foot(&original_command)
            && (self.travel_cleanup_required()
                || (self.pending_dismount.is_some() && !self.player_is_on_foot()))
        {
            if let Some(pending) = self.pending_dismount.as_mut() {
                if pending.action.is_none()
                    || pending.action.as_ref().is_some_and(|current| {
                        current.command == original_command && current.origin == action_origin
                    })
                    || action_origin == PlanOrigin::Recovery
                {
                    pending.action = Some(action);
                    if action_origin == PlanOrigin::Recovery {
                        pending.quest_action = None;
                    }
                }
            } else {
                self.pending_dismount = Some(PendingDismount {
                    action: Some(action),
                    quest_action: None,
                    mission_revision: self.state.mission_revision,
                    player: self.authoritative_player_id(),
                    started_at: Instant::now(),
                    last_sent_at: None,
                    attempts: 0,
                });
            }
            self.last_dispatch = DispatchOutcome::DeferredDismount;
            return true;
        }
        let mut snapshot = Snapshot::from_state(&self.state.authoritative);
        if action_origin == PlanOrigin::Recovery
            && self
                .pending_facing
                .as_ref()
                .is_some_and(|pending| pending.quest.is_some())
        {
            self.finish_pending_facing("cancelled", "recovery_action");
        }
        if crate::action::spatial::profile(&original_command).is_some() {
            if let Some(pending) = self.pending_facing.as_ref() {
                if pending.quest.is_some() || pending.started_at.elapsed() < Duration::from_secs(1)
                {
                    self.waiting(
                        "targeted action is waiting for authoritative facing confirmation".into(),
                    );
                    self.last_dispatch = DispatchOutcome::DeferredSpatial;
                    return true;
                }
                tracing::warn!(lane=?self.state.lane, mover=?pending.mover, orientation=pending.orientation, "facing request had no authoritative update after one second; using the sent direction for action validation");
                if let Some(mover) = pending.mover {
                    self.assumed_facing = Some((
                        mover,
                        pending.orientation,
                        Instant::now() + Duration::from_secs(30),
                    ));
                }
                self.finish_pending_facing("timeout_fallback", "timeout");
            }
            if let (Some((mover, orientation, expires_at)), Some(player)) =
                (self.assumed_facing, snapshot.state.position.player.as_mut())
                && expires_at > Instant::now()
                && self.state.authoritative.control.mover.is_none()
                && self
                    .state
                    .authoritative
                    .session
                    .character_guid
                    .map(EntityId)
                    == Some(mover)
            {
                player.orientation = orientation;
            } else if self
                .assumed_facing
                .is_some_and(|(_, _, expires_at)| expires_at <= Instant::now())
            {
                self.assumed_facing = None;
            }
        }
        if let GameplayCommand::Loot(target) = &original_command {
            snapshot = self.snapshot_with_post_combat_corpse(snapshot, *target);
        }

        if action_origin == PlanOrigin::SystemPolicy
            && let GameplayCommand::VendorSell { item, count, .. } = &original_command
            && !self.bag_relief_needed()
        {
            // A deferred approach can finish after money, danger or quest priorities changed.
            let price = snapshot
                .state
                .inventory
                .item_metadata
                .get(item)
                .map_or(0, |metadata| u64::from(metadata.sell_price));
            if self.bag_relief_sale_pending.is_some()
                || price == 0
                || self
                    .class_training_shortfall(&snapshot)
                    .is_none_or(|shortfall| u64::from(*count) > shortfall.div_ceil(price))
            {
                self.last_dispatch = DispatchOutcome::Rejected;
                return true;
            }
        }

        if let GameplayCommand::Cast { spell, .. } = &original_command
            && wow_policy::combat::spells::requires_stealth(*spell)
            && !wow_policy::combat::spells::player_has_stealth(&snapshot)
        {
            self.waiting(format!(
                "spell {spell} is waiting for an authoritative stealth aura"
            ));
            self.last_dispatch = DispatchOutcome::DeferredSpatial;
            return true;
        }

        if let GameplayCommand::Cast {
            spell,
            target: Some(target),
        } = &original_command
        {
            let key = (*spell, *target);
            let now = Instant::now();
            if self.behind_reposition_pending.remove(&key) {
                let Some(mover) = crate::action::spatial::active_mover(&snapshot) else {
                    self.behind_reposition_pending.insert(key);
                    self.waiting(
                        "rear-arc recovery is waiting for authoritative mover position".to_owned(),
                    );
                    self.last_dispatch = DispatchOutcome::DeferredSpatial;
                    return true;
                };
                let Some(target_position) =
                    crate::action::spatial::target_position(&snapshot, *target)
                else {
                    self.behind_reposition_pending.insert(key);
                    self.waiting(format!(
                        "rear-arc recovery is waiting for target {:?} position",
                        target
                    ));
                    self.last_dispatch = DispatchOutcome::DeferredSpatial;
                    return true;
                };
                let Some(requirement) =
                    crate::action::spatial::mob_behind_approach_requirement(mover, target_position)
                else {
                    self.behind_retry_cast_allowed.insert(key);
                    self.waiting(format!(
                        "rear-arc recovery cannot derive a safe position for {:?}",
                        target
                    ));
                    self.last_dispatch = DispatchOutcome::DeferredSpatial;
                    return true;
                };
                self.behind_retry_cast_allowed.insert(key);
                self.defer_spatial_movement(
                    requirement.destination,
                    requirement.acceptable_range,
                    original_command,
                    action_origin,
                    "server-required rear-arc reposition",
                );
                return true;
            }
            if self
                .behind_retry_after
                .get(&key)
                .is_some_and(|deadline| *deadline <= now)
            {
                self.behind_retry_after.remove(&key);
                self.behind_retry_cast_allowed.remove(&key);
            }
            if self.behind_retry_after.contains_key(&key)
                && !self.behind_retry_cast_allowed.remove(&key)
            {
                self.waiting(format!(
                    "spell {spell} is waiting for its rear-arc retry cooldown"
                ));
                self.last_dispatch = DispatchOutcome::DeferredSpatial;
                return true;
            }
        }

        if let Some(profile) = crate::action::spatial::profile(&original_command)
            && let Some((correction, attempts)) =
                self.server_range_recovery.get(&profile.target).copied()
        {
            let Some(mover) = crate::action::spatial::active_mover(&snapshot) else {
                self.waiting(
                    "server range recovery is waiting for authoritative mover position".to_owned(),
                );
                self.last_dispatch = DispatchOutcome::DeferredSpatial;
                return true;
            };
            let Some(target_position) =
                crate::action::spatial::target_position(&snapshot, profile.target)
            else {
                self.waiting(format!(
                    "server range recovery is waiting for target {:?} position",
                    profile.target
                ));
                self.last_dispatch = DispatchOutcome::DeferredSpatial;
                return true;
            };
            let attempt = attempts.saturating_sub(1);
            let Some(destination) = crate::action::spatial::server_range_reposition(
                mover,
                target_position,
                correction,
                attempt,
            ) else {
                self.waiting(format!(
                    "server range recovery cannot derive a safe reposition for {:?}",
                    profile.target
                ));
                self.last_dispatch = DispatchOutcome::DeferredSpatial;
                return true;
            };
            self.server_range_recovery.remove(&profile.target);
            self.defer_spatial_movement(
                destination,
                0.75,
                original_command,
                action_origin,
                "server range recovery",
            );
            return true;
        }

        // Normal deterministic range comes before LOS and facing.
        let normal_range_blocked =
            crate::action::spatial::movement_requirement(&snapshot, &original_command).is_some();
        if !normal_range_blocked
            && let Some(requirement) =
                crate::action::spatial::line_of_sight_requirement(&original_command, |target| {
                    if self.los_blocked.contains(&target) {
                        crate::action::spatial::LineOfSightStatus::Blocked
                    } else {
                        crate::action::spatial::LineOfSightStatus::Unknown
                    }
                })
        {
            let Some(mover) = crate::action::spatial::active_mover(&snapshot) else {
                self.waiting(
                    "line-of-sight recovery is waiting for authoritative mover position".to_owned(),
                );
                self.last_dispatch = DispatchOutcome::DeferredSpatial;
                return true;
            };
            let Some(target_position) =
                crate::action::spatial::target_position(&snapshot, requirement.target)
            else {
                self.waiting(format!(
                    "line-of-sight recovery is waiting for target {:?} position",
                    requirement.target
                ));
                self.last_dispatch = DispatchOutcome::DeferredSpatial;
                return true;
            };
            let attempt = self
                .los_attempts
                .get(&requirement.target)
                .copied()
                .unwrap_or(1)
                .saturating_sub(1);
            let Some(destination) =
                crate::action::spatial::line_of_sight_reposition(mover, target_position, attempt)
            else {
                self.waiting(format!(
                    "line-of-sight recovery cannot derive a safe reposition for {:?}",
                    requirement.target
                ));
                self.last_dispatch = DispatchOutcome::DeferredSpatial;
                return true;
            };
            self.los_blocked.remove(&requirement.target);
            self.defer_spatial_movement(
                destination,
                0.75,
                original_command,
                action_origin,
                "line-of-sight recovery",
            );
            return true;
        }
        let blocked_action_id = action.id;
        match finalize(&snapshot, self.validation_context(), action) {
            ValidationOutcome::Sendable(action) => self.send_validated_action(action).await,
            ValidationOutcome::NeedsMovement(requirement) => {
                let Some(destination) = self.safe_npc_approach_destination(
                    &snapshot,
                    &original_command,
                    requirement.destination,
                ) else {
                    self.waiting(
                        "NPC approach has no navigation-validated safe ground point".to_owned(),
                    );
                    self.last_dispatch = DispatchOutcome::DeferredSpatial;
                    return true;
                };
                self.defer_spatial_movement(
                    destination,
                    requirement.acceptable_range,
                    original_command,
                    action_origin,
                    "range precondition",
                );
                true
            }
            ValidationOutcome::NeedsFacing(requirement) => {
                self.dispatch_facing_precondition(
                    &snapshot,
                    requirement,
                    action_origin,
                    &original_command,
                    blocked_action_id,
                )
                .await
            }
            ValidationOutcome::NeedsLineOfSight(requirement) => {
                self.los_blocked.insert(requirement.target);
                self.last_dispatch = DispatchOutcome::DeferredSpatial;
                true
            }
            ValidationOutcome::Rejected(failure) => {
                self.diagnostic(
                    DiagnosticStream::Transition,
                    "action_rejected",
                    serde_json::json!({"code":failure.code,"retryable":failure.retryable}),
                );
                tracing::warn!(lane=?self.state.lane, code=%failure.code, message=%failure.message, retryable=failure.retryable, "gameplay action rejected by final validator");
                self.last_dispatch = DispatchOutcome::Rejected;
                true
            }
        }
    }

    fn quest_lifecycle_confirmation(
        &self,
        command: &GameplayCommand,
    ) -> Option<QuestLifecycleConfirmation> {
        use GameplayCommand::*;
        Some(match *command {
            Interact(giver)
                if matches!(self.state.mission.intent, MissionIntent::Quest)
                    && self.current_work.as_ref().is_some_and(|work| {
                        matches!(work.key, QuestWorkKey::AcquireQuest { .. })
                    }) =>
            {
                QuestLifecycleConfirmation::Giver(giver)
            }
            AcceptQuest { quest, giver } => QuestLifecycleConfirmation::Accept(quest, giver),
            TurnInQuest { quest, giver } => {
                QuestLifecycleConfirmation::TurnIn(quest, giver, QuestTurnInStep::Open)
            }
            RequestQuestReward { quest, giver } => {
                QuestLifecycleConfirmation::TurnIn(quest, giver, QuestTurnInStep::RequestReward)
            }
            ChooseQuestReward { quest, giver, .. } => {
                QuestLifecycleConfirmation::TurnIn(quest, giver, QuestTurnInStep::ChooseReward)
            }
            _ => return None,
        })
    }

    fn cancel_follow_up(&mut self, giver: EntityId) {
        if self.follow_up.is_some_and(|(pending, _)| pending == giver) {
            self.follow_up = None;
        }
    }

    fn take_nearby_follow_up(&mut self) -> Option<EntityId> {
        let (giver, at) = self.follow_up.take()?;
        if at.elapsed() > Duration::from_secs(5) || self.los_blocked.contains(&giver) {
            return None;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let command = GameplayCommand::Interact(giver);
        Self::can_interact_here(&snapshot, &command).then_some(giver)
    }

    fn can_interact_here(snapshot: &Snapshot, command: &GameplayCommand) -> bool {
        crate::action::spatial::is_in_range(snapshot, command) == Some(true)
            && crate::action::spatial::movement_requirement(snapshot, command).is_none()
    }

    fn confirm_quest_giver(&mut self, giver: EntityId, response: &'static str, actionable: bool) {
        if let Some((pending, started)) = self.pending_giver_interaction
            && pending == giver
        {
            self.watch_progress(
                ProgressActivity::QuestInteraction,
                giver,
                if actionable {
                    ProgressOutcome::Confirmed
                } else {
                    ProgressOutcome::Answered
                },
            );
            self.diagnostic(
                DiagnosticStream::Transition,
                response,
                serde_json::json!({"wait_ms": started.elapsed().as_millis()}),
            );
        }
        if self.state.authoritative.session.in_world
            && self
                .pending_giver_interaction
                .is_some_and(|(pending, _)| pending == giver)
        {
            self.pending_giver_interaction = None;
        }
    }

    fn preempt_facing_for_survival(&mut self, attacker: EntityId) {
        if self.pending_facing.as_ref().is_some_and(|pending| {
            pending.origin != PlanOrigin::Recovery || pending.target != Some(attacker)
        }) {
            self.finish_pending_facing("cancelled", "survival_combat");
        }
    }

    fn finish_pending_facing(&mut self, outcome: &'static str, reason: &'static str) {
        if let Some(pending) = self.pending_facing.take() {
            if matches!(outcome, "observed" | "timeout_fallback") {
                self.arm_facing_trace(&pending);
            } else {
                self.facing_trace = None;
            }
            self.report_facing_terminal(&pending, outcome, reason);
        }
    }

    fn arm_facing_trace(&mut self, pending: &PendingFacing) {
        self.facing_trace = Some((
            pending.facing_action_id,
            pending.blocked_command.clone(),
            pending.origin,
            Instant::now(),
        ));
    }

    fn report_facing_terminal(&mut self, pending: &PendingFacing, outcome: &str, reason: &str) {
        if let Some(target) = pending.target {
            let result = match outcome {
                "observed" => Some(ProgressOutcome::Confirmed),
                "timeout_fallback" => Some(ProgressOutcome::Unconfirmed),
                _ => None,
            };
            if let Some(result) = result {
                self.watch_progress(ProgressActivity::Facing, target, result);
            }
        }
        let observed = Instant::now();
        let threshold = Duration::from_secs(1);
        if outcome == "timeout_fallback" {
            self.record_scheduler_deadline(
                "facing",
                Some(threshold),
                pending.started_at + threshold,
                observed,
            );
        }
        let samples = &pending.samples;
        let last = (samples.matching_mover > samples.invalid_angle)
            .then_some(samples.last_orientation)
            .flatten();
        let orientation_evidence = if pending.confirmed {
            "confirmed"
        } else if samples.total == 0 {
            "no_orientation_update"
        } else if samples.matching_mover == 0 {
            "different_mover"
        } else if samples.invalid_angle == samples.matching_mover {
            "invalid_angle"
        } else if samples.unchanged == samples.matching_mover {
            "unchanged_orientation"
        } else if samples.outside_tolerance > 0 {
            "outside_tolerance"
        } else {
            "unconfirmed"
        };
        let (kind, spell) = match &pending.blocked_command {
            GameplayCommand::Cast { spell, .. } => ("cast", Some(*spell)),
            GameplayCommand::Attack(_) => ("attack", None),
            GameplayCommand::Loot(_) => ("loot", None),
            GameplayCommand::Interact(_) => ("interact", None),
            _ => ("other", None),
        };
        let current = pending
            .target
            .and_then(|target| self.state.authoritative.entities.0.get(&target))
            .and_then(|e| e.position);
        let target_movement_yards =
            pending
                .target_at_dispatch
                .zip(current)
                .and_then(|(start, end)| {
                    (start.map == end.map)
                        .then(|| Yards::between(start.point, end.point))
                        .flatten()
                        .map(|yards| yards.0)
                });
        self.diagnostic(DiagnosticStream::Transition, "facing_terminal", serde_json::json!({
            "facing_action_id": pending.facing_action_id,
            "blocked_action_id": pending.blocked_action_id,
            "target": pending.target, "mover": pending.mover,
            "orientation_samples": {
                "total": pending.samples.total, "matching_mover": pending.samples.matching_mover,
                "other_mover": pending.samples.other_mover, "unchanged": pending.samples.unchanged,
                "within_tolerance": pending.samples.within_tolerance, "outside_tolerance": pending.samples.outside_tolerance,
                "invalid_angle": pending.samples.invalid_angle, "last_orientation": pending.samples.last_orientation,
            },
            "orientation_evidence": orientation_evidence,
            "orientation": {
                "requested_rad": pending.orientation, "initial_rad": pending.initial_orientation, "latest_rad": last,
                "error_rad": last.map(|value| crate::action::spatial::angular_distance(value, pending.orientation)),
                "tolerance_rad": pending.tolerance
            },
            "blocked_action": {"kind": kind, "spell": spell},
            "fallback_ms": threshold.as_millis(),
            "observation_scope": "worker_projected_only",
            "stale_samples": serde_json::Value::Null,
            "outcome": outcome, "reason": reason,
            "elapsed_ms": observed.duration_since(pending.started_at).as_millis() as u64,
            "authoritatively_confirmed": pending.confirmed,
            "target_movement_yards": target_movement_yards,
            "target_map_changed": pending.target_at_dispatch.zip(current).map(|(a,b)| a.map != b.map),
        }));
    }

    async fn service_quest_facing(&mut self) -> Option<bool> {
        let pending = self.pending_facing.as_ref()?;
        let (command, stamp, position) = pending.quest.as_ref()?;
        let now = self.state.stamp();
        let authority_unchanged = (
            stamp.worker,
            stamp.mission,
            stamp.permission,
            stamp.ownership,
            stamp.movement,
        ) == (
            now.worker,
            now.mission,
            now.permission,
            now.ownership,
            now.movement,
        );
        let mover = self
            .state
            .authoritative
            .control
            .mover
            .or_else(|| self.authoritative_player_id());
        let present = crate::action::spatial::profile(command).is_some_and(|profile| {
            self.state
                .authoritative
                .entities
                .0
                .contains_key(&profile.target)
        });
        if !authority_unchanged
            || pending.mover != mover
            || !present
            || self.active_mover_position().is_none_or(|now| {
                now.map != position.map || now.point.distance(position.point) > 0.75
            })
            || self.pending_movement.is_some()
        {
            self.finish_pending_facing("cancelled", "quest_prerequisite_changed");
            return None;
        }
        if !pending.confirmed && pending.started_at.elapsed() < Duration::from_secs(1) {
            return Some(true);
        }
        let pending = self
            .pending_facing
            .take()
            .expect("checked facing prerequisite");
        self.arm_facing_trace(&pending);
        self.report_facing_terminal(
            &pending,
            if pending.confirmed {
                "observed"
            } else {
                "timeout_fallback"
            },
            if pending.confirmed {
                "authoritative_orientation"
            } else {
                "timeout"
            },
        );
        let (command, _, _) = pending.quest.expect("checked quest prerequisite");
        if !pending.confirmed
            && let Some(mover) = pending.mover
        {
            self.assumed_facing = Some((
                mover,
                pending.orientation,
                Instant::now() + Duration::from_secs(1),
            ));
        }
        self.diagnostic(DiagnosticStream::Transition, "quest_facing_resumed", serde_json::json!({
            "elapsed_ms": pending.started_at.elapsed().as_millis(), "confirmed": pending.confirmed,
        }));
        let running = self.propose_command(command, true).await;
        if !pending.confirmed {
            self.assumed_facing = None;
        }
        Some(running)
    }

    fn quest_transport_result(&mut self, action: ActionId, accepted: bool) {
        if !accepted
            && self
                .acceptance_trace
                .is_some_and(|(pending, _, _, _)| pending == action)
        {
            self.acceptance_trace = None;
        }
        let Some((pending, confirmation)) = self.pending_quest_transport else {
            return;
        };
        if pending != action {
            return;
        }
        self.pending_quest_transport = None;
        if accepted {
            return;
        }
        match confirmation {
            QuestLifecycleConfirmation::Giver(giver)
                if self
                    .pending_giver_interaction
                    .is_some_and(|(g, _)| g == giver) =>
            {
                self.pending_giver_interaction = None;
                self.defer_quest_giver(giver);
            }
            QuestLifecycleConfirmation::Accept(quest, giver)
                if self
                    .pending_accept
                    .is_some_and(|(q, g, _)| q == quest && g == giver) =>
            {
                self.pending_accept = None;
                self.defer_quest_giver(giver);
            }
            QuestLifecycleConfirmation::TurnIn(quest, giver, step)
                if self
                    .pending_turn_in
                    .is_some_and(|(q, g, _, s)| q == quest && g == giver && s == step) =>
            {
                self.pending_turn_in = None;
                self.defer_quest_interaction(quest, giver);
                self.opportunistic_turn_in_after
                    .insert(quest, Instant::now() + OPPORTUNISTIC_TURN_IN_RETRY_DELAY);
                self.last_quest_step = Some(Instant::now());
            }
            _ => return,
        }
        self.diagnostic(
            DiagnosticStream::Transition,
            "quest_transport_rejected",
            serde_json::json!({"action_id": action.get()}),
        );
    }

    async fn send_validated_action(&mut self, action: SendableAction) -> bool {
        let state = &self.state.authoritative;
        let next_swing_cast = match action.command() {
            GameplayCommand::Cast {
                spell,
                target: Some(target),
            } if state.capabilities.class_id == Some(1)
                && wow_policy::combat::selector::is_warrior_next_swing(*spell) =>
            {
                state.session.character_guid.map(|id| {
                    let player = EntityId(id);
                    let in_combat = state
                        .entities
                        .0
                        .get(&player)
                        .and_then(wow_state::entities::EntityState::in_combat)
                        == Some(true);
                    (player, *spell, *target, in_combat)
                })
            }
            _ => None,
        };
        let operator_cast = action.origin() == PlanOrigin::Operator;
        // A deferred/replayed action can reach the sender without being
        // selected against the latest history. Guard the actual send too.
        if next_swing_cast.is_some()
            && !operator_cast
            && self.warrior_next_swing.blocks_another_queue()
        {
            self.last_dispatch = DispatchOutcome::Rejected;
            return true;
        }
        let overpower_sent_at = if matches!(
            action.command(),
            GameplayCommand::Cast {
                spell: wow_state::capabilities::OVERPOWER_SPELL,
                ..
            }
        ) {
            Some(Millis::wall_clock_now().0)
        } else {
            None
        };
        let disease_application = match action.command() {
            GameplayCommand::Cast {
                spell,
                target: Some(target),
            } if self.state.authoritative.capabilities.class_id == Some(6)
                && matches!(
                    action.origin(),
                    PlanOrigin::SystemPolicy | PlanOrigin::Recovery
                ) =>
            {
                wow_policy::combat::selector::DeathKnightDisease::from_application_spell(*spell)
                    .map(|disease| (*target, disease))
            }
            _ => None,
        };
        let quest_dispatch = (action.origin() == PlanOrigin::SystemPolicy)
            .then(|| self.quest_lifecycle_confirmation(action.command()))
            .flatten();
        let repair_request = matches!(action.command(), GameplayCommand::RepairEquipment { .. });
        let skin_target = match action.command() {
            GameplayCommand::SkinCorpse { target, .. } => Some(*target),
            _ => None,
        };
        let gather_request = skin_target.is_some()
            || matches!(action.command(), GameplayCommand::GatherResource { .. });
        tracing::info!(lane=?self.state.lane, action=?action.id(), command=?action.command(), "validated gameplay action queued for proxy");
        let action_id = action.id();
        let move_position = match action.command() {
            GameplayCommand::MoveTo(position) => Some(*position),
            _ => None,
        };
        let gray_sale = if action.origin() == PlanOrigin::SystemPolicy
            && let GameplayCommand::VendorSell {
                item,
                item_guid,
                count,
                ..
            } = action.command()
        {
            let inventory = &self.state.authoritative.inventory;
            inventory.instances.get(item_guid).map(|instance| {
                let expected_money = if !self.bag_relief_needed() {
                    inventory.item_metadata.get(item).map(|metadata| {
                        inventory
                            .money
                            .saturating_add(u64::from(metadata.sell_price) * u64::from(*count))
                    })
                } else {
                    None
                };
                (*item_guid, instance.count, Instant::now(), expected_money)
            })
        } else {
            None
        };
        let combat_cast = self
            .diagnostics
            .is_some()
            .then(|| match action.command() {
                GameplayCommand::Cast { spell, target } if next_swing_cast.is_none() => {
                    Some((*spell, *target))
                }
                _ => None,
            })
            .flatten();
        let rogue_cheap_shot = action.origin() == PlanOrigin::SystemPolicy
            && matches!(action.command(), GameplayCommand::Cast { spell, .. }
                if *spell == wow_policy::combat::selector::ROGUE_CHEAP_SHOT);
        let sent = self.proxy.send(WorkerToProxy::Action(action)).await.is_ok();
        if sent && let Some((player, spell, target, in_combat)) = next_swing_cast {
            let now = Instant::now();
            self.warrior_next_swing
                .record(action_id, player, spell, target, in_combat, now);
        }
        if sent && rogue_cheap_shot {
            // A queued opener is not a confirmed cast. Do not repeat it on
            // the same stealth application while waiting for server evidence.
            self.rogue_cheap_shot_sent = true;
        }
        if sent && let Some((target, disease)) = disease_application {
            self.death_knight_openers.record_queued(target, disease);
        }
        if sent && let Some(at) = overpower_sent_at {
            self.last_overpower_attempt = Some((at, Instant::now()));
        }
        if sent && let Some((spell, target)) = combat_cast {
            self.combat_evidence
                .record_cast(action_id, spell, target, Instant::now());
        }
        if sent && let Some(sale) = gray_sale {
            self.bag_relief_sale_pending = Some(sale);
        }
        if sent && let Some(position) = move_position {
            let revision = self.state.authoritative.revision;
            let fields = self.pending_movement.as_mut().and_then(|movement| {
                if !movement.lifecycle.selected || movement.lifecycle.dispatched.is_some() {
                    return None;
                }
                movement.lifecycle.dispatched = Some((action_id, revision));
                movement.lifecycle.first_dispatched_position = Some(position);
                self.diagnostics
                    .is_some()
                    .then(|| movement.lifecycle_fields("dispatched"))
            });
            if let Some(fields) = fields {
                self.movement_lifecycle(fields);
            }
        }

        self.last_dispatch = if sent {
            DispatchOutcome::Sent
        } else {
            DispatchOutcome::TransportClosed
        };
        if sent && let Some(confirmation) = quest_dispatch {
            self.pending_quest_transport = Some((action_id, confirmation));
            let now = Instant::now();
            match confirmation {
                QuestLifecycleConfirmation::Giver(giver) => {
                    self.pending_giver_interaction = Some((giver, now))
                }
                QuestLifecycleConfirmation::Accept(quest, giver) => {
                    self.pending_accept = Some((quest, giver, now));
                    self.acceptance_trace = Some((action_id, quest, giver, now));
                }
                QuestLifecycleConfirmation::TurnIn(quest, giver, step) => {
                    self.pending_turn_in = Some((quest, giver, now, step))
                }
            }
            self.diagnostic(
                DiagnosticStream::Transition,
                "quest_interaction_dispatched",
                serde_json::json!({"confirmation_ms": QUEST_CONFIRMATION_TIMEOUT.as_millis()}),
            );
        }
        if sent && let Some(target) = skin_target {
            self.attempted_skinning.insert(target);
        }
        if sent && gather_request {
            // Preserve the stock cast/loot window; queuing never implies harvested loot.
            self.gather_dispatched_until = Some(Instant::now() + Duration::from_secs(6));
        }
        if sent && repair_request {
            self.repair_pending = Some((
                self.state.authoritative.inventory.equipment_condition,
                Instant::now(),
            ));
            self.repair_retry_after = None;
        }
        sent
    }

    /// Turn the active mover toward the target before retrying its action.
    async fn dispatch_facing_precondition(
        &mut self,
        snapshot: &Snapshot,
        requirement: FacingRequirement,
        action_origin: PlanOrigin,
        original_command: &GameplayCommand,
        blocked_action_id: ActionId,
    ) -> bool {
        let face = ProposedAction {
            id: ActionId(self.next_action),
            task: TaskId(self.next_task),
            origin: action_origin,
            stamp: self.state.stamp(),
            command: GameplayCommand::FaceDirection {
                orientation: requirement.orientation,
            },
        };
        self.next_action = self.next_action.wrapping_add(1).max(1);
        self.next_task = self.next_task.wrapping_add(1).max(1);

        match finalize(snapshot, self.validation_context(), face) {
            ValidationOutcome::Sendable(face) => {
                tracing::info!(lane=?self.state.lane, orientation=requirement.orientation, tolerance=requirement.tolerance, resume=?original_command, "shared facing precondition queued before targeted action");
                let facing_action_id = face.id();
                let sent = self.proxy.send(WorkerToProxy::Action(face)).await.is_ok();
                if sent {
                    self.finish_pending_facing("cancelled", "superseded");
                    let target =
                        crate::action::spatial::profile(original_command).map(|p| p.target);
                    let initial_orientation = self
                        .active_mover_position()
                        .map(|p| p.orientation)
                        .filter(|o| o.is_finite());
                    self.pending_facing = Some(PendingFacing {
                        facing_action_id,
                        blocked_action_id,
                        blocked_command: original_command.clone(),
                        initial_orientation,
                        samples: FacingSamples {
                            last_orientation: initial_orientation,
                            ..Default::default()
                        },
                        origin: action_origin,
                        target,
                        needs_living_target: matches!(
                            original_command,
                            GameplayCommand::Attack(_)
                                | GameplayCommand::PetAttack { .. }
                                | GameplayCommand::Cast { .. }
                        ) && target
                            .and_then(|id| self.state.authoritative.entities.0.get(&id))
                            .is_some_and(|entity| !entity.is_dead()),
                        target_at_dispatch: target
                            .and_then(|target| self.state.authoritative.entities.0.get(&target))
                            .and_then(|e| e.position),
                        mover: self.state.authoritative.control.mover.or_else(|| {
                            self.state
                                .authoritative
                                .session
                                .character_guid
                                .map(EntityId)
                        }),
                        orientation: requirement.orientation,
                        tolerance: requirement.tolerance,
                        confirmed: false,
                        quest: self
                            .quest_lifecycle_confirmation(original_command)
                            .and_then(|_| {
                                self.active_mover_position().map(|position| {
                                    (original_command.clone(), self.state.stamp(), position)
                                })
                            }),
                        started_at: Instant::now(),
                    });
                    self.diagnostic(DiagnosticStream::Transition, "facing_request", serde_json::json!({
                        "facing_action_id": facing_action_id, "blocked_action_id": blocked_action_id,
                        "target": target, "origin": format!("{action_origin:?}"), "fallback_ms": 1000,
                        "requested_orientation": requirement.orientation, "tolerance": requirement.tolerance,
                    }));
                }
                self.last_dispatch = if sent {
                    DispatchOutcome::DeferredSpatial
                } else {
                    DispatchOutcome::TransportClosed
                };
                sent
            }
            other => {
                tracing::warn!(lane=?self.state.lane, ?other, "shared facing precondition failed validation");
                self.last_dispatch = DispatchOutcome::Rejected;
                true
            }
        }
    }

    fn waiting(&mut self, reason: String) {
        if self.last_wait_reason.as_deref() != Some(reason.as_str()) {
            // Free-form reasons can contain user text. Publish only known categories.
            let category = match reason.as_str() {
                "login_player_missing" | "login_position_missing" | "login_settling" => {
                    reason.as_str()
                }
                "configured world session is not yet authoritative" => "session_not_ready",
                s if s.starts_with("lane paused") => "paused",
                s if s.starts_with("activation stage") => "activation",
                s if s.starts_with("movement step rejected") => "movement_step_rejected",
                s if s.starts_with("movement route planning") => "route_planning",
                s if s.contains("inventory is full") => "inventory_full",
                s if s.contains("cooldown") => "cooldown",
                s if s.contains("quest") => "quest",
                s if s.contains("combat") => "combat",
                _ => "other",
            };
            self.diagnostic(
                DiagnosticStream::Transition,
                "scheduler_waiting",
                serde_json::json!({"category":category,"mission_id":self.state.mission.id}),
            );
            tracing::info!(lane=?self.state.lane, reason=%reason, "mission scheduler waiting");
            self.last_wait_reason = Some(reason);
        }
    }

    fn clear_pending_quest_interactions(&mut self) {
        self.pending_accept = None;
        self.pending_giver_interaction = None;
        self.pending_quest_transport = None;
        self.follow_up = None;
        self.post_reward_offer = None;
        self.acceptance_trace = None;
        self.last_quest_giver_fallback = None;
        self.last_empty_quest_pull = None;
        self.last_empty_quest_field = None;
        self.empty_quest_hub_goal = None;
        self.empty_quest_hub_pull_until = None;
        self.pending_turn_in = None;
        self.reward_metadata_waiting = None;
    }

    fn reset_session_work(&mut self) {
        self.login_started = None;
        self.last_overpower_attempt = None;
        self.shaman_totems = Default::default();
        self.death_knight_openers = Default::default();
        self.rogue_cheap_shot_sent = false;
        self.warrior_next_swing = Default::default();
        self.quest_definition_retry.clear();
        self.progress_watchdog = ProgressWatchdog::default();
        self.gift_trade = Default::default();
        self.finish_debug_action("cancelled", "session_work_reset");
        self.debug_vendor_quote = None;
        self.fishing = Default::default();
        self.gather_dispatched_until = None;
        self.attempted_skinning.clear();
        self.group_pull_delay = None;
        self.next_standalone_group_heal = None;
        self.priest_shield_attempts.clear();
        self.last_quest_step = None;
        self.clear_pending_quest_interactions();
        // A new session forgets checked hubs; replacing a mission or dying does not.
        self.last_empty_quest_hub_end = None;
        self.empty_quest_checked_hubs.clear();
        self.empty_quest_discovery_trips = 0;
        self.giver_retry_after.clear();
        self.empty_quest_givers.clear();
        self.last_turn_in_search_query = None;
        self.turn_in_search_failures.clear();
        self.opportunistic_turn_in_after.clear();
        self.cancel_route_job();
        self.pending_movement = None;
        self.finish_pending_facing("cancelled", "session_reset");
        self.talent_flow = Default::default();
        self.training_report = None;
        self.combat_evidence = Default::default();
        self.facing_trace = None;
        self.facing_transport_trace = None;
        self.pending_quest_action = None;
        self.reset_local_searches();
        self.taming_lesson_attempts.clear();
        self.frostmane_exploration_sent = false;
        self.quest_start_search_attempts.clear();
        self.quest_discovery_sweep = None;
        self.quest_search_visited.clear();
        self.quest_waypoint_retry_after.clear();
        self.search_retry_after.clear();
        self.combat_target_retry_after.clear();
        self.current_work = None;
        self.last_wait_reason = None;
        self.last_dispatch = DispatchOutcome::Rejected;
        self.credited_quest_targets.clear();
        self.loot_retry_after.clear();
        self.bag_full_loot_targets.clear();
        self.bag_relief_equip_pending = None;
        self.bag_relief_list_pending = None;
        self.bag_relief_sale_pending = None;
        self.bag_relief_rejected_sales.clear();
        self.queried_item_templates.clear();
        self.looted_corpses.clear();
        self.corpses_ready_to_loot.clear();
        self.los_blocked.clear();
        self.los_attempts.clear();
        self.heal_spatial_failures.clear();
        self.server_range_recovery.clear();
        self.behind_reposition_pending.clear();
        self.behind_retry_after.clear();
        self.behind_retry_cast_allowed.clear();
        self.main_hand_recovery = MainHandRecovery::default();
        self.maintenance_retry_after.clear();
        self.active_player_recovery = None;
        self.recovery_vendor_buy_pending = None;
        self.repair_pending = None;
        self.repair_retry_after = None;
        self.remembered_class_trainers.clear();
        self.remembered_bankers.clear();
        self.bank_travel_retry_after = None;
        self.bank_open_pending = None;
        self.bank_deposit_pending = None;
        self.bank_retry_after = None;
        self.class_training_character = None;
        self.last_player_level = None;
        self.class_training_due = false;
        self.class_training_funding = None;
        self.class_trainer_travel_retry_after = None;
        self.last_maintenance_tick = None;
        self.last_maintenance_status = None;
        self.post_combat_loot = None;
        self.last_recovery_action = None;
        self.safety.reset_session();
        self.last_logged_player_life_status = None;
        self.last_survival_action = None;
        self.pve_interrupts = Default::default();
    }
}

const CORPSE_STALE_TARGET_DISTANCE: f32 = 6.0;

fn refresh_cached_post_combat_corpse(
    queued: &mut Option<(EntityId, Instant, Option<wow_state::entities::EntityState>)>,
    target: EntityId,
    observed: &wow_state::entities::EntityState,
) -> Option<WorldPosition> {
    if observed.health.is_some_and(|(current, _)| current > 0) {
        return None;
    }
    let Some((queued_target, _, cached)) = queued else {
        return None;
    };
    if *queued_target != target {
        return None;
    }
    let mut current = observed.clone();
    current.mark_dead();
    if let (Some(previous), Some(observed_position)) = (cached.as_ref(), current.position)
        && ((current.target.is_some() && current.target == previous.target)
            || (current.target.is_none() && previous.target.is_some()))
        && let Some(previous_position) = previous.position
        && previous_position.map == observed_position.map
        && previous_position.point.distance(observed_position.point) > CORPSE_STALE_TARGET_DISTANCE
    {
        // Keep the death-site correction when a later object update restores
        // the creature's stale spawn position. A death update can also clear
        // the target field, so an absent target does not invalidate the cached
        // correction.
        current.position = Some(previous_position);
    }
    let position = current.position;
    *cached = Some(current);
    position
}

fn current_loot_approach(snapshot: &Snapshot, target: EntityId) -> Option<(WorldPosition, f32)> {
    let target_position = crate::action::spatial::target_position(snapshot, target)?;
    let requirement =
        crate::action::spatial::movement_requirement(snapshot, &GameplayCommand::Loot(target))?;
    Some((
        WorldPosition {
            map: target_position.map,
            point: requirement.destination,
            orientation: target_position.orientation,
        },
        requirement.acceptable_range,
    ))
}

/// Replace an old creature location with the nearby unit it was attacking.
/// WotLK creature movement packets can leave the object's stored position at
/// its spawn point while the creature runs toward the player or pet.
fn relocate_moved_mob_corpse(
    state: &wow_state::AuthoritativeState,
    corpse: &mut wow_state::entities::EntityState,
) -> bool {
    let Some(attacker) = corpse.target else {
        return false;
    };
    let player = state.session.character_guid.map(EntityId);
    let player_is_attacker = player == Some(attacker);
    let pet_is_attacker = state.pet.guid == Some(attacker);
    if !player_is_attacker && !pet_is_attacker {
        return false;
    }

    let attacker_position = if player_is_attacker {
        state
            .control
            .active_position(state.position.player)
            .or_else(|| {
                state
                    .entities
                    .0
                    .get(&attacker)
                    .and_then(|entity| entity.position)
            })
    } else {
        state
            .entities
            .0
            .get(&attacker)
            .and_then(|entity| entity.position)
    };
    let (Some(corpse_position), Some(attacker_position)) = (corpse.position, attacker_position)
    else {
        return false;
    };
    if corpse_position.map != attacker_position.map
        || !corpse_position.point.is_finite()
        || !attacker_position.point.is_finite()
        || corpse_position.point.distance(attacker_position.point) <= CORPSE_STALE_TARGET_DISTANCE
    {
        return false;
    }

    corpse.position = Some(attacker_position);
    true
}

fn movement_step_due(last_step: Option<Instant>, now: Instant) -> bool {
    last_step.is_none_or(|at| {
        now.saturating_duration_since(at) >= MOVEMENT_STEP_INTERVAL - MOVEMENT_STEP_EARLY_TOLERANCE
    })
}

fn movement_step_distance(run_speed: f32, last_step: Option<Instant>, now: Instant) -> f32 {
    let elapsed = last_step
        .map(|at| now.saturating_duration_since(at))
        .unwrap_or(MOVEMENT_STEP_INTERVAL)
        .min(Duration::from_millis(250));
    run_speed * elapsed.as_secs_f32()
}

fn nearest_visible_gameobject(
    entities: &BTreeMap<EntityId, wow_state::entities::EntityState>,
    entry: u32,
    map: u32,
    from: Vec3,
) -> Option<EntityId> {
    entities
        .values()
        .filter(|entity| {
            entity.entry == entry && entity.kind == wow_state::entities::EntityKind::GameObject
        })
        .filter_map(|entity| {
            entity
                .position
                .filter(|position| position.map == map)
                .map(|position| (entity.id, position.point))
        })
        .min_by(|(_, left), (_, right)| left.distance(from).total_cmp(&right.distance(from)))
        .map(|(id, _)| id)
}

fn corpse_reclaim_is_safe(
    entities: &BTreeMap<EntityId, wow_state::entities::EntityState>,
    player: EntityId,
    corpse: WorldPosition,
) -> bool {
    !entities.iter().any(|(id, entity)| {
        *id != player
            && entity.hostile
            && !entity.is_dead()
            && entity.position.is_some_and(|position| {
                position.map == corpse.map
                    && position.point.distance(corpse.point) < CORPSE_HOSTILE_CLEARANCE_YARDS
            })
    })
}

fn corpse_reclaim_attempt_allowed(attempts: u8) -> bool {
    attempts < MAX_CORPSE_RECLAIM_ATTEMPTS
}

fn corpse_route_map_matches(player: WorldPosition, corpse: WorldPosition) -> bool {
    player.map == corpse.map
}

fn quest_confirmation_waiting(started: Instant, now: Instant) -> bool {
    now.saturating_duration_since(started) < QUEST_CONFIRMATION_TIMEOUT
}
fn giver_retry_delay(attempts: u8) -> Duration {
    Duration::from_secs(
        5_u64
            .saturating_mul(1_u64 << attempts.saturating_sub(1).min(3))
            .min(40),
    )
}

fn bounded_candidates(candidates: Vec<Vec3>, origin: Vec3) -> Vec<Vec3> {
    bounded_candidates_within(candidates, origin, QUEST_LOCAL_SEARCH_RADIUS)
}

fn objective_search_candidates(
    alternatives: Vec<Vec3>,
    origin: Vec3,
    destination: Vec3,
) -> (Vec<Vec3>, bool) {
    let candidates = bounded_candidates(alternatives, origin);
    // The radius limits the local sweep, not travel to the objective. Keep
    // the primary waypoint when there is no nearby hint; the normal route
    // planner still has to find a valid path before movement can proceed.
    if candidates.is_empty()
        && Yards::between(origin, destination)
            .is_some_and(|distance| distance.0 > QUEST_LOCAL_SEARCH_RADIUS)
    {
        return (vec![destination], true);
    }
    (candidates, false)
}

fn bounded_candidates_within(
    mut candidates: Vec<Vec3>,
    origin: Vec3,
    max_distance: f32,
) -> Vec<Vec3> {
    const LIMIT: usize = 5;
    let mut distances = [0.0; LIMIT];
    let mut kept = 0;
    // Keep the nearest distinct points in the processed prefix, in stable order.
    for index in 0..candidates.len() {
        let point = candidates[index];
        let distance = point.distance(origin);
        if !point.is_finite() || !(0.0..=max_distance).contains(&distance) {
            continue;
        }
        let slot = distances[..kept].partition_point(|&d| d <= distance);
        if slot == LIMIT || candidates[..kept].contains(&point) {
            continue;
        }
        kept = (kept + 1).min(LIMIT);
        candidates[slot..kept].rotate_right(1);
        distances[slot..kept].rotate_right(1);
        candidates[slot] = point;
        distances[slot] = distance;
    }
    candidates.truncate(kept);
    candidates
}

// Use explicit codes instead of Debug output, which can include local paths or details.
fn navigation_reason(error: &wow_navigation::NavigationError) -> &'static str {
    use wow_navigation::{NavigationError::*, detour::NavigationError as Cause};
    match error {
        NavigationDataError(_) => "NavigationDataError",
        Detour(cause) => match cause {
            Cause::Cancelled => "Cancelled",
            Cause::DeadlineExceeded { .. } => "DeadlineExceeded",
            Cause::Disconnected { .. } => "Disconnected",
            Cause::NoNearbyPolygon { .. } => "NoNearbyPolygon",
            Cause::SearchLimit { .. } => "SearchLimit",
            Cause::StartSurfaceMismatch { .. } => "StartSurfaceMismatch",
            Cause::WorkerUnavailable { .. } => "WorkerUnavailable",
            Cause::Superseded => "Superseded",
            Cause::Deferred => "Deferred",
            Cause::NoRoute { .. } => "NoRoute",
        },
        InvalidCoordinate => "InvalidCoordinate",
        MissingNavigationData => "MissingNavigationData",
        EmptyRoute => "EmptyRoute",
        RouteCursorMissing => "RouteCursorMissing",
        VerticalOnlyMovement => "VerticalOnlyMovement",
        ProjectionTooFar => "ProjectionTooFar",
        MissingRouteSurface => "MissingRouteSurface",
        NonGroundSurface => "NonGroundSurface",
        LocalGeometryUnavailable => "LocalGeometryUnavailable",
        LocalGeometryBlocked => "LocalGeometryBlocked",
        LocalGeometryUnknown => "LocalGeometryUnknown",
        LocalGeometryStale => "LocalGeometryStale",
        FloorDiscontinuity => "FloorDiscontinuity",
        RetryExhausted => "RetryExhausted",
        RoutePlannerBusy => "RoutePlannerBusy",
        RoutePlanningCancelled => "RoutePlanningCancelled",
        RoutePlanningDeadlineExceeded => "RoutePlanningDeadlineExceeded",
    }
}

fn is_terminal_navigation_failure(error: &wow_navigation::NavigationError) -> bool {
    matches!(
        error,
        wow_navigation::NavigationError::InvalidCoordinate
            | wow_navigation::NavigationError::MissingNavigationData
            | wow_navigation::NavigationError::RetryExhausted
    ) || error.is_path_failure()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MovementFailure {
    TimedOut,
    Stalled,
}

// Allow for corners, walking and planning, without extending the deadline on every retry.
fn route_budget(yards: f32) -> Duration {
    Duration::from_secs_f32(
        (yards / 3.5 + ROUTE_PLAN_DEADLINE.as_secs_f32())
            .clamp(MOVEMENT_OPERATION_TIMEOUT.as_secs_f32(), 900.0),
    )
}

fn combat_movement_route_is_safe(
    purpose: MovementPurpose,
    from: Vec3,
    points: &[Vec3],
    danger: &[Vec3],
) -> bool {
    use wow_policy::combat::survival::{escape_route_is_safe, tactical_route_is_safe};
    match purpose {
        MovementPurpose::TacticalReposition => tactical_route_is_safe(from, points, danger),
        MovementPurpose::Escape => {
            std::iter::once(from)
                .chain(points.iter().copied())
                .zip(points.iter().copied())
                .map(|(from, to)| from.distance(to))
                .sum::<f32>()
                <= 60.
                && escape_route_is_safe(from, points, danger)
        }
        _ => false,
    }
}

fn movement_failure(
    movement_elapsed: Duration,
    budget: Duration,
    no_progress_elapsed: Option<Duration>,
) -> Option<MovementFailure> {
    if movement_elapsed >= budget {
        Some(MovementFailure::TimedOut)
    } else if no_progress_elapsed.is_some_and(|elapsed| elapsed >= MOVEMENT_STALL_TIMEOUT) {
        Some(MovementFailure::Stalled)
    } else {
        None
    }
}

fn search_point_key(point: Vec3) -> (u32, u32, u32) {
    (point.x.to_bits(), point.y.to_bits(), point.z.to_bits())
}
fn resource_search_key(work: &QuestWorkKey) -> Option<SearchKey> {
    match *work {
        // quest == 0 identifies non-quest travel; a non-zero objective here
        // carries the gathering catalog entry for the active resource.
        QuestWorkKey::TravelToObjective {
            quest: 0,
            objective,
            ..
        } if objective != 0 => Some((u32::try_from(objective).ok()?, usize::MAX, 0)),
        _ => None,
    }
}

fn quest_search_key(work: &QuestWorkKey) -> Option<SearchKey> {
    match *work {
        QuestWorkKey::TravelToObjective {
            quest, objective, ..
        } if quest != 0 => Some((quest, objective, 0)),
        QuestWorkKey::CollectItem { quest, item } => Some((quest, usize::MAX, item)),
        _ => None,
    }
}

fn quest_start_search_point_key(map: u32, point: Vec3) -> SearchWaypoint {
    let (x, y, z) = search_point_key(point);
    (map, x, y, z)
}
fn turn_in_search_arrived(player: Vec3, destination: Vec3) -> bool {
    player.distance(destination) <= TURN_IN_SEARCH_RANGE
}
// The quest hint owns arrival, history and backoff. Only the route endpoint changes.
#[derive(Clone, Copy, Debug, Default)]
enum SearchDetour {
    #[default]
    Direct,
    Requested,
    Planned(Vec3),
}

const DETOUR_RANGE: f32 = 2.0;

impl PendingMovement {
    fn lifecycle_fields(&self, phase: &'static str) -> serde_json::Value {
        serde_json::json!({
            "movement_id": self.runtime.id.0,
            "work_id": self.work.id.0,
            "movement_epoch": self.runtime.epoch.get(),
            "phase": phase,
            "planned_position": self.destination_map_known.then_some(self.destination),
            "dispatched_position": self.lifecycle.first_dispatched_position,
            "action_id": self.lifecycle.dispatched.map(|(id, _)| id.get()),
            "transport_accepted": self.lifecycle.transport,
            "source": self.progress_source,
            "revision": self.progress_revision.map(StateRevision::get),
            "observed_after_dispatch": self.lifecycle.observed.is_some(),
        })
    }

    fn route_target(&self) -> Vec3 {
        match self.search_detour {
            SearchDetour::Planned(point) => point,
            _ => self.destination.point,
        }
    }

    fn request_search_detour(
        &mut self,
        error: &wow_navigation::NavigationError,
        mode: wow_navigation::LocomotionMode,
    ) -> bool {
        if matches!(error, wow_navigation::NavigationError::LocalGeometryBlocked)
            && mode == wow_navigation::LocomotionMode::Ground
            && self.purpose == MovementPurpose::SearchArea
            && quest_search_key(&self.work.key).is_some()
            && self.acceptable_range == QUEST_SEARCH_ARRIVAL_RANGE
            && matches!(self.search_detour, SearchDetour::Direct)
            && self.route_failures < 3
        {
            self.search_detour = SearchDetour::Requested;
            self.runtime.route = None;
            self.runtime.waypoint = 0;
            self.awaiting_progress = false;
            return true;
        }
        false
    }
}

fn search_detour_candidates(center: Vec3) -> [Vec3; 4] {
    [(10., 0.), (-10., 0.), (0., 10.), (0., -10.)]
        .map(|(x, y)| Vec3::new(center.x + x, center.y + y, center.z))
}

fn quest_search_arrived(player: Vec3, destination: Vec3) -> bool {
    player.distance(destination) <= QUEST_SEARCH_ARRIVAL_RANGE
}
fn quest_tool_search_arrived(player: Vec3, destination: Vec3) -> bool {
    player.distance(destination) <= QUEST_TOOL_SEARCH_RANGE
}
fn is_quest_search_work(movement: &PendingMovement) -> bool {
    matches!(
        movement.purpose,
        MovementPurpose::SearchArea | MovementPurpose::LocalExploration
    ) && matches!(
        &movement.work.key,
        QuestWorkKey::TravelToObjective { .. } | QuestWorkKey::CollectItem { .. }
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn navigation_diagnostic_codes_do_not_export_error_details() {
        use wow_navigation::{NavigationError, detour::NavigationError as Cause};

        let error = NavigationError::Detour(Cause::NoRoute {
            detail: "synthetic hidden context".into(),
        });
        assert_eq!(navigation_reason(&error), "NoRoute");
        assert_eq!(
            navigation_reason(&NavigationError::NavigationDataError(
                "synthetic local path".into()
            )),
            "NavigationDataError"
        );
    }

    use super::*;

    #[test]
    fn inventory_deltas_saturate_and_include_added_and_removed_items() {
        let stack = |item, count, guid| wow_state::inventory::InventoryItemInstance {
            item,
            count,
            guid: EntityId(guid),
            ..Default::default()
        };
        let after = inventory_totals(&[stack(1, u32::MAX, 1), stack(1, 1, 2), stack(2, 3, 3)]);
        let before = BTreeMap::from([(1, u32::MAX - 1), (3, 5)]);
        assert_eq!(
            inventory_increases(&after, &before),
            BTreeMap::from([(1, 1), (2, 3)])
        );
        assert_eq!(
            inventory_increases(&before, &after),
            BTreeMap::from([(3, 5)])
        );
    }

    fn low_health_recovery_state() -> wow_state::AuthoritativeState {
        let player = EntityId(1);
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(1);
        state.auras.by_entity.insert(player, Default::default());
        state.inventory.instances_authoritative = true;
        state.inventory.instances.insert(
            EntityId(2),
            wow_state::inventory::InventoryItemInstance {
                item: 100,
                guid: EntityId(2),
                backpack_slot: 23,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            100,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Conjured Bread".into(),
                item_class: 0,
                subclass: 5,
                use_spell_id: 200,
                allowable_class: 0,
                required_level: 1,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                kind: wow_state::entities::EntityKind::Player,
                health: Some((50, 100)),
                level: Some(10),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        state
    }

    #[tokio::test]
    async fn player_recovery_dispatches_shared_item_command_and_waits_for_server_progress() {
        let mut engine = test_engine(Mission::quest(MissionId(1)), low_health_recovery_state()).0;
        let (proxy_tx, mut proxy) = mpsc::channel(4);
        engine.proxy = proxy_tx;

        assert!(engine.tick_maintenance().await.unwrap());
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("recovery item action") else {
            panic!("expected a typed item action")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::UseItemInstance {
                item: 100,
                item_guid: EntityId(2),
                backpack_slot: 23,
                spell: 200,
                target: Some(EntityId(1)),
                cast_count: 0,
            }
        );
        assert!(engine.active_player_recovery.is_some());

        engine
            .state
            .authoritative
            .auras
            .by_entity
            .get_mut(&EntityId(1))
            .unwrap()
            .insert(
                0,
                wow_state::auras::AuraInstance {
                    slot: 0,
                    spell: 200,
                    positive: Some(true),
                    caster: Some(EntityId(1)),
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: None,
                },
            );
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_active_player_recovery(&snapshot, Instant::now()));
        assert!(engine.active_player_recovery.as_ref().unwrap().aura_seen);

        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((80, 100));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_active_player_recovery(&snapshot, Instant::now()));
        assert!(engine.active_player_recovery.is_some());

        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((90, 100));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(!engine.tick_active_player_recovery(&snapshot, Instant::now()));
        assert!(engine.active_player_recovery.is_none());
    }

    #[tokio::test]
    async fn player_recovery_uses_authoritative_drink_for_low_mana() {
        let mut state = low_health_recovery_state();
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.health = Some((100, 100));
        player.power = Some((20, 100));
        player.power_type = Some(0);
        state.inventory.instances.clear();
        state.inventory.item_metadata.clear();
        state.inventory.instances.insert(
            EntityId(3),
            wow_state::inventory::InventoryItemInstance {
                item: 101,
                guid: EntityId(3),
                backpack_slot: 24,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            101,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Conjured Water".into(),
                item_class: 0,
                subclass: 5,
                use_spell_id: 201,
                allowable_class: 0,
                required_level: 1,
                ..Default::default()
            },
        );
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);

        assert!(engine.tick_maintenance().await.unwrap());
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("drink item action") else {
            panic!("expected a typed drink action")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::UseItemInstance {
                item: 101,
                item_guid: EntityId(3),
                backpack_slot: 24,
                spell: 201,
                target: Some(EntityId(1)),
                cast_count: 0,
            }
        );
        assert_eq!(
            engine
                .active_player_recovery
                .as_ref()
                .unwrap()
                .selection
                .kind,
            wow_policy::maintenance::PlayerRecoveryKind::Drink
        );
    }

    #[test]
    fn combat_preempts_player_recovery_and_arms_bounded_retry() {
        let mut engine = test_engine(Mission::quest(MissionId(1)), low_health_recovery_state()).0;
        let now = Instant::now();
        let selection = wow_policy::maintenance::select_player_recovery_item(
            &Snapshot::from_state(&engine.state.authoritative),
        )
        .unwrap();
        engine.active_player_recovery = Some(ActivePlayerRecovery {
            selection: selection.clone(),
            started_at: now,
            deadline: now + PLAYER_RECOVERY_MAX,
            last_progress_at: now,
            last_resource: 50,
            aura_seen: false,
        });
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .unit_flags = Some(0x0008_0000);

        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(!engine.tick_active_player_recovery(&snapshot, now));
        assert!(engine.active_player_recovery.is_none());
        assert_eq!(
            engine
                .maintenance_retry_after
                .get(&(selection.spell, selection.player)),
            Some(&(now + PLAYER_RECOVERY_RETRY))
        );
    }

    #[tokio::test]
    async fn observed_direct_threat_preempts_active_recovery_before_player_combat_flags() {
        use wow_state::entities::{EntityKind, EntityState};

        let mut state = low_health_recovery_state();
        let player = EntityId(1);
        let point = WorldPosition {
            map: 1,
            ..Default::default()
        };
        state.position.player = Some(point);
        state.capabilities.specialization_tree = Some(0);
        let player_state = state.entities.0.get_mut(&player).unwrap();
        player_state.position = Some(point);
        player_state.power_type = Some(1);
        player_state.power = Some((20, 100));
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        assert!(engine.tick_maintenance().await.unwrap());
        assert!(matches!(
            proxy.try_recv(),
            Ok(WorkerToProxy::Action(action)) if matches!(action.command(), GameplayCommand::UseItemInstance { .. })
        ));
        assert!(engine.active_player_recovery.is_some());

        let attacker = EntityState {
            id: EntityId(9),
            kind: EntityKind::Unit,
            hostile: true,
            target: Some(player),
            position: Some(WorldPosition {
                map: 2,
                point: Vec3::new(3., 0., 0.),
                ..point
            }),
            health: Some((100, 100)),
            level: Some(10),
            ..Default::default()
        };
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::EntityUpsert {
                        entity: attacker.clone(),
                    }
                ))
                .await
        );
        assert!(
            engine.active_player_recovery.is_some(),
            "a stale attacker on a different map must not release recovery"
        );
        assert!(proxy.try_recv().is_err());

        let current = EntityId(10);
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::EntityUpsert {
                        entity: EntityState {
                            id: current,
                            position: Some(WorldPosition {
                                point: Vec3::new(3., 0., 0.),
                                ..point
                            }),
                            ..attacker
                        },
                    }
                ))
                .await
        );
        assert_eq!(
            engine.state.authoritative.entities.0[&player].in_combat(),
            Some(false)
        );
        assert!(
            engine.active_player_recovery.is_none(),
            "direct threat evidence must release recovery on this observation"
        );
        assert!(
            engine
                .maintenance_retry_after
                .get(&(200, player))
                .is_some_and(|deadline| *deadline > Instant::now())
        );
        let response = proxy.try_recv();
        assert!(
            matches!(
                &response,
                Ok(WorkerToProxy::Action(action)) if action.origin() == PlanOrigin::Recovery && action.command() == &GameplayCommand::Attack(current)
            ),
            "the same observation must hand off to eligible defense: {response:?}; wait={:?}",
            engine.last_wait_reason,
        );
    }

    #[test]
    fn unarmed_retry_is_per_weapon_and_resets_only_on_observed_main_hand() {
        let mut recovery = MainHandRecovery::default();
        for seconds in [15, 30, 60, 120, 120] {
            assert_eq!(recovery.delay(101).as_secs(), seconds);
            recovery.observe(&BTreeMap::from([(15, 0), (16, 202)]));
        }
        assert_eq!(recovery.delay(102).as_secs(), 15);
        recovery.observe(&BTreeMap::from([(15, 101)]));
        assert_eq!(recovery.delay(101).as_secs(), 15);
    }

    #[test]
    fn recovery_vendor_purchase_wait_is_bounded_and_tracks_inventory_changes() {
        let now = Instant::now();
        let deadline = now + RECOVERY_VENDOR_BUY_PENDING_TIMEOUT;
        assert!(!recovery_vendor_buy_pending_done(4, 4, deadline, now));
        assert!(recovery_vendor_buy_pending_done(4, 5, deadline, now));
        assert!(recovery_vendor_buy_pending_done(4, 4, deadline, deadline));
    }

    #[test]
    fn health_and_mana_potions_share_a_one_hour_fallback_lockout() {
        let now = Instant::now();
        let lockout = now + COMBAT_POTION_FALLBACK_LOCKOUT;
        assert!(!combat_potion_lockout_ready(Some(lockout), now));
        assert!(combat_potion_lockout_ready(Some(lockout), lockout));
        assert!(combat_potion_lockout_ready(None, now));
        assert_eq!(COMBAT_POTION_FALLBACK_LOCKOUT, Duration::from_secs(3_600));
    }

    #[test]
    fn mail_action_wait_suppresses_duplicates_until_state_changes_or_timeout() {
        let now = Instant::now();
        let deadline = now + MAILBOX_ACTION_TIMEOUT;
        assert!(waiting_for_mail_observation(9, 9, deadline, now));
        assert!(!waiting_for_mail_observation(9, 10, deadline, now));
        assert!(!waiting_for_mail_observation(9, 9, deadline, deadline));
    }

    #[test]
    fn survival_item_retry_windows_are_independent_of_the_potion_lockout() {
        let now = Instant::now();
        assert_eq!(COMBAT_HEALTHSTONE_RETRY, Duration::from_secs(5));
        assert_eq!(COMBAT_EMERGENCY_HEALTH_ITEM_RETRY, Duration::from_secs(30));
        assert!(!combat_item_retry_ready(
            Some(now + COMBAT_HEALTHSTONE_RETRY),
            now
        ));
        assert!(combat_item_retry_ready(
            Some(now + COMBAT_HEALTHSTONE_RETRY),
            now + COMBAT_HEALTHSTONE_RETRY
        ));
        assert!(combat_potion_lockout_ready(None, now));
        assert!(!combat_potion_lockout_ready(
            Some(now + COMBAT_POTION_FALLBACK_LOCKOUT),
            now
        ));
    }
    use crate::activity::ActivityArbiter;

    #[test]
    fn group_follow_spacing_uses_party_and_raid_roles() {
        for (intent, expected) in [
            (
                MissionIntent::Party {
                    role: GroupRole::Tank,
                },
                4.0,
            ),
            (
                MissionIntent::Raid {
                    role: GroupRole::Healer,
                },
                20.0,
            ),
            (
                MissionIntent::Party {
                    role: GroupRole::Ranged,
                },
                17.0,
            ),
            (
                MissionIntent::Raid {
                    role: GroupRole::Melee,
                },
                5.0,
            ),
            (MissionIntent::Idle, 17.0),
        ] {
            assert_eq!(group_follow_stop_distance(&intent), expected);
        }
    }

    #[tokio::test]
    async fn assigned_healer_heals_a_reachable_roster_member_without_an_enemy() {
        use wow_state::entities::{EntityKind, EntityState};
        use wow_state::group::{GroupLootMethod, GroupMember, ObservedGroupRoster};
        let (mut engine, mut proxy, enemy) = interrupt_fixture();
        engine.state.mission.intent = MissionIntent::Party {
            role: GroupRole::Healer,
        };
        let state = &mut engine.state.authoritative;
        state.entities.0.remove(&enemy);
        state.active_casts.clear();
        state.capabilities.class_id = Some(5);
        state.capabilities.specialization_tree = Some(0);
        state.capabilities.spells.clear();
        state.capabilities.spells.insert(2061);
        let player_position = state.position.player.unwrap();
        let tank = EntityId(51);
        let unreachable = EntityId(52);
        for (guid, health, distance) in [(tank, 20, 5.), (unreachable, 5, 60.)] {
            state.entities.0.insert(
                guid,
                EntityState {
                    id: guid,
                    kind: EntityKind::Player,
                    health: Some((health, 100)),
                    position: Some(WorldPosition {
                        point: Vec3::new(distance, 0., 0.),
                        ..player_position
                    }),
                    ..Default::default()
                },
            );
        }
        state.group.update_roster(ObservedGroupRoster {
            group: EntityId(80),
            counter: 1,
            leader: tank,
            raid: false,
            members: [tank, unreachable]
                .into_iter()
                .map(|entity| GroupMember {
                    entity,
                    online: true,
                    ..Default::default()
                })
                .collect(),
            loot_method: GroupLootMethod::NeedBeforeGreed,
        });
        assert!(engine.tick_group_encounter().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("healer cast without an enemy")
        else {
            panic!("expected a friendly spell");
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::Cast {
                spell: 2061,
                target: Some(tank)
            }
        );
        assert!(engine.pending_movement.is_none());
        assert!(engine.tick_group_encounter().await);
        assert!(
            proxy.try_recv().is_err(),
            "don't repeat while awaiting cast/GCD observation"
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::CastFailed {
                    spell: 2061,
                    reason: 47,
                    target: Some(tank),
                }))
                .await
        );
        engine.next_standalone_group_heal = None;
        assert!(engine.tick_group_encounter().await);
        assert!(
            proxy.try_recv().is_err(),
            "unchanged geometry must not retry the failed heal"
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&tank)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x += 2.;
        assert!(engine.tick_group_encounter().await);
        let WorkerToProxy::Action(retry) = proxy
            .try_recv()
            .expect("materially changed tank position permits a retry")
        else {
            panic!("expected friendly heal retry");
        };
        assert_eq!(
            retry.command(),
            &GameplayCommand::Cast {
                spell: 2061,
                target: Some(tank)
            }
        );
        engine.next_standalone_group_heal = None;
        assert!(engine.tick_group_encounter().await);
        assert!(
            proxy.try_recv().is_err(),
            "same changed position gets only one bounded attempt"
        );
    }

    #[tokio::test]
    async fn discipline_tank_shield_needs_full_auras_respects_heals_and_does_not_repeat_on_silence()
    {
        use wow_state::entities::{EntityKind, EntityState};
        use wow_state::group::{GroupLootMethod, GroupMember, ObservedGroupRoster};
        let (mut engine, mut proxy, enemy) = interrupt_fixture();
        engine.state.mission.intent = MissionIntent::Party {
            role: GroupRole::Healer,
        };
        let state = &mut engine.state.authoritative;
        state.entities.0.remove(&enemy);
        state.active_casts.clear();
        state.capabilities.class_id = Some(5);
        state.capabilities.specialization_tree = Some(0);
        state.capabilities.spells = [17, 2061].into_iter().collect();
        let tank = EntityId(51);
        let at = state.position.player.unwrap();
        state.entities.0.insert(
            tank,
            EntityState {
                id: tank,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                position: Some(WorldPosition {
                    point: Vec3::new(5., 0., 0.),
                    ..at
                }),
                unit_flags: Some(0x0008_0000),
                ..Default::default()
            },
        );
        state.group.update_roster(ObservedGroupRoster {
            group: EntityId(80),
            counter: 1,
            leader: tank,
            raid: false,
            members: vec![GroupMember {
                entity: tank,
                online: true,
                role: Some("tank".into()),
                ..Default::default()
            }],
            loot_method: GroupLootMethod::NeedBeforeGreed,
        });
        let aura_snapshot = |auras| {
            LaneMessage::Observation(ProtocolObservation::AuraSnapshot {
                entity: tank,
                auras,
            })
        };
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::AuraSlot {
                    entity: tank,
                    slot: 0,
                    aura: None
                }))
                .await
        );
        assert!(engine.tick_group_encounter().await);
        assert!(
            proxy.try_recv().is_err(),
            "slot silence is not complete evidence"
        );
        let weakened = wow_state::auras::AuraInstance {
            slot: 0,
            spell: 6788,
            positive: Some(false),
            caster: None,
            max_duration_ms: None,
            remaining_ms: None,
            observed_at_ms: None,
        };
        assert!(engine.handle(aura_snapshot(vec![weakened])).await);
        assert!(engine.tick_group_encounter().await);
        assert!(proxy.try_recv().is_err(), "Weakened Soul blocks shield");
        assert!(engine.handle(aura_snapshot(vec![])).await);
        {
            let target = engine
                .state
                .authoritative
                .entities
                .0
                .get_mut(&tank)
                .unwrap();
            target.health = Some((67, 100));
            target.position.as_mut().unwrap().point.x = 42.;
        }
        assert!(engine.tick_group_encounter().await);
        assert!(
            proxy.try_recv().is_err(),
            "do not move or cast for an out-of-range shield"
        );
        assert!(engine.pending_movement.is_none());
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&tank)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 5.;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&tank)
            .unwrap()
            .health = Some((20, 100));
        assert!(engine.tick_group_encounter().await);
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::Cast { spell: 2061, target: Some(tank) }));
        engine.next_standalone_group_heal = None;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&tank)
            .unwrap()
            .health = Some((60, 100));
        assert!(engine.tick_group_encounter().await);
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::Cast { spell: 17, target: Some(tank) }));
        engine.state.authoritative.capabilities.spells.remove(&2061);
        engine.next_standalone_group_heal = None;
        engine.priest_shield_attempts.get_mut(&tank).unwrap().1 -= Duration::from_secs(5);
        assert!(engine.tick_group_encounter().await);
        assert!(
            proxy.try_recv().is_err(),
            "elapsed time without a new snapshot is not confirmation"
        );
        let update = |aura| {
            LaneMessage::Observation(ProtocolObservation::AuraSlot {
                entity: tank,
                slot: 0,
                aura,
            })
        };
        let aura = wow_state::auras::AuraInstance {
            slot: 0,
            spell: 6788,
            positive: Some(false),
            caster: None,
            max_duration_ms: None,
            remaining_ms: None,
            observed_at_ms: None,
        };
        assert!(engine.handle(update(Some(aura.clone()))).await);
        assert!(engine.tick_group_encounter().await);
        assert!(
            proxy.try_recv().is_err(),
            "known Weakened Soul still prevents redispatch"
        );
        assert!(engine.handle(update(None)).await);
        assert!(engine.tick_group_encounter().await);
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::Cast { spell: 17, target: Some(tank) }));
    }

    fn group_engagement_fixture() -> (LaneEngine, Snapshot, EntityId) {
        let player = EntityId(1);
        let member = EntityId(2);
        let target = EntityId(9);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Active;
        authoritative.group.generation = 4;
        authoritative
            .group
            .members
            .push(wow_state::group::GroupMember {
                entity: member,
                online: true,
                ..Default::default()
            });
        authoritative.group.encounter_target = Some(target);
        authoritative.entities.0.insert(
            target,
            wow_state::entities::EntityState {
                id: target,
                hostile: true,
                health: Some((100, 100)),
                target: Some(member),
                unit_flags: Some(0x0008_0000),
                ..Default::default()
            },
        );
        let (engine, _) = test_engine(
            Mission {
                id: MissionId(92),
                intent: MissionIntent::Party {
                    role: GroupRole::Melee,
                },
                permissions: PermissionSet::MOVE | PermissionSet::COMBAT,
            },
            authoritative,
        );
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        (engine, snapshot, target)
    }

    #[test]
    fn group_pull_timer_starts_on_observed_engagement_and_is_target_scoped() {
        let (mut engine, snapshot, target) = group_engagement_fixture();
        let now = Instant::now();
        assert!(!engine.group_pull_delay_elapsed(
            &snapshot,
            GroupRole::Melee,
            Some(EntityId(1)),
            target,
            now,
        ));
        assert!(engine.group_pull_delay.is_some());

        engine.group_pull_delay = Some(GroupPullDelay {
            target,
            group_generation: snapshot.state.group.generation,
            map: Some(1),
            started_at: now - Duration::from_millis(1_501),
        });
        assert!(engine.group_pull_delay_elapsed(
            &snapshot,
            GroupRole::Melee,
            Some(EntityId(1)),
            target,
            now,
        ));

        let other_target = EntityId(10);
        let mut changed = snapshot.clone();
        changed.state.group.encounter_target = Some(other_target);
        changed.state.entities.0.insert(
            other_target,
            wow_state::entities::EntityState {
                id: other_target,
                hostile: true,
                target: Some(EntityId(2)),
                unit_flags: Some(0x0008_0000),
                ..Default::default()
            },
        );
        assert!(!engine.group_pull_delay_elapsed(
            &changed,
            GroupRole::Melee,
            Some(EntityId(1)),
            other_target,
            now,
        ));
        assert_eq!(engine.group_pull_delay.unwrap().target, other_target);

        engine.group_pull_delay.as_mut().unwrap().started_at = now - Duration::from_millis(1_501);
        let mut new_group = changed.clone();
        new_group.state.group.generation += 1;
        assert!(!engine.group_pull_delay_elapsed(
            &new_group,
            GroupRole::Melee,
            Some(EntityId(1)),
            other_target,
            now,
        ));
        assert_eq!(
            engine.group_pull_delay.unwrap().group_generation,
            new_group.state.group.generation
        );

        engine.group_pull_delay.as_mut().unwrap().started_at = now - Duration::from_millis(1_501);
        let mut new_map = new_group.clone();
        new_map.state.position.player.as_mut().unwrap().map = 2;
        assert!(!engine.group_pull_delay_elapsed(
            &new_map,
            GroupRole::Melee,
            Some(EntityId(1)),
            other_target,
            now,
        ));
        assert_eq!(engine.group_pull_delay.unwrap().map, Some(2));
    }

    #[test]
    fn group_pull_timer_clears_when_engagement_is_lost_or_tank_takes_over() {
        let (mut engine, snapshot, target) = group_engagement_fixture();
        let now = Instant::now();
        engine.group_pull_delay_elapsed(
            &snapshot,
            GroupRole::Melee,
            Some(EntityId(1)),
            target,
            now,
        );

        let mut disengaged = snapshot.clone();
        disengaged
            .state
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .unit_flags = Some(0);
        assert!(!engine.group_pull_delay_elapsed(
            &disengaged,
            GroupRole::Melee,
            Some(EntityId(1)),
            target,
            now,
        ));
        assert!(engine.group_pull_delay.is_none());

        engine.group_pull_delay_elapsed(
            &snapshot,
            GroupRole::Melee,
            Some(EntityId(1)),
            target,
            now,
        );
        assert!(engine.group_pull_delay_elapsed(
            &snapshot,
            GroupRole::Tank,
            Some(EntityId(1)),
            target,
            now,
        ));
        assert!(engine.group_pull_delay.is_none());
    }

    #[tokio::test]
    async fn login_requires_local_player_and_position_even_after_settling() {
        use wow_state::entities::{EntityKind, EntityState};
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), Default::default());
        let position = WorldPosition::default();
        let login = ProtocolObservation::EnteredWorld {
            character_guid: 1,
            position: Some(position),
        };
        engine.handle(LaneMessage::Observation(login.clone())).await;
        assert!(engine.tick_mission().await);
        assert!(engine.pending_movement.is_none());
        assert!(proxy.try_recv().is_err());
        engine.login_started = Some(Instant::now() - Duration::from_secs(10));
        let mut player = EntityState {
            id: EntityId(2),
            kind: EntityKind::Player,
            health: Some((10, 10)),
            position: Some(position),
            ..Default::default()
        };
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::EntityUpsert {
                    entity: player.clone(),
                },
            ))
            .await;
        assert!(engine.login_pending());
        player.id = EntityId(1);
        player.position = None;
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::EntityUpsert {
                    entity: player.clone(),
                },
            ))
            .await;
        assert!(engine.login_pending());
        player.position = Some(position);
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::EntityUpsert {
                    entity: player.clone(),
                },
            ))
            .await;
        assert!(!engine.login_pending());
        engine.handle(LaneMessage::Observation(login)).await;
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::EntityUpsert { entity: player },
            ))
            .await;
        assert!(engine.login_pending());
        assert_eq!(engine.last_wait_reason.as_deref(), Some("login_settling"));
        engine
            .handle(LaneMessage::Observation(ProtocolObservation::LeftWorld))
            .await;
        assert!(engine.login_started.is_none());
    }

    #[tokio::test]
    async fn headless_default_does_not_replace_a_same_character_mission_after_reconnect() {
        let mut engine = test_engine(Mission::idle(), wow_state::AuthoritativeState::default()).0;
        for (step, character) in [42, 42, 42, 43].into_iter().enumerate() {
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::EnteredWorld {
                        character_guid: character,
                        position: None,
                    },
                ))
                .await;
            engine
                .handle(LaneMessage::DefaultHeadlessMission {
                    character_guid: character,
                    mission_id: MissionId(character),
                })
                .await;
            let mut default = Mission::quest(MissionId(character));
            default.permissions.insert(PermissionSet::CHAT);
            if step == 0 {
                assert_eq!(engine.state.mission, default);
                let original = Mission::gather(MissionId(501), "Copper Vein");
                engine.handle(LaneMessage::ReplaceMission(original)).await;
            } else if step == 1 {
                assert_eq!(
                    engine.state.mission,
                    Mission::gather(MissionId(501), "Copper Vein")
                );
                engine
                    .handle(LaneMessage::ReplaceMission(Mission::idle()))
                    .await;
            } else if step == 2 {
                assert_eq!(engine.state.mission, Mission::idle());
            } else {
                assert_eq!(engine.state.mission, default);
            }
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::LeftWorld))
                .await;
        }
    }

    #[tokio::test]
    async fn group_pull_timer_clears_on_world_and_mission_changes() {
        let (mut engine, _, target) = group_engagement_fixture();
        let timer = || GroupPullDelay {
            target,
            group_generation: 4,
            map: Some(1),
            started_at: Instant::now(),
        };
        engine.group_pull_delay = Some(timer());
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::WorldChanged {
                    character_guid: 1,
                    position: WorldPosition {
                        map: 2,
                        point: Vec3::new(10.0, 10.0, 0.0),
                        orientation: 0.0,
                    },
                },
            ))
            .await;
        assert!(engine.group_pull_delay.is_none());

        engine.group_pull_delay = Some(timer());
        engine
            .handle(LaneMessage::ReplaceMission(Mission::idle()))
            .await;
        assert!(engine.group_pull_delay.is_none());
    }

    #[test]
    fn rogue_restock_vendor_must_be_a_live_cataloged_seller_within_interaction_range() {
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let seller = catalog
            .world()
            .vendor_services
            .iter()
            .find(|service| service.can_sell && !service.spawns.is_empty())
            .expect("catalog contains a seller");
        let spawn = &seller.spawns[0];
        let position = WorldPosition {
            map: spawn.map_id,
            point: Vec3::new(spawn.x, spawn.y, spawn.z),
            orientation: 0.0,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.character_guid = Some(7);
        state.position.player = Some(position);
        let vendor = EntityId(55);
        state.entities.0.insert(
            vendor,
            wow_state::entities::EntityState {
                id: vendor,
                entry: seller.entry_id,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                position: Some(position),
                ..Default::default()
            },
        );
        assert_eq!(
            nearby_sell_vendor(&Snapshot::from_state(&state)),
            Some(vendor)
        );

        state.entities.0.get_mut(&vendor).unwrap().position = Some(WorldPosition {
            point: Vec3::new(position.point.x + 6.0, position.point.y, position.point.z),
            ..position
        });
        assert_eq!(nearby_sell_vendor(&Snapshot::from_state(&state)), None);
    }

    #[test]
    fn class_trainer_selection_requires_observed_class_service_flags_and_range() {
        let position = WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let trainer = EntityId(55);
        let mut state = wow_state::AuthoritativeState::default();
        state.position.player = Some(position);
        state.entities.0.insert(
            trainer,
            wow_state::entities::EntityState {
                id: trainer,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                npc_flags: Some(0x30),
                position: Some(position),
                ..Default::default()
            },
        );
        assert_eq!(
            nearby_class_trainer(&Snapshot::from_state(&state)),
            Some(trainer)
        );

        state.entities.0.get_mut(&trainer).unwrap().npc_flags = Some(0x50);
        assert_eq!(nearby_class_trainer(&Snapshot::from_state(&state)), None);
        state.entities.0.get_mut(&trainer).unwrap().npc_flags = Some(0x30);
        state.entities.0.get_mut(&trainer).unwrap().position = Some(WorldPosition {
            point: Vec3::new(6.0, 0.0, 0.0),
            ..position
        });
        assert_eq!(nearby_class_trainer(&Snapshot::from_state(&state)), None);
    }

    #[test]
    fn remembered_class_trainer_requires_recent_same_map_location_within_detour_radius() {
        let now = Instant::now();
        let player_position = WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let destination = WorldPosition {
            point: Vec3::new(29.0, 0.0, 0.0),
            ..player_position
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.position.player = Some(player_position);
        let snapshot = Snapshot::from_state(&state);
        let memory = BTreeMap::from([(1, (destination, now))]);
        assert_eq!(
            remembered_class_trainer_destination(&snapshot, &memory, now),
            Some(destination)
        );

        let far = WorldPosition {
            point: Vec3::new(31.0, 0.0, 0.0),
            ..player_position
        };
        assert_eq!(
            remembered_class_trainer_destination(
                &snapshot,
                &BTreeMap::from([(1, (far, now))]),
                now
            ),
            None
        );
        assert_eq!(
            remembered_class_trainer_destination(
                &snapshot,
                &BTreeMap::from([(2, (destination, now))]),
                now
            ),
            None
        );
        assert_eq!(
            remembered_class_trainer_destination(
                &snapshot,
                &memory,
                now + CLASS_TRAINER_MEMORY_MAX_AGE + Duration::from_secs(1)
            ),
            None
        );
    }

    #[test]
    fn trainer_travel_obeys_permission_group_money_combat_and_quest_gates() {
        let position = WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let player = EntityId(1);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(position);
        authoritative.inventory.money = CLASS_TRAINER_MONEY_RESERVE_COPPER + 1;
        authoritative.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                kind: wow_state::entities::EntityKind::Player,
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), authoritative);
        engine.class_training_due = true;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.class_trainer_travel_allowed(&snapshot));

        engine.state.mission.permissions = PermissionSet::MAINTENANCE;
        assert!(!engine.class_trainer_travel_allowed(&snapshot));
        engine.state.mission.permissions = PermissionSet::MAINTENANCE | PermissionSet::MOVE;
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Active;
        assert!(!engine.class_trainer_travel_allowed(&snapshot));
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        engine.state.authoritative.inventory.money = CLASS_TRAINER_MONEY_RESERVE_COPPER;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(!engine.class_trainer_travel_allowed(&snapshot));
        engine.state.authoritative.inventory.money = CLASS_TRAINER_MONEY_RESERVE_COPPER + 1;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&player)
            .unwrap()
            .unit_flags = Some(0x0008_0000);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(!engine.class_trainer_travel_allowed(&snapshot));
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&player)
            .unwrap()
            .unit_flags = Some(0);
        let giver = EntityId(22);
        engine.state.authoritative.entities.0.insert(
            giver,
            wow_state::entities::EntityState {
                id: giver,
                position: Some(WorldPosition {
                    point: Vec3::new(39.0, 0.0, 0.0),
                    ..position
                }),
                ..Default::default()
            },
        );
        engine
            .state
            .authoritative
            .quests
            .offers
            .insert(99, wow_state::quests::QuestOffer { giver, icon: 0 });
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(!engine.class_trainer_travel_allowed(&snapshot));
    }

    #[test]
    fn trainer_travel_queues_short_detour_without_replacing_mission() {
        let position = WorldPosition {
            map: 4,
            point: Vec3::new(10.0, 10.0, 5.0),
            orientation: 0.0,
        };
        let player = EntityId(1);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(position);
        authoritative.inventory.money = CLASS_TRAINER_MONEY_RESERVE_COPPER + 1;
        authoritative.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                kind: wow_state::entities::EntityKind::Player,
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        let mission = Mission::quest(MissionId(88));
        let intent = mission.intent.clone();
        let (mut engine, _) = test_engine(mission, authoritative);
        engine.class_training_due = true;
        let destination = WorldPosition {
            point: Vec3::new(20.0, 10.0, 5.0),
            ..position
        };
        engine
            .remembered_class_trainers
            .insert(4, (destination, Instant::now()));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);

        assert_eq!(engine.tick_class_trainer_travel(&snapshot), Some(true));
        assert_eq!(engine.state.mission.intent, intent);
        assert!(engine.pending_movement.as_ref().is_some_and(|movement| {
            movement.purpose == MovementPurpose::ClassTrainer && movement.destination == destination
        }));
    }

    #[test]
    fn profession_trainer_travel_uses_a_nearby_catalog_hint_and_preserves_mission() {
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let service = catalog
            .world()
            .trainer_services
            .iter()
            .find(|service| {
                service
                    .skills
                    .contains(&wow_policy::gathering::professions::COOKING)
                    && !service.spawns.is_empty()
            })
            .expect("cooking trainer service");
        let spawn = &service.spawns[0];
        let destination = WorldPosition {
            map: spawn.map_id,
            point: Vec3::new(spawn.x, spawn.y, spawn.z),
            orientation: 0.0,
        };
        let position = WorldPosition {
            point: Vec3::new(
                destination.point.x + 10.0,
                destination.point.y,
                destination.point.z,
            ),
            ..destination
        };
        let player = EntityId(1);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(position);
        authoritative.inventory.money = CLASS_TRAINER_MONEY_RESERVE_COPPER + 1;
        authoritative.professions.known = true;
        authoritative.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                kind: wow_state::entities::EntityKind::Player,
                level: Some(10),
                health: Some((100, 100)),
                position: Some(position),
                ..Default::default()
            },
        );
        let mission = Mission::quest(MissionId(89));
        let intent = mission.intent.clone();
        let (mut engine, _) = test_engine(mission, authoritative);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);

        assert!(engine.profession_trainer_travel_allowed(&snapshot));
        assert_eq!(engine.tick_profession_trainer_travel(&snapshot), Some(true));
        assert_eq!(engine.state.mission.intent, intent);
        assert!(engine.pending_movement.as_ref().is_some_and(|movement| {
            movement.purpose == MovementPurpose::ProfessionTrainer
                && movement.destination == destination
        }));
        engine.runtime_tuning.maintenance.auto_professions_enabled = false;
        assert!(!engine.profession_trainer_travel_allowed(&snapshot));
    }

    #[tokio::test]
    async fn bank_travel_queues_a_bounded_remembered_location_without_authorizing_bank_actions() {
        use wow_state::inventory::{InventoryItemInstance, ItemTemplateMetadata};

        let position = WorldPosition {
            map: 4,
            point: Vec3::new(10.0, 10.0, 5.0),
            orientation: 0.0,
        };
        let player = EntityId(1);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(position);
        authoritative.inventory.instances_authoritative = true;
        authoritative.inventory.free_slots = 2;
        authoritative.inventory.instances.insert(
            EntityId(90),
            InventoryItemInstance {
                item: 2589,
                guid: EntityId(90),
                backpack_slot: 23,
                count: 4,
            },
        );
        authoritative.inventory.item_metadata.insert(
            2589,
            ItemTemplateMetadata {
                item_class: 7,
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                kind: wow_state::entities::EntityKind::Player,
                health: Some((100, 100)),
                position: Some(position),
                ..Default::default()
            },
        );
        let mission = Mission::quest(MissionId(88));
        let intent = mission.intent.clone();
        let (mut engine, mut proxy) = test_engine(mission, authoritative);
        engine.state.mission.permissions = PermissionSet::MAINTENANCE | PermissionSet::MOVE;
        let destination = WorldPosition {
            point: Vec3::new(20.0, 10.0, 5.0),
            ..position
        };
        engine
            .remembered_bankers
            .insert(4, (destination, Instant::now()));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);

        assert!(
            engine
                .tick_bank_deposit(&snapshot, Instant::now())
                .await
                .is_none()
        );
        assert_eq!(engine.tick_bank_travel(&snapshot), Some(true));
        assert_eq!(engine.state.mission.intent, intent);
        assert!(engine.pending_movement.as_ref().is_some_and(|movement| {
            movement.purpose == MovementPurpose::Banker && movement.destination == destination
        }));
        assert!(proxy.try_recv().is_err());

        engine.state.authoritative.inventory.free_slots = 3;
        engine.tick_mission().await;
        assert!(engine.pending_movement.is_none());
        let WorkerToProxy::Action(stop) = proxy.try_recv().expect("detour stop action") else {
            panic!("expected action");
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        assert_eq!(engine.state.mission.intent, intent);
    }

    #[tokio::test]
    async fn authoritative_player_level_initialization_and_increase_mark_training_due() {
        let player = EntityId(1);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), authoritative);
        let player_state = |level| wow_state::entities::EntityState {
            id: player,
            kind: wow_state::entities::EntityKind::Player,
            level: Some(level),
            health: Some((100, 100)),
            ..Default::default()
        };

        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::EntityUpsert {
                    entity: player_state(5),
                },
            ))
            .await;
        assert!(engine.class_training_due);
        engine.class_training_due = false;
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::EntityUpsert {
                    entity: player_state(6),
                },
            ))
            .await;
        assert!(engine.class_training_due);
    }

    #[tokio::test]
    async fn trainer_memory_and_due_state_reset_when_character_or_session_changes() {
        let player = EntityId(1);
        let position = WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 0.0,
        };
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), authoritative);
        engine.class_training_character = Some(player.0);
        engine.last_player_level = Some(10);
        engine.class_training_due = true;
        engine
            .remembered_class_trainers
            .insert(1, (position, Instant::now()));

        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::EnteredWorld {
                    character_guid: 2,
                    position: Some(position),
                },
            ))
            .await;
        assert_eq!(engine.class_training_character, Some(2));
        assert_eq!(engine.last_player_level, None);
        assert!(!engine.class_training_due);
        assert!(engine.remembered_class_trainers.is_empty());

        engine.class_training_due = true;
        engine
            .remembered_class_trainers
            .insert(1, (position, Instant::now()));
        engine
            .handle(LaneMessage::Observation(ProtocolObservation::LeftWorld))
            .await;
        assert_eq!(engine.class_training_character, None);
        assert_eq!(engine.last_player_level, None);
        assert!(!engine.class_training_due);
        assert!(engine.remembered_class_trainers.is_empty());
    }

    #[tokio::test]
    async fn banker_memory_uses_observed_service_position_and_resets_on_world_entry() {
        let player = EntityId(1);
        let position = WorldPosition {
            map: 4,
            point: Vec3::new(20.0, 30.0, 2.0),
            orientation: 0.0,
        };
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(position);
        let (mut engine, _) = test_engine(Mission::idle(), authoritative);
        let banker = EntityId(44);
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::EntityUpsert {
                    entity: wow_state::entities::EntityState {
                        id: banker,
                        kind: wow_state::entities::EntityKind::Unit,
                        interactable: true,
                        npc_flags: Some(0x0002_0000),
                        position: Some(position),
                        ..Default::default()
                    },
                },
            ))
            .await;
        assert_eq!(
            engine.remembered_bankers.get(&4).map(|(p, _)| *p),
            Some(position)
        );

        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::EnteredWorld {
                    character_guid: player.0,
                    position: Some(position),
                },
            ))
            .await;
        assert!(engine.remembered_bankers.is_empty());
    }

    #[tokio::test]
    async fn nearby_banker_opens_authoritatively_then_receives_one_safe_deposit() {
        let player = EntityId(1);
        let banker = EntityId(2);
        let item_guid = EntityId(3);
        let position = WorldPosition {
            map: 1,
            point: Vec3::new(10.0, 10.0, 5.0),
            orientation: 0.0,
        };
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(position);
        authoritative.inventory.instances_authoritative = true;
        authoritative.inventory.free_slots = 2;
        authoritative.inventory.instances.insert(
            item_guid,
            wow_state::inventory::InventoryItemInstance {
                item: 2589,
                guid: item_guid,
                backpack_slot: 23,
                count: 4,
            },
        );
        authoritative.inventory.item_metadata.insert(
            2589,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 7,
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                kind: wow_state::entities::EntityKind::Player,
                health: Some((100, 100)),
                position: Some(position),
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(
            banker,
            wow_state::entities::EntityState {
                id: banker,
                kind: wow_state::entities::EntityKind::Unit,
                npc_flags: Some(0x0002_0000),
                interactable: true,
                position: Some(WorldPosition {
                    point: Vec3::new(11.0, 10.0, 5.0),
                    ..position
                }),
                ..Default::default()
            },
        );
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), authoritative);
        let now = Instant::now();

        assert_eq!(
            engine
                .tick_bank_deposit(&Snapshot::from_state(&engine.state.authoritative), now)
                .await,
            Some(true)
        );
        let WorkerToProxy::Action(open) = proxy.try_recv().expect("bank-open action") else {
            panic!("expected bank-open action");
        };
        assert_eq!(open.command(), &GameplayCommand::BankActivate { banker });
        assert!(engine.bank_open_pending.is_some());

        assert_eq!(
            engine
                .tick_bank_deposit(
                    &Snapshot::from_state(&engine.state.authoritative),
                    now + Duration::from_secs(2),
                )
                .await,
            Some(true)
        );
        assert!(
            proxy.try_recv().is_err(),
            "do not repeat the bank-open action while waiting"
        );

        engine
            .handle(LaneMessage::Observation(ProtocolObservation::BankOpened {
                banker,
            }))
            .await;
        assert_eq!(
            engine
                .tick_bank_deposit(
                    &Snapshot::from_state(&engine.state.authoritative),
                    now + Duration::from_secs(3)
                )
                .await,
            Some(true)
        );
        let WorkerToProxy::Action(deposit) = proxy.try_recv().expect("bank-deposit action") else {
            panic!("expected bank-deposit action");
        };
        assert_eq!(
            deposit.command(),
            &GameplayCommand::BankDeposit {
                banker,
                item: 2589,
                item_guid,
                backpack_slot: 23,
            }
        );
        assert!(engine.bank_deposit_pending.is_some());
        assert_eq!(
            engine
                .tick_bank_deposit(
                    &Snapshot::from_state(&engine.state.authoritative),
                    now + Duration::from_secs(5),
                )
                .await,
            Some(true)
        );
        assert!(
            proxy.try_recv().is_err(),
            "do not repeat a deposit before inventory confirmation"
        );
    }

    #[tokio::test]
    async fn damaged_equipment_uses_a_live_repair_vendor() {
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let vendor = catalog
            .world()
            .vendor_services
            .iter()
            .find(|service| service.can_repair && !service.spawns.is_empty())
            .expect("catalog contains a repair vendor");
        let spawn = &vendor.spawns[0];
        let player_position = WorldPosition {
            map: spawn.map_id,
            point: Vec3::new(spawn.x, spawn.y, spawn.z),
            orientation: 0.0,
        };
        let player = EntityId(1);
        let repairer = EntityId(2);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(player_position);
        authoritative.inventory.equipment_condition = wow_state::inventory::EquipmentCondition {
            observed: true,
            lowest_durability_percent: Some(12),
            broken_items: 0,
        };
        authoritative.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                kind: wow_state::entities::EntityKind::Player,
                position: Some(player_position),
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(
            repairer,
            wow_state::entities::EntityState {
                id: repairer,
                kind: wow_state::entities::EntityKind::Unit,
                entry: vendor.entry_id,
                interactable: true,
                position: Some(WorldPosition {
                    point: Vec3::new(spawn.x + 1.0, spawn.y, spawn.z),
                    ..player_position
                }),
                ..Default::default()
            },
        );
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), authoritative);

        assert!(
            engine
                .tick_equipment_repair(&Snapshot::from_state(&engine.state.authoritative))
                .await
                .unwrap()
        );
        assert_eq!(
            engine.last_dispatch,
            DispatchOutcome::Sent,
            "repair action did not dispatch: {:?}",
            engine.last_wait_reason
        );
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("repair action") else {
            panic!("expected a repair action")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::RepairEquipment { vendor: repairer }
        );
        assert!(engine.repair_pending.is_some());
    }

    #[tokio::test]
    async fn equipment_repair_does_not_start_a_detour_for_an_active_group() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.inventory.equipment_condition = wow_state::inventory::EquipmentCondition {
            observed: true,
            lowest_durability_percent: Some(10),
            broken_items: 0,
        };
        authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Active;
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), authoritative);

        assert!(
            engine
                .tick_equipment_repair(&Snapshot::from_state(&engine.state.authoritative))
                .await
                .is_none()
        );
        assert!(proxy.try_recv().is_err());
    }

    #[test]
    fn repair_detour_stops_when_repair_is_complete_or_group_becomes_active() {
        let damaged = wow_state::inventory::EquipmentCondition {
            observed: true,
            lowest_durability_percent: Some(10),
            broken_items: 0,
        };
        let repaired = wow_state::inventory::EquipmentCondition {
            observed: true,
            lowest_durability_percent: Some(100),
            broken_items: 0,
        };
        assert!(repair_detour_should_continue(
            damaged,
            wow_state::group::GroupLifecycle::Solo
        ));
        assert!(!repair_detour_should_continue(
            repaired,
            wow_state::group::GroupLifecycle::Solo
        ));
        assert!(!repair_detour_should_continue(
            damaged,
            wow_state::group::GroupLifecycle::Active
        ));
    }

    #[test]
    fn quest_confirmation_wait_ends_at_the_shared_deadline() {
        let started = Instant::now();
        assert!(quest_confirmation_waiting(
            started,
            started + QUEST_CONFIRMATION_TIMEOUT - Duration::from_nanos(1)
        ));
        assert!(!quest_confirmation_waiting(
            started,
            started + QUEST_CONFIRMATION_TIMEOUT
        ));
    }

    #[tokio::test]
    async fn moved_mob_loot_uses_its_nearby_player_target_position() {
        let player = EntityId(1);
        let target = EntityId(2);
        let player_position = WorldPosition {
            map: 0,
            point: Vec3::new(-6455.0, 544.0, 387.0),
            orientation: 0.0,
        };
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(player_position);
        authoritative.entities.0.insert(
            target,
            wow_state::entities::EntityState {
                id: target,
                kind: wow_state::entities::EntityKind::Unit,
                position: Some(WorldPosition {
                    map: 0,
                    point: Vec3::new(-6477.6, 534.1, 387.5),
                    orientation: 0.0,
                }),
                health: Some((1, 100)),
                target: Some(player),
                ..Default::default()
            },
        );
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), authoritative);

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::CreatureKilled {
                        killer: player,
                        victim: target,
                    }
                ))
                .await
        );

        let Some((queued_target, _, Some(corpse))) = &engine.post_combat_loot else {
            panic!("the owned kill must queue its corpse");
        };
        assert_eq!(*queued_target, target);
        assert_eq!(corpse.position, Some(player_position));
        assert_eq!(
            engine.state.authoritative.entities.0[&target].position,
            Some(player_position)
        );
    }

    #[test]
    fn later_corpse_updates_replace_the_cached_position_when_target_is_unknown() {
        let target = EntityId(2);
        let old_position = WorldPosition {
            map: 0,
            point: Vec3::new(10.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let current_position = WorldPosition {
            point: Vec3::new(20.0, 5.0, 1.0),
            ..old_position
        };
        let old = wow_state::entities::EntityState {
            id: target,
            position: Some(old_position),
            health: Some((0, 100)),
            ..Default::default()
        };
        let observed = wow_state::entities::EntityState {
            position: Some(current_position),
            ..old.clone()
        };
        let mut queued = Some((target, Instant::now(), Some(old)));

        let position = refresh_cached_post_combat_corpse(&mut queued, target, &observed);

        assert_eq!(queued.unwrap().2.unwrap().position, Some(current_position));
        assert_eq!(position, Some(current_position));
    }

    #[test]
    fn stale_corpse_update_keeps_a_corrected_position_for_the_same_attacker() {
        let target = EntityId(2);
        let attacker = EntityId(7);
        let death_site = WorldPosition {
            map: 0,
            point: Vec3::new(10.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let spawn = WorldPosition {
            point: Vec3::new(0.0, 0.0, 0.0),
            ..death_site
        };
        let old = wow_state::entities::EntityState {
            id: target,
            target: Some(attacker),
            position: Some(death_site),
            health: Some((0, 100)),
            ..Default::default()
        };
        let observed = wow_state::entities::EntityState {
            position: Some(spawn),
            ..old.clone()
        };
        let mut queued = Some((target, Instant::now(), Some(old)));

        let position = refresh_cached_post_combat_corpse(&mut queued, target, &observed);

        assert_eq!(queued.unwrap().2.unwrap().position, Some(death_site));
        assert_eq!(position, Some(death_site));
    }

    #[test]
    fn stale_corpse_update_keeps_a_corrected_position_after_target_is_cleared() {
        let target = EntityId(2);
        let attacker = EntityId(1);
        let spawn = WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let death_site = WorldPosition {
            point: Vec3::new(12.0, 0.0, 0.0),
            ..spawn
        };
        let old = wow_state::entities::EntityState {
            target: Some(attacker),
            position: Some(death_site),
            ..Default::default()
        };
        let observed = wow_state::entities::EntityState {
            target: None,
            position: Some(spawn),
            ..old.clone()
        };
        let mut queued = Some((target, Instant::now(), Some(old)));

        let position = refresh_cached_post_combat_corpse(&mut queued, target, &observed);

        assert_eq!(queued.unwrap().2.unwrap().position, Some(death_site));
        assert_eq!(position, Some(death_site));
    }

    #[test]
    fn corpse_approach_uses_its_latest_observed_position() {
        let player = EntityId(1);
        let target = EntityId(2);
        let mut state = wow_state::AuthoritativeState::default();
        state.session.character_guid = Some(player.0);
        state.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.entities.0.insert(
            target,
            wow_state::entities::EntityState {
                id: target,
                kind: wow_state::entities::EntityKind::Unit,
                position: Some(WorldPosition {
                    map: 0,
                    point: Vec3::new(10.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                health: Some((0, 100)),
                ..Default::default()
            },
        );
        let first = current_loot_approach(&Snapshot::from_state(&state), target)
            .expect("the first corpse position must have an approach");

        state.entities.0.get_mut(&target).unwrap().position = Some(WorldPosition {
            map: 0,
            point: Vec3::new(20.0, 5.0, 1.0),
            orientation: 0.0,
        });
        let current = current_loot_approach(&Snapshot::from_state(&state), target)
            .expect("the updated corpse position must have an approach");

        assert_ne!(first.0.point, current.0.point);
        assert_eq!(current.0.map, 0);
    }

    #[test]
    fn cached_post_combat_corpse_replaces_stale_world_position_for_loot_approach() {
        let target = EntityId(2);
        let stale_position = WorldPosition {
            map: 0,
            point: Vec3::new(-6508.82, 300.758, 370.446),
            orientation: 0.0,
        };
        let corpse_position = WorldPosition {
            map: 0,
            point: Vec3::new(-6499.8955, 326.72925, 368.62262),
            orientation: 1.84,
        };
        let corpse = wow_state::entities::EntityState {
            id: target,
            kind: wow_state::entities::EntityKind::Unit,
            position: Some(corpse_position),
            health: Some((0, 100)),
            ..Default::default()
        };
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        authoritative.entities.0.insert(
            target,
            wow_state::entities::EntityState {
                id: target,
                kind: wow_state::entities::EntityKind::Unit,
                position: Some(stale_position),
                health: Some((0, 100)),
                ..Default::default()
            },
        );
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), authoritative);
        engine.post_combat_loot = Some((target, Instant::now(), Some(corpse)));

        let actual_snapshot = engine.snapshot_with_post_combat_corpse(
            Snapshot::from_state(&engine.state.authoritative),
            target,
        );
        let mut expected_snapshot = Snapshot::from_state(&engine.state.authoritative);
        expected_snapshot
            .state
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position = Some(corpse_position);

        assert_eq!(
            actual_snapshot.state.entities.0[&target].position,
            Some(corpse_position)
        );
        assert_eq!(
            current_loot_approach(&actual_snapshot, target),
            current_loot_approach(&expected_snapshot, target)
        );
    }

    #[tokio::test]
    async fn blocked_selected_target_queues_movement_before_retry() {
        let target = EntityId(2);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        authoritative.entities.0.insert(
            target,
            wow_state::entities::EntityState {
                id: target,
                kind: wow_state::entities::EntityKind::Unit,
                hostile: true,
                health: Some((100, 100)),
                position: Some(WorldPosition {
                    map: 0,
                    point: Vec3::new(10.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), authoritative);
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::CastFailed {
                    spell: 686,
                    reason: 47,
                    target: Some(target),
                }))
                .await
        );

        assert!(
            engine
                .propose_command(
                    GameplayCommand::Cast {
                        spell: 686,
                        target: Some(target),
                    },
                    true,
                )
                .await
        );

        let movement = engine
            .pending_movement
            .as_ref()
            .expect("a line-of-sight failure must start recovery movement");
        assert_eq!(movement.destination.point, Vec3::new(0.0, 3.0, 0.0));
        assert_eq!(
            movement.resume,
            Some(GameplayCommand::Cast {
                spell: 686,
                target: Some(target),
            })
        );
    }

    #[test]
    fn corpse_not_targeting_player_keeps_its_world_position() {
        let player = EntityId(1);
        let mut state = wow_state::AuthoritativeState::default();
        state.session.character_guid = Some(player.0);
        state.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(20.0, 0.0, 0.0),
            orientation: 0.0,
        });
        let corpse_position = WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let mut corpse = wow_state::entities::EntityState {
            target: None,
            position: Some(corpse_position),
            ..Default::default()
        };

        assert!(!relocate_moved_mob_corpse(&state, &mut corpse));
        assert_eq!(corpse.position, Some(corpse_position));
    }

    #[test]
    fn owned_kill_without_target_evidence_keeps_observed_corpse_position() {
        let player = EntityId(1);
        let corpse_position = WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let player_position = WorldPosition {
            point: Vec3::new(20.0, 0.0, 0.0),
            ..corpse_position
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.character_guid = Some(player.0);
        state.position.player = Some(player_position);
        let mut corpse = wow_state::entities::EntityState {
            target: None,
            position: Some(corpse_position),
            ..Default::default()
        };

        assert!(!relocate_moved_mob_corpse(&state, &mut corpse));
        assert_eq!(corpse.position, Some(corpse_position));
    }

    pub(super) fn test_engine(
        mission: Mission,
        authoritative: wow_state::AuthoritativeState,
    ) -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let (_lane_tx, lane_rx) = mpsc::channel(1);
        let (proxy_tx, proxy_rx) = mpsc::channel(4);
        let state = LaneState {
            lane: LaneId(1),
            worker: WorkerGeneration(1),
            ownership: OwnershipGeneration::ZERO,
            movement_epoch: MovementEpoch::ZERO,
            mission,
            mission_revision: MissionRevision::ZERO,
            permission_revision: PermissionRevision::ZERO,
            pause: PauseReasons::empty(),
            activation: ActivationStage::Act,
            authoritative,
            activity: ActivityArbiter::default(),
        };
        (LaneEngine::new(state, lane_rx, proxy_tx), proxy_rx)
    }

    #[tokio::test]
    async fn headless_social_replies_require_address_or_roster_and_respect_pause_and_cooldown() {
        let player = EntityId(7);
        let sender = EntityId(9);
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                kind: wow_state::entities::EntityKind::Player,
                health: Some((50, 50)),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        let (mut engine, mut out) = test_engine(Mission::idle(), state);
        assert!(
            engine
                .handle(LaneMessage::DefaultHeadlessMission {
                    character_guid: player.0,
                    mission_id: MissionId(42),
                })
                .await
        );
        assert!(
            engine
                .state
                .mission
                .permissions
                .contains(PermissionSet::CHAT)
        );
        let chat = |sender, channel, text: &str| {
            LaneMessage::Observation(ProtocolObservation::SocialChat {
                sender,
                character_name: "Twarrior".into(),
                channel,
                text: text.into(),
            })
        };
        engine.waiting("idle fixture".into());
        for denied in [
            chat(sender, 1, "hi everyone"),
            chat(player, 1, "hi Twarrior"),
            chat(sender, 2, "thanks"),
            chat(sender, 7, "hi Twarrior"),
        ] {
            assert!(engine.handle(denied).await);
            assert!(out.try_recv().is_err());
        }
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert!(engine.handle(chat(sender, 1, "hi Twarrior")).await);
        assert!(out.try_recv().is_err());
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);
        engine.state.authoritative.position.moving = true;
        assert!(engine.handle(chat(sender, 1, "hi Twarrior")).await);
        assert!(out.try_recv().is_err());
        engine.state.authoritative.position.moving = false;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&player)
            .unwrap()
            .unit_flags = Some(0x0008_0000);
        assert!(engine.handle(chat(sender, 1, "hi Twarrior")).await);
        assert!(out.try_recv().is_err());
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&player)
            .unwrap()
            .unit_flags = Some(0);
        assert!(engine.handle(chat(sender, 1, "hi Twarrior")).await);
        let WorkerToProxy::Action(say) = out.try_recv().expect("addressed /say should dispatch")
        else {
            panic!("expected chat action")
        };
        assert_eq!(say.origin(), PlanOrigin::Dialogue);
        assert_eq!(
            say.command(),
            &GameplayCommand::Chat {
                channel: 1,
                text: "hey".into()
            }
        );
        assert!(engine.handle(chat(sender, 1, "thanks Twarrior")).await);
        assert!(
            out.try_recv().is_err(),
            "cooldown must suppress the next reply"
        );
        engine.last_social_reply = Some(Instant::now() - Duration::from_secs(31));
        engine.waiting("idle fixture".into());
        engine.state.authoritative.group.lifecycle = wow_state::group::GroupLifecycle::Active;
        engine
            .state
            .authoritative
            .group
            .members
            .push(wow_state::group::GroupMember {
                entity: sender,
                online: true,
                ..Default::default()
            });
        assert!(engine.handle(chat(sender, 2, "thanks")).await);
        assert!(matches!(out.try_recv(), Ok(WorkerToProxy::Action(reply))
            if reply.command() == &GameplayCommand::Chat { channel: 2, text: "np".into() }));
    }

    fn mounted_combat_fixture() -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.entities.0.insert(
            EntityId(1),
            wow_state::entities::EntityState {
                id: EntityId(1),
                kind: wow_state::entities::EntityKind::Player,
                health: Some((100, 100)),
                mount_display_id: Some(123),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(
            EntityId(2),
            wow_state::entities::EntityState {
                id: EntityId(2),
                kind: wow_state::entities::EntityKind::Unit,
                hostile: true,
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        let mission = Mission {
            id: MissionId(91),
            intent: MissionIntent::Goal {
                text: "test dismount lifecycle".into(),
            },
            permissions: PermissionSet::MOVE | PermissionSet::COMBAT,
        };
        test_engine(mission, authoritative)
    }

    #[test]
    fn on_foot_gate_covers_combat_and_service_interactions() {
        let commands = [
            GameplayCommand::Attack(EntityId(1)),
            GameplayCommand::Cast {
                spell: 1,
                target: None,
            },
            GameplayCommand::AcceptQuest {
                quest: 1,
                giver: EntityId(1),
            },
            GameplayCommand::UseGameObject(EntityId(1)),
            GameplayCommand::Gather(EntityId(1)),
            GameplayCommand::VendorBuy {
                vendor: EntityId(1),
                item: 1,
                slot: 0,
                count: 1,
            },
            GameplayCommand::RepairEquipment {
                vendor: EntityId(1),
            },
            GameplayCommand::TrainerList {
                trainer: EntityId(1),
            },
            GameplayCommand::BankActivate {
                banker: EntityId(1),
            },
            GameplayCommand::AuctionBuy {
                query_generation: 1,
                listing_id: 1,
                max_buyout: 1,
            },
            GameplayCommand::TradeAccept {
                generation: 1,
                gift_only: true,
            },
            GameplayCommand::MailboxList {
                mailbox: EntityId(1),
            },
        ];
        assert!(commands.iter().all(LaneEngine::action_requires_on_foot));
        assert!(!LaneEngine::action_requires_on_foot(
            &GameplayCommand::UseItem {
                item: 1,
                target: None,
            }
        ));
        assert!(!LaneEngine::action_requires_on_foot(
            &GameplayCommand::MoveTo(Vec3::new(1.0, 0.0, 0.0),)
        ));
    }

    #[tokio::test]
    async fn mounted_on_foot_action_waits_for_authoritative_mount_and_form_removal() {
        let (mut engine, mut proxy) = mounted_combat_fixture();
        engine.state.authoritative.auras.by_entity.insert(
            EntityId(1),
            [(
                1,
                wow_state::auras::AuraInstance {
                    slot: 1,
                    spell: 783,
                    positive: Some(true),
                    caster: Some(EntityId(1)),
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: None,
                },
            )]
            .into_iter()
            .collect(),
        );
        let action = ProposedAction {
            id: ActionId(44),
            task: TaskId(44),
            origin: PlanOrigin::SystemPolicy,
            stamp: engine.state.stamp(),
            command: GameplayCommand::Attack(EntityId(2)),
        };

        assert!(engine.submit(action).await);
        assert_eq!(engine.last_dispatch, DispatchOutcome::DeferredDismount);
        assert!(proxy.try_recv().is_err());

        assert!(engine.service_pending_dismount().await);
        let mut observed_cancel_mount = false;
        let mut observed_cancel_form = false;
        while let Ok(WorkerToProxy::Action(action)) = proxy.try_recv() {
            match action.command() {
                GameplayCommand::CancelMount => observed_cancel_mount = true,
                GameplayCommand::CancelAura { spell: 783 } => observed_cancel_form = true,
                command => panic!("unexpected cleanup command: {command:?}"),
            }
        }
        assert!(observed_cancel_mount);
        assert!(observed_cancel_form);

        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .mount_display_id = Some(0);
        engine
            .state
            .authoritative
            .auras
            .by_entity
            .remove(&EntityId(1));
        assert!(engine.service_pending_dismount().await);
        let Some(WorkerToProxy::Action(action)) = proxy.try_recv().ok() else {
            panic!("expected the held attack after authoritative cleanup")
        };
        assert_eq!(action.command(), &GameplayCommand::Attack(EntityId(2)));
        assert!(engine.pending_dismount.is_none());
    }

    #[tokio::test]
    async fn travel_cleanup_cancels_after_timeout_and_does_not_resume_stale_work() {
        let (mut engine, mut proxy) = mounted_combat_fixture();
        let action = ProposedAction {
            id: ActionId(45),
            task: TaskId(45),
            origin: PlanOrigin::SystemPolicy,
            stamp: engine.state.stamp(),
            command: GameplayCommand::Attack(EntityId(2)),
        };
        assert!(engine.submit(action).await);
        for attempt in 0..MAX_DISMOUNT_ATTEMPTS {
            if attempt > 0 {
                engine.pending_dismount.as_mut().unwrap().last_sent_at =
                    Some(Instant::now() - DISMOUNT_RETRY_INTERVAL);
            }
            assert!(engine.service_pending_dismount().await);
            while proxy.try_recv().is_ok() {}
        }
        assert_eq!(
            engine.pending_dismount.as_ref().unwrap().attempts,
            MAX_DISMOUNT_ATTEMPTS
        );
        assert!(engine.service_pending_dismount().await);
        assert!(engine.pending_dismount.is_none());
        assert!(proxy.try_recv().is_err());

        let action = ProposedAction {
            id: ActionId(46),
            task: TaskId(46),
            origin: PlanOrigin::SystemPolicy,
            stamp: engine.state.stamp(),
            command: GameplayCommand::Attack(EntityId(2)),
        };
        assert!(engine.submit(action).await);
        engine.state.mission_revision = MissionRevision(1);
        assert!(engine.service_pending_dismount().await);
        assert!(engine.pending_dismount.is_none());
        assert!(proxy.try_recv().is_err());

        engine.begin_travel_cleanup();
        engine.state.mission_revision = MissionRevision(2);
        assert!(engine.service_pending_dismount().await);
        assert!(engine.pending_dismount.is_none());
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn blocked_item_template_query_can_send_once_after_activation() {
        let (mut engine, mut out) = combat_engine();
        let item = 1234;
        let inventory = || {
            LaneMessage::Observation(ProtocolObservation::InventoryInstances {
                items: vec![wow_state::inventory::InventoryItemInstance {
                    item,
                    guid: EntityId(44),
                    backpack_slot: 23,
                    count: 1,
                }],
            })
        };

        assert!(
            engine
                .handle(LaneMessage::SetActivation(ActivationStage::Observe))
                .await
        );
        assert!(engine.handle(inventory()).await);
        assert!(out.try_recv().is_err());

        assert!(
            engine
                .handle(LaneMessage::SetActivation(ActivationStage::Act))
                .await
        );
        assert!(engine.handle(inventory()).await);
        assert!(matches!(out.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::QueryItem { item }));

        assert!(engine.handle(inventory()).await);
        assert!(
            out.try_recv().is_err(),
            "an already sent query is deduplicated"
        );
    }

    #[tokio::test]
    async fn quest_turn_in_selects_the_best_authoritative_equipment_reward() {
        use wow_state::{
            entities::{EntityKind, EntityState},
            inventory::ItemTemplateMetadata,
            quests::{QuestTurnInDialog, QuestTurnInStage},
        };

        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.capabilities.class_id = Some(1);
        authoritative.capabilities.specialization_tree = Some(0);
        authoritative.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                level: Some(60),
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(
            EntityId(77),
            EntityState {
                id: EntityId(77),
                kind: EntityKind::Unit,
                interactable: true,
                ..Default::default()
            },
        );
        authoritative.quests.active.insert(
            55,
            wow_state::quests::QuestProgress {
                complete: true,
                objectives: Vec::new(),
            },
        );
        authoritative.inventory.equipped_items.insert(0, 100);
        let item = |item_level, strength| ItemTemplateMetadata {
            item_class: 4,
            subclass: 1,
            quality: 2,
            sell_price: item_level,
            inventory_type: 1,
            allowable_class: u32::MAX,
            item_level,
            required_level: 1,
            stats: vec![(4, strength)],
            armor: item_level,
            ..Default::default()
        };
        authoritative
            .inventory
            .item_metadata
            .insert(100, item(10, 1));
        authoritative
            .inventory
            .item_metadata
            .insert(200, item(18, 10));
        authoritative
            .inventory
            .item_metadata
            .insert(201, item(20, 15));
        authoritative.quests.turn_in.insert(
            55,
            QuestTurnInDialog {
                giver: EntityId(77),
                stage: QuestTurnInStage::OfferReward {
                    reward_items: vec![200, 201],
                },
            },
        );
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), authoritative);

        assert!(engine.tick_complete_quest(55).await);

        let WorkerToProxy::Action(action) = proxy.try_recv().expect("reward selection action")
        else {
            panic!("expected quest reward action")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::ChooseQuestReward {
                quest: 55,
                giver: EntityId(77),
                reward: 1,
            }
        );
    }

    #[tokio::test]
    async fn quest_reward_waits_for_metadata_then_uses_a_bounded_fallback() {
        use wow_state::{
            entities::{EntityKind, EntityState},
            quests::{QuestTurnInDialog, QuestTurnInStage},
        };

        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                level: Some(60),
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(
            EntityId(77),
            EntityState {
                id: EntityId(77),
                kind: EntityKind::Unit,
                interactable: true,
                ..Default::default()
            },
        );
        authoritative.quests.active.insert(
            55,
            wow_state::quests::QuestProgress {
                complete: true,
                objectives: Vec::new(),
            },
        );
        authoritative.quests.turn_in.insert(
            55,
            QuestTurnInDialog {
                giver: EntityId(77),
                stage: QuestTurnInStage::OfferReward {
                    reward_items: vec![200, 201],
                },
            },
        );
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), authoritative);

        assert!(engine.tick_complete_quest(55).await);
        let WorkerToProxy::Action(query) = proxy.try_recv().expect("reward item query") else {
            panic!("expected reward metadata query")
        };
        assert_eq!(query.command(), &GameplayCommand::QueryItem { item: 200 });

        engine.reward_metadata_waiting = Some((
            55,
            Instant::now() - wow_policy::questing::rewards::metadata_wait(),
        ));
        assert!(engine.tick_complete_quest(55).await);
        let WorkerToProxy::Action(choice) = proxy.try_recv().expect("reward fallback") else {
            panic!("expected quest reward selection")
        };
        assert_eq!(
            choice.command(),
            &GameplayCommand::ChooseQuestReward {
                quest: 55,
                giver: EntityId(77),
                reward: 0,
            }
        );
    }

    #[tokio::test]
    async fn full_bag_vendor_relief_travels_to_a_known_sell_vendor() {
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let initial_spawn = catalog
            .world()
            .vendor_services
            .iter()
            .find(|vendor| vendor.can_sell && !vendor.spawns.is_empty())
            .and_then(|vendor| vendor.spawns.first().map(|spawn| (vendor.entry_id, spawn)))
            .expect("the embedded catalog contains a sell vendor spawn");
        let origin = Vec3::new(
            initial_spawn.1.x + 50.0,
            initial_spawn.1.y + 50.0,
            initial_spawn.1.z,
        );
        let (_, destination) = catalog
            .nearest_vendor(
                wow_infra::world_knowledge::VendorKind::Sell,
                initial_spawn.1.map_id,
                origin,
            )
            .expect("the catalog contains a sell vendor on this map");
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.inventory.instances_authoritative = true;
        authoritative.position.player = Some(WorldPosition {
            map: initial_spawn.1.map_id,
            point: origin,
            orientation: 0.0,
        });
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), authoritative);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_bag_relief(&snapshot).await,
            None,
            "unknown free slots are not proof of full bags"
        );
        engine
            .state
            .authoritative
            .inventory
            .free_slots_authoritative = true;
        assert!(
            engine.bag_full_loot_targets.is_empty(),
            "no loot rejection precedes this test"
        );
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_bag_relief(&snapshot).await,
            None,
            "do not travel without safe junk"
        );
        use wow_state::inventory::{InventoryItemInstance, ItemTemplateMetadata};
        let item_guid = EntityId(703);
        engine.state.authoritative.inventory.instances.insert(
            item_guid,
            InventoryItemInstance {
                item: 39,
                guid: item_guid,
                count: 1,
                backpack_slot: 23,
            },
        );
        engine.state.authoritative.inventory.item_metadata.insert(
            39,
            ItemTemplateMetadata {
                name: "Recruit's Pants".into(),
                item_class: 4,
                quality: 0,
                sell_price: 1,
                ..Default::default()
            },
        );

        engine
            .state
            .authoritative
            .quests
            .active
            .insert(777, Default::default());
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_bag_relief(&snapshot).await, None);
        assert!(
            engine.pending_movement.is_none(),
            "unknown quest needs must unblock hydration without spending or walking"
        );
        engine.state.authoritative.quests.active.clear();
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_bag_relief(&snapshot).await, Some(true));
        assert!(proxy.try_recv().is_err());
        let movement = engine
            .pending_movement
            .as_ref()
            .expect("full-bag relief should queue travel to a vendor");
        assert_eq!(movement.destination.point, destination);
        assert_eq!(movement.destination.map, initial_spawn.1.map_id);
    }

    #[tokio::test]
    async fn character_development_is_opt_in_and_waits_for_authoritative_talent_rank() {
        let player = EntityId(71);
        let mut state = wow_state::AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: player.0,
                position: Some(WorldPosition::default()),
            },
        );
        reduce(&mut state, ProtocolObservation::PlayerClass { class_id: 1 });
        state.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                kind: wow_state::entities::EntityKind::Player,
                level: Some(10),
                health: Some((10, 10)),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        state.auras.by_entity.entry(player).or_default();
        reduce(
            &mut state,
            ProtocolObservation::PlayerTalents {
                unspent_points: Some(1),
                group_count: Some(1),
                active_group: Some(0),
                talents: vec![],
                glyph_properties: Some(vec![]),
                groups: None,
            },
        );
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        engine
            .runtime_tuning
            .character_development
            .specialization_tree = Some(0);
        assert_eq!(engine.tick_character_development().await, None);
        assert!(
            proxy.try_recv().is_err(),
            "default-off policy only computes a preview"
        );
        engine.runtime_tuning.character_development.auto_talents = true;
        assert_eq!(engine.tick_character_development().await, Some(true));
        let first = proxy.try_recv().expect("validated typed point");
        let WorkerToProxy::Action(first) = first else {
            panic!("expected talent action")
        };
        let GameplayCommand::LearnTalent { talent, rank, .. } = first.command() else {
            panic!("expected talent point")
        };
        assert_eq!(*rank, 0);
        let report = |engine: &LaneEngine| {
            engine.talent_flow.report(
                &engine.state.authoritative,
                engine.runtime_tuning.character_development,
                Instant::now(),
            )
        };
        assert_eq!(report(&engine)["result"]["status"], "awaiting_confirmation");
        assert_eq!(engine.tick_character_development().await, None);
        assert!(
            proxy.try_recv().is_err(),
            "never retry or learn twice from the same observation"
        );
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::PlayerTalents {
                    unspent_points: Some(0),
                    group_count: Some(1),
                    active_group: Some(0),
                    talents: vec![wow_state::capabilities::TalentRank {
                        talent_id: *talent,
                        rank: *rank,
                    }],
                    glyph_properties: Some(vec![]),
                    groups: None,
                },
            ))
            .await;
        assert_eq!(report(&engine)["result"]["status"], "confirmed");
        assert_eq!(engine.tick_character_development().await, None);
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn manual_talent_input_invalidates_old_evidence_even_after_bot_control_resumes() {
        use wow_state::entities::{EntityKind, EntityState};
        let player = EntityId(73);
        let mut state = wow_state::AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: player.0,
                position: Some(WorldPosition::default()),
            },
        );
        reduce(&mut state, ProtocolObservation::PlayerClass { class_id: 1 });
        reduce(
            &mut state,
            ProtocolObservation::EntityUpsert {
                entity: EntityState {
                    id: player,
                    kind: EntityKind::Player,
                    level: Some(10),
                    health: Some((20, 20)),
                    unit_flags: Some(0),
                    ..Default::default()
                },
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::AuraSnapshot {
                entity: player,
                auras: vec![],
            },
        );
        let snapshot = || ProtocolObservation::PlayerTalents {
            unspent_points: Some(1),
            group_count: Some(1),
            active_group: Some(0),
            talents: vec![],
            glyph_properties: Some(vec![]),
            groups: None,
        };
        reduce(&mut state, snapshot());
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        engine.runtime_tuning.character_development.auto_talents = true;
        engine
            .runtime_tuning
            .character_development
            .specialization_tree = Some(0);
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::PlayerTalentInput
                ))
                .await
        );
        assert!(
            engine
                .state
                .authoritative
                .capabilities
                .unspent_talent_points
                .is_none()
        );
        assert!(
            engine
                .state
                .authoritative
                .capabilities
                .talent_observation
                .is_none()
        );
        assert_eq!(engine.tick_character_development().await, None);
        assert!(
            proxy.try_recv().is_err(),
            "old points don't survive manual input"
        );
        assert!(engine.handle(LaneMessage::Observation(snapshot())).await);
        assert_eq!(engine.tick_character_development().await, Some(true));
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("fresh server snapshot") else {
            panic!("expected a talent action");
        };
        assert!(
            matches!(action.command(), GameplayCommand::LearnTalent { character, .. } if *character == player)
        );
    }

    #[tokio::test]
    async fn first_level_up_needs_both_level_and_free_point_in_either_order() {
        use wow_state::{
            capabilities::{TalentGroupSnapshot, TalentRank},
            entities::{EntityKind, EntityState},
        };
        let player = EntityId(72);
        let unit = |level| EntityState {
            id: player,
            kind: EntityKind::Player,
            level: Some(level),
            health: Some((25, 25)),
            unit_flags: Some(0),
            ..Default::default()
        };
        let talents = |points, talents: Vec<TalentRank>| ProtocolObservation::PlayerTalents {
            unspent_points: Some(points),
            group_count: Some(1),
            active_group: Some(0),
            groups: Some(vec![TalentGroupSnapshot {
                talents: talents.clone(),
                glyph_properties: vec![],
            }]),
            talents,
            glyph_properties: Some(vec![]),
        };

        for talent_snapshot_first in [false, true] {
            let mut state = wow_state::AuthoritativeState::default();
            reduce(
                &mut state,
                ProtocolObservation::EnteredWorld {
                    character_guid: player.0,
                    position: Some(WorldPosition::default()),
                },
            );
            reduce(&mut state, ProtocolObservation::PlayerClass { class_id: 1 });
            reduce(
                &mut state,
                ProtocolObservation::EntityUpsert { entity: unit(9) },
            );
            reduce(
                &mut state,
                ProtocolObservation::AuraSnapshot {
                    entity: player,
                    auras: vec![],
                },
            );
            reduce(&mut state, talents(0, vec![]));
            let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
            engine.runtime_tuning.character_development.auto_talents = true;
            engine
                .runtime_tuning
                .character_development
                .specialization_tree = Some(0);
            assert_eq!(engine.tick_character_development().await, None);
            let level = ProtocolObservation::EntityUpsert { entity: unit(10) };
            let point = talents(1, vec![]);
            let (first, second) = if talent_snapshot_first {
                (point, level)
            } else {
                (level, point)
            };
            assert!(engine.handle(LaneMessage::Observation(first)).await);
            assert_eq!(engine.tick_character_development().await, None);
            assert!(
                proxy.try_recv().is_err(),
                "one level-up observation alone is not enough"
            );
            assert!(engine.handle(LaneMessage::Observation(second)).await);
            assert_eq!(engine.tick_character_development().await, Some(true));
            let WorkerToProxy::Action(action) =
                proxy.try_recv().expect("one point after both observations")
            else {
                panic!("expected typed talent action");
            };
            let GameplayCommand::LearnTalent {
                character,
                talent,
                rank,
                tree,
                active_group,
                observation_revision,
            } = action.command()
            else {
                panic!("expected LearnTalent");
            };
            assert_eq!((*character, *rank, *tree, *active_group), (player, 0, 0, 0));
            assert_eq!(
                Some(*observation_revision),
                engine
                    .state
                    .authoritative
                    .capabilities
                    .talent_observation
                    .map(|seen| seen.observation_revision),
            );
            assert_eq!(engine.tick_character_development().await, None);
            assert!(proxy.try_recv().is_err(), "queued is not learned");
            assert!(
                engine
                    .handle(LaneMessage::Observation(talents(
                        0,
                        vec![TalentRank {
                            talent_id: *talent,
                            rank: *rank,
                        }]
                    )))
                    .await
            );
            let report = engine.talent_flow.report(
                &engine.state.authoritative,
                engine.runtime_tuning.character_development,
                Instant::now(),
            );
            assert_eq!(report["result"]["status"], "confirmed");
            assert_eq!(engine.tick_character_development().await, None);
            assert!(proxy.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn full_bag_vendor_relief_equips_a_bag_before_travel_or_sale() {
        use wow_state::entities::{EntityKind, EntityState};
        use wow_state::inventory::{InventoryItemInstance, ItemTemplateMetadata};
        let player = EntityId(1);
        let bag = EntityId(10);
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(1);
        state.position.player = Some(WorldPosition::default());
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                level: Some(8),
                health: Some((100, 100)),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.instances_authoritative = true;
        state.inventory.free_slots_authoritative = true;
        for (guid, item, metadata) in [
            (
                bag,
                5571,
                ItemTemplateMetadata {
                    item_class: 1,
                    inventory_type: 18,
                    container_slots: 6,
                    ..Default::default()
                },
            ),
            (
                EntityId(11),
                39,
                ItemTemplateMetadata {
                    item_class: 4,
                    sell_price: 1,
                    ..Default::default()
                },
            ),
        ] {
            state.inventory.instances.insert(
                guid,
                InventoryItemInstance {
                    item,
                    guid,
                    count: 1,
                    backpack_slot: 23 + (guid == EntityId(11)) as u8,
                },
            );
            state.inventory.item_metadata.insert(item, metadata);
        }
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_bag_relief(&snapshot).await, Some(true));
        assert!(
            matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action)) if
            action.command() == &GameplayCommand::EquipItem { item_guid: bag, destination_slot: 19 })
        );
        assert!(engine.pending_movement.is_none());
        assert_eq!(engine.tick_bag_relief(&snapshot).await, Some(true));
        assert!(
            proxy.try_recv().is_err(),
            "wait for bag confirmation before considering a sale"
        );
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::InventoryFreeSlots { count: 6 },
            ))
            .await;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_bag_relief(&snapshot).await, None);
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn full_bag_vendor_relief_sells_without_a_loot_error_and_stops_when_space_opens() {
        use wow_state::entities::{EntityKind, EntityState};
        use wow_state::inventory::{InventoryItemInstance, ItemTemplateMetadata};
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let (entry, spawn) = catalog
            .world()
            .vendor_services
            .iter()
            .find_map(|service| {
                service
                    .can_sell
                    .then(|| service.spawns.first())
                    .flatten()
                    .map(|spawn| (service.entry_id, spawn))
            })
            .unwrap();
        let vendor = EntityId(20);
        let item_guid = EntityId(21);
        let position = WorldPosition {
            map: spawn.map_id,
            point: Vec3::new(spawn.x, spawn.y, spawn.z),
            orientation: 0.0,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(WorldPosition {
            point: Vec3::new(
                spawn.x + crate::action::spatial::NPC_FRONT_STANDOFF,
                spawn.y,
                spawn.z,
            ),
            orientation: std::f32::consts::PI,
            ..position
        });
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                health: Some((100, 100)),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            vendor,
            EntityState {
                id: vendor,
                entry,
                kind: EntityKind::Unit,
                interactable: true,
                position: Some(position),
                ..Default::default()
            },
        );
        state.inventory.instances_authoritative = true;
        state.inventory.free_slots_authoritative = true;
        state.inventory.vendor = Some(vendor);
        state.inventory.instances.insert(
            item_guid,
            InventoryItemInstance {
                item: 39,
                guid: item_guid,
                count: 1,
                backpack_slot: 23,
            },
        );
        state.inventory.item_metadata.insert(
            39,
            ItemTemplateMetadata {
                item_class: 4,
                quality: 0,
                sell_price: 1,
                ..Default::default()
            },
        );
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        assert!(engine.bag_full_loot_targets.is_empty());
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_bag_relief(&snapshot).await, Some(true));
        assert!(
            matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action)) if
                action.command() == &GameplayCommand::VendorSell {
                    vendor, item: 39, item_guid, count: 1,
                }
            )
        );
        assert!(
            matches!(engine.bag_relief_sale_pending, Some((guid, 1, _, None)) if guid == item_guid)
        );
        assert_eq!(engine.tick_bag_relief(&snapshot).await, Some(true));
        assert!(
            proxy.try_recv().is_err(),
            "wait for inventory confirmation before retry"
        );
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::InventoryFreeSlots { count: 1 },
            ))
            .await;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_bag_relief(&snapshot).await, None);
        assert!(proxy.try_recv().is_err(), "do not sell after a slot opens");
    }

    #[tokio::test]
    async fn class_training_sells_only_enough_safe_junk_and_waits_for_copper() {
        use wow_state::entities::{EntityKind, EntityState};
        use wow_state::inventory::{InventoryItemInstance, ItemTemplateMetadata};
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let (entry, spawn) = catalog
            .world()
            .vendor_services
            .iter()
            .find_map(|service| {
                service
                    .can_sell
                    .then(|| service.spawns.first())
                    .flatten()
                    .map(|spawn| (service.entry_id, spawn))
            })
            .unwrap();
        let vendor = EntityId(2);
        let trainer = EntityId(3);
        let item_guid = EntityId(4);
        let at = WorldPosition {
            map: spawn.map_id,
            point: Vec3::new(spawn.x, spawn.y, spawn.z),
            orientation: 0.0,
        };
        let mut state = wow_state::AuthoritativeState::default();
        let player = EntityId(1);
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(WorldPosition {
            point: Vec3::new(
                spawn.x + crate::action::spatial::NPC_FRONT_STANDOFF,
                spawn.y,
                spawn.z,
            ),
            orientation: std::f32::consts::PI,
            ..at
        });
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                level: Some(8),
                unit_flags: Some(0),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            vendor,
            EntityState {
                id: vendor,
                entry,
                kind: EntityKind::Unit,
                interactable: true,
                position: Some(at),
                ..Default::default()
            },
        );
        state.inventory.vendor = Some(vendor);
        state.inventory.instances_authoritative = true;
        state.inventory.instances.insert(
            item_guid,
            InventoryItemInstance {
                item: 100,
                guid: item_guid,
                count: 6,
                backpack_slot: 23,
            },
        );
        state.inventory.item_metadata.insert(
            100,
            ItemTemplateMetadata {
                item_class: 2,
                sell_price: 20,
                ..Default::default()
            },
        );
        let reserve = wow_domain::MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER;
        state.inventory.money = reserve + 5;
        let (mut engine, mut output) = test_engine(Mission::quest(MissionId(1)), state);
        engine
            .handle(LaneMessage::Observation(ProtocolObservation::TrainerList {
                trainer,
                trainer_type: 0,
                offers: vec![wow_state::trainer::TrainerSpellOffer {
                    spell: 101,
                    cost_copper: 60,
                    required_level: 8,
                    ..Default::default()
                }],
            }))
            .await;
        assert_eq!(
            engine.class_training_funding.map(|(budget, _)| budget),
            Some(reserve + 60)
        );
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_class_training_funding(&snapshot).await,
            None,
            "unknown copper must not authorize sales"
        );
        engine
            .handle(LaneMessage::Observation(ProtocolObservation::Money {
                copper: reserve + 5,
            }))
            .await;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_class_training_funding(&snapshot).await,
            Some(true)
        );
        let WorkerToProxy::Action(action) = output.try_recv().expect("safe junk sale") else {
            panic!("unexpected output")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::VendorSell {
                vendor,
                item: 100,
                item_guid,
                count: 3
            }
        );
        engine
            .state
            .authoritative
            .inventory
            .instances
            .get_mut(&item_guid)
            .unwrap()
            .count = 3;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_class_training_funding(&snapshot).await,
            Some(true)
        );
        assert!(
            output.try_recv().is_err(),
            "inventory change alone cannot authorize another sale"
        );
        engine
            .handle(LaneMessage::Observation(ProtocolObservation::Money {
                copper: reserve + 65,
            }))
            .await;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_class_training_funding(&snapshot).await, None);
        assert!(engine.class_training_funding.is_none());
        assert!(engine.class_trainer_travel_retry_after.is_none());
        assert!(wow_policy::maintenance::class_training_has_affordable_offer(&snapshot));
        assert_eq!(
            engine.state.authoritative.inventory.instances[&item_guid].count,
            3
        );
    }

    #[test]
    fn observation_reports_only_fresh_session_memory_counts() {
        use wow_infra::logging::structured::{diagnostic_path, diagnostic_snapshot_path};

        let root = std::env::temp_dir().join(format!("wow-memory-snapshot-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let (mut engine, _) = test_engine(
            Mission::quest(MissionId(1)),
            wow_state::AuthoritativeState::default(),
        );
        let lane = engine.state.lane;
        let stream = DiagnosticStream::Transition;
        let logger = DiagnosticLogger::new(
            "test-memory",
            [(stream, lane, diagnostic_path(&root, stream, lane))],
        );
        engine.diagnostics = Some(logger.clone());

        let point = WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 0.0,
        };
        let oldest = Instant::now();
        let now = oldest + CLASS_TRAINER_MEMORY_MAX_AGE + Duration::from_secs(1);
        engine.remembered_class_trainers.insert(1, (point, now));
        engine
            .remembered_class_trainers
            .insert(2, (WorldPosition { map: 2, ..point }, oldest));
        engine.remembered_bankers.insert(1, (point, now));
        engine.publish_observation(now);
        logger.flush();
        let observation: serde_json::Value =
            serde_json::from_slice(&std::fs::read(diagnostic_snapshot_path(&root, lane)).unwrap())
                .unwrap();
        std::fs::remove_dir_all(root).unwrap();

        assert_eq!(
            observation["memory"],
            serde_json::json!({
                "scope": "session",
                "reconnect_scope": "same_worker_same_character",
                "death_risk_count": 0,
                "remembered_class_trainers": 1,
                "remembered_bankers": 1,
            })
        );
    }

    #[tokio::test]
    async fn quest_milestones_exclude_initial_journal_and_duplicate_observations() {
        use wow_infra::logging::structured::diagnostic_path;

        let root =
            std::env::temp_dir().join(format!("wow-quest-milestones-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let lane = LaneId(1);
        let stream = DiagnosticStream::Transition;
        let path = diagnostic_path(&root, stream, lane);
        let logger = DiagnosticLogger::new("synthetic-run", [(stream, lane, path.clone())]);
        let (engine, _proxy) = test_engine(Mission::quest(MissionId(1)), Default::default());
        let mut engine = engine.with_diagnostics(logger.clone());
        let progress = |count, complete| ProtocolObservation::QuestProgress {
            quest: 380,
            objectives: vec![count],
            complete,
        };
        for observation in [
            progress(2, false),
            progress(2, false),
            progress(3, false),
            progress(3, true),
            progress(3, true),
            ProtocolObservation::QuestRemoved { quest: 3096 },
            ProtocolObservation::QuestCompleted { quest: 380 },
            ProtocolObservation::QuestCompleted { quest: 380 },
        ] {
            assert!(engine.handle(LaneMessage::Observation(observation)).await);
        }
        logger.flush();
        let rows: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|row: &serde_json::Value| {
                matches!(
                    row["record_type"].as_str(),
                    Some("quest_progress_confirmed" | "quest_reward_confirmed")
                )
            })
            .collect();
        drop(engine);
        drop(logger);
        std::fs::remove_dir_all(root).unwrap();

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["credit_increased"], true);
        assert_eq!(rows[0]["became_complete"], false);
        assert_eq!(rows[1]["credit_increased"], false);
        assert_eq!(rows[1]["became_complete"], true);
        assert_eq!(rows[2]["record_type"], "quest_reward_confirmed");
        assert_eq!(rows[2]["quest"], 380);
    }

    #[tokio::test]
    async fn repeated_search_preserves_route_until_destination_or_work_changes() {
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.position.player = Some(WorldPosition {
            map: 1,
            ..Default::default()
        });
        let (mut engine, _proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let mut work = QuestWorkRuntime {
            id: QuestWorkId(7),
            key: QuestWorkKey::AcquireQuest { quest: None },
        };
        let first = Vec3::new(10.0, 2.0, 3.0);
        let second = Vec3::new(10.0, 3.0, 3.0);
        engine.queue_search_movement(first, work.clone()).await;
        let id = engine.pending_movement.as_ref().unwrap().runtime.id;
        engine.queue_search_movement(first, work.clone()).await;
        assert_eq!(engine.pending_movement.as_ref().unwrap().runtime.id, id);
        engine.queue_search_movement(second, work.clone()).await;
        let replacement = engine.pending_movement.as_ref().unwrap().runtime.id;
        assert_ne!(replacement, id);
        work.id = QuestWorkId(8);
        engine.queue_search_movement(second, work).await;
        assert_ne!(
            engine.pending_movement.as_ref().unwrap().runtime.id,
            replacement
        );
    }

    #[tokio::test]
    async fn final_step_rejection_reaches_disk_without_another_tick_or_shutdown() {
        use wow_infra::logging::structured::diagnostic_path;

        let root = std::env::temp_dir().join(format!("wow-final-rejection-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let lane = LaneId(1);
        let stream = DiagnosticStream::Navigation;
        let path = diagnostic_path(&root, stream, lane);
        let logger = DiagnosticLogger::new("synthetic-run", [(stream, lane, path.clone())]);
        for event in ["run_started", "movement_step_selected"] {
            logger.record(stream, lane, event, serde_json::json!({}));
        }

        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.position.player = Some(WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 0.0,
        });
        let (engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), authoritative);
        // No navigation data: the engine must publish the typed rejection and send no step.
        let mut engine = engine.with_diagnostics(logger.clone());
        engine.queue_movement(
            Vec3::new(10.0, 2.0, 3.0),
            1.0,
            None,
            PlanOrigin::SystemPolicy,
            QuestWorkRuntime {
                id: QuestWorkId(7),
                key: QuestWorkKey::AcquireQuest { quest: None },
            },
            MovementPurpose::SearchArea,
        );
        assert!(engine.tick_movement().await);
        assert!(proxy.try_recv().is_err());

        let row = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(content) = std::fs::read_to_string(&path)
                    && let Some(row) = content
                        .split_inclusive('\n')
                        .filter(|line| line.ends_with('\n'))
                        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                        .find(|row| row["record_type"] == MOVEMENT_STEP_REJECTED)
                {
                    break row;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        drop(engine);
        drop(logger);
        std::fs::remove_dir_all(root).unwrap();
        let row = row.expect("rejection was not visible while the logger was still running");
        // Two fixture records plus the common planned lifecycle record.
        assert_eq!(row["sequence"], 4);
        assert_eq!(row["reason"], "MissingNavigationData");
        assert_eq!(row["from"]["map"], 1);
        assert_eq!(row["destination"]["point"]["x"], 10.0);
        assert!(row["geometry"].is_null());
    }

    #[test]
    fn movement_step_uses_elapsed_packet_time_with_a_bounded_gap() {
        let now = Instant::now();
        assert!(
            (movement_step_distance(7.0, Some(now - Duration::from_millis(95)), now) - 0.665).abs()
                < 0.001
        );
        assert!((movement_step_distance(7.0, None, now) - 0.7).abs() < 0.001);
        assert!(
            (movement_step_distance(7.0, Some(now - Duration::from_millis(200)), now) - 1.4).abs()
                < 0.001
        );
        assert!(
            (movement_step_distance(7.0, Some(now - Duration::from_secs(2)), now) - 1.75).abs()
                < 0.001
        );
    }

    #[test]
    fn movement_progress_ignores_replayed_positions_and_requires_authoritative_displacement() {
        let (mut engine, _proxy_rx) = test_engine(
            Mission::quest(MissionId(1)),
            wow_state::AuthoritativeState::default(),
        );
        let start = Vec3::new(1.0, 2.0, 3.0);
        engine.queue_movement(
            Vec3::new(10.0, 2.0, 3.0),
            1.0,
            None,
            PlanOrigin::SystemPolicy,
            QuestWorkRuntime {
                id: QuestWorkId(7),
                key: QuestWorkKey::AcquireQuest { quest: None },
            },
            MovementPurpose::SearchArea,
        );
        let movement = engine.pending_movement.as_mut().expect("queued movement");
        movement.last_progress_position = Some(start);
        movement.last_player_client_time = Some(40);
        movement.last_progress_at = Instant::now() - Duration::from_secs(6);
        let stalled_since = movement.last_progress_at;

        engine.observe_movement_position(
            "player",
            WorldPosition {
                map: 0,
                point: start,
                orientation: 0.0,
            },
            Some(40),
            0,
            StateRevision(1),
        );
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().last_progress_at,
            stalled_since
        );

        engine.observe_movement_position(
            "player",
            WorldPosition {
                map: 0,
                point: start,
                orientation: 0.0,
            },
            Some(41),
            0,
            StateRevision(2),
        );
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().last_progress_at,
            stalled_since
        );
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().progress_source,
            Some("player")
        );
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().progress_revision,
            Some(StateRevision(2))
        );

        engine.observe_movement_position(
            "player",
            WorldPosition {
                map: 0,
                point: Vec3::new(2.0, 2.0, 3.0),
                orientation: 0.0,
            },
            Some(42),
            0,
            StateRevision(3),
        );
        assert!(engine.pending_movement.as_ref().unwrap().last_progress_at > stalled_since);
    }

    #[tokio::test]
    async fn movement_ack_and_inactive_player_pose_do_not_confirm_active_mover_arrival() {
        let start = WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let destination = WorldPosition {
            point: Vec3::new(21.0, 0.0, 0.0),
            ..start
        };
        let mover = EntityId(7);
        let (mut engine, mut out) = test_engine(Mission::quest(MissionId(1)), Default::default());
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::ControlledMover {
                        mover: Some(mover),
                        position: Some(start),
                        flags: 0,
                    }
                ))
                .await
        );
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 380,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            1.0,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::ApproachGroundedTarget,
        );
        let initial_revision = engine.pending_movement.as_ref().unwrap().progress_revision;
        let revision = initial_revision.expect("initial active mover");
        let evidence = &mut engine.pending_movement.as_mut().unwrap().lifecycle;
        evidence.selected = true;
        evidence.dispatched = Some((ActionId(1), revision));
        assert!(
            engine
                .handle(LaneMessage::DebugTransportResult {
                    action: ActionId(1),
                    accepted: true,
                })
                .await
        );
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().progress_revision,
            initial_revision
        );
        assert_eq!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .lifecycle
                .transport,
            Some(true)
        );
        assert!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .lifecycle
                .observed
                .is_none()
        );

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::PlayerPosition {
                        position: destination,
                        moving: false,
                        flags: 0,
                        client_time: 5,
                    }
                ))
                .await
        );
        assert_eq!(engine.active_mover_position(), Some(start));
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().progress_revision,
            initial_revision
        );
        assert!(out.try_recv().is_err());
        assert!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .lifecycle
                .observed
                .is_none()
        );

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::ControlledMover {
                        mover: Some(mover),
                        position: Some(destination),
                        flags: 0,
                    }
                ))
                .await
        );
        assert_eq!(engine.active_mover_position(), Some(destination));
        assert!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .lifecycle
                .observed
                .is_some_and(|observed| observed > revision)
        );
        assert!(engine.pending_movement.as_ref().unwrap().progress_revision > initial_revision);
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().progress_source,
            Some("controlled_mover")
        );
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
    }

    #[tokio::test]
    async fn delayed_movement_receipt_is_not_attributed_to_replanned_route() {
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), Default::default());
        let queue = |engine: &mut LaneEngine, id| {
            engine.queue_movement(
                Vec3::new(5., 0., 0.),
                1.,
                None,
                PlanOrigin::SystemPolicy,
                QuestWorkRuntime {
                    id: QuestWorkId(id),
                    key: QuestWorkKey::AcquireQuest { quest: None },
                },
                MovementPurpose::SearchArea,
            );
        };
        queue(&mut engine, 1);
        engine
            .pending_movement
            .as_mut()
            .unwrap()
            .lifecycle
            .dispatched = Some((ActionId(4), StateRevision(0)));
        engine
            .handle(LaneMessage::MovementFence(MovementEpoch(6)))
            .await;
        assert!(engine.pending_movement.is_none());
        queue(&mut engine, 2);
        engine
            .handle(LaneMessage::DebugTransportResult {
                action: ActionId(4),
                accepted: true,
            })
            .await;
        let current = engine.pending_movement.as_ref().unwrap();
        assert_eq!(current.runtime.epoch, MovementEpoch(6));
        assert!(current.lifecycle.dispatched.is_none());
        assert!(current.lifecycle.transport.is_none());
        assert!(current.lifecycle.observed.is_none());
    }

    #[tokio::test]
    async fn visible_quest_target_does_not_cancel_search_area_movement() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        authoritative.quests.active.insert(
            218,
            wow_state::quests::QuestProgress {
                complete: false,
                objectives: vec![0],
            },
        );
        authoritative.quests.definitions.insert(
            218,
            wow_state::quests::QuestDefinition {
                quest: 218,
                title: "Test cave objective".into(),
                poi_map: Some(0),
                poi_x: Some(100.0),
                poi_y: Some(100.0),
                targets: vec![wow_state::quests::QuestTargetObjective {
                    slot: 0,
                    kind: wow_state::quests::QuestTargetKind::Creature,
                    entry: 7,
                    required: 1,
                    item_drop: 0,
                    text: "Test target".into(),
                }],
                items: vec![],
            },
        );
        authoritative.entities.0.insert(
            EntityId(9),
            wow_state::entities::EntityState {
                id: EntityId(9),
                entry: 7,
                kind: wow_state::entities::EntityKind::Unit,
                hostile: true,
                position: Some(WorldPosition {
                    map: 0,
                    point: Vec3::new(20.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        let (mut engine, _proxy_rx) = test_engine(Mission::quest(MissionId(1)), authoritative);
        engine.queue_movement(
            Vec3::new(100.0, 100.0, 0.0),
            QUEST_SEARCH_ARRIVAL_RANGE,
            None,
            PlanOrigin::Deterministic,
            QuestWorkRuntime {
                id: QuestWorkId(7),
                key: QuestWorkKey::TravelToObjective {
                    quest: 218,
                    objective: 0,
                    destination: WorldPosition {
                        map: 0,
                        point: Vec3::new(100.0, 100.0, 0.0),
                        orientation: 0.0,
                    },
                },
            },
            MovementPurpose::SearchArea,
        );

        assert!(engine.tick_movement().await);
        let movement = engine
            .pending_movement
            .as_ref()
            .expect("visible target must not cancel the cave search route");
        assert_eq!(movement.purpose, MovementPurpose::SearchArea);
        assert_eq!(movement.destination.point, Vec3::new(100.0, 100.0, 0.0));
    }

    fn combat_engine() -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.position.player = Some(wow_domain::WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        authoritative.capabilities.class_id = Some(1);
        authoritative.capabilities.specialization_tree = Some(0);
        authoritative.entities.0.insert(
            EntityId(1),
            wow_state::entities::EntityState {
                id: EntityId(1),
                kind: wow_state::entities::EntityKind::Player,
                position: authoritative.position.player,
                power_type: Some(1),
                power: Some((20, 100)),
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(
            EntityId(9),
            wow_state::entities::EntityState {
                id: EntityId(9),
                kind: wow_state::entities::EntityKind::Unit,
                hostile: true,
                position: Some(wow_domain::WorldPosition {
                    map: 0,
                    point: Vec3::new(2.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        test_engine(Mission::quest(MissionId(9)), authoritative)
    }

    #[tokio::test]
    async fn empty_journal_prefers_an_unchecked_hub_over_a_local_pull() {
        let (mut engine, mut proxy) = combat_engine();
        let player = WorldPosition {
            map: 0,
            point: Vec3::new(-6011.8286, -210.90208, 408.8002),
            orientation: 0.,
        };
        let state = &mut engine.state.authoritative;
        state.position.player = Some(player);
        state.quests.journal_authoritative = true;
        for (id, dx) in [(EntityId(1), 0.), (EntityId(9), 2.)] {
            let entity = state.entities.0.get_mut(&id).unwrap();
            entity.health = Some((100, 100));
            entity.level = Some(6);
            entity.unit_flags = Some(0);
            entity.mount_display_id = Some(0);
            entity.position = Some(WorldPosition {
                point: Vec3::new(player.point.x + dx, player.point.y, player.point.z),
                ..player
            });
        }
        for hint in wow_policy::questing::static_hints::nearby_quest_starts(
            player.map,
            player.point,
            Some(1),
            QUEST_START_EMPTY_LOG_RADIUS_YARDS,
        ) {
            engine
                .quest_start_search_attempts
                .insert(quest_start_search_point_key(player.map, hint.location));
        }
        let now = Instant::now();
        engine.last_quest_giver_fallback = Some(now - Duration::from_secs(4));
        assert_eq!(engine.empty_quest_pull_target(now), Some(EntityId(9)));
        assert!(engine.tick_quest().await);
        let movement = engine
            .pending_movement
            .as_ref()
            .expect("prefer traveling to the hub");
        assert_eq!(movement.purpose, MovementPurpose::EmptyQuestHub);
        assert_eq!(movement.resume, Some(GameplayCommand::QueryQuestGivers));
        assert!(
            proxy.try_recv().is_err(),
            "do not initiate a pull instead of traveling"
        );

        assert_eq!(engine.empty_quest_discovery_trips, 1);
        // After three fruitless trips, even an unchecked cluster or static
        // hint must not outrank an observed, safe, level-appropriate pull.
        engine.pending_movement = None;
        engine.empty_quest_hub_goal = None;
        engine.quest_start_search_attempts.clear();
        for _ in 1..EMPTY_QUEST_DISCOVERY_TRIP_LIMIT {
            engine.record_empty_quest_discovery_trip();
        }
        assert!(!engine.try_empty_quest_hub(now));
        assert!(engine.tick_quest().await);
        assert!(engine.pending_movement.is_none());
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::Attack(EntityId(9))));

        // Merely waiting or fighting does not renew the speculative budget.
        assert_eq!(
            engine.empty_quest_discovery_trips,
            EMPTY_QUEST_DISCOVERY_TRIP_LIMIT
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestProgress {
                        quest: 1234,
                        objectives: vec![0],
                        complete: false,
                    }
                ))
                .await
        );
        assert_eq!(engine.empty_quest_discovery_trips, 0);
    }

    #[tokio::test]
    async fn empty_journal_fallback_uses_one_local_pull_after_discovery() {
        let (mut engine, mut proxy) = combat_engine();
        let state = &mut engine.state.authoritative;
        for id in [EntityId(1), EntityId(9)] {
            let entity = state.entities.0.get_mut(&id).unwrap();
            entity.health = Some((100, 100));
            entity.level = Some(6);
            entity.unit_flags = Some(0);
            entity.mount_display_id = Some(0);
            entity.position.as_mut().unwrap().map = 9999;
        }
        state.position.player.as_mut().unwrap().map = 9999;
        let now = Instant::now();
        engine.last_quest_giver_fallback = Some(now - Duration::from_secs(4));
        assert_eq!(engine.empty_quest_pull_target(now), None);
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestJournalObserved
                ))
                .await
        );
        let service = EntityId(22);
        let position = engine.state.authoritative.position.player;
        engine.state.authoritative.entities.0.insert(
            service,
            wow_state::entities::EntityState {
                id: service,
                kind: wow_state::entities::EntityKind::Unit,
                position,
                npc_flags: Some(0x80),
                ..Default::default()
            },
        );
        assert_eq!(engine.empty_quest_pull_target(now), None);
        engine.state.authoritative.entities.0.remove(&service);
        assert_eq!(engine.empty_quest_pull_target(now), Some(EntityId(9)));
        assert!(engine.tick_quest().await);
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::Attack(EntityId(9))));
        assert_eq!(engine.empty_quest_pull_target(now), None);
        assert!(engine.pending_movement.is_none());
    }

    #[tokio::test]
    async fn empty_journal_hub_travel_stops_for_safe_contact_then_resumes_same_hub() {
        let (mut engine, mut out) = combat_engine();
        let state = &mut engine.state.authoritative;
        for id in [EntityId(1), EntityId(9)] {
            let entity = state.entities.0.get_mut(&id).unwrap();
            entity.health = Some((100, 100));
            entity.level = Some(6);
            entity.unit_flags = Some(0);
            entity.mount_display_id = Some(0);
            entity.position.as_mut().unwrap().map = 9999;
        }
        state.position.player.as_mut().unwrap().map = 9999;
        state.position.moving = true;
        state.quests.journal_authoritative = true;
        let hub = WorldPosition {
            point: Vec3::new(100., 0., 0.),
            ..state.position.player.unwrap()
        };
        engine.empty_quest_hub_goal = Some(hub);
        let work = engine.set_work(QuestWorkKey::AcquireQuest { quest: None });
        engine.queue_world_movement(
            hub,
            5.,
            Some(GameplayCommand::QueryQuestGivers),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::EmptyQuestHub,
        );
        assert!(engine.tick_mission().await);
        assert!(
            matches!(out.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::StopMovement)
        );
        assert!(engine.pending_movement.is_none());
        assert_eq!(engine.empty_quest_hub_goal, Some(hub));
        assert!(engine.tick_quest().await);
        assert!(
            out.try_recv().is_err(),
            "do not pull before observing a stop"
        );
        engine.state.authoritative.position.moving = false;
        assert!(engine.tick_quest().await);
        assert!(
            matches!(out.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::Attack(EntityId(9)))
        );
        engine.pending_quest_action = None;
        engine.last_quest_step = Some(Instant::now() - Duration::from_secs(2));
        assert!(engine.tick_quest().await);
        let movement = engine
            .pending_movement
            .take()
            .expect("resumed the hub trip");
        assert_eq!(movement.destination, hub);
        assert_eq!(movement.purpose, MovementPurpose::EmptyQuestHub);
        engine.record_search_arrival(&movement);
        assert_eq!(engine.empty_quest_hub_goal, None);
        assert!(engine.empty_quest_hub_was_checked(9999, Vec3::new(120., 0., 0.)));
        assert!(!engine.empty_quest_hub_was_checked(9999, Vec3::new(200., 0., 0.)));
        assert!(!engine.empty_quest_hub_was_checked(0, hub.point));
        assert!(
            engine
                .quest_start_search_attempts
                .contains(&quest_start_search_point_key(hub.map, hub.point))
        );
    }

    #[tokio::test]
    async fn checked_hub_history_survives_replacing_quest_mission_until_world_exit() {
        let (mut engine, _) = combat_engine();
        let hub = WorldPosition {
            map: 0,
            point: Vec3::new(100., 0., 0.),
            ..Default::default()
        };
        engine.finish_empty_quest_hub(hub);
        let cooldown_started = engine.last_empty_quest_hub_end.unwrap();
        let nearby_hint = Vec3::new(120., 0., 0.);
        engine.empty_quest_hub_goal = Some(WorldPosition {
            point: Vec3::new(200., 0., 0.),
            ..hub
        });
        engine.empty_quest_hub_pull_until = Some(cooldown_started + Duration::from_secs(2));

        assert!(
            engine
                .handle(LaneMessage::ReplaceMission(Mission::quest(MissionId(10))))
                .await
        );
        assert!(engine.empty_quest_hub_goal.is_none());
        assert!(engine.empty_quest_hub_pull_until.is_none());
        assert!(engine.empty_quest_hub_was_checked(hub.map, nearby_hint));
        assert_eq!(engine.last_empty_quest_hub_end, Some(cooldown_started));

        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::LeftWorld))
                .await
        );
        assert!(!engine.empty_quest_hub_was_checked(hub.map, nearby_hint));
        assert!(engine.last_empty_quest_hub_end.is_none());
    }

    #[tokio::test]
    async fn empty_journal_field_move_requires_safe_observed_target_and_yields_to_quests() {
        use wow_state::entities::{EntityKind, EntityState};
        let (mut engine, mut proxy) = combat_engine();
        let player = WorldPosition {
            map: 9999,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        let target = WorldPosition {
            point: Vec3::new(65., 0., 0.),
            ..player
        };
        let state = &mut engine.state.authoritative;
        state.position.player = Some(player);
        state.quests.journal_authoritative = true;
        for (id, position, level) in [(EntityId(1), player, 6), (EntityId(9), target, 10)] {
            let unit = state.entities.0.get_mut(&id).unwrap();
            unit.health = Some((100, 100));
            unit.level = Some(level);
            unit.unit_flags = Some(0);
            unit.mount_display_id = Some(0);
            unit.position = Some(position);
        }
        state.entities.0.insert(
            EntityId(22),
            EntityState {
                id: EntityId(22),
                kind: EntityKind::Unit,
                position: Some(player),
                npc_flags: Some(0x80),
                ..Default::default()
            },
        );
        let now = Instant::now();
        engine.last_quest_giver_fallback = Some(now - Duration::from_secs(4));
        assert!(!engine.try_empty_quest_field(now), "overlevel target");
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(9))
            .unwrap()
            .level = Some(6);
        assert!(engine.tick_quest().await);
        let movement = engine.pending_movement.as_ref().expect("field move");
        assert_eq!(
            movement.purpose,
            MovementPurpose::EmptyQuestField(EntityId(9))
        );
        assert_eq!(movement.destination, target);
        assert!(movement.resume.is_none());
        assert!(
            proxy.try_recv().is_err(),
            "must not attack from stale state"
        );
        assert!(
            !engine.try_empty_quest_field(Instant::now()),
            "bounded retry"
        );
        engine.state.authoritative.quests.journal_authoritative = false;
        assert!(engine.tick_movement().await);
        assert!(
            engine.pending_movement.is_none(),
            "yield when journal evidence changes"
        );
    }

    #[tokio::test]
    async fn maintenance_dispatches_hunter_pet_recovery_only_in_a_safe_window() {
        use wow_state::entities::{EntityKind, EntityState};
        let (mut engine, mut proxy) = combat_engine();
        let player = EntityId(1);
        let enemy = EntityId(9);
        let pet = EntityId(10);
        {
            let state = &mut engine.state.authoritative;
            state.capabilities.class_id = Some(3);
            state.capabilities.spells.extend([883, 982]);
            state.auras.by_entity.entry(player).or_default();
            let caster = state.entities.0.get_mut(&player).unwrap();
            caster.health = Some((1000, 1000));
            caster.power_type = Some(0);
            caster.power = Some((1000, 1000));
            caster.base_mana = Some(1000);
            caster.power_cost_modifiers = Some([0; 7]);
            caster.power_cost_multipliers = Some([0.; 7]);
            caster.shapeshift_form = Some(0);
            caster.unit_flags = Some(0);
            caster.mount_display_id = Some(0);
            state.pet.control_known = true;
        }
        assert_eq!(engine.tick_maintenance().await, None);
        assert!(proxy.try_recv().is_err(), "hostile unit nearby");
        engine.state.authoritative.entities.0.remove(&enemy);
        assert_eq!(engine.tick_maintenance().await, Some(true));
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("typed Call Pet") else {
            panic!("expected maintenance cast");
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::MaintainBuff {
                spell: 883,
                target: player
            }
        );
        assert_eq!(engine.tick_maintenance().await, None);
        assert!(proxy.try_recv().is_err(), "respect bounded retry");

        {
            let state = &mut engine.state.authoritative;
            state.pet.guid = Some(pet);
            state.entities.0.insert(
                pet,
                EntityState {
                    id: pet,
                    kind: EntityKind::Unit,
                    summoned_by: Some(player),
                    position: state.position.player,
                    health: Some((0, 100)),
                    ..Default::default()
                },
            );
        }
        assert_eq!(engine.tick_maintenance().await, Some(true));
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("typed Revive Pet") else {
            panic!("expected maintenance cast");
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::MaintainBuff {
                spell: 982,
                target: player
            }
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&pet)
            .unwrap()
            .health = Some((100, 100));
        assert!(
            engine
                .propose_command(
                    GameplayCommand::MaintainBuff {
                        spell: 982,
                        target: player
                    },
                    false
                )
                .await
        );
        assert_eq!(
            engine.last_dispatch,
            DispatchOutcome::Rejected,
            "late validation rejects the previously selected action after the pet becomes alive"
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn pet_follow_requires_observed_escape_progress_and_does_not_interrupt_owner_defense() {
        use wow_state::entities::{EntityKind, EntityState};
        let (mut engine, mut proxy) = combat_engine();
        let owner = EntityId(1);
        let enemy = EntityId(9);
        let pet = EntityId(10);
        let start = engine.state.authoritative.position.player.unwrap();
        {
            let state = &mut engine.state.authoritative;
            state.entities.0.get_mut(&owner).unwrap().health = Some((100, 100));
            state.pet.control_known = true;
            state.pet.guid = Some(pet);
            state.entities.0.get_mut(&enemy).unwrap().target = Some(pet);
            state.entities.0.insert(
                pet,
                EntityState {
                    id: pet,
                    kind: EntityKind::Unit,
                    summoned_by: Some(owner),
                    target: Some(enemy),
                    position: Some(start),
                    health: Some((100, 100)),
                    ..Default::default()
                },
            );
        }
        let destination = WorldPosition {
            point: Vec3::new(-12., 0., 0.),
            ..start
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            3.,
            None,
            PlanOrigin::Recovery,
            work,
            MovementPurpose::Escape,
        );

        assert!(engine.maybe_recall_pet_after_escape_step(start).await);
        assert!(engine.maybe_recall_pet_after_escape_step(start).await);
        assert!(
            proxy.try_recv().is_err(),
            "queued movement alone does not recall"
        );

        let moved = WorldPosition {
            point: Vec3::new(-1., 0., 0.),
            ..start
        };
        engine.state.authoritative.revision = StateRevision(1);
        engine.state.authoritative.position.player = Some(moved);
        engine.observe_movement_position("player", moved, Some(1), 0, StateRevision(1));
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&enemy)
            .unwrap()
            .target = Some(owner);
        assert!(engine.maybe_recall_pet_after_escape_step(moved).await);
        assert!(
            proxy.try_recv().is_err(),
            "do not recall a pet defending its owner"
        );

        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&enemy)
            .unwrap()
            .target = Some(pet);
        assert!(engine.maybe_recall_pet_after_escape_step(moved).await);
        let WorkerToProxy::Action(recall) = proxy
            .try_recv()
            .expect("one recall after actual escape movement")
        else {
            panic!("expected typed pet follow");
        };
        assert_eq!(recall.command(), &GameplayCommand::PetFollow { pet });
        assert_eq!(recall.origin(), PlanOrigin::SystemPolicy);
        assert!(engine.maybe_recall_pet_after_escape_step(moved).await);
        assert!(
            proxy.try_recv().is_err(),
            "do not repeat an unacknowledged recall"
        );
    }

    #[tokio::test]
    async fn observed_new_attacker_preempts_quest_movement_without_waiting_for_mission_tick() {
        let (mut engine, mut proxy) = combat_engine();
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((100, 100));
        let destination = WorldPosition {
            point: Vec3::new(20., 0., 0.),
            ..engine.state.authoritative.position.player.unwrap()
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 1,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            2.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );

        let mut threat = engine.state.authoritative.entities.0[&EntityId(9)].clone();
        threat.target = Some(EntityId(1));
        threat.position.as_mut().unwrap().map = 1;
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::EntityUpsert {
                        entity: threat.clone()
                    }
                ))
                .await
        );
        assert!(
            engine.pending_movement.is_some(),
            "other-map observations must not preempt"
        );
        assert!(proxy.try_recv().is_err());

        threat.position.as_mut().unwrap().map = 0;
        // Losing and reacquiring contact on the active map is a new engagement,
        // even if the older copy already named the same target.
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::EntityUpsert {
                        entity: threat.clone()
                    }
                ))
                .await
        );
        assert!(
            engine.pending_movement.is_none(),
            "the same observation should stop the quest move"
        );
        let mut commands = Vec::new();
        while let Ok(WorkerToProxy::Action(action)) = proxy.try_recv() {
            commands.push(action.command().clone());
        }
        assert_eq!(commands.first(), Some(&GameplayCommand::StopMovement));
        assert!(commands.contains(&GameplayCommand::Attack(EntityId(9))));

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::EntityUpsert { entity: threat }
                ))
                .await
        );
        assert!(
            proxy.try_recv().is_err(),
            "refreshing the same threat is not a new wake"
        );
    }

    #[tokio::test]
    async fn completed_escape_does_not_idle_during_replan_cooldown_with_direct_attackers() {
        let (mut engine, _proxy) = combat_engine();
        let player = EntityId(1);
        let state = &mut engine.state.authoritative;
        state.capabilities.class_id = Some(3);
        let me = state.entities.0.get_mut(&player).unwrap();
        me.health = Some((100, 100));
        me.power_type = Some(0);
        me.power = Some((90, 100));
        me.level = Some(10);
        let threat = state.entities.0.get_mut(&EntityId(9)).unwrap();
        threat.position.as_mut().unwrap().point.x = 5.;
        threat.target = Some(player);
        threat.level = Some(10);
        let mut second = threat.clone();
        second.id = EntityId(10);
        second.position.as_mut().unwrap().point.x = 7.;
        state.entities.0.insert(second.id, second);
        let directory = std::env::temp_dir();
        let terrain = wow_navigation::TerrainSampler::new(&directory).unwrap();
        engine.movement_controller =
            Some(wow_navigation::MovementController::new_with_mmaps(terrain, &directory).unwrap());
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_safety(&snapshot).await);
        assert_eq!(
            engine.pending_movement.take().map(|m| m.purpose),
            Some(MovementPurpose::Escape)
        );
        assert!(
            !engine.tick_safety(&snapshot).await,
            "a route retry cooldown cannot suppress defense when no move remains and the attackers still target us"
        );
        assert!(
            engine.pending_movement.is_none(),
            "the route cooldown itself still applies"
        );
    }

    #[tokio::test]
    async fn tactical_caster_reposition_yields_to_a_new_cast_and_does_not_restart() {
        let (mut engine, mut proxy) = combat_engine();
        let player = EntityId(1);
        let target = EntityId(9);
        {
            let state = &mut engine.state.authoritative;
            state.capabilities.class_id = Some(9);
            state.capabilities.spells.insert(686);
            let me = state.entities.0.get_mut(&player).unwrap();
            me.health = Some((100, 100));
            me.power = Some((90, 100));
            me.power_type = Some(0);
            me.level = Some(10);
            let attacker = state.entities.0.get_mut(&target).unwrap();
            attacker.target = Some(player);
            attacker.level = Some(10);
        }
        let directory = std::env::temp_dir();
        let terrain = wow_navigation::TerrainSampler::new(&directory).unwrap();
        engine.movement_controller =
            Some(wow_navigation::MovementController::new_with_mmaps(terrain, &directory).unwrap());
        let selected = GameplayCommand::Cast {
            spell: 686,
            target: Some(target),
        };
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(
            !engine.tick_safety(&snapshot).await,
            "defense remains the primary decision"
        );
        assert!(engine.try_caster_reposition(&snapshot, target, &selected));
        let movement = engine.pending_movement.as_ref().unwrap();
        assert_eq!(movement.purpose, MovementPurpose::TacticalReposition);
        assert_eq!(movement.destination.point, Vec3::new(-6., 0., 0.));
        assert!(
            movement.resume.is_none(),
            "defense is selected afresh on arrival"
        );
        assert!(engine.tick_safety(&snapshot).await);
        assert!(proxy.try_recv().is_err(), "no move before route validation");

        let now_ms = Millis::wall_clock_now().0;
        engine.state.authoritative.active_casts.insert(
            target,
            wow_state::authoritative::ActiveCastState {
                spell: 116,
                started_at_ms: now_ms,
                ends_at_ms: now_ms + 5000,
            },
        );
        let new_pressure = Snapshot::from_state(&engine.state.authoritative);
        assert!(
            !engine.tick_safety(&new_pressure).await,
            "new combat evidence returns immediately to normal defense"
        );
        assert!(engine.pending_movement.is_none());
        let WorkerToProxy::Action(stop) = proxy.try_recv().expect("movement handoff stops") else {
            panic!("expected a stop action");
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        engine.state.authoritative.active_casts.clear();
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(!engine.try_caster_reposition(&snapshot, target, &selected));
    }

    #[tokio::test]
    async fn tactical_caster_pet_reposition_yields_if_the_enemy_leaves_its_cast_envelope() {
        use wow_state::entities::{EntityKind, EntityState};
        let (mut engine, mut proxy) = combat_engine();
        let player = EntityId(1);
        let target = EntityId(9);
        let pet = EntityId(10);
        {
            let state = &mut engine.state.authoritative;
            state.capabilities.class_id = Some(9);
            state.capabilities.spells.insert(686);
            let me = state.entities.0.get_mut(&player).unwrap();
            me.health = Some((100, 100));
            me.power = Some((90, 100));
            me.power_type = Some(0);
            me.level = Some(10);
            let attacker = state.entities.0.get_mut(&target).unwrap();
            attacker.target = Some(pet);
            attacker.level = Some(10);
            state.pet.control_known = true;
            state.pet.guid = Some(pet);
            state.entities.0.insert(
                pet,
                EntityState {
                    id: pet,
                    kind: EntityKind::Unit,
                    summoned_by: Some(player),
                    position: state.position.player,
                    health: Some((100, 100)),
                    ..Default::default()
                },
            );
        }
        let directory = std::env::temp_dir();
        let terrain = wow_navigation::TerrainSampler::new(&directory).unwrap();
        engine.movement_controller =
            Some(wow_navigation::MovementController::new_with_mmaps(terrain, &directory).unwrap());
        let selected = GameplayCommand::Cast {
            spell: 686,
            target: Some(target),
        };
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(!engine.tick_safety(&snapshot).await);
        assert!(engine.try_caster_reposition(&snapshot, target, &selected));
        assert!(engine.tick_safety(&snapshot).await);
        let destination = engine.pending_movement.as_ref().unwrap().destination;
        assert!(engine.tactical_cast_envelope_contains(destination.map, &[destination.point]));
        let (_, maximum) = wow_policy::combat::spells::range_for(686, true).unwrap();
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = maximum - 2.;

        // The enemy still targets the owned pet, and is still in range at the
        // player's current position, but it would be outside range at the exit.
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(!engine.tactical_cast_envelope_contains(destination.map, &[destination.point]));
        assert!(!engine.tick_safety(&snapshot).await);
        assert!(engine.pending_movement.is_none());
        let WorkerToProxy::Action(stop) = proxy.try_recv().expect("movement handoff stops") else {
            panic!("expected a stop action");
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        assert!(!engine.try_caster_reposition(&snapshot, target, &selected));
    }

    #[tokio::test]
    async fn rejected_post_combat_loot_keeps_corpse_queued_until_retry_then_loots_it() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        let target = EntityId(77);
        authoritative.entities.0.insert(
            target,
            wow_state::entities::EntityState {
                id: target,
                kind: wow_state::entities::EntityKind::Unit,
                health: Some((0, 100)),
                position: Some(WorldPosition {
                    map: 0,
                    point: Vec3::new(2.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        let (mut engine, mut proxy_rx) = test_engine(Mission::quest(MissionId(1)), authoritative);
        engine.post_combat_loot = Some((target, Instant::now(), None));
        engine.pending_quest_action = Some(PendingQuestAction::CorpseLoot {
            target,
            baseline_generation: 0,
            started: Instant::now(),
        });

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::LootRejected {
                        target,
                        loot_type: 0,
                        error: None,
                    }
                ))
                .await
        );
        assert!(engine.pending_quest_action.is_none());
        assert_eq!(
            engine
                .post_combat_loot
                .as_ref()
                .map(|(queued, _, _)| *queued),
            Some(target)
        );

        assert!(engine.tick_quest().await);
        assert!(proxy_rx.try_recv().is_err());

        engine.loot_retry_after.get_mut(&target).unwrap().1 = Some(Instant::now());
        assert!(engine.tick_quest().await);
        let Some(PendingQuestAction::CorpseLootDelay { arrived_at, .. }) =
            engine.pending_quest_action.as_mut()
        else {
            panic!("an in-range corpse must continue through the arrival delay");
        };
        *arrived_at = Instant::now() - Duration::from_secs(1);
        assert!(engine.tick_quest().await);
        let Ok(WorkerToProxy::Action(stop)) = proxy_rx.try_recv() else {
            panic!("corpse arrival must stop movement before loot");
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        let Ok(WorkerToProxy::Action(loot)) = proxy_rx.try_recv() else {
            panic!("the retained post-combat corpse must receive a loot request");
        };
        assert_eq!(loot.command(), &GameplayCommand::Loot(target));
    }

    #[tokio::test]
    async fn repeated_blocked_casts_defer_quest_target() {
        let (mut engine, _rx) = test_engine(Mission::quest(MissionId(1)), Default::default());
        let target = EntityId(77);
        for n in 1..=4 {
            assert!(
                engine
                    .handle(LaneMessage::Observation(ProtocolObservation::CastFailed {
                        target: Some(target),
                        spell: 686,
                        reason: 47,
                    }))
                    .await
            );
            assert_eq!(
                engine.combat_target_retry_after.contains_key(&target),
                n == 4
            );
        }
        assert!(!engine.los_blocked.contains(&target));
    }

    #[tokio::test]
    async fn third_loot_rejection_releases_quest_work() {
        let (mut engine, _rx) = test_engine(Mission::quest(MissionId(1)), Default::default());
        let target = EntityId(77);
        engine.post_combat_loot = Some((target, Instant::now(), None));
        for attempt in 1..=3 {
            engine.pending_quest_action = Some(PendingQuestAction::CorpseLoot {
                target,
                baseline_generation: 0,
                started: Instant::now(),
            });
            assert!(
                engine
                    .handle(LaneMessage::Observation(
                        ProtocolObservation::LootRejected {
                            target,
                            loot_type: 0,
                            error: None,
                        }
                    ))
                    .await
            );
            assert!(engine.pending_quest_action.is_none());
            assert_eq!(engine.post_combat_loot.is_some(), attempt < 3);
        }
        assert_eq!(engine.loot_retry_after[&target], (3, None));
    }

    #[tokio::test]
    async fn full_bag_rejection_blocks_retry_until_space_is_available() {
        let (mut engine, _proxy_rx) = test_engine(
            Mission::quest(MissionId(1)),
            wow_state::AuthoritativeState::default(),
        );
        let target = EntityId(77);
        engine.state.authoritative.entities.0.insert(
            target,
            wow_state::entities::EntityState {
                id: target,
                kind: wow_state::entities::EntityKind::Unit,
                health: Some((0, 100)),
                ..Default::default()
            },
        );
        engine.pending_quest_action = Some(PendingQuestAction::CorpseLoot {
            target,
            baseline_generation: 0,
            started: Instant::now(),
        });
        engine.post_combat_loot = Some((target, Instant::now(), None));

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::LootRejected {
                        target,
                        loot_type: 0,
                        error: Some(12),
                    }
                ))
                .await
        );
        assert_eq!(engine.loot_retry_after[&target], (u8::MAX, None));
        assert!(engine.bag_full_loot_targets.contains(&target));
        assert!(engine.pending_quest_action.is_none());
        assert!(engine.post_combat_loot.is_none());

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::InventoryFreeSlots { count: 0 }
                ))
                .await
        );
        assert!(engine.bag_full_loot_targets.contains(&target));

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::InventoryFreeSlots { count: 1 }
                ))
                .await
        );
        assert!(!engine.bag_full_loot_targets.contains(&target));
        assert!(!engine.loot_retry_after.contains_key(&target));

        assert!(!engine.looted_corpses.contains(&target));
    }

    fn collection_threshold_fixture() -> (LaneEngine, mpsc::Receiver<WorkerToProxy>, WorldPosition)
    {
        let mut state = wow_state::AuthoritativeState::default();
        let position = WorldPosition {
            map: 0,
            point: Vec3::new(50., 100., 10.),
            orientation: 0.,
        };
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(position);
        state
            .quests
            .active
            .insert(218, wow_state::quests::QuestProgress::default());
        state.quests.definitions.insert(
            218,
            wow_state::quests::QuestDefinition {
                quest: 218,
                title: "Collection fixture".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![],
                items: vec![wow_state::quests::QuestItemObjective {
                    item: 750,
                    required: 3,
                }],
            },
        );
        state.entities.0.insert(
            EntityId(78),
            wow_state::entities::EntityState {
                id: EntityId(78),
                kind: wow_state::entities::EntityKind::Unit,
                position: Some(position),
                health: Some((0, 100)),
                ..Default::default()
            },
        );
        state.inventory.items.insert(750, 2);
        let (engine, rx) = test_engine(Mission::quest(MissionId(1)), state);
        (engine, rx, position)
    }

    #[tokio::test]
    async fn collection_count_reaching_target_cancels_queued_acquisition_before_dispatch() {
        let (mut engine, mut proxy, position) = collection_threshold_fixture();
        let work = engine.set_work(QuestWorkKey::CollectItem {
            quest: 218,
            item: 750,
        });
        engine.queue_world_movement(
            position,
            3.,
            Some(GameplayCommand::Loot(EntityId(78))),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::ApproachGroundedTarget,
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::InventoryCount {
                        item: 750,
                        count: 3
                    }
                ))
                .await
        );
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert!(
            engine.pending_quest_action.is_none(),
            "already satisfied collection must not resume corpse acquisition"
        );
        while let Ok(message) = proxy.try_recv() {
            if let WorkerToProxy::Action(action) = message {
                assert!(matches!(action.command(), GameplayCommand::StopMovement));
            }
        }
        let work = QuestWorkKey::CollectItem {
            quest: 218,
            item: 750,
        };
        assert!(
            engine
                .dispatch_resumed_quest_action(GameplayCommand::Loot(EntityId(78)), &work)
                .await
        );
        assert!(
            proxy.try_recv().is_err(),
            "a stale resumed collection must not dispatch"
        );
        assert!(!engine.state.authoritative.quests.active[&218].complete);
        assert_eq!(engine.ready_quest_turn_in(), None);
    }

    #[tokio::test]
    async fn removed_quest_does_not_resume_stale_item_acquisition() {
        let (mut engine, mut proxy, _) = collection_threshold_fixture();
        let work = QuestWorkKey::CollectItem {
            quest: 218,
            item: 750,
        };
        engine.set_work(work.clone());
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestRemoved { quest: 218 }
                ))
                .await
        );
        assert!(!engine.state.authoritative.quests.active.contains_key(&218));
        assert!(
            engine
                .dispatch_resumed_quest_action(GameplayCommand::Loot(EntityId(78)), &work)
                .await
        );
        assert!(
            engine.pending_quest_action.is_none(),
            "an inactive quest cannot arm corpse loot"
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn satisfied_or_unsupported_focused_quest_yields_to_other_available_work() {
        let (mut engine, _, _) = collection_threshold_fixture();
        engine.state.authoritative.inventory.items.insert(750, 3);
        engine
            .state
            .authoritative
            .quests
            .active
            .insert(500, Default::default());
        engine.set_work(QuestWorkKey::CollectItem {
            quest: 218,
            item: 750,
        });
        assert_eq!(engine.next_incomplete_quest(), Some(218));
        assert!(engine.tick_incomplete_quest(218).await);
        assert_eq!(engine.next_incomplete_quest(), Some(500));
        assert!(!engine.state.authoritative.quests.active[&218].complete);
    }

    #[tokio::test]
    async fn ungrounded_quest_marker_does_not_hide_same_objective_static_hints() {
        use wow_state::quests::{
            QuestDefinition, QuestProgress, QuestTargetKind, QuestTargetObjective,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.position.player = Some(WorldPosition {
            map: 1,
            ..Default::default()
        });
        let marker = Vec3::new(50., 60., 0.);
        state.quests.active.insert(
            500,
            QuestProgress {
                complete: false,
                objectives: vec![0],
            },
        );
        state.quests.definitions.insert(
            500,
            QuestDefinition {
                quest: 500,
                title: "Static fallback fixture".into(),
                poi_map: Some(1),
                poi_x: Some(marker.x),
                poi_y: Some(marker.y),
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 10556,
                    required: 5,
                    item_drop: 0,
                    text: String::new(),
                }],
                items: Vec::new(),
            },
        );
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), state);
        assert!(engine.tick_incomplete_quest(500).await);
        let movement = engine
            .pending_movement
            .as_ref()
            .expect("authored target spawn fallback");
        assert_eq!(movement.destination.map, 1);
        assert_ne!(movement.destination.point, marker);
    }

    #[tokio::test]
    async fn taming_prerequisite_yields_to_other_active_work() {
        let (mut engine, _, _) = collection_threshold_fixture();
        let q = &mut engine.state.authoritative.quests;
        q.definitions.insert(6064, q.definitions[&218].clone());
        q.active.insert(6064, Default::default());
        assert!(engine.tick_incomplete_quest(6064).await);
        assert!(engine.search_retry_after.keys().any(|key| key.0 == 6064));
        assert_eq!(engine.next_incomplete_quest(), Some(218));
    }

    #[test]
    fn quest_loot_does_not_count_a_disappeared_corpse_as_item_progress() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.inventory.items.insert(750, 2);
        let (mut engine, _proxy_rx) = test_engine(Mission::quest(MissionId(1)), authoritative);
        let target = EntityId(78);
        engine.pending_quest_action = Some(PendingQuestAction::Loot {
            item: 750,
            target,
            baseline_count: 2,
            baseline_generation: 0,
            started: Instant::now(),
        });

        assert!(!engine.pending_quest_action_blocks());
        assert!(engine.pending_quest_action.is_none());
        assert!(!engine.looted_corpses.contains(&target));
    }

    #[test]
    fn quest_loot_completes_only_after_authoritative_item_count_increases() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.inventory.items.insert(750, 3);
        let (mut engine, _proxy_rx) = test_engine(Mission::quest(MissionId(1)), authoritative);
        let target = EntityId(79);
        engine.pending_quest_action = Some(PendingQuestAction::Loot {
            item: 750,
            target,
            baseline_count: 2,
            baseline_generation: 0,
            started: Instant::now(),
        });

        assert!(!engine.pending_quest_action_blocks());
        assert!(engine.pending_quest_action.is_none());
        assert!(engine.looted_corpses.contains(&target));
    }

    #[test]
    fn one_loot_close_without_an_open_does_not_complete_corpse_loot() {
        let (mut engine, _proxy_rx) = test_engine(
            Mission::quest(MissionId(1)),
            wow_state::AuthoritativeState::default(),
        );
        let target = EntityId(77);
        engine.state.authoritative.entities.0.insert(
            target,
            wow_state::entities::EntityState {
                id: target,
                kind: wow_state::entities::EntityKind::Unit,
                health: Some((0, 100)),
                ..Default::default()
            },
        );
        engine.pending_quest_action = Some(PendingQuestAction::CorpseLoot {
            target,
            baseline_generation: 0,
            started: Instant::now(),
        });
        reduce(
            &mut engine.state.authoritative,
            ProtocolObservation::LootClosed {
                ownership: wow_state::LootOwnership::Bot,
            },
        );

        assert!(engine.pending_quest_action_blocks());
        assert!(!engine.looted_corpses.contains(&target));
    }

    #[tokio::test]
    async fn corpse_loot_delay_starts_only_after_authoritative_in_range_arrival() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        let target = EntityId(77);
        authoritative.entities.0.insert(
            target,
            wow_state::entities::EntityState {
                id: target,
                kind: wow_state::entities::EntityKind::Unit,
                health: Some((0, 100)),
                position: None,
                ..Default::default()
            },
        );
        let (mut engine, mut proxy_rx) = test_engine(Mission::quest(MissionId(1)), authoritative);
        let dispatch = || PendingQuestAction::CorpseLoot {
            target,
            baseline_generation: 0,
            started: Instant::now(),
        };

        engine
            .dispatch_quest_semantic(GameplayCommand::Loot(target), dispatch())
            .await;
        assert!(engine.pending_quest_action.is_none());
        assert!(proxy_rx.try_recv().is_err());

        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position = Some(WorldPosition {
            map: 0,
            point: Vec3::new(2.0, 0.0, 0.0),
            orientation: 0.0,
        });
        engine
            .dispatch_quest_semantic(GameplayCommand::Loot(target), dispatch())
            .await;
        let Some(PendingQuestAction::CorpseLootDelay { arrived_at, .. }) =
            engine.pending_quest_action.as_mut()
        else {
            panic!("in-range corpse must enter the arrival delay");
        };
        let Ok(WorkerToProxy::Action(stop)) = proxy_rx.try_recv() else {
            panic!("corpse arrival must send a stop movement action");
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        *arrived_at = Instant::now() - Duration::from_secs(1);
        assert!(!engine.pending_quest_action_blocks());
        assert!(engine.corpses_ready_to_loot.contains(&target));
        engine.state.authoritative.position.moving = true;
        engine
            .dispatch_quest_semantic(GameplayCommand::Loot(target), dispatch())
            .await;
        let Ok(WorkerToProxy::Action(stop)) = proxy_rx.try_recv() else {
            panic!("moving character must receive another stop action");
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        let Some(PendingQuestAction::CorpseLootDelay { arrived_at, .. }) =
            engine.pending_quest_action.as_mut()
        else {
            panic!("looting must wait until movement stops");
        };
        engine.state.authoritative.position.moving = false;
        *arrived_at = Instant::now() - Duration::from_secs(1);
        assert!(!engine.pending_quest_action_blocks());

        engine
            .dispatch_quest_semantic(GameplayCommand::Loot(target), dispatch())
            .await;
        let Ok(WorkerToProxy::Action(loot)) = proxy_rx.try_recv() else {
            panic!("stopped character must send the loot action");
        };
        assert_eq!(loot.command(), &GameplayCommand::Loot(target));
        assert!(matches!(
            engine.pending_quest_action,
            Some(PendingQuestAction::CorpseLoot { target: pending, .. }) if pending == target
        ));
    }

    #[tokio::test]
    async fn opened_and_closed_loot_marks_corpse_complete() {
        let (mut engine, _proxy_rx) = test_engine(
            Mission::quest(MissionId(1)),
            wow_state::AuthoritativeState::default(),
        );
        let target = EntityId(77);
        engine.pending_quest_action = Some(PendingQuestAction::CorpseLoot {
            target,
            baseline_generation: 0,
            started: Instant::now(),
        });
        engine
            .handle(LaneMessage::Observation(ProtocolObservation::LootOpened {
                target,
                ownership: wow_state::LootOwnership::Bot,
            }))
            .await;
        engine
            .handle(LaneMessage::Observation(ProtocolObservation::LootClosed {
                ownership: wow_state::LootOwnership::Bot,
            }))
            .await;

        assert!(!engine.pending_quest_action_blocks());
        assert!(engine.looted_corpses.contains(&target));
    }

    #[tokio::test]
    async fn player_opened_loot_cancels_matching_bot_loot_intents_without_crediting_success() {
        let (mut engine, _proxy_rx) = test_engine(
            Mission::quest(MissionId(1)),
            wow_state::AuthoritativeState::default(),
        );
        let target = EntityId(78);
        engine.pending_quest_action = Some(PendingQuestAction::CorpseLoot {
            target,
            baseline_generation: 0,
            started: Instant::now(),
        });
        engine.post_combat_loot = Some((target, Instant::now(), None));

        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::LootOpened {
                    target,
                    ownership: wow_state::LootOwnership::Player,
                }))
                .await
        );

        assert!(engine.pending_quest_action.is_none());
        assert!(engine.post_combat_loot.is_none());
        assert!(!engine.looted_corpses.contains(&target));
    }

    #[test]
    fn quest_discovery_sweep_finishes_same_side_before_reversing() {
        let start = WorldPosition::default();
        let now = Instant::now();
        let point = |x| Vec3::new(x, 0., 0.);
        let sweep = QuestDiscoverySweep {
            from: start,
            toward: point(6.),
            since: now,
        };
        let player = WorldPosition {
            point: point(6.),
            ..start
        };
        let pick = |at| {
            [point(3.), point(13.)].into_iter().min_by(|a, b| {
                sweep
                    .rank(player, *a, at)
                    .cmp(&sweep.rank(player, *b, at))
                    .then_with(|| {
                        player
                            .point
                            .distance(*a)
                            .total_cmp(&player.point.distance(*b))
                    })
            })
        };
        assert_eq!(pick(now), Some(point(13.)));
        assert_eq!(pick(now + QUEST_DISCOVERY_SWEEP_TIME), Some(point(3.)));
    }

    #[test]
    fn static_starter_hint_defers_to_authoritative_status_for_that_spawn() {
        let mut state = wow_state::AuthoritativeState::default();
        let position = WorldPosition {
            map: 0,
            point: Vec3::new(35., 0., 0.),
            ..Default::default()
        };
        let hint = wow_policy::questing::static_hints::QuestStartLocation {
            quest_id: 7,
            giver_entry_id: 123,
            giver_kind: wow_infra::world_knowledge::KnowledgeEntityKind::Creature,
            giver_name: None,
            location: position.point,
            distance: 35.,
        };
        for (id, where_) in [
            (EntityId(10), position),
            (EntityId(11), WorldPosition { map: 1, ..position }),
            (
                EntityId(12),
                WorldPosition {
                    point: Vec3::new(55., 0., 0.),
                    ..position
                },
            ),
        ] {
            state.entities.0.insert(
                id,
                wow_state::entities::EntityState {
                    id,
                    entry: hint.giver_entry_id,
                    kind: wow_state::entities::EntityKind::Unit,
                    position: Some(where_),
                    ..Default::default()
                },
            );
        }
        state
            .quests
            .giver_status
            .extend([(EntityId(11), 8), (EntityId(12), 8)]);
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), state);
        let now = Instant::now();
        assert!(engine.quest_starter_hint_is_eligible(0, &hint, now));
        engine
            .state
            .authoritative
            .quests
            .giver_status
            .insert(EntityId(10), 0);
        assert!(!engine.quest_starter_hint_is_eligible(0, &hint, now));
        engine
            .state
            .authoritative
            .quests
            .giver_status
            .insert(EntityId(10), 8);
        assert!(engine.quest_starter_hint_is_eligible(0, &hint, now));
        engine
            .state
            .authoritative
            .quests
            .completed
            .push(hint.quest_id);
        assert!(!engine.quest_starter_hint_is_eligible(0, &hint, now));
    }

    #[tokio::test]
    async fn quest_discovery_prefers_a_visible_available_giver_and_cancels_on_negative_status() {
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(WorldPosition::default());
        let giver = EntityId(44);
        state.entities.0.insert(
            giver,
            wow_state::entities::EntityState {
                id: giver,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                position: Some(WorldPosition {
                    point: Vec3::new(106., 0., 0.),
                    ..Default::default()
                }),
                npc_flags: Some(2),
                ..Default::default()
            },
        );
        state.quests.giver_status.insert(giver, 8);
        let (mut engine, mut output) = test_engine(Mission::quest(MissionId(1)), state);
        assert!(engine.tick_quest().await);
        let movement = engine
            .pending_movement
            .as_ref()
            .expect("approach the visible giver");
        assert_eq!(movement.resume, Some(GameplayCommand::Interact(giver)));
        assert!(output.try_recv().is_err(), "no remote interaction");
        engine
            .state
            .authoritative
            .quests
            .giver_status
            .insert(giver, 0);
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        while let Ok(message) = output.try_recv() {
            assert!(matches!(message, WorkerToProxy::Action(action)
                if action.command() == &GameplayCommand::StopMovement));
        }
    }

    #[tokio::test]
    async fn discovery_skips_an_empty_giver_until_new_positive_evidence() {
        let giver = EntityId(44);
        let location = Vec3::new(64., 0., 0.);
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(WorldPosition::default());
        state.entities.0.insert(
            giver,
            wow_state::entities::EntityState {
                id: giver,
                kind: wow_state::entities::EntityKind::Unit,
                entry: 123,
                interactable: true,
                npc_flags: Some(2),
                position: Some(WorldPosition {
                    point: location,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        state.quests.giver_status.insert(giver, 8);
        let hint = wow_policy::questing::static_hints::QuestStartLocation {
            quest_id: 7,
            giver_entry_id: 123,
            giver_kind: wow_infra::world_knowledge::KnowledgeEntityKind::Creature,
            giver_name: None,
            location,
            distance: 64.,
        };
        let (mut engine, mut outgoing) = test_engine(Mission::quest(MissionId(1)), state);
        assert!(engine.tick_quest().await);
        assert_eq!(
            engine
                .pending_movement
                .as_ref()
                .and_then(|m| m.resume.as_ref()),
            Some(&GameplayCommand::Interact(giver))
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestGiverListReceived {
                        giver,
                        offer_count: 0
                    },
                ))
                .await
        );
        // Expiration of the interaction delay does not erase authoritative
        // negative evidence from the reply.
        engine.giver_retry_after.clear();
        let now = Instant::now();
        assert_eq!(engine.quest_discovery_giver_within(now, 100.), None);
        assert!(!engine.quest_starter_hint_is_eligible(0, &hint, now));
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        while let Ok(message) = outgoing.try_recv() {
            assert!(matches!(message, WorkerToProxy::Action(action)
                if action.command() == &GameplayCommand::StopMovement));
        }

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestGiverStatus { giver, status: 8 },
                ))
                .await
        );
        assert_eq!(engine.quest_discovery_giver_within(now, 100.), None);
        for status in [0, 8] {
            assert!(
                engine
                    .handle(LaneMessage::Observation(
                        ProtocolObservation::QuestGiverStatus { giver, status },
                    ))
                    .await
            );
        }
        assert_eq!(
            engine.quest_discovery_giver_within(now, 100.),
            Some((giver, 8))
        );
        assert!(engine.quest_starter_hint_is_eligible(0, &hint, now));
    }

    #[test]
    fn quest_discovery_status_is_nearby_same_floor_and_respects_defer() {
        let mut state = wow_state::AuthoritativeState::default();
        state.position.player = Some(WorldPosition::default());
        for (id, x, z) in [(1, 30., 0.), (2, 9., 0.), (3, 2., 6.57), (4, 4., 0.)] {
            let id = EntityId(id);
            state.quests.giver_status.insert(id, 8);
            state.entities.0.insert(
                id,
                wow_state::entities::EntityState {
                    id,
                    position: Some(WorldPosition {
                        point: Vec3::new(x, 0., z),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), state);
        let now = Instant::now();
        assert_eq!(
            engine.nearby_quest_discovery_giver(now),
            Some((EntityId(4), 8))
        );
        engine.defer_quest_giver(EntityId(4));
        assert_eq!(
            engine.nearby_quest_discovery_giver(now),
            Some((EntityId(2), 8))
        );
        engine.defer_quest_giver(EntityId(2));
        assert_eq!(engine.nearby_quest_discovery_giver(now), None);
    }

    #[tokio::test]
    async fn quest_discovery_static_starter_does_not_arrive_on_inn_floor_above() {
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.position.player = Some(WorldPosition {
            point: Vec3::new(4.35, 0., 399.097),
            ..Default::default()
        });
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let work = engine.set_work(QuestWorkKey::AcquireQuest { quest: None });
        let destination = Vec3::new(0., 0., 392.53);
        engine.queue_movement(
            destination,
            QUEST_START_ARRIVAL_RANGE,
            Some(GameplayCommand::QueryQuestGivers),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        assert!(engine.tick_movement().await);
        assert!(
            !engine
                .quest_start_search_attempts
                .contains(&quest_start_search_point_key(0, destination))
        );
        while let Ok(message) = proxy.try_recv() {
            assert!(
                !matches!(message, WorkerToProxy::Action(action) if action.command() == &GameplayCommand::QueryQuestGivers)
            );
        }
    }

    #[tokio::test]
    async fn quest_scheduler_searches_static_starters_for_empty_and_active_logs() {
        let start = [0, 1, 530, 571]
            .into_iter()
            .find_map(|map| {
                wow_policy::questing::static_hints::nearby_quest_starts(
                    map,
                    Vec3::default(),
                    Some(1),
                    f32::MAX,
                )
                .into_iter()
                .next()
                .map(|start| (map, start.location))
            })
            .expect("the embedded AzerothCore catalog contains quest starters");

        for active_quest in [false, true] {
            let (map, location) = start;
            let mut authoritative = wow_state::AuthoritativeState::default();
            authoritative.session.in_world = true;
            authoritative.capabilities.class_id = Some(1);
            authoritative.position.player = Some(wow_domain::WorldPosition {
                map,
                point: location,
                orientation: 0.0,
            });
            if active_quest {
                authoritative
                    .quests
                    .active
                    .insert(7, wow_state::quests::QuestProgress::default());
            }
            let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(17)), authoritative);

            assert!(engine.tick_quest().await);
            if active_quest {
                assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                    if *action.command() == GameplayCommand::QueryQuest { quest: 7 }));
                engine.last_quest_step = None;
                // The outstanding definition wait does not prevent other work.
                assert!(engine.tick_quest().await);
            }
            let movement = engine.pending_movement.as_ref().expect(
                "the quest scheduler should search a nearby starter when journal work yields",
            );
            assert_eq!(movement.purpose, MovementPurpose::SearchArea);
            assert_eq!(movement.destination.point, location);
            assert_eq!(movement.resume, Some(GameplayCommand::QueryQuestGivers));
            assert!(matches!(
                &movement.work.key,
                QuestWorkKey::AcquireQuest { quest: None }
            ));
            assert!(proxy.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn quest_scheduler_queries_server_when_no_static_starters_are_nearby() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.capabilities.class_id = Some(1);
        authoritative.position.player = Some(wow_domain::WorldPosition {
            map: u32::MAX,
            point: Vec3::default(),
            orientation: 0.0,
        });
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(18)), authoritative);

        assert!(engine.tick_quest().await);
        let WorkerToProxy::Action(action) = proxy
            .try_recv()
            .expect("the scheduler should request authoritative giver statuses")
        else {
            panic!("expected a quest-giver query action")
        };
        assert_eq!(action.command(), &GameplayCommand::QueryQuestGivers);
    }

    #[tokio::test]
    async fn quest_scheduler_skips_offers_for_active_or_completed_quests() {
        let active_giver = EntityId(8);
        let completed_giver = EntityId(9);
        let available_giver = EntityId(10);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative
            .quests
            .active
            .insert(218, wow_state::quests::QuestProgress::default());
        authoritative.quests.completed.push(219);
        authoritative.quests.offers.extend([
            (
                218,
                wow_state::quests::QuestOffer {
                    giver: active_giver,
                    icon: 0,
                },
            ),
            (
                219,
                wow_state::quests::QuestOffer {
                    giver: completed_giver,
                    icon: 0,
                },
            ),
            (
                220,
                wow_state::quests::QuestOffer {
                    giver: available_giver,
                    icon: 0,
                },
            ),
        ]);
        for giver in [active_giver, completed_giver, available_giver] {
            authoritative.entities.0.insert(
                giver,
                wow_state::entities::EntityState {
                    id: giver,
                    ..Default::default()
                },
            );
        }
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(19)), authoritative);

        assert!(engine.tick_quest().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("valid offer should be sent")
        else {
            panic!("expected a quest acceptance action")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::AcceptQuest {
                quest: 220,
                giver: available_giver,
            }
        );
        assert_eq!(engine.pending_accept.map(|(quest, _, _)| quest), Some(220));
    }

    #[tokio::test]
    async fn incomplete_6395_dialog_yields_to_journal_work_instead_of_reopening_giver() {
        use wow_state::quests::{QuestTurnInDialog, QuestTurnInStage};
        let giver = EntityId(900);
        let quest = 6395;
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.quests.active.insert(quest, Default::default());
        state.quests.giver_status.insert(giver, 8);
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        // The validated acquisition probe was already sent; this is its exact
        // dialog-only response, not an available-quest list or a turn-in action.
        engine.pending_giver_interaction = Some((giver, Instant::now()));
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestTurnInDialog {
                        quest,
                        dialog: QuestTurnInDialog {
                            giver,
                            stage: QuestTurnInStage::RequestItems {
                                can_complete: false
                            }
                        },
                    }
                ))
                .await
        );
        assert!(engine.pending_giver_interaction.is_none());
        assert!(
            engine
                .giver_retry_after
                .get(&giver)
                .is_some_and(|&(attempts, until)| attempts == 1 && until > Instant::now())
        );
        assert!(!engine.state.authoritative.quests.active[&quest].complete);
        assert!(engine.tick_quest().await);
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::QueryQuest { quest })));
        assert!(proxy.try_recv().is_err());

        // A real offer for another quest from the same NPC is not suppressed.
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::QuestOffer {
                    giver,
                    quest: 8000,
                    icon: 0,
                }))
                .await
        );
        engine.last_quest_step = None;
        assert!(engine.tick_quest().await);
        assert!(matches!(
            engine.current_work.as_ref().map(|work| &work.key),
            Some(QuestWorkKey::AcquireQuest { quest: Some(8000) })
        ));
    }

    #[tokio::test]
    async fn empty_and_incomplete_givers_yield_to_active_quest_after_walk() {
        use wow_state::{
            entities::{EntityKind, EntityState},
            quests::{QuestTurnInDialog, QuestTurnInStage},
        };
        let empty = EntityId(8);
        let incomplete = EntityId(9);
        let quest = 170;
        let player = WorldPosition::default();
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(player);
        state.quests.active.insert(quest, Default::default());
        for giver in [empty, incomplete] {
            state.quests.giver_status.insert(giver, 8);
            state.entities.0.insert(
                giver,
                EntityState {
                    id: giver,
                    kind: EntityKind::Unit,
                    interactable: true,
                    position: Some(WorldPosition {
                        point: Vec3::new(crate::action::spatial::NPC_FRONT_STANDOFF, 0., 0.),
                        orientation: std::f32::consts::PI,
                        ..player
                    }),
                    ..Default::default()
                },
            );
        }
        let (mut engine, mut output) = test_engine(Mission::quest(MissionId(1)), state);
        let work = QuestWorkKey::AcquireQuest { quest: None };
        assert!(
            engine
                .dispatch_resumed_quest_action(GameplayCommand::Interact(incomplete), &work)
                .await
        );
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action))
            if *action.command() == GameplayCommand::Interact(incomplete))
        );
        assert!(engine.pending_quest_action.is_none());
        assert!(
            engine
                .pending_giver_interaction
                .is_some_and(|(id, _)| id == incomplete)
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestTurnInDialog {
                        quest,
                        dialog: QuestTurnInDialog {
                            giver: incomplete,
                            stage: QuestTurnInStage::RequestItems {
                                can_complete: false
                            }
                        }
                    }
                ))
                .await
        );
        assert!(engine.giver_retry_after.contains_key(&incomplete));
        engine.pending_giver_interaction = Some((empty, Instant::now()));
        for _ in 0..2 {
            assert!(
                engine
                    .handle(LaneMessage::Observation(
                        ProtocolObservation::QuestGiverListReceived {
                            giver: empty,
                            offer_count: 0
                        }
                    ))
                    .await
            );
        }
        assert_eq!(engine.giver_retry_after[&empty].0, 2);
        // Even if both discovery delays have expired, journal work wins.
        engine.giver_retry_after.clear();
        engine.last_quest_step = None;
        assert!(engine.tick_quest().await);
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action))
            if *action.command() == GameplayCommand::QueryQuest {quest})
        );
    }

    #[tokio::test]
    async fn targeted_action_waits_for_authoritative_facing_update() {
        let target = EntityId(9);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.position.player = Some(wow_domain::WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        authoritative.entities.0.insert(
            target,
            wow_state::entities::EntityState {
                id: target,
                kind: wow_state::entities::EntityKind::GameObject,
                interactable: true,
                position: Some(wow_domain::WorldPosition {
                    map: 0,
                    point: Vec3::new(0.0, 2.0, 0.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(9)), authoritative);

        assert!(
            engine
                .propose_command(GameplayCommand::UseGameObject(target), true)
                .await
        );
        assert_eq!(engine.last_dispatch, DispatchOutcome::DeferredSpatial);
        let WorkerToProxy::Action(facing) =
            proxy.try_recv().expect("facing action should be queued")
        else {
            panic!("expected facing action")
        };
        assert!(matches!(
            facing.command(),
            GameplayCommand::FaceDirection { orientation }
                if (*orientation - std::f32::consts::FRAC_PI_2).abs() < 1.0e-5
        ));

        assert!(
            engine
                .propose_command(GameplayCommand::UseGameObject(target), true)
                .await
        );
        assert_eq!(engine.last_dispatch, DispatchOutcome::DeferredSpatial);
        assert!(
            proxy.try_recv().is_err(),
            "interaction must wait for server facing confirmation"
        );

        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::PlayerPosition {
                    position: wow_domain::WorldPosition {
                        map: 0,
                        point: Vec3::new(0.0, 0.0, 0.0),
                        orientation: std::f32::consts::FRAC_PI_2,
                    },
                    moving: false,
                    flags: 0,
                    client_time: 0,
                },
            ))
            .await;
        assert!(
            engine
                .propose_command(GameplayCommand::UseGameObject(target), true)
                .await
        );
        let WorkerToProxy::Action(interaction) = proxy
            .try_recv()
            .expect("interaction should be queued after facing confirmation")
        else {
            panic!("expected interaction action after facing confirmation")
        };
        assert_eq!(
            interaction.command(),
            &GameplayCommand::UseGameObject(target)
        );
    }

    #[tokio::test]
    async fn confirmed_reward_checks_nearby_giver_once_and_accepts_fresh_offer() {
        use wow_state::entities::{EntityKind, EntityState};
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(WorldPosition::default());
        let giver = EntityId(41);
        state.entities.0.insert(
            giver,
            EntityState {
                id: giver,
                kind: EntityKind::Unit,
                interactable: true,
                position: Some(WorldPosition {
                    point: Vec3::new(crate::action::spatial::NPC_FRONT_STANDOFF, 0., 0.),
                    orientation: std::f32::consts::PI,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        state
            .quests
            .offers
            .insert(99, wow_state::quests::QuestOffer { giver, icon: 0 });
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let dir = std::env::temp_dir().join(format!("wow-acceptance-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let stream = DiagnosticStream::Transition;
        let path = wow_infra::logging::structured::diagnostic_path(&dir, stream, LaneId(1));
        let logger = DiagnosticLogger::new("synthetic-offer", [(stream, LaneId(1), path.clone())]);
        engine = engine.with_diagnostics(logger.clone());
        engine.pending_turn_in = Some((287, giver, Instant::now(), QuestTurnInStep::ChooseReward));
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::QuestCompleted { quest: 288 },
            ))
            .await;
        assert!(engine.follow_up.is_none());
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::QuestCompleted { quest: 287 },
            ))
            .await;
        assert!(engine.state.authoritative.quests.offers.is_empty());
        assert!(engine.tick_quest().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(action.command(), &GameplayCommand::Interact(giver));
        assert!(engine.follow_up.is_none());
        engine.last_quest_step = None;
        assert!(engine.tick_quest().await);
        assert!(proxy.try_recv().is_err());
        engine
            .handle(LaneMessage::Observation(ProtocolObservation::QuestOffer {
                giver,
                quest: 300,
                icon: 0,
            }))
            .await;
        assert!(engine.tick_quest().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::AcceptQuest { quest: 300, giver }
        );
        logger.flush();
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("quest_acceptance_confirmed")
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestGiverStatus { giver, status: 0 }
                ))
                .await
        );
        assert!(engine.pending_accept.is_none());
        let progress = ProtocolObservation::QuestProgress {
            quest: 300,
            objectives: vec![0],
            complete: false,
        };
        assert!(
            engine
                .handle(LaneMessage::Observation(progress.clone()))
                .await
        );
        assert!(engine.handle(LaneMessage::Observation(progress)).await);
        logger.flush();
        let acceptance: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|row: &serde_json::Value| row["record_type"] == "quest_acceptance_confirmed")
            .collect();
        assert_eq!(acceptance.len(), 1);
        assert_eq!(acceptance[0]["quest"], 300);
        assert_eq!(acceptance[0]["same_giver_after_reward"], true);
        assert_eq!(acceptance[0]["after_reward_quest"], 287);
        assert!(acceptance[0]["follow_up"].is_null());
        std::fs::remove_dir_all(dir).unwrap();
        engine.follow_up = Some((giver, Instant::now()));
        engine
            .state
            .authoritative
            .position
            .player
            .as_mut()
            .unwrap()
            .point
            .x = 100.;
        assert_eq!(engine.take_nearby_follow_up(), None);
    }

    #[test]
    fn shared_source_counts_distinct_ready_quests_before_distance() {
        use wow_state::{
            entities::{EntityKind, EntityState},
            quests::{QuestDefinition, QuestTargetKind, QuestTargetObjective},
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.position.player = Some(WorldPosition::default());
        for (quest, entry) in [(10, 1), (11, 1), (12, 2), (13, 2), (14, 2)] {
            state.quests.active.insert(quest, Default::default());
            state.quests.definitions.insert(
                quest,
                QuestDefinition {
                    quest,
                    title: String::new(),
                    poi_map: None,
                    poi_x: None,
                    poi_y: None,
                    targets: (0..2)
                        .map(|slot| QuestTargetObjective {
                            slot,
                            kind: QuestTargetKind::Creature,
                            entry,
                            required: 1,
                            item_drop: 0,
                            text: String::new(),
                        })
                        .collect(),
                    items: vec![],
                },
            );
        }
        for (entry, x) in [(1, 2.), (2, 8.)] {
            let id = EntityId(entry as u64);
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    entry,
                    kind: EntityKind::Unit,
                    position: Some(WorldPosition {
                        point: Vec3::new(x, 0., 0.),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), state);
        assert_eq!(
            engine.select_incomplete_quest(),
            Some((12, Some(EntityId(2))))
        );
        engine
            .search_retry_after
            .insert((14, 0, 0), Instant::now() + Duration::from_secs(10));
        assert_eq!(
            engine.select_incomplete_quest(),
            Some((10, Some(EntityId(1))))
        );
        engine
            .state
            .authoritative
            .quests
            .active
            .get_mut(&11)
            .unwrap()
            .complete = true;
        assert_eq!(
            engine.select_incomplete_quest(),
            Some((12, Some(EntityId(2))))
        );
        engine
            .state
            .authoritative
            .quests
            .active
            .get_mut(&13)
            .unwrap()
            .objectives = vec![1, 1];
        assert_eq!(engine.select_incomplete_quest(), Some((10, None)));
    }

    #[tokio::test]
    async fn turn_in_evidence_requires_matching_giver_and_next_stage() {
        use wow_state::quests::{QuestTurnInDialog, QuestTurnInStage};
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), Default::default());
        let giver = EntityId(41);
        engine.pending_turn_in = Some((287, giver, Instant::now(), QuestTurnInStep::RequestReward));
        for (other, stage, expected) in [
            (
                EntityId(42),
                QuestTurnInStage::OfferReward {
                    reward_items: vec![],
                },
                true,
            ),
            (
                giver,
                QuestTurnInStage::RequestItems { can_complete: true },
                true,
            ),
            (
                giver,
                QuestTurnInStage::OfferReward {
                    reward_items: vec![],
                },
                false,
            ),
        ] {
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestTurnInDialog {
                        quest: 287,
                        dialog: QuestTurnInDialog {
                            giver: other,
                            stage,
                        },
                    },
                ))
                .await;
            assert_eq!(engine.pending_turn_in.is_some(), expected);
        }
    }

    #[test]
    fn rejected_quest_transport_only_clears_matching_dispatch() {
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), Default::default());
        let giver = EntityId(41);
        engine.pending_giver_interaction = Some((giver, Instant::now()));
        engine.pending_quest_transport =
            Some((ActionId(4), QuestLifecycleConfirmation::Giver(giver)));
        engine.quest_transport_result(ActionId(3), false);
        assert!(engine.pending_giver_interaction.is_some());
        engine.quest_transport_result(ActionId(4), false);
        assert!(engine.pending_giver_interaction.is_none());
        assert!(engine.giver_retry_after.contains_key(&giver));
    }

    #[tokio::test]
    async fn quest_facing_preparation_never_arms_response_until_original_send() {
        for confirmed in [true, false] {
            let giver = EntityId(9);
            let mut state = wow_state::AuthoritativeState::default();
            state.session.in_world = true;
            state.session.character_guid = Some(1);
            let start = WorldPosition::default();
            state.position.player = Some(start);
            state.entities.0.insert(
                giver,
                wow_state::entities::EntityState {
                    id: giver,
                    kind: wow_state::entities::EntityKind::Unit,
                    interactable: true,
                    position: Some(WorldPosition {
                        point: Vec3::new(0., crate::action::spatial::NPC_FRONT_STANDOFF, 0.),
                        orientation: -std::f32::consts::FRAC_PI_2,
                        ..start
                    }),
                    ..Default::default()
                },
            );
            let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(9)), state);
            engine.set_work(QuestWorkKey::AcquireQuest { quest: None });
            assert!(
                engine
                    .propose_command(GameplayCommand::Interact(giver), true)
                    .await
            );
            assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                if matches!(action.command(), GameplayCommand::FaceDirection { .. })));
            assert!(engine.pending_giver_interaction.is_none());
            assert_eq!(engine.service_quest_facing().await, Some(true));
            assert!(proxy.try_recv().is_err());
            if confirmed {
                assert!(
                    engine
                        .handle(LaneMessage::Observation(
                            ProtocolObservation::PlayerPosition {
                                position: WorldPosition {
                                    orientation: std::f32::consts::FRAC_PI_2,
                                    ..start
                                },
                                moving: false,
                                flags: 0,
                                client_time: 1,
                            }
                        ))
                        .await
                );
            } else {
                engine.pending_facing.as_mut().unwrap().started_at =
                    Instant::now() - Duration::from_secs(1);
            }
            let samples = &engine.pending_facing.as_ref().unwrap().samples;
            assert_eq!(samples.total, u32::from(confirmed));
            assert_eq!(samples.within_tolerance, u32::from(confirmed));
            assert_eq!(engine.service_quest_facing().await, Some(true));
            assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                if action.command() == &GameplayCommand::Interact(giver)));
            assert!(
                engine.facing_trace.is_none(),
                "exact resumed action consumes diagnostic trace once"
            );
            assert!(
                engine
                    .pending_giver_interaction
                    .is_some_and(|(target, _)| target == giver)
            );
            assert_eq!(engine.service_quest_facing().await, None);
            assert!(proxy.try_recv().is_err());
            for who in [EntityId(20), giver] {
                assert!(
                    engine
                        .handle(LaneMessage::Observation(
                            ProtocolObservation::QuestGiverListReceived {
                                giver: who,
                                offer_count: 0,
                            }
                        ))
                        .await
                );
                assert_eq!(engine.pending_giver_interaction.is_none(), who == giver);
            }
        }
    }

    fn interrupt_fixture() -> (LaneEngine, mpsc::Receiver<WorkerToProxy>, EntityId) {
        let (mut engine, proxy) = combat_engine();
        let state = &mut engine.state.authoritative;
        state.capabilities.class_id = Some(8);
        state.capabilities.spells.insert(2139);
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.health = Some((100, 100));
        player.power_type = Some(0);
        player.power = Some((100, 100));
        player.base_mana = Some(100);
        player.power_cost_modifiers = Some([0; 7]);
        player.power_cost_multipliers = Some([0.0; 7]);
        player.shapeshift_form = Some(0);
        player.aura_state = Some(0);
        player.mount_display_id = Some(0);
        let target = EntityId(9);
        state.entities.0.get_mut(&target).unwrap().health = Some((100, 100));
        let now = Millis::wall_clock_now().0;
        state.active_casts.insert(
            target,
            wow_state::authoritative::ActiveCastState {
                spell: 133,
                started_at_ms: now.saturating_sub(100),
                ends_at_ms: now + 5_000,
            },
        );
        (engine, proxy, target)
    }

    fn assert_counterspell(
        proxy: &mut mpsc::Receiver<WorkerToProxy>,
        target: EntityId,
        origin: PlanOrigin,
    ) {
        let WorkerToProxy::Action(action) = proxy
            .try_recv()
            .expect("ready observed interrupt needs to cut the ordinary combat wait")
        else {
            panic!("expected a validated combat action");
        };
        assert_eq!(action.origin(), origin);
        assert_eq!(
            action.command(),
            &GameplayCommand::Cast {
                spell: 2139,
                target: Some(target)
            }
        );
    }

    #[tokio::test]
    async fn group_cast_only_interrupts_fresh_enemy_cast_targeting_a_confirmed_member() {
        use wow_state::group::{GroupLootMethod, GroupMember, ObservedGroupRoster};
        let (mut engine, mut proxy, enemy) = interrupt_fixture();
        let ally = EntityId(4);
        engine.state.mission.intent = MissionIntent::Party {
            role: GroupRole::Ranged,
        };
        engine.state.mission.permissions |= PermissionSet::GROUP;
        let state = &mut engine.state.authoritative;
        state.active_casts.clear();
        state.entities.0.get_mut(&enemy).unwrap().target = Some(ally);
        state.entities.0.get_mut(&enemy).unwrap().unit_flags = Some(0x0008_0000);
        state.entities.0.insert(
            ally,
            wow_state::entities::EntityState {
                id: ally,
                kind: wow_state::entities::EntityKind::Player,
                health: Some((100, 100)),
                position: state.position.player,
                ..Default::default()
            },
        );
        let now = Millis::wall_clock_now().0;
        let started = |ends_at_ms| {
            LaneMessage::Observation(ProtocolObservation::CastStarted {
                caster: enemy,
                spell: 133,
                started_at_ms: now,
                ends_at_ms,
            })
        };
        assert!(engine.handle(started(now + 500)).await);
        assert!(
            proxy.try_recv().is_err(),
            "visible players are not proof of a roster"
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::ObservedGroupRoster(Some(ObservedGroupRoster {
                        group: EntityId(41),
                        counter: 1,
                        leader: ally,
                        raid: false,
                        members: vec![GroupMember {
                            entity: ally,
                            online: true,
                            ..Default::default()
                        }],
                        loot_method: GroupLootMethod::NeedBeforeGreed,
                    }))
                ))
                .await
        );
        assert!(engine.handle(started(now + 100)).await);
        assert!(
            proxy.try_recv().is_err(),
            "do not race a nearly expired cast"
        );
        assert!(engine.handle(started(now + 750)).await);
        assert_counterspell(&mut proxy, enemy, PlanOrigin::SystemPolicy);
        assert!(engine.handle(started(now + 1000)).await);
        assert!(
            proxy.try_recv().is_err(),
            "allow only one local attempt for this cast"
        );
    }

    #[tokio::test]
    async fn rejected_defense_does_not_arm_the_combat_throttle() {
        let (mut engine, mut proxy) = combat_engine();
        let target = EntityId(9);
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .target = Some(EntityId(1));
        assert!(
            engine
                .dispatch_survival_action(
                    GameplayCommand::Cast {
                        spell: u32::MAX,
                        target: Some(target)
                    },
                    Some(target),
                )
                .await
        );
        assert_eq!(engine.last_dispatch, DispatchOutcome::Rejected);
        assert!(engine.last_survival_action.is_none());
        assert!(proxy.try_recv().is_err());
        assert!(
            engine
                .dispatch_survival_action(GameplayCommand::Attack(target), Some(target))
                .await
        );
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("ready defense") else {
            panic!("missing normal attack");
        };
        assert_eq!(action.command(), &GameplayCommand::Attack(target));
        assert_eq!(
            engine.last_survival_action.map(|(who, _)| who),
            Some(target)
        );
    }

    #[test]
    #[ignore = "offline microbenchmark of counter overhead; use an optimized build"]
    fn facing_counter_overhead_sample() {
        use std::hint::black_box;
        let sample = |record: bool| {
            let start = Instant::now();
            let mut counters = FacingSamples::default();
            let mut matches = 0u64;
            for i in 0..1_000_000 {
                let orientation = black_box((i % 64) as f32 / 10.0);
                let target = black_box(2.3);
                let tolerance = black_box(0.349);
                matches += u64::from(
                    crate::action::spatial::angular_distance(orientation, target) <= tolerance,
                );
                if record {
                    counters.record(true, orientation, target, tolerance);
                }
            }
            black_box((counters, matches));
            start.elapsed().as_nanos() as f64 / 1_000_000.0
        };
        let _ = (sample(false), sample(true));
        let mut before = Vec::new();
        let mut after = Vec::new();
        for i in 0..9 {
            if i % 2 == 0 {
                before.push(sample(false));
                after.push(sample(true));
            } else {
                after.push(sample(true));
                before.push(sample(false));
            }
        }
        before.sort_by(f64::total_cmp);
        after.sort_by(f64::total_cmp);
        eprintln!(
            "isolated orientation predicate ns/observation without counters={:.2}, with counters={:.2}",
            before[4], after[4]
        );
    }

    #[test]
    fn facing_sample_summary_distinguishes_unchanged_other_mover_and_outside_tolerance() {
        let mut samples = FacingSamples {
            last_orientation: Some(0.),
            ..Default::default()
        };
        samples.record(true, 0., 1., 0.2);
        samples.record(false, 1., 1., 0.2);
        samples.record(true, 1., 1., 0.2);
        samples.record(true, f32::NAN, 1., 0.2);
        assert_eq!(
            (samples.total, samples.matching_mover, samples.other_mover),
            (4, 3, 1)
        );
        assert_eq!(
            (
                samples.unchanged,
                samples.outside_tolerance,
                samples.within_tolerance,
                samples.invalid_angle
            ),
            (1, 1, 1, 1)
        );
        assert_eq!(samples.last_orientation, Some(1.));
    }

    #[tokio::test]
    async fn same_attacker_recovery_facing_keeps_the_original_deadline() {
        let (mut engine, mut proxy, target) = interrupt_fixture();
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(
            engine
                .dispatch_facing_precondition(
                    &snapshot,
                    FacingRequirement {
                        orientation: 1.,
                        tolerance: 0.1
                    },
                    PlanOrigin::Recovery,
                    &GameplayCommand::Attack(target),
                    ActionId(777),
                )
                .await
        );
        let started = engine.pending_facing.as_ref().unwrap().started_at;
        engine.preempt_facing_for_survival(target);
        assert_eq!(engine.pending_facing.as_ref().unwrap().started_at, started);
        assert!(proxy.try_recv().is_ok());
        assert!(proxy.try_recv().is_err());
        engine.preempt_facing_for_survival(EntityId(target.0 + 1));
        assert!(engine.pending_facing.is_none());
    }

    #[tokio::test]
    async fn server_kill_retires_targeted_facing_before_other_actions() {
        let (mut engine, _proxy, target) = interrupt_fixture();
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(
            engine
                .dispatch_facing_precondition(
                    &snapshot,
                    FacingRequirement {
                        orientation: 1.,
                        tolerance: 0.1,
                    },
                    PlanOrigin::Recovery,
                    &GameplayCommand::Attack(target),
                    ActionId(778)
                )
                .await
        );
        assert!(engine.pending_facing.is_some());
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::CreatureKilled {
                        killer: EntityId(1),
                        victim: target,
                    }
                ))
                .await
        );
        assert!(engine.pending_facing.is_none());
    }

    #[tokio::test]
    async fn ready_healthstone_preempts_escape_planning_and_a_recent_defense() {
        let (mut engine, mut proxy, target) = interrupt_fixture();
        let player = EntityId(1);
        let state = &mut engine.state.authoritative;
        state.active_casts.clear();
        state.entities.0.get_mut(&player).unwrap().health = Some((10, 100));
        state.entities.0.get_mut(&target).unwrap().target = Some(player);
        state.inventory.instances_authoritative = true;
        let item_guid = EntityId(11);
        state.inventory.instances.insert(
            item_guid,
            wow_state::inventory::InventoryItemInstance {
                item: 5512,
                guid: item_guid,
                backpack_slot: 23,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            5512,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Minor Healthstone".into(),
                item_class: 0,
                use_spell_id: 6262,
                ..Default::default()
            },
        );
        let directory = std::env::temp_dir();
        let terrain = wow_navigation::TerrainSampler::new(&directory).unwrap();
        engine.movement_controller =
            Some(wow_navigation::MovementController::new_with_mmaps(terrain, &directory).unwrap());
        engine.last_survival_action = Some((target, Instant::now()));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(
            engine
                .dispatch_facing_precondition(
                    &snapshot,
                    FacingRequirement {
                        orientation: 1.,
                        tolerance: 0.1
                    },
                    PlanOrigin::SystemPolicy,
                    &GameplayCommand::Attack(target),
                    ActionId(777),
                )
                .await
        );
        assert!(
            matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(request))
            if matches!(request.command(), GameplayCommand::FaceDirection { .. }))
        );
        assert!(engine.pending_facing.is_some());
        assert!(engine.tick_mission().await);
        assert!(
            engine.pending_facing.is_none(),
            "emergency item cancels the pending facing wait"
        );
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("ready critical healthstone")
        else {
            panic!("missing typed healthstone");
        };
        assert!(
            matches!(action.command(), GameplayCommand::UseItemInstance {
            item: 5512, item_guid: used, target: Some(owner), ..
        } if *used == item_guid && *owner == player)
        );
        assert!(
            engine.pending_movement.is_none(),
            "first tick belongs to the ready instant item"
        );
        assert!(engine.combat_healthstone_retry_until.is_some());
    }

    #[tokio::test]
    async fn critical_escape_uses_health_item_instead_of_mana_potion() {
        let (mut engine, mut proxy, target) = interrupt_fixture();
        let player = EntityId(1);
        let state = &mut engine.state.authoritative;
        state.active_casts.clear();
        state.entities.0.get_mut(&player).unwrap().power = Some((1, 100));
        state.auras.by_entity.insert(player, Default::default());
        state.inventory.instances.insert(
            EntityId(12),
            wow_state::inventory::InventoryItemInstance {
                item: 2455,
                guid: EntityId(12),
                backpack_slot: 24,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            2455,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Minor Mana Potion".into(),
                item_class: 0,
                subclass: 1,
                use_spell_id: 437,
                ..Default::default()
            },
        );
        state.entities.0.get_mut(&player).unwrap().health = Some((10, 100));
        state.entities.0.get_mut(&target).unwrap().target = Some(player);
        state.inventory.instances_authoritative = true;
        let item_guid = EntityId(11);
        state.inventory.instances.insert(
            item_guid,
            wow_state::inventory::InventoryItemInstance {
                item: 11951,
                guid: item_guid,
                backpack_slot: 23,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            11951,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Whipper Root Tuber".into(),
                item_class: 0,
                use_spell_id: 15668,
                ..Default::default()
            },
        );
        let directory = std::env::temp_dir();
        let terrain = wow_navigation::TerrainSampler::new(&directory).unwrap();
        engine.movement_controller =
            Some(wow_navigation::MovementController::new_with_mmaps(terrain, &directory).unwrap());
        engine.last_survival_action = Some((target, Instant::now()));
        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("ready critical health item")
        else {
            panic!("missing typed health item");
        };
        assert!(
            matches!(action.command(), GameplayCommand::UseItemInstance {
            item: 11951, item_guid: used, target: Some(owner), ..
        } if *used == item_guid && *owner == player)
        );
        assert!(
            engine.pending_movement.is_none(),
            "first tick belongs to the ready instant item"
        );
        assert!(engine.combat_potion_lockout_until.is_none());
    }

    #[tokio::test]
    async fn grounded_enemy_cast_observation_wakes_interrupt_without_waiting_for_the_tick() {
        let (mut engine, mut proxy, target) = interrupt_fixture();
        engine.state.authoritative.active_casts.clear();
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .target = Some(EntityId(1));
        engine.last_survival_action = Some((target, Instant::now()));
        let now = Millis::wall_clock_now().0;
        let started = |ends_at_ms| {
            LaneMessage::Observation(ProtocolObservation::CastStarted {
                caster: target,
                spell: 133,
                started_at_ms: now,
                ends_at_ms,
            })
        };
        assert!(engine.handle(started(now + 500)).await);
        assert_counterspell(&mut proxy, target, PlanOrigin::Recovery);
        assert!(engine.handle(started(now + 700)).await);
        assert!(
            proxy.try_recv().is_err(),
            "updated estimate is not a new enemy cast"
        );
    }

    #[tokio::test]
    async fn observed_pve_interrupt_bypasses_the_recovery_combat_cooldown_once_per_cast() {
        let (mut engine, mut proxy, target) = interrupt_fixture();
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .target = Some(EntityId(1));
        engine.last_survival_action = Some((target, Instant::now()));

        assert!(engine.tick_survival(target).await);
        assert_counterspell(&mut proxy, target, PlanOrigin::Recovery);
        let cast = engine
            .state
            .authoritative
            .active_casts
            .get_mut(&target)
            .unwrap();
        cast.ends_at_ms += 1_000; // timing update, not a new cast
        assert!(engine.tick_survival(target).await);
        assert!(proxy.try_recv().is_err());

        engine
            .state
            .authoritative
            .active_casts
            .get_mut(&target)
            .unwrap()
            .started_at_ms += 1;
        assert!(engine.tick_survival(target).await);
        assert_counterspell(&mut proxy, target, PlanOrigin::Recovery);
    }

    #[tokio::test]
    async fn overpower_cuts_only_the_matching_pending_combat_wait_once() {
        use wow_state::capabilities::OVERPOWER_SPELL;
        let (mut engine, mut proxy, target) = interrupt_fixture();
        engine.pending_quest_action = Some(engine.combat_pending(target, Duration::from_secs(12)));
        let state = &mut engine.state.authoritative;
        state.active_casts.clear();
        state.capabilities.class_id = Some(1);
        state.capabilities.spells.insert(OVERPOWER_SPELL);
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(15, 12282);
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.power_type = Some(1);
        player.power = Some((50, 1000));
        player.shapeshift_form = Some(17);
        let now = Millis::wall_clock_now().0;
        state.capabilities.overpower_combo = Some((EntityId(20), now));
        assert!(engine.tick_quest().await);
        assert!(proxy.try_recv().is_err());

        engine.state.authoritative.capabilities.overpower_combo = Some((target, now));
        engine.state.pause.insert(PauseReasons::PLAYER_CONTROL);
        assert!(engine.tick_quest().await);
        assert!(proxy.try_recv().is_err());
        engine.state.pause.remove(PauseReasons::PLAYER_CONTROL);
        engine.state.authoritative.active_casts.insert(
            EntityId(1),
            wow_state::ActiveCastState {
                spell: 772,
                started_at_ms: now,
                ends_at_ms: u64::MAX,
            },
        );
        assert!(engine.tick_quest().await);
        assert!(proxy.try_recv().is_err());
        engine.state.authoritative.active_casts.clear();

        assert!(engine.tick_quest().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("ready reaction") else {
            panic!("expected the Overpower cast");
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::Cast {
                spell: OVERPOWER_SPELL,
                target: Some(target)
            }
        );
        assert!(engine.pending_movement.is_none());
        assert!(
            matches!(engine.pending_quest_action, Some(PendingQuestAction::Combat { target: active, .. }) if active == target)
        );
        assert!(engine.tick_quest().await);
        assert!(
            proxy.try_recv().is_err(),
            "same window must not queue a duplicate"
        );
    }

    #[tokio::test]
    async fn observed_pve_interrupt_bypasses_pending_quest_combat_without_ending_its_task() {
        let (mut engine, mut proxy, target) = interrupt_fixture();
        engine.pending_quest_action = Some(engine.combat_pending(target, Duration::from_secs(3)));

        assert!(engine.tick_quest().await);
        assert_counterspell(&mut proxy, target, PlanOrigin::SystemPolicy);
        assert!(engine.tick_quest().await);
        assert!(proxy.try_recv().is_err());
        assert!(
            matches!(engine.pending_quest_action, Some(PendingQuestAction::Combat { target: pending, .. }) if pending == target)
        );
    }

    #[tokio::test]
    async fn observed_pve_interrupt_preserves_own_cast_and_never_chases_an_out_of_range_cast() {
        let (mut engine, mut proxy, target) = interrupt_fixture();
        engine.pending_quest_action = Some(engine.combat_pending(target, Duration::from_secs(3)));
        let now = Millis::wall_clock_now().0;
        engine.state.authoritative.active_casts.insert(
            EntityId(1),
            wow_state::ActiveCastState {
                spell: 116,
                started_at_ms: now,
                ends_at_ms: now + 5_000,
            },
        );
        assert!(engine.tick_quest().await);
        assert!(
            proxy.try_recv().is_err(),
            "do not cancel the player's own cast"
        );
        engine.state.authoritative.active_casts.remove(&EntityId(1));

        let position = engine
            .state
            .authoritative
            .entities
            .0
            .get(&target)
            .unwrap()
            .position
            .unwrap();
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 100.0;
        assert!(engine.tick_quest().await);
        assert!(proxy.try_recv().is_err());
        assert!(
            engine.pending_movement.is_none(),
            "enemy cast must not become a stale chase"
        );

        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position = Some(position);
        assert!(engine.tick_quest().await);
        assert_counterspell(&mut proxy, target, PlanOrigin::SystemPolicy);
    }

    #[tokio::test]
    async fn quest_and_survival_combat_share_selection_and_action_validation() {
        let target = EntityId(9);
        let (mut quest_engine, mut quest_proxy) = combat_engine();
        assert!(quest_engine.dispatch_combat_target(target, false).await);
        let WorkerToProxy::Action(quest_action) = quest_proxy.recv().await.unwrap() else {
            panic!("expected validated quest combat action")
        };
        assert_eq!(quest_action.command(), &GameplayCommand::Attack(target));
        assert_eq!(quest_action.origin(), PlanOrigin::SystemPolicy);
        assert!(matches!(
            quest_engine.pending_quest_action,
            Some(PendingQuestAction::Combat { target: pending, .. }) if pending == target
        ));

        let (mut survival_engine, mut survival_proxy) = combat_engine();
        assert!(survival_engine.dispatch_combat_target(target, true).await);
        let WorkerToProxy::Action(survival_action) = survival_proxy.recv().await.unwrap() else {
            panic!("expected validated survival combat action")
        };
        assert_eq!(survival_action.command(), quest_action.command());
        assert_eq!(survival_action.origin(), PlanOrigin::Recovery);
    }

    fn voluntary_pull_fixture() -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let (mut engine, proxy) = combat_engine();
        let entities = &mut engine.state.authoritative.entities.0;
        let player = entities.get_mut(&EntityId(1)).unwrap();
        player.level = Some(10);
        player.health = Some((60, 100));
        let target = entities.get_mut(&EntityId(9)).unwrap();
        target.level = Some(10);
        target.name = Some("Wolf".into());
        let mut neighbor = target.clone();
        neighbor.id = EntityId(10);
        neighbor.name = Some("Guard".into());
        neighbor.position.as_mut().unwrap().point.x = 5.;
        entities.insert(neighbor.id, neighbor);
        (engine, proxy)
    }

    #[tokio::test]
    async fn quest_rogue_cheap_shot_requires_live_stealth_and_a_safe_stationary_pull() {
        let target = EntityId(9);
        let player = EntityId(1);
        for (stealthed, clustered, expected) in [
            (true, false, true),
            (false, false, false),
            (true, true, false),
        ] {
            let (mut engine, mut outgoing) = voluntary_pull_fixture();
            let state = &mut engine.state.authoritative;
            if !clustered {
                state.entities.0.remove(&EntityId(10));
            }
            state.capabilities.class_id = Some(4);
            state.capabilities.specialization_tree = Some(1);
            state.capabilities.spells.extend([1752, 1833]);
            state.inventory.equipment_slots_authoritative = true;
            state.inventory.equipped_items.insert(15, 12282);
            let actor = state.entities.0.get_mut(&player).unwrap();
            actor.power_type = Some(3);
            actor.power = Some((100, 100));
            actor.power_cost_modifiers = Some([0; 7]);
            actor.power_cost_multipliers = Some([0.; 7]);
            actor.unit_flags = Some(0);
            actor.mount_display_id = Some(0);
            actor.shapeshift_form = Some(30);
            let opponent = state.entities.0.get_mut(&target).unwrap();
            opponent.unit_flags = Some(0);
            opponent.health = Some((80, 80));
            opponent.entry = 705;
            state.quests.active.insert(179, Default::default());
            state.quests.definitions.insert(
                179,
                wow_state::quests::QuestDefinition {
                    quest: 179,
                    title: "Dwarven Outfitters".into(),
                    poi_map: None,
                    poi_x: None,
                    poi_y: None,
                    targets: vec![],
                    items: vec![wow_state::quests::QuestItemObjective {
                        item: 750,
                        required: 8,
                    }],
                },
            );
            if stealthed {
                state.auras.by_entity.entry(player).or_default().insert(
                    0,
                    wow_state::auras::AuraInstance {
                        slot: 0,
                        spell: 1784,
                        positive: Some(true),
                        caster: None,
                        max_duration_ms: None,
                        remaining_ms: None,
                        observed_at_ms: None,
                    },
                );
            }
            assert!(engine.tick_selected_quest(179, None).await);
            if expected {
                assert!(
                    matches!(outgoing.try_recv(), Ok(WorkerToProxy::Action(action))
                    if action.command() == &GameplayCommand::Cast { spell: 1833, target: Some(target) })
                );
            }
            let mut sent = expected;
            while let Ok(message) = outgoing.try_recv() {
                if matches!(message, WorkerToProxy::Action(action) if action.command() ==
                    &GameplayCommand::Cast { spell: 1833, target: Some(target) })
                {
                    sent = true;
                }
            }
            assert_eq!(
                sent, expected,
                "stealthed={stealthed}, clustered={clustered}"
            );
            if expected {
                assert!(engine.rogue_cheap_shot_sent);
                engine.pending_quest_action = None;
                assert!(engine.dispatch_combat_target(target, false).await);
                while let Ok(message) = outgoing.try_recv() {
                    assert!(
                        !matches!(message, WorkerToProxy::Action(action) if action.command() ==
                        &GameplayCommand::Cast { spell: 1833, target: Some(target) })
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn quest_voluntary_pull_matches_grind_safety_and_preserves_defense() {
        let target = EntityId(9);
        let (mut engine, mut proxy) = voluntary_pull_fixture();
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            wow_policy::missions::grind::select_named_grind_target(&snapshot, "Wolf"),
            None
        );
        assert!(engine.dispatch_combat_target(target, false).await);
        assert!(
            proxy.try_recv().is_err(),
            "unsafe quest pull should not dispatch"
        );
        assert!(engine.pending_movement.is_none());
        assert!(engine.pending_quest_action.is_none());

        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .target = Some(EntityId(1));
        assert!(engine.dispatch_combat_target(target, true).await);
        let WorkerToProxy::Action(defense) =
            proxy.try_recv().expect("direct defense must dispatch")
        else {
            panic!("expected defense action");
        };
        assert_eq!(defense.command(), &GameplayCommand::Attack(target));
        assert_eq!(defense.origin(), PlanOrigin::Recovery);
    }

    #[tokio::test]
    async fn warrior_next_swing_does_not_requeue_until_same_rank_is_observed() {
        let player = EntityId(1);
        let target = EntityId(9);
        let (mut engine, mut output) = voluntary_pull_fixture();
        let state = &mut engine.state.authoritative;
        state.entities.0.remove(&EntityId(10));
        state.capabilities.specialization_tree = Some(0);
        state.capabilities.spells.extend([78, 284]);
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(15, 12282);
        let actor = state.entities.0.get_mut(&player).unwrap();
        actor.power_type = Some(1);
        actor.power = Some((400, 1000));
        actor.power_cost_modifiers = Some([0; 7]);
        actor.power_cost_multipliers = Some([0.; 7]);
        actor.unit_flags = Some(0x0008_0000);
        actor.mount_display_id = Some(0);
        actor.shapeshift_form = Some(17);
        let victim = state.entities.0.get_mut(&target).unwrap();
        victim.target = Some(player);
        victim.unit_flags = Some(0x0008_0000);

        let command = GameplayCommand::Cast {
            spell: 284,
            target: Some(target),
        };
        assert!(engine.dispatch_combat_target(target, false).await);
        let WorkerToProxy::Action(queued) = output.try_recv().expect("initial rank queued") else {
            panic!("expected typed action");
        };
        assert_eq!(queued.command(), &command);
        assert!(engine.warrior_next_swing.blocks_another_queue());

        assert!(
            engine
                .handle(LaneMessage::DebugTransportResult {
                    action: queued.id(),
                    accepted: true
                })
                .await
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::CastFinished {
                        caster: player,
                        spell: 78
                    }
                ))
                .await
        );
        assert!(engine.warrior_next_swing.blocks_another_queue());
        assert!(engine.propose_command(command.clone(), false).await);
        assert!(
            output.try_recv().is_err(),
            "a direct policy send cannot bypass the queue"
        );

        assert!(engine.dispatch_combat_target(target, false).await);
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::Attack(target))
        );
        assert!(engine.warrior_next_swing.blocks_another_queue());

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::CastFinished {
                        caster: player,
                        spell: 284
                    }
                ))
                .await
        );
        assert!(!engine.warrior_next_swing.blocks_another_queue());
        assert!(engine.dispatch_combat_target(target, false).await);
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &command)
        );
    }

    #[tokio::test]
    async fn dwarf_warrior_can_start_quest_loot_combat_without_rage_and_keeps_pull_guard() {
        let target = EntityId(9);
        let (mut engine, mut proxy) = voluntary_pull_fixture();
        let state = &mut engine.state.authoritative;
        state.capabilities.class_id = Some(1);
        state.capabilities.specialization_tree = None;
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.power = None;
        player.power_type = Some(1);
        player.level = Some(1);
        let wolf = state.entities.0.get_mut(&target).unwrap();
        wolf.entry = 705;
        wolf.level = Some(1);
        state.quests.active.insert(179, Default::default());
        state.quests.definitions.insert(
            179,
            wow_state::quests::QuestDefinition {
                quest: 179,
                title: "Dwarven Outfitters".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![],
                items: vec![wow_state::quests::QuestItemObjective {
                    item: 750,
                    required: 8,
                }],
            },
        );

        assert!(engine.tick_selected_quest(179, None).await);
        assert!(
            proxy.try_recv().is_err(),
            "unsafe crowded pull remains blocked"
        );
        engine.state.authoritative.entities.0.remove(&EntityId(10));
        assert!(engine.tick_selected_quest(179, None).await);
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::Attack(target)));
        assert_eq!(engine.state.authoritative.inventory.count(750), 0);
    }

    #[tokio::test]
    async fn accepted_step_free_route_replans_once_without_crediting_arrival() {
        let (engine, mut output) = combat_engine();
        let directory =
            std::env::temp_dir().join(format!("wow-step-free-route-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let stream = DiagnosticStream::Navigation;
        let path = wow_infra::logging::structured::diagnostic_path(&directory, stream, LaneId(1));
        let logger =
            DiagnosticLogger::new("synthetic-step-free", [(stream, LaneId(1), path.clone())]);
        let mut engine = engine.with_diagnostics(logger.clone());

        let player = engine.active_mover_position().unwrap();
        let destination = WorldPosition {
            point: Vec3::new(player.point.x + 40.0, player.point.y, player.point.z),
            ..player
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 179,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            1.0,
            Some(GameplayCommand::QueryQuestGivers),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );

        // The accepted intermediate endpoint is already within step range,
        // but the authoritative position is still outside the owned goal.
        let mut movement = engine.pending_movement.take().unwrap();
        let routed_endpoint = Vec3::new(player.point.x + 0.5, player.point.y, player.point.z);
        assert!(player.point.distance(routed_endpoint) <= DETOUR_RANGE);
        assert!(player.point.distance(destination.point) > movement.acceptable_range);
        movement.search_detour = SearchDetour::Planned(routed_endpoint);
        let route = wow_navigation::Route {
            points: vec![player.point, routed_endpoint],
            cost: 0.5,
        };
        movement.runtime.route = Some(route.clone());
        movement.runtime.waypoint = 1;
        movement.awaiting_progress = true;
        let original = (
            movement.runtime.id,
            movement.started_at,
            movement.operation_budget,
        );

        assert!(engine.handle_step_free_movement(movement).await);
        let mut retry = engine.pending_movement.take().unwrap();
        assert!(
            retry.runtime.route.is_none(),
            "the exhausted plan must be invalidated"
        );
        assert_eq!(retry.runtime.waypoint, 0);
        assert!(!retry.awaiting_progress);
        assert!(matches!(retry.search_detour, SearchDetour::Direct));
        assert_eq!(retry.destination, destination);
        assert_eq!(retry.route_target(), destination.point);
        assert_eq!(
            (retry.runtime.id, retry.started_at, retry.operation_budget),
            original
        );
        assert!(
            output.try_recv().is_err(),
            "do not resume or stop on the replan"
        );
        assert!(engine.quest_search_visited.is_empty());

        retry.runtime.route = Some(route);
        assert!(engine.handle_step_free_movement(retry).await);
        assert!(
            engine.pending_movement.is_none(),
            "second no-step releases the work"
        );
        assert!(engine.quest_search_visited.is_empty());
        assert!(!engine.quest_waypoint_retry_after.is_empty());
        assert_eq!(engine.active_mover_position(), Some(player));
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action))
            if *action.command() == GameplayCommand::StopMovement)
        );
        assert!(
            output.try_recv().is_err(),
            "the deferred command must not resume"
        );

        logger.flush();
        let rows: Vec<serde_json::Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        drop(engine);
        drop(logger);
        std::fs::remove_dir_all(directory).unwrap();
        assert!(
            !rows
                .iter()
                .any(|row| row["record_type"] == "movement_arrived")
        );
        let recovery: Vec<_> = rows
            .iter()
            .filter(|row| row["record_type"] == "movement_recovery")
            .collect();
        assert_eq!(recovery.len(), 2);
        assert_eq!(recovery[0]["reason"], "route_without_step_before_arrival");
        assert_eq!(recovery[0]["outcome"], "replan");
        assert_eq!(recovery[1]["outcome"], "route_released");
    }

    #[tokio::test]
    async fn turn_in_route_summary_distinguishes_interruption_from_exhaustion() {
        use wow_navigation::NavigationError;
        let directory =
            std::env::temp_dir().join(format!("wow-turn-in-summary-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let stream = DiagnosticStream::Navigation;
        for (index, (error, lane_deadline, reason, waiting)) in [
            (
                NavigationError::RoutePlanningDeadlineExceeded,
                false,
                "route_planning_deadline_exceeded",
                "quest turn-in detour planning exceeded its deadline",
            ),
            (
                NavigationError::RoutePlanningCancelled,
                false,
                "route_planning_cancelled",
                "quest turn-in detour planning was cancelled",
            ),
            (
                NavigationError::RetryExhausted,
                false,
                "candidate_batch_exhausted",
                "quest turn-in detour has no clear grounded route around observed hostiles",
            ),
            (
                NavigationError::RoutePlanningCancelled,
                true,
                "route_planning_deadline_exceeded",
                "quest turn-in detour planning exceeded its deadline",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let (engine, mut output) = combat_engine();
            let path = directory.join(format!("{index}-{reason}.jsonl"));
            let logger =
                DiagnosticLogger::new("synthetic-turn-in", [(stream, LaneId(1), path.clone())]);
            let mut engine = engine.with_diagnostics(logger.clone());
            let terrain = wow_navigation::TerrainSampler::new(&directory).unwrap();
            engine.movement_controller = Some(
                wow_navigation::MovementController::new_with_mmaps(terrain, &directory).unwrap(),
            );
            let player = engine.active_mover_position().unwrap();
            let work = engine.set_work(QuestWorkKey::TurnIn { quest: 179 });
            engine.queue_world_movement(
                WorldPosition {
                    point: Vec3::new(player.point.x + 40.0, player.point.y, player.point.z),
                    ..player
                },
                1.0,
                None,
                PlanOrigin::SystemPolicy,
                work,
                MovementPurpose::SearchArea,
            );
            let movement = engine.pending_movement.as_mut().unwrap();
            movement.turn_in_danger = Some(turn_in_route::TurnInAttempt {
                mode: turn_in_route::DetourMode::Flank(0),
                remembered: vec![player.point],
            });
            let token = crate::movement::ReplanToken {
                movement: movement.runtime.id,
                epoch: movement.runtime.epoch,
            };
            let task = tokio::spawn(async move { Err(error) });
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
            let cancellation = crate::runtime::CancellationToken::new();
            if lane_deadline {
                cancellation.cancel();
            }
            engine.route_job = Some(RoutePlanJob {
                token,
                stamped: crate::runtime::Stamped {
                    stamp: engine.state.stamp(),
                    value: player,
                },
                cancellation,
                started_at: Instant::now(),
                deadline_exceeded: lane_deadline,
                task,
            });

            assert!(engine.tick_movement().await);
            assert!(engine.pending_movement.is_none());
            assert_eq!(engine.last_wait_reason.as_deref(), Some(waiting));
            assert!(
                matches!(output.try_recv(), Ok(WorkerToProxy::Action(action))
                if *action.command() == GameplayCommand::StopMovement)
            );
            logger.flush();
            let rows = std::fs::read_to_string(path).unwrap();
            assert!(
                rows.lines()
                    .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                    .any(
                        |row| row["record_type"] == "quest_turn_in_alternate_blocked"
                            && row["reason"] == reason
                    )
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn step_free_quest_attack_approach_replans_once_then_defers_without_attacking() {
        let (mut engine, mut output) = combat_engine();
        let target = EntityId(9);
        let destination = Vec3::new(10.0, 0.0, 0.0);
        let work = engine.set_work(QuestWorkKey::CombatObjective {
            quest: 179,
            objective: 0,
            target,
        });
        engine.queue_movement(
            destination,
            0.75,
            Some(GameplayCommand::Attack(target)),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::ApproachGroundedTarget,
        );

        let first = engine.pending_movement.take().unwrap();
        let (id, started, budget) = (first.runtime.id, first.started_at, first.operation_budget);
        assert!(engine.handle_step_free_movement(first).await);
        let retry = engine.pending_movement.take().unwrap();
        assert!(retry.replanned_without_step);
        assert_eq!(
            (retry.runtime.id, retry.started_at, retry.operation_budget),
            (id, started, budget)
        );
        assert_eq!(retry.acceptable_range, 0.75);
        assert!(output.try_recv().is_err());

        assert!(engine.handle_step_free_movement(retry).await);
        assert!(engine.pending_movement.is_none());
        assert!(engine.combat_target_retry_after[&target] > Instant::now());
        while let Ok(message) = output.try_recv() {
            assert!(matches!(message, WorkerToProxy::Action(action)
                if *action.command() == GameplayCommand::StopMovement));
        }
    }

    #[tokio::test]
    async fn quest_voluntary_pull_rechecks_pack_risk_on_resume() {
        let target = EntityId(9);
        let (mut engine, mut proxy) = voluntary_pull_fixture();
        let quests = &mut engine.state.authoritative.quests;
        quests.active.insert(1, Default::default());
        quests.definitions.insert(
            1,
            wow_state::quests::QuestDefinition {
                quest: 1,
                title: "Grounded pull fixture".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![],
                items: vec![wow_state::quests::QuestItemObjective {
                    item: 2,
                    required: 1,
                }],
            },
        );
        let work = QuestWorkKey::CollectItem { quest: 1, item: 2 };
        let command = GameplayCommand::Attack(target);
        assert!(
            engine
                .dispatch_resumed_quest_action(command.clone(), &work)
                .await
        );
        assert!(
            proxy.try_recv().is_err(),
            "resumed unsafe quest pull should not dispatch"
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((85, 100));
        assert!(
            engine
                .dispatch_resumed_quest_action(command.clone(), &work)
                .await
        );
        let WorkerToProxy::Action(action) =
            proxy.try_recv().expect("improved evidence permits pull")
        else {
            panic!("expected attack action");
        };
        assert_eq!(action.command(), &command);
    }

    #[tokio::test]
    async fn emergency_non_potion_health_items_ignore_potion_lockout() {
        let target = EntityId(9);
        let (mut engine, _) = combat_engine();
        engine.state.authoritative.inventory.instances_authoritative = true;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((15, 100));
        engine.state.authoritative.inventory.instances.insert(
            EntityId(11),
            wow_state::inventory::InventoryItemInstance {
                item: 101,
                guid: EntityId(11),
                backpack_slot: 23,
                count: 1,
            },
        );
        engine.state.authoritative.inventory.item_metadata.insert(
            101,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Whipper Root Tuber".into(),
                item_class: 0,
                use_spell_id: 900,
                ..Default::default()
            },
        );
        engine.combat_potion_lockout_until = Some(Instant::now() + COMBAT_POTION_FALLBACK_LOCKOUT);

        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        let command = engine
            .select_combat_emergency_health_item(&snapshot, target, true)
            .expect("non-potion survival items must ignore Potion Sickness fallback lockout");
        assert_eq!(
            command,
            GameplayCommand::UseItemInstance {
                item: 101,
                item_guid: EntityId(11),
                backpack_slot: 23,
                spell: 900,
                target: Some(EntityId(1)),
                cast_count: 0,
            }
        );
    }

    #[tokio::test]
    async fn skinning_mission_uses_a_live_ready_normal_corpse() {
        let position = WorldPosition {
            map: 0,
            point: Vec3::new(1., 1., 1.),
            orientation: 0.,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(position);
        state.entities.0.insert(
            EntityId(1),
            wow_state::entities::EntityState {
                id: EntityId(1),
                kind: wow_state::entities::EntityKind::Player,
                position: Some(position),
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                shapeshift_form: Some(0),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(2),
            wow_state::entities::EntityState {
                id: EntityId(2),
                kind: wow_state::entities::EntityKind::Unit,
                entry: 1125,
                health: Some((0, 10)),
                level: Some(7),
                position: Some(WorldPosition {
                    point: Vec3::new(3., 1., 1.),
                    ..position
                }),
                unit_flags: Some(0x0400_0000),
                ..Default::default()
            },
        );
        state.professions.known = true;
        state.professions.skills.insert(393, (75, 75));
        state.capabilities.spells.insert(8613);
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(15, 7005);
        let (mut engine, mut proxy) = test_engine(Mission::gather(MissionId(1), "Skinning"), state);
        engine.state.mission = Mission::quest(MissionId(2));
        assert!(
            engine
                .propose_command(
                    GameplayCommand::SkinCorpse {
                        spell: 8613,
                        target: EntityId(2)
                    },
                    false
                )
                .await
        );
        assert!(
            proxy.try_recv().is_err(),
            "quest missions cannot send a Skinning action"
        );
        engine.state.mission = Mission::gather(MissionId(3), "Skinning");
        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy
            .try_recv()
            .expect("a verified skinning corpse should dispatch")
        else {
            panic!("expected typed skinning action")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::SkinCorpse {
                spell: 8613,
                target: EntityId(2)
            }
        );
        engine.gather_dispatched_until = None;
        assert!(engine.tick_mission().await);
        assert!(
            proxy.try_recv().is_err(),
            "stale corpse readiness must not dispatch another attempt"
        );
        let corpse = engine
            .state
            .authoritative
            .entities
            .0
            .get(&EntityId(2))
            .unwrap()
            .clone();
        for (id, x) in [(3, 2.), (4, 4.)] {
            engine.state.authoritative.entities.0.insert(
                EntityId(id),
                wow_state::entities::EntityState {
                    id: EntityId(id),
                    position: Some(WorldPosition {
                        point: Vec3::new(x, 1., 1.),
                        ..position
                    }),
                    ..corpse.clone()
                },
            );
        }
        engine.defer_combat_target(EntityId(3));
        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("an eligible corpse remains")
        else {
            panic!("expected Skinning action")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::SkinCorpse {
                spell: 8613,
                target: EntityId(4)
            }
        );
    }

    #[tokio::test]
    async fn known_herbalist_opens_a_live_catalogued_silverleaf_node() {
        let position = WorldPosition {
            map: 0,
            point: Vec3::new(1., 1., 1.),
            orientation: 0.,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(position);
        state.entities.0.insert(
            EntityId(1),
            wow_state::entities::EntityState {
                id: EntityId(1),
                kind: wow_state::entities::EntityKind::Player,
                position: Some(position),
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                shapeshift_form: Some(0),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(2),
            wow_state::entities::EntityState {
                id: EntityId(2),
                kind: wow_state::entities::EntityKind::GameObject,
                entry: 1617,
                name: None, // headless receives the authoritative entry without a query name
                position: Some(WorldPosition {
                    point: Vec3::new(3., 1., 1.),
                    ..position
                }),
                interactable: true,
                resource_node_ready: true,
                ..Default::default()
            },
        );
        state.professions.known = true;
        state.professions.skills.insert(182, (75, 75));
        state.capabilities.spells.insert(2366);
        let (mut engine, mut proxy) =
            test_engine(Mission::gather(MissionId(1), "Silverleaf"), state);
        assert!(engine.tick_gather("Silverleaf").await);
        let WorkerToProxy::Action(action) = proxy
            .try_recv()
            .expect("verified Silverleaf should reach the proxy")
        else {
            panic!("expected typed action");
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::GatherResource {
                spell: 2366,
                target: EntityId(2)
            }
        );
        assert!(engine.tick_gather("Silverleaf").await);
        assert!(
            proxy.try_recv().is_err(),
            "queued spell must wait for the loot window"
        );
        let node = engine
            .state
            .authoritative
            .entities
            .0
            .get(&EntityId(2))
            .unwrap()
            .clone();
        // A closer same-name decoy is not the catalogued entity. The nearest
        // real entry is cooling down after a failed route; choose the other.
        for (id, entry, x, name) in [(3, 1, 1.5, "Silverleaf"), (4, 1617, 4., "Feuillargent")] {
            engine.state.authoritative.entities.0.insert(
                EntityId(id),
                wow_state::entities::EntityState {
                    id: EntityId(id),
                    entry,
                    name: Some(name.into()),
                    position: Some(WorldPosition {
                        point: Vec3::new(x, 1., 1.),
                        ..position
                    }),
                    ..node.clone()
                },
            );
        }
        engine.gather_dispatched_until = None;
        engine.defer_combat_target(EntityId(2));
        assert!(engine.tick_gather("Silverleaf").await);
        let WorkerToProxy::Action(action) =
            proxy.try_recv().expect("an eligible alternative remains")
        else {
            panic!("expected resource action")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::GatherResource {
                spell: 2366,
                target: EntityId(4)
            }
        );
    }

    #[tokio::test]
    async fn unsupported_gather_rejects_name_only_nodes_without_dispatch() {
        use wow_state::entities::{EntityKind, EntityState};
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.position.player = Some(WorldPosition::default());
        for (id, position) in [
            (
                1,
                Some(WorldPosition {
                    map: 1,
                    ..WorldPosition::default()
                }),
            ),
            (2, None),
            (
                3,
                Some(WorldPosition {
                    point: Vec3::new(3.0, 0.0, 0.0),
                    ..WorldPosition::default()
                }),
            ),
            (
                4,
                Some(WorldPosition {
                    point: Vec3::new(2.0, 0.0, 0.0),
                    ..WorldPosition::default()
                }),
            ),
        ] {
            state.entities.0.insert(
                EntityId(id),
                EntityState {
                    id: EntityId(id),
                    name: Some("Audit Node".into()),
                    position,
                    kind: EntityKind::GameObject,
                    interactable: true,
                    ..Default::default()
                },
            );
        }
        let (mut engine, mut rx) = test_engine(Mission::gather(MissionId(1), "Audit Node"), state);
        assert!(engine.tick_gather("Audit Node").await);
        assert!(
            rx.try_recv().is_err(),
            "a visible node does not prove dispatch support"
        );
        assert!(
            engine
                .last_wait_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("Audit Node")
                    && reason.contains("waiting for a verified lock"))
        );
        assert!(engine.tick_gather("Audit Node").await);
        assert!(
            rx.try_recv().is_err(),
            "an unsupported visible node must not enqueue again"
        );
    }

    #[tokio::test]
    async fn pet_attack_follows_dispatch_not_an_unfinished_player_approach() {
        let (mut engine, mut proxy) = combat_engine();
        engine.state.authoritative.pet.control_known = true;
        engine.state.authoritative.pet.guid = Some(EntityId(10));
        let target = engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(9))
            .unwrap();
        target.position.as_mut().unwrap().point.x = 20.0;
        assert!(
            engine
                .propose_command(GameplayCommand::Attack(EntityId(9)), false)
                .await
        );
        assert_eq!(engine.last_dispatch, DispatchOutcome::DeferredMovement);
        assert!(
            proxy.try_recv().is_err(),
            "the pet must not pull the target before its owner"
        );
        let target = engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(9))
            .unwrap();
        target.position.as_mut().unwrap().point.x = 2.0;
        assert!(
            engine
                .propose_command(GameplayCommand::Attack(EntityId(9)), false)
                .await
        );
        assert!(
            matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::Attack(EntityId(9)))
        );
        assert!(
            matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::PetAttack { pet: EntityId(10), target: EntityId(9) })
        );
    }

    #[tokio::test]
    async fn a_rejected_potion_does_not_consume_the_fallback_lockout() {
        let (mut engine, mut proxy) = combat_engine();
        let state = &mut engine.state.authoritative;
        state.inventory.instances_authoritative = true;
        let player = EntityId(1);
        state.auras.by_entity.insert(player, Default::default());
        state.entities.0.get_mut(&player).unwrap().health = Some((15, 100));
        state.inventory.instances.insert(
            EntityId(11),
            wow_state::inventory::InventoryItemInstance {
                item: 101,
                guid: EntityId(11),
                backpack_slot: 23,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            101,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Minor Healing Potion".into(),
                item_class: 0,
                subclass: 1,
                use_spell_id: 900,
                ..Default::default()
            },
        );
        assert!(
            engine
                .select_combat_potion(
                    &Snapshot::from_state(&engine.state.authoritative),
                    EntityId(9),
                    true,
                    false
                )
                .is_some()
        );
        engine.state.pause = PauseReasons::OPERATOR;
        assert!(engine.dispatch_combat_target(EntityId(9), true).await);
        assert!(engine.combat_potion_lockout_until.is_none());
        assert!(engine.combat_potion_retry_until.is_some());
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn calm_warlock_can_restore_missing_imp_before_recent_quest_throttle_expires() {
        use wow_state::entities::{EntityKind, EntityState};
        let mut state = wow_state::AuthoritativeState::default();
        let player = EntityId(7);
        let wolf = EntityId(9);
        let position = WorldPosition {
            map: 0,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(position);
        state.capabilities.class_id = Some(9);
        state.capabilities.spells.insert(688);
        state.auras.by_entity.entry(player).or_default();
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: Some(position),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                health: Some((500, 500)),
                power_type: Some(0),
                power: Some((500, 500)),
                base_health: Some(500),
                base_mana: Some(500),
                power_cost_modifiers: Some([0; 7]),
                power_cost_multipliers: Some([0.0; 7]),
                shapeshift_form: Some(0),
                aura_state: Some(0),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            wolf,
            EntityState {
                id: wolf,
                kind: EntityKind::Unit,
                health: Some((100, 100)),
                hostile: true,
                position: Some(WorldPosition {
                    point: Vec3::new(5., 0., 0.),
                    ..position
                }),
                ..Default::default()
            },
        );
        state.pet.control_known = true;
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        engine.last_quest_step = Some(Instant::now());
        assert!(engine.tick_mission().await);
        assert!(
            proxy.try_recv().is_err(),
            "don't summon beside a live hostile"
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&wolf)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 30.;
        engine.state.authoritative.pet.control_known = false;
        assert!(engine.tick_mission().await);
        assert!(
            proxy.try_recv().is_err(),
            "unconfirmed pet state is not confirmed absence"
        );
        engine.state.authoritative.pet.control_known = true;
        let missing = EntityId(8);
        engine.state.authoritative.pet.guid = Some(missing);
        assert!(engine.tick_mission().await);
        assert!(
            proxy.try_recv().is_err(),
            "an unobserved pet GUID does not prove death"
        );
        engine.state.authoritative.entities.0.insert(
            missing,
            EntityState {
                id: missing,
                kind: EntityKind::Unit,
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        assert!(engine.tick_mission().await);
        assert!(proxy.try_recv().is_err(), "do not replace a living demon");
        engine.state.authoritative.pet.guid = None;
        engine.state.authoritative.entities.0.remove(&missing);
        // The final typed action gate must also reject a new request while
        // the last observed wolf is still within the safety envelope.
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&wolf)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 5.;
        assert!(
            engine
                .propose_command(GameplayCommand::SummonPet { spell: 688, player }, false)
                .await
        );
        assert_eq!(engine.last_dispatch, DispatchOutcome::Rejected);
        assert!(proxy.try_recv().is_err());
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&wolf)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 30.;
        engine.state.authoritative.position.moving = true;
        assert!(engine.tick_mission().await);
        assert!(
            proxy.try_recv().is_err(),
            "no summon while the server still reports movement"
        );
        engine.state.authoritative.position.moving = false;
        assert!(engine.tick_mission().await);
        let Ok(WorkerToProxy::Action(action)) = proxy.try_recv() else {
            panic!(
                "known imp should be summoned after the stationary, calm recovery window is confirmed"
            );
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::SummonPet { spell: 688, player }
        );
        assert!(engine.tick_mission().await);
        assert!(
            proxy.try_recv().is_err(),
            "await pet evidence under the existing bounded retry"
        );
    }

    fn ready_fishing_state() -> wow_state::AuthoritativeState {
        use wow_state::{
            entities::{EntityKind, EntityState},
            inventory::ItemTemplateMetadata,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(WorldPosition::default());
        state.capabilities.can_fish = true;
        state
            .capabilities
            .spells
            .insert(wow_domain::fishing::SPELL_ID);
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(15, 6256);
        state.inventory.item_metadata.insert(
            6256,
            ItemTemplateMetadata {
                item_class: 2,
                subclass: 20,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                shapeshift_form: Some(0),
                ..Default::default()
            },
        );
        state
    }

    #[tokio::test]
    async fn rejected_fishing_cast_does_not_wait_for_a_bobber() {
        let (mut engine, mut proxy) = test_engine(
            Mission::gather(MissionId(1), "Fishing"),
            ready_fishing_state(),
        );
        engine.state.pause = PauseReasons::OPERATOR;
        assert!(engine.tick_fishing().await);
        assert!(!engine.fishing.waiting_for_bobber());
        assert!(proxy.try_recv().is_err());
        engine.state.pause = PauseReasons::empty();
        assert!(engine.tick_fishing().await);
        assert!(engine.fishing.waiting_for_bobber());
        assert!(
            matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::Fish)
        );
    }

    #[tokio::test]
    async fn server_rejected_fishing_releases_the_bobber_wait_without_retrying_immediately() {
        let (mut engine, mut proxy) = test_engine(
            Mission::gather(MissionId(1), "Fishing"),
            ready_fishing_state(),
        );
        assert!(engine.tick_fishing().await);
        assert!(engine.fishing.waiting_for_bobber());
        assert!(proxy.try_recv().is_ok());
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::CastFailed {
                    spell: wow_domain::fishing::SPELL_ID,
                    reason: 47,
                    target: None
                }))
                .await
        );
        assert!(!engine.fishing.waiting_for_bobber());
        assert!(engine.tick_fishing().await);
        assert!(
            proxy.try_recv().is_err(),
            "server rejection should respect retry delay"
        );
    }

    #[tokio::test]
    async fn frostmane_exploration_uses_grounded_position_only_after_kills_and_waits_for_journal() {
        use wow_state::{
            entities::{EntityKind, EntityState},
            quests::{
                QuestDefinition, QuestProgress, QuestTargetKind, QuestTargetObjective,
                QuestTurnInDialog, QuestTurnInStage,
            },
        };
        let player = EntityId(7);
        let position = WorldPosition {
            map: 0,
            point: Vec3::new(-5_586.46, 679.298, 384.955),
            orientation: 0.,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(position);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                position: Some(position),
                ..Default::default()
            },
        );
        state.quests.active.insert(
            287,
            QuestProgress {
                complete: false,
                objectives: vec![5],
            },
        );
        state.quests.definitions.insert(
            287,
            QuestDefinition {
                quest: 287,
                title: "Frostmane Hold".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 1123,
                    required: 5,
                    item_drop: 0,
                    text: String::new(),
                }],
                items: vec![],
            },
        );
        state.quests.turn_in.insert(
            287,
            QuestTurnInDialog {
                giver: EntityId(8),
                stage: QuestTurnInStage::OfferReward {
                    reward_items: vec![],
                },
            },
        );
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        engine
            .state
            .authoritative
            .position
            .player
            .as_mut()
            .unwrap()
            .map = 1;
        assert!(engine.tick_incomplete_quest(287).await);
        assert!(proxy.try_recv().is_err(), "wrong map is not eligible");
        engine.state.authoritative.position.player = Some(position);
        engine
            .state
            .authoritative
            .quests
            .active
            .get_mut(&287)
            .unwrap()
            .objectives[0] = 4;
        assert!(engine.tick_incomplete_quest(287).await);
        assert!(
            proxy.try_recv().is_err(),
            "four kills cannot authorize the location objective"
        );
        engine
            .state
            .authoritative
            .quests
            .active
            .get_mut(&287)
            .unwrap()
            .objectives[0] = 5;
        engine
            .state
            .authoritative
            .position
            .player
            .as_mut()
            .unwrap()
            .point
            .z += 8.5;
        assert!(engine.tick_incomplete_quest(287).await);
        assert!(
            proxy.try_recv().is_err(),
            "same-map position one floor away does not prove entry"
        );
        engine.state.authoritative.position.player = Some(position);
        engine.state.authoritative.position.moving = true;
        assert!(engine.tick_incomplete_quest(287).await);
        assert!(
            proxy.try_recv().is_err(),
            "a moving player has not settled at the trigger"
        );
        engine.state.authoritative.position.moving = false;
        let current = engine.state.stamp();
        assert!(
            engine
                .submit(ProposedAction {
                    id: ActionId(42),
                    task: TaskId(42),
                    origin: PlanOrigin::Operator,
                    stamp: current,
                    command: GameplayCommand::ExploreFrostmaneHold { player },
                })
                .await
        );
        assert!(
            proxy.try_recv().is_err(),
            "only this quest's deterministic system policy may report the trigger"
        );
        engine.pending_movement = None;
        engine.search_retry_after.clear();
        assert!(engine.tick_incomplete_quest(287).await);
        let Ok(WorkerToProxy::Action(action)) = proxy.try_recv() else {
            panic!(
                "expected a typed area interaction after five confirmed kills and verified location"
            );
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::ExploreFrostmaneHold { player }
        );
        assert!(!engine.state.authoritative.quests.active[&287].complete);
        assert_eq!(engine.ready_quest_turn_in(), None);
        assert!(engine.tick_incomplete_quest(287).await);
        assert!(
            proxy.try_recv().is_err(),
            "the same arrived evidence cannot resend while waiting"
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::QuestProgress {
                        quest: 287,
                        objectives: vec![5],
                        complete: true,
                    }
                ))
                .await
        );
        assert_eq!(engine.ready_quest_turn_in(), Some(287));
    }

    #[test]
    fn a_reward_icon_for_another_quest_does_not_win_the_turn_in() {
        use wow_state::entities::{EntityKind, EntityState};
        let mut state = wow_state::AuthoritativeState::default();
        state.position.player = Some(WorldPosition::default());
        for quest in [287, 400] {
            state.quests.active.insert(
                quest,
                wow_state::quests::QuestProgress {
                    complete: true,
                    ..Default::default()
                },
            );
        }
        for (guid, entry, map) in [(2, 1252, 0), (3, 1376, 1), (4, 1376, 0)] {
            state.quests.giver_status.insert(EntityId(guid), 6);
            state.entities.0.insert(
                EntityId(guid),
                EntityState {
                    id: EntityId(guid),
                    kind: EntityKind::Unit,
                    entry,
                    position: Some(WorldPosition {
                        map,
                        point: Vec3::new(guid as f32, 0.0, 0.0),
                        orientation: 0.0,
                    }),
                    ..Default::default()
                },
            );
        }
        let (engine, _proxy) = test_engine(Mission::quest(MissionId(1)), state);
        assert_eq!(
            engine.observed_quest_reward_giver(287),
            Some((EntityId(2), 6))
        );
        assert_eq!(
            engine.observed_quest_reward_giver(400),
            Some((EntityId(4), 6))
        );
    }

    #[test]
    fn reached_turn_in_hint_prefers_verified_local_giver_but_never_distant_giver() {
        use wow_state::entities::{EntityKind, EntityState};
        let mut state = wow_state::AuthoritativeState::default();
        let start = WorldPosition::default();
        state.position.player = Some(start);
        state.quests.active.insert(
            287,
            wow_state::quests::QuestProgress {
                complete: true,
                ..Default::default()
            },
        );
        state.quests.active.insert(3901, Default::default());
        let giver = EntityId(22);
        state.quests.giver_status.insert(giver, 6);
        state.entities.0.insert(
            giver,
            EntityState {
                id: giver,
                entry: 1252,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    point: Vec3::new(-crate::action::spatial::NPC_FRONT_STANDOFF, 0., 0.),
                    ..start
                }),
                ..Default::default()
            },
        );
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), state);
        let now = Instant::now();
        engine
            .opportunistic_turn_in_after
            .insert(287, now + Duration::from_secs(30));
        assert_eq!(engine.nearby_quest_turn_in(now, Some(217.5)), None);
        engine.last_turn_in_search_query = Some((287, now));
        assert_eq!(
            engine.nearby_quest_turn_in(now, Some(217.5)),
            Some((287, giver, "turn_in_search_handoff", 0.))
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&giver)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = -335.8;
        assert_eq!(engine.nearby_quest_turn_in(now, Some(217.5)), None);
        assert_eq!(engine.next_incomplete_quest(), Some(3901));
    }

    #[tokio::test]
    async fn quest_search_detour_is_bounded_and_ground_only() {
        use wow_navigation::{LocomotionMode::*, NavigationError::*};
        let (mut engine, _proxy) = test_engine(Mission::quest(MissionId(1)), Default::default());
        let destination = WorldPosition::default();
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 380,
            objective: 1,
            destination,
        });
        engine.queue_world_movement(
            destination,
            QUEST_SEARCH_ARRIVAL_RANGE,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        let m = engine.pending_movement.as_mut().unwrap();
        assert!(!m.request_search_detour(&LocalGeometryBlocked, Flight));
        assert!(!m.request_search_detour(&MissingNavigationData, Ground));
        m.acceptable_range = 2.;
        assert!(!m.request_search_detour(&LocalGeometryBlocked, Ground));
        m.acceptable_range = QUEST_SEARCH_ARRIVAL_RANGE;
        assert!(m.request_search_detour(&LocalGeometryBlocked, Ground));
        assert!(!m.request_search_detour(&LocalGeometryBlocked, Ground));
        m.search_detour = SearchDetour::Planned(destination.point);
        assert!(!m.request_search_detour(&LocalGeometryBlocked, Ground));
    }

    #[tokio::test]
    #[ignore = "requires WOW_TEST_DATA with local maps and mmaps"]
    async fn quest_search_380_blocked_step_reaches_original_radius() {
        use wow_navigation::{LocomotionMode, MovementController, TerrainSampler};
        let dir = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let ctrl = MovementController::new_with_mmaps(
            TerrainSampler::new(dir.join("maps")).unwrap(),
            dir.join("mmaps"),
        )
        .unwrap();
        let mut player = WorldPosition {
            map: 0,
            point: Vec3::new(1900.2659, 1687.8843, 87.95065),
            orientation: 0.9598704,
        };
        let destination = WorldPosition {
            point: Vec3::new(2045.1, 1831.24, 107.879),
            ..player
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.position.player = Some(player);
        let (mut engine, _proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 380,
            objective: 1,
            destination,
        });
        engine.queue_world_movement(
            destination,
            QUEST_SEARCH_ARRIVAL_RANGE,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        engine.movement_controller = Some(ctrl.clone());
        ctrl.install_route(
            ctrl.plan_route_cancellable(player, destination.point, &|| false)
                .unwrap(),
            player.point,
        );
        assert!(engine.tick_movement().await);
        let m = engine.pending_movement.as_mut().unwrap();
        assert!(matches!(m.search_detour, SearchDetour::Requested));
        m.last_step = None;
        assert!(engine.tick_movement().await);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !engine.route_job.as_ref().unwrap().task.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(engine.tick_movement().await);
        let m = engine.pending_movement.as_ref().unwrap();
        assert_eq!(m.destination, destination);
        assert_eq!(m.route_failures, 1);
        let target = m.route_target();
        assert_ne!(target, destination.point);
        assert!(target.distance(destination.point) + DETOUR_RANGE <= QUEST_SEARCH_ARRIVAL_RANGE);
        for _ in 0..600 {
            if quest_search_arrived(player.point, destination.point) {
                return;
            }
            let step = ctrl
                .clone()
                .with_maximum_step(0.7)
                .next_step_with_3d_arrival(
                    player,
                    target,
                    DETOUR_RANGE,
                    LocomotionMode::Ground,
                    true,
                )
                .unwrap()
                .unwrap();
            assert!(step.next.distance(player.point) <= 0.701);
            player.point = step.next;
        }
        panic!("did not reach original quest search area");
    }

    #[tokio::test]
    async fn quest_search_does_not_arrive_under_or_over_the_destination() {
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.position.player = Some(WorldPosition::default());
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let destination = WorldPosition {
            point: Vec3::new(0.0, 0.0, 60.0),
            ..WorldPosition::default()
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 287,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            QUEST_SEARCH_ARRIVAL_RANGE,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_some());
        assert!(engine.quest_search_visited.is_empty());
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn unsupported_gather_does_not_disable_matching_authorized_grind() {
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        let origin = WorldPosition {
            map: 0,
            point: Vec3::default(),
            orientation: 0.0,
        };
        state.position.player = Some(origin);
        state.entities.0.insert(
            EntityId(21),
            wow_state::entities::EntityState {
                id: EntityId(21),
                kind: wow_state::entities::EntityKind::GameObject,
                name: Some("Copper Vein".into()),
                interactable: true,
                position: Some(WorldPosition {
                    point: Vec3::new(2.0, 0.0, 0.0),
                    ..origin
                }),
                ..Default::default()
            },
        );
        let (mut engine, mut rx) = test_engine(
            Mission::gather(MissionId(1), " copper vein "),
            state.clone(),
        );
        assert!(engine.tick_mission().await);
        assert!(rx.try_recv().is_err(), "generic gathering is not encoded");

        state.entities.0.insert(
            EntityId(22),
            wow_state::entities::EntityState {
                id: EntityId(22),
                kind: wow_state::entities::EntityKind::Unit,
                name: Some("Wolf".into()),
                position: Some(WorldPosition {
                    map: 0,
                    point: Vec3::new(2.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                hostile: true,
                health: Some((10, 10)),
                ..Default::default()
            },
        );
        state.session.character_guid = Some(1);
        state.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.entities.0.insert(
            EntityId(1),
            wow_state::entities::EntityState {
                id: EntityId(1),
                kind: wow_state::entities::EntityKind::Player,
                health: Some((100, 100)),
                level: Some(10),
                ..Default::default()
            },
        );
        let (mut engine, mut rx) = test_engine(Mission::grind(MissionId(2), "wolf"), state);
        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = rx.recv().await.unwrap() else {
            panic!("expected grind action")
        };
        assert_eq!(action.command(), &GameplayCommand::Attack(EntityId(22)));
    }

    #[tokio::test]
    async fn gather_mission_searches_trusted_local_spawns_until_a_live_node_appears() {
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let node = catalog
            .world()
            .gather_nodes
            .iter()
            .find(|node| node.entry_id == 1617 && !node.spawns.is_empty())
            .expect("embedded catalog contains gathering spawns");
        let spawn = &node.spawns[0];
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.position.player = Some(WorldPosition {
            map: spawn.map_id,
            point: Vec3::new(spawn.x + 20.0, spawn.y, spawn.z),
            orientation: 0.0,
        });
        authoritative.professions.known = true;
        let (mut engine, mut proxy) = test_engine(
            Mission::gather(MissionId(1), node.name.clone()),
            authoritative,
        );

        assert!(engine.tick_gather(&node.name).await);
        assert!(
            engine.pending_movement.is_none(),
            "zero skill does not authorize search even on a zero-threshold stock entry"
        );
        engine
            .state
            .authoritative
            .professions
            .skills
            .insert(182, (75, 75));
        assert!(engine.tick_gather(&node.name).await);
        assert!(
            engine.pending_movement.is_none(),
            "a skill alone does not replace the learned open-lock spell"
        );
        engine.state.authoritative.capabilities.spells.insert(2366);
        engine.state.authoritative.entities.0.insert(
            EntityId(99),
            wow_state::entities::EntityState {
                id: EntityId(99),
                entry: node.entry_id,
                name: Some(node.name.clone()),
                kind: wow_state::entities::EntityKind::GameObject,
                position: engine.state.authoritative.position.player,
                interactable: true,
                resource_node_ready: false,
                ..Default::default()
            },
        );
        assert!(engine.tick_gather(&node.name).await);

        assert!(
            proxy.try_recv().is_err(),
            "a static hint cannot authorize gathering"
        );
        let movement = engine
            .pending_movement
            .as_ref()
            .expect("a trusted spawn hint should create search movement");
        assert_eq!(movement.destination.map, spawn.map_id);
        assert_eq!(
            movement.destination.point,
            Vec3::new(spawn.x, spawn.y, spawn.z)
        );

        // With the same resource still enabled but no local spawn hint,
        // waiting must not fall back to a synthetic circular search.
        engine.pending_movement = None;
        engine
            .state
            .authoritative
            .position
            .player
            .as_mut()
            .unwrap()
            .point
            .z += 100_000.0;
        assert!(engine.tick_gather(&node.name).await);
        assert!(engine.pending_movement.is_none());
        assert!(
            engine
                .last_wait_reason
                .as_deref()
                .unwrap()
                .contains("waiting for an observed")
        );
    }

    #[tokio::test]
    async fn fishing_does_not_treat_generic_object_names_as_owned_ready_bobbers() {
        let (mut engine, mut proxy) = test_engine(
            Mission::gather(MissionId(1), "Fishing"),
            ready_fishing_state(),
        );
        assert!(engine.tick_fishing().await);
        let _ = proxy.try_recv().expect("starts fishing attempt");
        engine.state.authoritative.entities.0.insert(
            EntityId(3),
            wow_state::entities::EntityState {
                id: EntityId(3),
                kind: wow_state::entities::EntityKind::GameObject,
                name: Some("Fishing Bobber".into()),
                position: Some(WorldPosition::default()),
                target: Some(EntityId(1)),
                ..Default::default()
            },
        );
        assert!(engine.tick_fishing().await);
        assert!(
            proxy.try_recv().is_err(),
            "a name or old unit target is not stock object ownership/ready evidence"
        );
    }

    #[tokio::test]
    async fn gather_authority_and_fishing_capability_gates_prevent_actions() {
        let mut state = ready_fishing_state();
        state.capabilities.can_fish = false;
        let (mut engine, mut rx) = test_engine(Mission::gather(MissionId(1), "Fishing"), state);
        engine.state.mission.permissions = PermissionSet::MOVE;
        assert!(engine.tick_mission().await);
        assert!(rx.try_recv().is_err());
        engine.state.mission.permissions = PermissionSet::GATHER | PermissionSet::LOOT;
        assert!(engine.tick_mission().await);
        assert!(rx.try_recv().is_err(), "no profession capability");
        engine.state.authoritative.capabilities.can_fish = true;
        engine
            .state
            .authoritative
            .inventory
            .equipment_slots_authoritative = false;
        assert!(engine.tick_mission().await);
        assert!(rx.try_recv().is_err(), "unknown equipped pole");
        engine
            .state
            .authoritative
            .inventory
            .equipment_slots_authoritative = true;

        let bobber = |id, owner, ready| wow_state::entities::EntityState {
            id: EntityId(id),
            entry: wow_domain::fishing::BOBBER_ENTRY,
            kind: wow_state::entities::EntityKind::GameObject,
            summoned_by: Some(EntityId(owner)),
            position: Some(WorldPosition::default()),
            interactable: ready,
            ..Default::default()
        };
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(EntityId(30), bobber(30, 1, true));
        assert!(engine.tick_mission().await);
        assert!(
            matches!(rx.try_recv(), Ok(WorkerToProxy::Action(a)) if a.command() == &GameplayCommand::Fish)
        );

        engine
            .state
            .authoritative
            .entities
            .0
            .insert(EntityId(31), bobber(31, 99, true));
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(EntityId(32), bobber(32, 1, false));
        assert!(engine.tick_mission().await);
        assert!(
            rx.try_recv().is_err(),
            "reject prior, foreign, and unready bobbers"
        );

        engine
            .state
            .authoritative
            .entities
            .0
            .insert(EntityId(32), bobber(32, 1, true));
        assert!(engine.tick_mission().await);
        assert!(
            matches!(rx.try_recv(), Ok(WorkerToProxy::Action(a)) if a.command() == &GameplayCommand::UseFishingBobber(EntityId(32)))
        );
        assert!(engine.tick_mission().await);
        assert!(rx.try_recv().is_err(), "only use the new owned bobber once");
        assert!(engine.state.authoritative.inventory.current_loot.is_none());
        assert_eq!(
            engine.state.authoritative.inventory.bot_loot_generation, 0,
            "no catch is inferred from a send"
        );
    }

    #[tokio::test]
    async fn fishing_revalidates_current_observed_bobber_and_gather_permission_at_send() {
        let (mut engine, mut rx) = test_engine(
            Mission::gather(MissionId(1), "Fishing"),
            ready_fishing_state(),
        );
        let target = EntityId(31);
        engine.state.authoritative.entities.0.insert(
            target,
            wow_state::entities::EntityState {
                id: target,
                entry: wow_domain::fishing::BOBBER_ENTRY,
                kind: wow_state::entities::EntityKind::GameObject,
                summoned_by: Some(EntityId(99)),
                position: Some(WorldPosition::default()),
                interactable: true,
                ..Default::default()
            },
        );
        assert!(
            engine
                .propose_command(GameplayCommand::UseFishingBobber(target), false)
                .await
        );
        assert!(
            rx.try_recv().is_err(),
            "cannot use another character's ready bobber"
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .summoned_by = Some(EntityId(1));
        engine.state.mission.permissions = PermissionSet::QUEST;
        assert!(
            engine
                .propose_command(GameplayCommand::UseFishingBobber(target), false)
                .await
        );
        assert!(
            rx.try_recv().is_err(),
            "quest permission does not authorize fishing"
        );
        engine.state.mission.permissions = PermissionSet::GATHER;
        assert!(
            engine
                .propose_command(GameplayCommand::UseFishingBobber(target), false)
                .await
        );
        assert!(
            rx.try_recv().is_err(),
            "opening bot-serviced loot also requires LOOT permission"
        );
        engine.state.mission.permissions = PermissionSet::GATHER | PermissionSet::LOOT;
        assert!(
            engine
                .propose_command(GameplayCommand::UseGameObject(target), false)
                .await
        );
        assert!(
            rx.try_recv().is_err(),
            "generic game-object actions cannot bypass the bobber grant"
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .map = 2;
        assert!(
            engine
                .propose_command(GameplayCommand::UseFishingBobber(target), false)
                .await
        );
        assert!(
            rx.try_recv().is_err(),
            "a bobber on another map is not actionable"
        );
    }

    #[tokio::test]
    async fn named_battleground_waits_when_only_random_queueing_is_supported() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        let mission = Mission {
            id: MissionId(4),
            intent: MissionIntent::Battleground {
                battleground: Some("Warsong Gulch".into()),
            },
            permissions: PermissionSet::MOVE | PermissionSet::COMBAT,
        };
        let (mut engine, mut proxy) = test_engine(mission, authoritative);

        assert!(engine.tick_mission().await);
        assert!(
            engine
                .last_wait_reason
                .as_deref()
                .is_some_and(|reason| { reason.contains("is not supported by the queue command") })
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn random_battleground_checks_queue_status_before_joining() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        let mission = Mission {
            id: MissionId(4),
            intent: MissionIntent::Battleground { battleground: None },
            permissions: PermissionSet::GROUP,
        };
        let (mut engine, mut proxy) = test_engine(mission, authoritative);

        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy.recv().await.unwrap() else {
            panic!("expected battleground status query")
        };
        assert_eq!(action.command(), &GameplayCommand::BattlegroundStatus);

        engine.battleground_status_requested_at =
            Some(Instant::now() - BATTLEGROUND_QUEUE_START_DELAY);
        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy.recv().await.unwrap() else {
            panic!("expected random queue request")
        };
        assert_eq!(action.command(), &GameplayCommand::BattlegroundJoinRandom);
    }

    #[tokio::test]
    async fn active_battleground_mission_dispatches_only_to_observed_hostile_players() {
        use wow_state::{battleground::BattlegroundQueueStatus, entities::EntityKind};

        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.capabilities.class_id = Some(1);
        authoritative.capabilities.specialization_tree = Some(0);
        authoritative.position.player = Some(WorldPosition {
            map: 489,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        authoritative.entities.0.insert(
            EntityId(1),
            wow_state::entities::EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                health: Some((100, 100)),
                power_type: Some(1),
                power: Some((20, 100)),
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(
            EntityId(2),
            wow_state::entities::EntityState {
                id: EntityId(2),
                kind: EntityKind::Player,
                hostile: true,
                health: Some((100, 100)),
                position: Some(WorldPosition {
                    map: 489,
                    point: Vec3::new(4.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        authoritative.battleground.queues.insert(
            0,
            wow_state::battleground::BattlegroundQueueState {
                queue_slot: 0,
                battleground_type_id: Some(2),
                status: BattlegroundQueueStatus::InProgress,
                map_id: Some(489),
                invite_timeout_ms: None,
                elapsed_time_ms: Some(10_000),
                auto_leave_time_ms: None,
                team_alliance: Some(true),
            },
        );
        let mission = Mission {
            id: MissionId(4),
            intent: MissionIntent::Battleground { battleground: None },
            permissions: PermissionSet::GROUP | PermissionSet::COMBAT,
        };
        let (mut engine, mut proxy) = test_engine(mission, authoritative);
        engine.battleground_status_retry_after = Some(Instant::now() + Duration::from_secs(20));

        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().unwrap_or_else(|error| {
            panic!(
                "expected a combat action; reason={:?}, dispatch={:?}, error={error:?}",
                engine.last_wait_reason, engine.last_dispatch
            )
        }) else {
            panic!("expected battleground combat action")
        };
        assert!(matches!(
            action.command(),
            GameplayCommand::Attack(EntityId(2))
                | GameplayCommand::Cast {
                    target: Some(EntityId(2)),
                    ..
                }
        ));
    }

    #[tokio::test]
    async fn warsong_escort_requires_fresh_exact_carrier_and_never_repeats_the_same_approach() {
        use wow_state::{
            battleground::{BattlegroundQueueState, BattlegroundQueueStatus},
            entities::{EntityKind, EntityState},
        };

        let mut state = wow_state::AuthoritativeState::default();
        let own = EntityId(1);
        let carrier = EntityId(2);
        let from = WorldPosition {
            map: 489,
            point: Vec3::new(0., 0., 10.),
            orientation: 0.,
        };
        state.session.in_world = true;
        state.session.character_guid = Some(own.0);
        state.position.player = Some(from);
        state.entities.0.insert(
            own,
            EntityState {
                id: own,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            carrier,
            EntityState {
                id: carrier,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                position: Some(WorldPosition {
                    point: Vec3::new(22., 0., 10.),
                    ..from
                }),
                ..Default::default()
            },
        );
        state.battleground.queues.insert(
            0,
            BattlegroundQueueState {
                queue_slot: 0,
                battleground_type_id: Some(2),
                status: BattlegroundQueueStatus::InProgress,
                map_id: Some(489),
                invite_timeout_ms: None,
                elapsed_time_ms: Some(10_000),
                auto_leave_time_ms: Some(0),
                team_alliance: Some(true),
            },
        );
        state.battleground.map_id = Some(489);
        state.battleground.world_states.insert(4247, 1);
        let mut aura = wow_state::auras::AuraInstance {
            slot: 0,
            spell: 23335,
            positive: None,
            caster: None,
            max_duration_ms: None,
            remaining_ms: None,
            observed_at_ms: None,
        };
        state
            .auras
            .by_entity
            .entry(carrier)
            .or_default()
            .insert(0, aura.clone());
        let (engine, mut proxy) = test_engine(Mission::battleground(MissionId(5)), state);
        let directory = std::env::temp_dir();
        let terrain = wow_navigation::TerrainSampler::new(&directory).unwrap();
        let controller =
            wow_navigation::MovementController::new_with_mmaps(terrain, &directory).unwrap();
        let mut engine = engine.with_movement_controller(controller);
        assert!(engine.tick_battleground_combat().await);
        assert!(
            engine.pending_movement.is_none(),
            "own flag aura identifies an opponent, not a friendly carrier"
        );
        aura.spell = 23333;
        engine
            .state
            .authoritative
            .auras
            .by_entity
            .get_mut(&carrier)
            .unwrap()
            .insert(0, aura.clone());
        engine
            .state
            .authoritative
            .battleground
            .world_states
            .insert(4247, 0);
        assert!(engine.tick_battleground_combat().await);
        assert!(engine.pending_movement.is_none(), "expired active timer");
        engine
            .state
            .authoritative
            .battleground
            .world_states
            .insert(4247, 1);
        assert!(engine.tick_battleground_combat().await);
        assert!(
            engine.pending_movement.is_some(),
            "the live matching enemy flag aura should allow an escort approach"
        );
        assert!(
            proxy.try_recv().is_err(),
            "planning must not directly dispatch movement or an interaction"
        );
        engine.state.authoritative.auras.by_entity.clear();
        assert!(engine.tick_movement().await);
        assert!(
            engine.pending_movement.is_none(),
            "stale aura must cancel the route before moving"
        );
        while let Ok(message) = proxy.try_recv() {
            if let WorkerToProxy::Action(action) = message {
                assert_eq!(action.command(), &GameplayCommand::StopMovement);
            }
        }
        engine
            .state
            .authoritative
            .auras
            .by_entity
            .entry(carrier)
            .or_default()
            .insert(0, aura);
        assert!(engine.tick_battleground_combat().await);
        assert!(
            engine.pending_movement.is_none(),
            "the same position must not start repeated movement"
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&carrier)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 31.;
        assert!(engine.tick_battleground_combat().await);
        assert!(
            engine.pending_movement.is_some(),
            "a fresh displaced carrier can be approached"
        );
        engine.state.authoritative.entities.0.insert(
            EntityId(3),
            EntityState {
                id: EntityId(3),
                kind: EntityKind::Player,
                hostile: true,
                health: Some((100, 100)),
                position: Some(WorldPosition {
                    point: Vec3::new(3., 0., 10.),
                    ..from
                }),
                ..Default::default()
            },
        );
        assert!(engine.tick_movement().await);
        assert!(
            engine.pending_movement.is_none(),
            "combat preempts non-combat movement"
        );
    }

    #[tokio::test]
    async fn group_mission_passes_a_fresh_allowed_loot_roll_once() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.group.loot_method = Some(wow_state::group::GroupLootMethod::NeedBeforeGreed);
        let mission = Mission {
            id: MissionId(5),
            intent: MissionIntent::Party {
                role: wow_domain::GroupRole::Auto,
            },
            permissions: PermissionSet::GROUP | PermissionSet::COMBAT | PermissionSet::LOOT,
        };
        let (mut engine, mut proxy) = test_engine(mission, authoritative);
        let request = wow_state::group::GroupLootRollRequest {
            item: EntityId(700),
            map_id: 571,
            item_slot: 2,
            item_id: 1234,
            item_count: 1,
            countdown_ms: 30_000,
            vote_mask: 0b1001,
        };
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::GroupLootRollStarted(request.clone()),
            ))
            .await;

        let WorkerToProxy::Action(query) = proxy.try_recv().expect("expected item metadata query")
        else {
            panic!("expected a metadata query")
        };
        assert_eq!(query.command(), &GameplayCommand::QueryItem { item: 1234 });
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::ItemTemplate {
                    item: 1234,
                    metadata: wow_state::inventory::ItemTemplateMetadata {
                        quality: 2,
                        ..Default::default()
                    },
                },
            ))
            .await;

        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("expected pass vote") else {
            panic!("expected a loot roll vote")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::LootRollVote {
                item: EntityId(700),
                item_slot: 2,
                choice: LootRollChoice::Pass,
            }
        );
        let observed_at = engine.group_loot_roll_observed_at[&request.item];
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::GroupLootRollStarted(request.clone()),
            ))
            .await;
        assert_eq!(
            engine.group_loot_roll_observed_at[&request.item],
            observed_at
        );
        assert!(engine.tick_mission().await);
        assert!(
            proxy.try_recv().is_err(),
            "the same live roll is voted once"
        );
    }

    #[tokio::test]
    async fn group_loot_roll_tracking_preserves_live_rolls_and_clears_retired_rolls() {
        let position = WorldPosition {
            map: 571,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let request = wow_state::group::GroupLootRollRequest {
            item: EntityId(702),
            map_id: 571,
            item_slot: 2,
            item_id: 1236,
            item_count: 1,
            countdown_ms: 30_000,
            vote_mask: 0b1001,
        };
        for reset in [
            ProtocolObservation::GroupLootMethod(None),
            ProtocolObservation::ObservedGroupRoster(None),
            ProtocolObservation::WorldChanged {
                character_guid: 1,
                position,
            },
            ProtocolObservation::LeftWorld,
        ] {
            let mut authoritative = wow_state::AuthoritativeState::default();
            authoritative.session.in_world = true;
            authoritative.session.character_guid = Some(1);
            let mission = Mission {
                id: MissionId(5),
                intent: MissionIntent::Party {
                    role: wow_domain::GroupRole::Auto,
                },
                permissions: PermissionSet::GROUP | PermissionSet::LOOT,
            };
            let (mut engine, _proxy) = test_engine(mission, authoritative);
            let start = || ProtocolObservation::GroupLootRollStarted(request.clone());
            engine.handle(LaneMessage::Observation(start())).await;

            let prior = Instant::now() - Duration::from_secs(1);
            engine
                .group_loot_roll_observed_at
                .insert(request.item, prior);
            engine.group_loot_votes_sent.insert(request.item);
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::PlayerPosition {
                        position,
                        moving: false,
                        flags: 0,
                        client_time: 0,
                    },
                ))
                .await;
            engine.handle(LaneMessage::Observation(start())).await;
            assert_eq!(engine.group_loot_roll_observed_at[&request.item], prior);
            assert!(engine.group_loot_votes_sent.contains(&request.item));

            engine.handle(LaneMessage::Observation(reset)).await;
            assert!(
                !engine
                    .group_loot_roll_observed_at
                    .contains_key(&request.item)
            );
            assert!(!engine.group_loot_votes_sent.contains(&request.item));

            engine.handle(LaneMessage::Observation(start())).await;
            assert!(engine.group_loot_roll_observed_at[&request.item] > prior);
            assert!(!engine.group_loot_votes_sent.contains(&request.item));
        }
    }

    #[tokio::test]
    async fn group_mission_does_not_vote_after_the_observed_roll_expires() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.group.loot_method = Some(wow_state::group::GroupLootMethod::NeedBeforeGreed);
        authoritative
            .group
            .loot_rolls
            .push(wow_state::group::GroupLootRollRequest {
                item: EntityId(701),
                map_id: 571,
                item_slot: 2,
                item_id: 1235,
                item_count: 1,
                countdown_ms: 100,
                vote_mask: 0b1001,
            });
        let mission = Mission {
            id: MissionId(5),
            intent: MissionIntent::Party {
                role: wow_domain::GroupRole::Auto,
            },
            permissions: PermissionSet::GROUP | PermissionSet::COMBAT | PermissionSet::LOOT,
        };
        let (mut engine, mut proxy) = test_engine(mission, authoritative);
        engine
            .group_loot_roll_observed_at
            .insert(EntityId(701), Instant::now() - Duration::from_millis(101));

        assert!(engine.tick_mission().await);
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn configured_group_loot_needs_only_a_proven_usable_upgrade() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.capabilities.class_id = Some(1);
        authoritative.capabilities.specialization_tree = Some(0);
        authoritative.group.loot_method = Some(wow_state::group::GroupLootMethod::NeedBeforeGreed);
        authoritative.inventory.equipment_authoritative = true;
        authoritative.inventory.equipment_slots_authoritative = true;
        authoritative.inventory.equipped_items.insert(0, 100);
        authoritative.inventory.item_metadata.insert(
            100,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 4,
                subclass: 2,
                inventory_type: 1,
                allowable_class: u32::MAX,
                item_level: 1,
                required_level: 1,
                ..Default::default()
            },
        );
        authoritative.inventory.item_metadata.insert(
            1234,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 4,
                subclass: 2,
                quality: 2,
                inventory_type: 1,
                allowable_class: u32::MAX,
                item_level: 80,
                required_level: 1,
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(
            EntityId(1),
            wow_state::entities::EntityState {
                id: EntityId(1),
                kind: wow_state::entities::EntityKind::Player,
                level: Some(60),
                ..Default::default()
            },
        );
        let mission = Mission {
            id: MissionId(5),
            intent: MissionIntent::Party {
                role: wow_domain::GroupRole::Auto,
            },
            permissions: PermissionSet::GROUP | PermissionSet::COMBAT | PermissionSet::LOOT,
        };
        let (mut engine, mut proxy) = test_engine(mission, authoritative);
        engine.runtime_tuning.group.loot.need_usable_upgrades = true;
        engine
            .handle(LaneMessage::Observation(
                ProtocolObservation::GroupLootRollStarted(wow_state::group::GroupLootRollRequest {
                    item: EntityId(702),
                    map_id: 571,
                    item_slot: 2,
                    item_id: 1234,
                    item_count: 1,
                    countdown_ms: 30_000,
                    vote_mask: 0b0011,
                }),
            ))
            .await;

        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("expected need vote") else {
            panic!("expected a loot roll vote")
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::LootRollVote {
                item: EntityId(702),
                item_slot: 2,
                choice: LootRollChoice::Need,
            }
        );
    }

    #[tokio::test]
    async fn recovery_operates_without_diagnostics_and_never_credits_unconfirmed_loot() {
        let (mut engine, _) = test_engine(Mission::idle(), Default::default());
        assert!(engine.diagnostics.is_none());
        let npc = EntityId(924);
        let corpse = EntityId(925);
        for _ in 0..3 {
            engine.defer_unconfirmed_quest_giver(npc);
            engine.pending_quest_action = Some(PendingQuestAction::Loot {
                target: corpse,
                item: 100,
                baseline_count: 0,
                baseline_generation: 0,
                started: Instant::now() - Duration::from_secs(7),
            });
            engine
                .state
                .authoritative
                .entities
                .0
                .entry(corpse)
                .or_default();
            assert!(!engine.pending_quest_action_blocks());
        }
        let (attempts, deadline) = engine.giver_retry_after[&npc];
        assert_eq!(attempts, 3);
        assert!(deadline > Instant::now() + giver_retry_delay(3));
        assert_eq!(engine.loot_retry_after[&corpse], (3, None));
        assert!(!engine.looted_corpses.contains(&corpse));
        assert_eq!(engine.quest_item_count(100), 0);
    }

    #[tokio::test]
    async fn missing_definition_yields_to_other_quests_and_evidence_releases_wait() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        for quest in [42, 43] {
            authoritative.quests.active.insert(
                quest,
                wow_state::quests::QuestProgress {
                    complete: false,
                    objectives: vec![0],
                },
            );
        }
        let (mut engine, mut proxy) = test_engine(
            Mission::goal(MissionId(5), "complete my active objective"),
            authoritative,
        );
        assert!(engine.tick_selected_quest(42, None).await);
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::QueryQuest { quest: 42 })));
        assert_eq!(
            engine.select_incomplete_quest().map(|(quest, _)| quest),
            Some(43)
        );
        for _ in 1..QUEST_DEFINITION_ATTEMPTS {
            engine.quest_definition_retry.get_mut(&42).unwrap().1 =
                Instant::now() - Duration::from_secs(1);
            assert!(engine.tick_selected_quest(42, None).await);
            assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                if action.command() == &(GameplayCommand::QueryQuest { quest: 42 })));
        }
        engine.quest_definition_retry.get_mut(&42).unwrap().1 =
            Instant::now() - Duration::from_secs(1);
        assert!(engine.tick_selected_quest(42, None).await);
        assert!(
            proxy.try_recv().is_err(),
            "definition retries have a hard cap"
        );
        engine.state.authoritative.quests.definitions.insert(
            42,
            wow_state::quests::QuestDefinition {
                quest: 42,
                title: String::new(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: Vec::new(),
                items: Vec::new(),
            },
        );
        assert_eq!(
            engine.select_incomplete_quest().map(|(quest, _)| quest),
            Some(42)
        );
    }

    #[tokio::test]
    async fn goal_mission_dispatches_grounded_active_quest_work_through_shared_validator() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.quests.active.insert(
            42,
            wow_state::quests::QuestProgress {
                complete: false,
                objectives: vec![0],
            },
        );
        let mission = Mission::goal(MissionId(5), "complete my active objective");
        let (mut engine, mut proxy) = test_engine(mission, authoritative);

        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy.recv().await.unwrap() else {
            panic!("expected shared quest action")
        };
        assert_eq!(action.command(), &GameplayCommand::QueryQuest { quest: 42 });
        assert_eq!(action.origin(), PlanOrigin::SystemPolicy);
    }

    #[tokio::test]
    async fn hunter_taming_uses_only_the_observed_rod_and_waits_for_authoritative_completion() {
        use wow_state::{
            inventory::{InventoryItemInstance, ItemTemplateMetadata},
            quests::{
                QuestDefinition, QuestItemObjective, QuestProgress, QuestTurnInDialog,
                QuestTurnInStage,
            },
        };
        for (quest, item, spell, creature) in [
            (6064, 15911, 19674, 1126),
            (6084, 15913, 19687, 1201),
            (6085, 15908, 19548, 1196),
        ] {
            let mut state = wow_state::AuthoritativeState::default();
            let player = EntityId(1);
            let rod = EntityId(90);
            let victim = EntityId(93);
            let position = WorldPosition {
                map: 0,
                point: Vec3::new(0., 0., 0.),
                orientation: 0.,
            };
            state.session.in_world = true;
            state.session.character_guid = Some(player.0);
            state.position.player = Some(position);
            state.capabilities.class_id = Some(3);
            state.pet.control_known = true;
            state.quests.active.insert(
                quest,
                QuestProgress {
                    complete: false,
                    objectives: vec![],
                },
            );
            state.quests.definitions.insert(
                quest,
                QuestDefinition {
                    quest,
                    title: "Taming the Beast".into(),
                    poi_map: None,
                    poi_x: None,
                    poi_y: None,
                    targets: vec![],
                    items: vec![QuestItemObjective { item, required: 1 }],
                },
            );
            state.quests.turn_in.insert(
                quest,
                QuestTurnInDialog {
                    giver: EntityId(500),
                    stage: QuestTurnInStage::OfferReward {
                        reward_items: vec![],
                    },
                },
            );
            state.inventory.instances_authoritative = true;
            state.inventory.instances.insert(
                rod,
                InventoryItemInstance {
                    item,
                    guid: rod,
                    backpack_slot: 23,
                    count: 1,
                },
            );
            state.inventory.item_metadata.insert(
                item,
                ItemTemplateMetadata {
                    use_spell_id: spell + 1,
                    ..Default::default()
                },
            );
            state.entities.0.insert(
                player,
                wow_state::entities::EntityState {
                    id: player,
                    kind: wow_state::entities::EntityKind::Player,
                    position: Some(position),
                    health: Some((100, 100)),
                    unit_flags: Some(0),
                    mount_display_id: Some(0),
                    ..Default::default()
                },
            );
            state.entities.0.insert(
                victim,
                wow_state::entities::EntityState {
                    id: victim,
                    kind: wow_state::entities::EntityKind::Unit,
                    entry: creature,
                    position: Some(WorldPosition {
                        point: Vec3::new(4., 0., 0.),
                        ..position
                    }),
                    health: Some((100, 100)),
                    ..Default::default()
                },
            );
            let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(93)), state);
            assert!(engine.tick_incomplete_quest(quest).await);
            assert!(
                proxy.try_recv().is_err(),
                "unexpected template must never cast"
            );
            engine
                .state
                .authoritative
                .inventory
                .item_metadata
                .get_mut(&item)
                .unwrap()
                .use_spell_id = spell;
            engine.state.authoritative.capabilities.class_id = Some(1);
            assert!(engine.tick_incomplete_quest(quest).await);
            assert!(proxy.try_recv().is_err(), "non-hunter cannot tame");
            engine.state.authoritative.capabilities.class_id = Some(3);
            engine.state.authoritative.pet.guid = Some(EntityId(89));
            assert!(engine.tick_incomplete_quest(quest).await);
            assert!(proxy.try_recv().is_err(), "must not replace a live pet");
            engine.state.authoritative.pet.guid = None;
            engine
                .state
                .authoritative
                .entities
                .0
                .get_mut(&victim)
                .unwrap()
                .position
                .as_mut()
                .unwrap()
                .map = 1;
            assert!(engine.tick_incomplete_quest(quest).await);
            assert!(proxy.try_recv().is_err(), "does not reach across maps");
            engine
                .state
                .authoritative
                .entities
                .0
                .get_mut(&victim)
                .unwrap()
                .position
                .as_mut()
                .unwrap()
                .map = 0;
            assert!(engine.tick_incomplete_quest(quest).await);
            let Ok(WorkerToProxy::Action(action)) = proxy.try_recv() else {
                panic!(
                    "exact observed hunter, rod and living local target should allow the shared item-use action"
                );
            };
            assert_eq!(
                action.command(),
                &GameplayCommand::UseItemInstance {
                    item,
                    item_guid: rod,
                    backpack_slot: 23,
                    spell,
                    target: Some(victim),
                    cast_count: 0,
                }
            );
            assert!(!engine.state.authoritative.quests.active[&quest].complete);
            assert!(
                engine.state.authoritative.quests.active[&quest]
                    .objectives
                    .is_empty()
            );
            assert_eq!(engine.ready_quest_turn_in(), None);
            assert!(engine.tick_incomplete_quest(quest).await);
            assert!(
                proxy.try_recv().is_err(),
                "unchanged evidence must not repeat a taming cast"
            );
            assert!(
                engine
                    .handle(LaneMessage::Observation(
                        ProtocolObservation::QuestProgress {
                            quest,
                            complete: true,
                            objectives: vec![],
                        }
                    ))
                    .await
            );
            assert_eq!(engine.ready_quest_turn_in(), Some(quest));
        }
    }

    #[tokio::test]
    async fn inoculation_waits_for_item_spell_metadata_before_shared_targeted_use() {
        use wow_state::{
            inventory::{InventoryItemInstance, ItemTemplateMetadata},
            quests::{
                QuestDefinition, QuestItemObjective, QuestProgress, QuestTargetKind,
                QuestTargetObjective,
            },
        };

        let position = WorldPosition {
            map: 530,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.position.player = Some(position);
        authoritative.quests.active.insert(
            9303,
            QuestProgress {
                complete: false,
                objectives: vec![0],
            },
        );
        authoritative.quests.definitions.insert(
            9303,
            QuestDefinition {
                quest: 9303,
                title: "Inoculation".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 16534,
                    required: 6,
                    item_drop: 0,
                    text: "Nestlewood Owlkin inoculated".into(),
                }],
                items: vec![QuestItemObjective {
                    item: 22962,
                    required: 1,
                }],
            },
        );
        authoritative.inventory.instances_authoritative = true;
        authoritative.inventory.instances.insert(
            EntityId(92),
            InventoryItemInstance {
                item: 22962,
                guid: EntityId(92),
                backpack_slot: 23,
                count: 1,
            },
        );
        authoritative.entities.0.insert(
            EntityId(93),
            wow_state::entities::EntityState {
                id: EntityId(93),
                entry: 16518,
                kind: wow_state::entities::EntityKind::Unit,
                position: Some(WorldPosition {
                    point: Vec3::new(4.0, 0.0, 0.0),
                    ..position
                }),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(93)), authoritative);

        assert!(engine.tick_incomplete_quest(9303).await);
        let WorkerToProxy::Action(query) = proxy.recv().await.unwrap() else {
            panic!("missing item metadata must request the item template")
        };
        assert_eq!(query.command(), &GameplayCommand::QueryItem { item: 22962 });

        engine.state.authoritative.inventory.item_metadata.insert(
            22962,
            ItemTemplateMetadata {
                use_spell_id: 29529,
                ..Default::default()
            },
        );
        assert!(engine.tick_incomplete_quest(9303).await);
        assert!(proxy.try_recv().is_err());
        assert!(
            engine
                .last_wait_reason
                .as_deref()
                .is_some_and(|reason| { reason.contains("does not match grounded quest spell") })
        );

        engine
            .state
            .authoritative
            .inventory
            .item_metadata
            .get_mut(&22962)
            .unwrap()
            .use_spell_id = 29528;
        assert!(engine.tick_incomplete_quest(9303).await);
        let WorkerToProxy::Action(use_item) = proxy.recv().await.unwrap() else {
            panic!("matching authoritative template should allow shared item use")
        };
        assert_eq!(
            use_item.command(),
            &GameplayCommand::UseItemInstance {
                item: 22962,
                item_guid: EntityId(92),
                backpack_slot: 23,
                spell: 29528,
                target: Some(EntityId(93)),
                cast_count: 1,
            }
        );
        assert!(matches!(
            engine.pending_quest_action,
            Some(PendingQuestAction::QuestCredit {
                quest: 9303,
                objective: 0,
                target: EntityId(93),
                ..
            })
        ));
    }

    #[tokio::test]
    async fn goal_mission_does_not_treat_free_form_text_as_action_authority() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        let (mut engine, mut proxy) = test_engine(
            Mission::goal(MissionId(6), "attack a nearby stranger"),
            authoritative,
        );

        assert!(engine.tick_mission().await);
        assert!(
            engine
                .last_wait_reason
                .as_deref()
                .is_some_and(|reason| { reason.contains("waiting for grounded supported work") })
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn goal_quest_work_remains_blocked_when_mission_lacks_quest_permission() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.quests.active.insert(
            42,
            wow_state::quests::QuestProgress {
                complete: false,
                objectives: vec![0],
            },
        );
        let mission = Mission {
            id: MissionId(7),
            intent: MissionIntent::Goal {
                text: "complete my active objective".into(),
            },
            permissions: PermissionSet::MOVE,
        };
        let (mut engine, mut proxy) = test_engine(mission, authoritative);

        assert!(engine.tick_mission().await);
        assert_eq!(engine.last_dispatch, DispatchOutcome::Rejected);
        assert!(proxy.try_recv().is_err());
    }

    #[test]
    fn corpse_route_defers_when_the_corpse_map_does_not_match() {
        let corpse = WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let mut entities = BTreeMap::new();
        entities.insert(
            EntityId(2),
            wow_state::entities::EntityState {
                id: EntityId(2),
                hostile: true,
                position: Some(WorldPosition { map: 2, ..corpse }),
                ..Default::default()
            },
        );
        let ghost = WorldPosition { map: 2, ..corpse };
        assert!(!corpse_route_map_matches(ghost, corpse));
        assert!(corpse_reclaim_is_safe(&entities, EntityId(1), corpse));
    }

    #[test]
    fn corpse_reclaim_waits_for_nearby_living_hostile_risk_to_clear() {
        let corpse = WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let mut entities = BTreeMap::new();
        entities.insert(
            EntityId(2),
            wow_state::entities::EntityState {
                id: EntityId(2),
                hostile: true,
                position: Some(WorldPosition {
                    point: Vec3::new(10.0, 0.0, 0.0),
                    ..corpse
                }),
                ..Default::default()
            },
        );
        assert!(!corpse_reclaim_is_safe(&entities, EntityId(1), corpse));
        entities.get_mut(&EntityId(2)).unwrap().mark_dead();
        assert!(corpse_reclaim_is_safe(&entities, EntityId(1), corpse));
    }

    fn death_risk_fixture() -> (LaneEngine, mpsc::Receiver<WorkerToProxy>, WorldPosition) {
        use wow_state::entities::{EntityKind, EntityState};

        let position = WorldPosition {
            map: 1,
            ..Default::default()
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(position);
        for (id, kind, target, entry) in [
            (EntityId(1), EntityKind::Player, None, 0),
            (EntityId(2), EntityKind::Unit, Some(EntityId(1)), 587),
        ] {
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    entry,
                    kind,
                    target,
                    position: Some(position),
                    health: Some((10, 10)),
                    ..Default::default()
                },
            );
        }
        let (mut engine, proxy) = test_engine(Mission::quest(MissionId(1)), state);
        engine.last_logged_player_life_status = Some(PlayerLifeStatus::Alive);
        (engine, proxy, position)
    }

    #[tokio::test]
    async fn death_risk_reclaim_does_not_leak_to_remote_spawns_of_the_same_entry() {
        let (mut engine, _proxy, death) = death_risk_fixture();
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        engine.tick_safety(&snapshot).await;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .mark_dead();
        engine.tick_mission().await;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(2))
            .unwrap()
            .target = None;

        assert!(!engine.safe_reclaim_position(EntityId(1), death, death));
        for nearby in [
            WorldPosition {
                point: Vec3::new(100.0, 0.0, 0.0),
                ..death
            },
            WorldPosition {
                point: Vec3::new(0.0, 0.0, 25.0),
                ..death
            },
            WorldPosition { map: 2, ..death },
        ] {
            engine
                .state
                .authoritative
                .entities
                .0
                .get_mut(&EntityId(2))
                .unwrap()
                .position = Some(nearby);
            assert!(engine.safe_reclaim_position(EntityId(1), nearby, nearby));
        }
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(2))
            .unwrap()
            .position = Some(death);
        engine.reset_session_work();
        assert!(!engine.safe_reclaim_position(EntityId(1), death, death));
    }

    #[tokio::test]
    async fn death_risk_survives_same_character_reconnect_but_not_forget_or_character_change() {
        let (mut engine, mut proxy, death) = death_risk_fixture();
        let mut enemy = engine.state.authoritative.entities.0[&EntityId(2)].clone();
        engine.safety.record_death(&engine.state.authoritative);
        enemy.target = None;
        let prior = engine.state.stamp();
        let active_risk_count = |engine: &LaneEngine| {
            engine
                .safety
                .reconnect_death_risk_count(&engine.state.authoritative, Instant::now())
        };
        assert_eq!(active_risk_count(&engine), 1);

        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::LeftWorld))
                .await
        );
        assert!(!engine.state.authoritative.session.in_world);
        assert!(engine.state.authoritative.entities.0.is_empty());
        assert_ne!(prior.state, engine.state.stamp().state);
        assert_eq!(active_risk_count(&engine), 0);
        assert!(engine.safe_reclaim_position(EntityId(1), death, death));

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::EnteredWorld {
                        character_guid: 1,
                        position: Some(death),
                    }
                ))
                .await
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(enemy.id, enemy.clone());
        assert!(!engine.safe_reclaim_position(EntityId(1), death, death));
        assert_eq!(active_risk_count(&engine), 1);

        assert!(
            engine
                .handle(LaneMessage::ForgetReconnectMemory(RequestId(17)))
                .await
        );
        assert!(matches!(
            proxy.try_recv(),
            Ok(WorkerToProxy::ReconnectMemoryForgotten(RequestId(17)))
        ));
        assert_eq!(active_risk_count(&engine), 0);
        assert!(engine.safe_reclaim_position(EntityId(1), death, death));

        enemy.target = Some(EntityId(1));
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(enemy.id, enemy.clone());
        engine.safety.record_death(&engine.state.authoritative);
        enemy.target = None;
        for id in [9, 1] {
            assert!(
                engine
                    .handle(LaneMessage::Observation(
                        ProtocolObservation::EnteredWorld {
                            character_guid: id,
                            position: Some(death),
                        }
                    ))
                    .await
            );
            engine
                .state
                .authoritative
                .entities
                .0
                .insert(enemy.id, enemy.clone());
            assert!(engine.safe_reclaim_position(EntityId(id), death, death));
        }
    }

    #[tokio::test]
    async fn death_risk_reclaim_uses_current_direct_attacker_even_without_a_prior_assessment() {
        let (mut engine, _proxy, death) = death_risk_fixture();
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .mark_dead();
        engine.tick_mission().await;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(2))
            .unwrap()
            .target = None;
        assert!(!engine.safe_reclaim_position(EntityId(1), death, death));
    }

    #[tokio::test]
    async fn a_server_selected_self_resurrection_precedes_normal_release() {
        let (mut engine, mut proxy) = combat_engine();
        engine.state.authoritative.entities.0.remove(&EntityId(9));
        let player = engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap();
        player.health = Some((0, 100));
        player.self_resurrection_spell = Some(20707);
        assert!(engine.tick_mission().await);
        let WorkerToProxy::Action(action) = proxy
            .try_recv()
            .expect("known safe recovery must take a step")
        else {
            panic!("expected a validated recovery action");
        };
        assert_eq!(
            action.command(),
            &GameplayCommand::SelfResurrect {
                player: EntityId(1),
                observed_spell: 20707
            }
        );
        engine.last_recovery_action = None;
        assert!(engine.tick_death_recovery().await);
        assert!(
            proxy.try_recv().is_err(),
            "wait for authoritative recovery without repeats"
        );
        engine
            .safety
            .note_self_resurrection(Instant::now() - Duration::from_secs(4));
        engine.last_recovery_action = None;
        assert!(engine.tick_death_recovery().await);
        let WorkerToProxy::Action(action) = proxy
            .try_recv()
            .expect("expired attempt falls back to normal release")
        else {
            panic!("expected a validated release action");
        };
        assert_eq!(action.command(), &GameplayCommand::ReleaseSpirit);
    }

    #[test]
    fn corpse_reclaim_attempts_are_bounded_and_reset_on_resurrection() {
        let (mut engine, _) = test_engine(
            Mission::quest(MissionId(1)),
            wow_state::AuthoritativeState::default(),
        );
        engine.corpse_reclaim_attempts = MAX_CORPSE_RECLAIM_ATTEMPTS;
        assert!(!corpse_reclaim_attempt_allowed(
            engine.corpse_reclaim_attempts
        ));
        engine.corpse_reclaim_attempts -= 1;
        assert!(corpse_reclaim_attempt_allowed(
            engine.corpse_reclaim_attempts
        ));
        engine.corpse_reclaim_attempts = 0; // The live-player tick clears this counter.
        assert_eq!(engine.corpse_reclaim_attempts, 0);
    }

    #[test]
    fn observed_resurrection_is_not_treated_as_dead() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.character_guid = Some(1);
        authoritative.entities.0.insert(
            EntityId(1),
            wow_state::entities::EntityState {
                id: EntityId(1),
                health: Some((1, 100)),
                ..Default::default()
            },
        );
        let (engine, _) = test_engine(Mission::quest(MissionId(1)), authoritative);
        assert!(!engine.player_is_dead());
    }

    #[tokio::test]
    async fn death_recovery_stops_and_clears_active_quest_movement() {
        let player = EntityId(1);
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        authoritative.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                id: player,
                health: Some((0, 100)),
                ..Default::default()
            },
        );
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), authoritative);
        engine.queue_movement(
            Vec3::new(20.0, 0.0, 0.0),
            1.0,
            None,
            PlanOrigin::SystemPolicy,
            QuestWorkRuntime {
                id: QuestWorkId(7),
                key: QuestWorkKey::AcquireQuest { quest: None },
            },
            MovementPurpose::SearchArea,
        );

        assert!(engine.tick_mission().await);

        assert!(engine.pending_movement.is_none());
        assert!(engine.current_work.is_none());
        let WorkerToProxy::Action(action) = proxy.try_recv().expect("stop movement action") else {
            panic!("expected a stop movement action")
        };
        assert_eq!(action.command(), &GameplayCommand::StopMovement);
    }

    #[test]
    fn ghost_aura_triggers_death_recovery_without_zero_health() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.character_guid = Some(1);
        authoritative.entities.0.insert(
            EntityId(1),
            wow_state::entities::EntityState {
                id: EntityId(1),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        authoritative
            .auras
            .by_entity
            .entry(EntityId(1))
            .or_default()
            .insert(
                0,
                wow_state::auras::AuraInstance {
                    slot: 0,
                    spell: wow_state::life::GHOST_AURA_SPELL_ID,
                    positive: Some(true),
                    caster: None,
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: None,
                },
            );

        let (engine, _) = test_engine(Mission::quest(MissionId(1)), authoritative);

        assert_eq!(engine.player_life_status(), PlayerLifeStatus::Ghost);
        assert!(engine.player_is_dead());
    }

    #[test]
    fn quest_tool_activation_waits_for_temporary_item_target() {
        let (mut engine, _proxy) = combat_engine();
        engine.state.authoritative.quests.active.insert(
            10584,
            wow_state::quests::QuestProgress {
                complete: false,
                objectives: vec![0, 0, 0, 0],
            },
        );
        engine.state.authoritative.quests.definitions.insert(
            10584,
            wow_state::quests::QuestDefinition {
                quest: 10584,
                title: "Picking Up Some Power Converters".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![wow_state::quests::QuestTargetObjective {
                    slot: 0,
                    kind: wow_state::quests::QuestTargetKind::Creature,
                    entry: 21731,
                    required: 5,
                    item_drop: 0,
                    text: "Electromentals collected".into(),
                }],
                items: vec![],
            },
        );
        engine.current_work = Some(QuestWorkRuntime {
            id: QuestWorkId(1),
            key: QuestWorkKey::InteractObjective {
                quest: 10584,
                objective: usize::MAX,
                target: EntityId(80),
            },
        });
        engine.pending_quest_action = Some(PendingQuestAction::ControlActivation {
            target: EntityId(80),
            started: Instant::now(),
        });

        assert!(engine.pending_quest_action_blocks());
        assert!(engine.pending_quest_action.is_some());

        engine.state.authoritative.entities.0.insert(
            EntityId(81),
            wow_state::entities::EntityState {
                id: EntityId(81),
                entry: 21729,
                kind: wow_state::entities::EntityKind::Unit,
                position: Some(wow_domain::WorldPosition {
                    map: 0,
                    point: Vec3::new(3.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                health: Some((100, 100)),
                ..Default::default()
            },
        );

        assert!(!engine.pending_quest_action_blocks());
        assert!(engine.pending_quest_action.is_none());
    }

    #[tokio::test]
    async fn llm_proposal_uses_the_shared_action_validator() {
        let (mut engine, mut proxy) = combat_engine();
        let action = ProposedAction {
            id: ActionId(41),
            task: TaskId(42),
            origin: PlanOrigin::Llm,
            stamp: engine.state.stamp(),
            command: GameplayCommand::Attack(EntityId(9)),
        };

        assert!(engine.handle(LaneMessage::Propose(action)).await);
        let WorkerToProxy::Action(validated) = proxy.recv().await.unwrap() else {
            panic!("expected validated LLM proposal")
        };
        assert_eq!(validated.command(), &GameplayCommand::Attack(EntityId(9)));
        assert_eq!(validated.origin(), PlanOrigin::Llm);
    }

    #[tokio::test]
    async fn death_discards_quest_attempts_but_preserves_authoritative_progress() {
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(WorldPosition {
            map: 1,
            ..Default::default()
        });
        state.entities.0.insert(
            EntityId(1),
            wow_state::entities::EntityState {
                id: EntityId(1),
                health: Some((0, 100)),
                ..Default::default()
            },
        );
        state.quests.active.insert(
            380,
            wow_state::quests::QuestProgress {
                objectives: vec![8, 2],
                complete: false,
            },
        );
        let (mut engine, mut out) = test_engine(Mission::quest(MissionId(9)), state);
        let now = Instant::now();
        let giver = EntityId(7);
        engine.pending_quest_action = Some(PendingQuestAction::CorpseLoot {
            target: EntityId(4),
            baseline_generation: 0,
            started: now,
        });
        engine.post_combat_loot = Some((EntityId(4), now, None));
        engine.pending_accept = Some((3901, giver, now));
        engine.pending_giver_interaction = Some((giver, now));
        let hub = WorldPosition {
            map: 1,
            point: Vec3::new(100., 0., 0.),
            ..Default::default()
        };
        engine.finish_empty_quest_hub(hub);
        let cooldown_started = engine.last_empty_quest_hub_end.unwrap();
        engine.empty_quest_hub_goal = Some(WorldPosition {
            point: Vec3::new(200., 0., 0.),
            ..hub
        });
        engine.empty_quest_hub_pull_until = Some(cooldown_started + Duration::from_secs(2));

        assert!(engine.tick_mission().await);
        assert!(engine.pending_quest_action.is_none() && engine.post_combat_loot.is_none());
        assert!(engine.pending_accept.is_none() && engine.pending_giver_interaction.is_none());
        assert!(engine.empty_quest_hub_goal.is_none());
        assert!(engine.empty_quest_hub_pull_until.is_none());
        assert!(engine.empty_quest_hub_was_checked(hub.map, hub.point));
        assert_eq!(engine.last_empty_quest_hub_end, Some(cooldown_started));
        assert_eq!(engine.state.mission.id, MissionId(9));
        assert_eq!(
            engine.state.authoritative.quests.active[&380].objectives,
            [8, 2]
        );
        assert!(matches!(out.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::ReleaseSpirit));
    }

    #[tokio::test]
    async fn world_exit_discards_pending_work_and_keeps_mission() {
        let mission = Mission::quest(MissionId(9));
        let (mut engine, _proxy_rx) = test_engine(mission, Default::default());
        let destination = Vec3::new(10.0, 0.0, 0.0);
        let work = QuestWorkRuntime {
            id: QuestWorkId(1),
            key: QuestWorkKey::TravelToObjective {
                quest: 42,
                objective: 0,
                destination: WorldPosition {
                    map: 0,
                    point: destination,
                    orientation: 0.0,
                },
            },
        };
        engine.current_work = Some(work.clone());
        engine.queue_movement(
            destination,
            4.0,
            Some(GameplayCommand::Interact(EntityId(8))),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::ApproachGroundedTarget,
        );
        engine.pending_quest_action = Some(PendingQuestAction::Interact {
            target: EntityId(8),
            started: Instant::now(),
        });
        engine.pending_accept = Some((42, EntityId(8), Instant::now()));
        engine.credited_quest_targets.insert((42, 0, EntityId(8)));
        engine.los_blocked.insert(EntityId(8));
        assert_eq!(
            engine.defer_quest_interaction(42, EntityId(8)),
            (1, Duration::from_secs(5))
        );

        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::LeftWorld))
                .await
        );
        assert!(engine.pending_movement.is_none());
        assert!(engine.pending_quest_action.is_none());
        assert!(engine.pending_accept.is_none());
        assert_eq!(
            engine.defer_quest_interaction(42, EntityId(8)),
            (2, Duration::from_secs(10))
        );
        assert!(engine.current_work.is_none());
        assert!(engine.credited_quest_targets.is_empty());
        assert!(engine.los_blocked.is_empty());
        assert!(matches!(engine.state.mission.intent, MissionIntent::Quest));

        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::EnteredWorld {
                        character_guid: 7,
                        position: None
                    }
                ))
                .await
        );
        assert!(engine.pending_movement.is_none());
        assert!(engine.current_work.is_none());
    }

    #[tokio::test]
    async fn observed_fall_holds_owned_arrival_until_a_newer_landing_position() {
        let position = WorldPosition {
            map: 1,
            point: Vec3::new(3., 4., 20.),
            orientation: 0.,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.position.player = Some(position);
        state.position.client_time = 39;
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 1,
            objective: 0,
            destination: position,
        });
        engine.queue_world_movement(
            position,
            3.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );

        let packet = |flags, client_time| {
            LaneMessage::Observation(ProtocolObservation::PlayerPosition {
                position,
                moving: false,
                flags,
                client_time,
            })
        };
        assert!(engine.handle(packet(0x1000, 41)).await);
        assert!(engine.tick_movement().await);
        assert!(
            engine.pending_movement.is_some(),
            "an airborne pose is not a grounded arrival"
        );
        assert!(
            proxy.try_recv().is_err(),
            "holding must not transmit a ground movement or arrival"
        );

        assert!(engine.handle(packet(0, 40)).await);
        assert!(engine.tick_movement().await);
        assert!(
            engine.pending_movement.is_some(),
            "stale landing evidence cannot resume movement"
        );
        assert!(proxy.try_recv().is_err());

        assert!(engine.handle(packet(0, 42)).await);
        assert!(engine.tick_movement().await);
        assert!(
            engine.pending_movement.is_none(),
            "a newer pose can resume the still-owned move"
        );
    }

    #[tokio::test]
    async fn ground_hold_expires_without_sending_an_airborne_stop() {
        let position = WorldPosition {
            map: 1,
            ..Default::default()
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.position.player = Some(position);
        state.position.flags = 0x2000;
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 1,
            objective: 0,
            destination: position,
        });
        engine.queue_world_movement(
            position,
            3.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        assert!(engine.tick_movement().await);
        let work = engine
            .pending_movement
            .as_mut()
            .expect("a fresh hold preserves bounded work");
        work.operation_budget = Duration::ZERO;
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn attached_same_map_passenger_without_a_validated_exit_does_not_walk() {
        let pos = WorldPosition {
            map: 1,
            point: Vec3::new(0., 0., 10.),
            orientation: 0.,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.position.player = Some(pos);
        state.transport = wow_state::transport::TransportState {
            attached: Some(true),
            transport: Some(EntityId(7)),
            relative_position: Some(Vec3::default()),
            relative_orientation: Some(0.),
            ..Default::default()
        };
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let destination = WorldPosition {
            point: Vec3::new(4., 0., 25.),
            ..pos
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 1,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            1.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        assert!(engine.tick_movement().await);
        assert!(
            engine.pending_movement.is_none(),
            "missing authored exit must not enter the ground path"
        );
        assert!(
            proxy.try_recv().is_err(),
            "do not issue movement or stop an attached passenger"
        );
    }

    #[test]
    fn turn_in_search_continues_past_the_old_eighteen_yard_envelope() {
        let destination = Vec3::new(0.0, 0.0, 20.0);
        assert!(!turn_in_search_arrived(
            Vec3::new(17.8, 0.0, 0.0),
            destination
        ));
        assert!(!turn_in_search_arrived(
            Vec3::new(4.9, 0.0, 0.0),
            destination
        ));
        assert!(turn_in_search_arrived(
            Vec3::new(2.0, 0.0, 17.0),
            destination
        ));
    }

    #[test]
    fn unreachable_turn_in_hint_stays_blocked_until_player_moves_or_changes_map() {
        let (mut engine, _proxy_rx) = test_engine(Mission::quest(MissionId(9)), Default::default());
        let failed_area = WorldPosition {
            map: 0,
            point: Vec3::new(-5732.0, -367.0, 366.0),
            orientation: 0.0,
        };
        engine.record_turn_in_search_failure(5541, failed_area);

        assert!(engine.turn_in_search_hint_blocked(5541, failed_area));
        assert!(engine.turn_in_search_failures.contains_key(&5541));

        let moved = WorldPosition {
            point: Vec3::new(-5670.0, -367.0, 366.0),
            ..failed_area
        };
        assert!(!engine.turn_in_search_hint_blocked(5541, moved));
        assert!(!engine.turn_in_search_failures.contains_key(&5541));

        engine.record_turn_in_search_failure(5541, failed_area);
        let other_map = WorldPosition {
            map: 1,
            ..failed_area
        };
        assert!(!engine.turn_in_search_hint_blocked(5541, other_map));
        assert!(!engine.turn_in_search_failures.contains_key(&5541));
    }

    #[test]
    fn fleeing_defers_the_interrupted_turn_in_hint_without_hiding_other_work() {
        let quest = 2160;
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-5700., -200., 360.),
            ..Default::default()
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.position.player = Some(start);
        state.quests.active.insert(
            quest,
            wow_state::quests::QuestProgress {
                complete: true,
                ..Default::default()
            },
        );
        let (mut engine, _proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let now = Instant::now();
        assert_eq!(engine.fallback_quest_turn_in(now), Some(quest));

        let work = engine.set_work(QuestWorkKey::TurnIn { quest });
        let destination =
            wow_policy::questing::static_hints::nearest_turn_in(quest, start.map, start.point)
                .expect("quest 2160 has a catalog turn-in hint");
        engine.queue_movement(
            destination,
            TURN_IN_SEARCH_RANGE,
            Some(GameplayCommand::QueryQuestGivers),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        engine
            .pending_movement
            .as_mut()
            .unwrap()
            .lifecycle
            .first_dispatched_position = Some(start.point);
        let interrupted = WorldPosition {
            point: Vec3::new(start.point.x + 20., start.point.y, start.point.z),
            ..start
        };
        engine.defer_interrupted_turn_in_search(interrupted);
        engine.pending_movement = None;

        engine.state.authoritative.position.player = Some(WorldPosition {
            point: Vec3::new(
                interrupted.point.x - 32.,
                interrupted.point.y,
                interrupted.point.z,
            ),
            ..start
        });
        assert_eq!(engine.fallback_quest_turn_in(now), None);
        let giver = EntityId(22);
        let player = engine.active_mover_position().unwrap();
        engine.state.authoritative.entities.0.insert(
            giver,
            wow_state::entities::EntityState {
                id: giver,
                kind: wow_state::entities::EntityKind::Unit,
                position: Some(WorldPosition {
                    point: Vec3::new(
                        player.point.x - crate::action::spatial::NPC_FRONT_STANDOFF,
                        player.point.y,
                        player.point.z,
                    ),
                    ..player
                }),
                ..Default::default()
            },
        );
        engine.state.authoritative.quests.turn_in.insert(
            quest,
            wow_state::quests::QuestTurnInDialog {
                giver,
                stage: wow_state::quests::QuestTurnInStage::OfferReward {
                    reward_items: Vec::new(),
                },
            },
        );
        assert_eq!(
            engine.nearby_quest_turn_in(now, None),
            Some((quest, giver, "nearby_ready_dialog", 0.))
        );
        engine.state.authoritative.quests.turn_in.remove(&quest);

        engine.state.authoritative.quests.active.insert(
            3096,
            wow_state::quests::QuestProgress {
                complete: true,
                ..Default::default()
            },
        );
        assert_eq!(engine.fallback_quest_turn_in(now), Some(3096));

        engine.state.authoritative.position.player = Some(WorldPosition {
            point: Vec3::new(start.point.x + 80., start.point.y, start.point.z),
            ..start
        });
        assert_eq!(engine.fallback_quest_turn_in(now), Some(quest));
    }

    #[test]
    fn static_search_advances_after_arrival_and_sets_a_short_retry() {
        let (mut engine, _proxy_rx) = test_engine(Mission::quest(MissionId(9)), Default::default());
        let key = (456, 0, 0);
        let first = Vec3::new(1.0, 0.0, 0.0);
        let second = Vec3::new(2.0, 0.0, 0.0);
        let candidates = vec![first, second];

        assert_eq!(
            engine.next_search_destination(key, &candidates, None),
            Some(first)
        );
        assert_eq!(
            engine.next_search_destination(key, &candidates, Some(first)),
            Some(second)
        );
        assert_eq!(
            engine.next_search_destination(key, &candidates, Some(second)),
            None
        );
        let retry_after = engine.search_retry_after[&key];
        assert!(retry_after > Instant::now());
        assert!(retry_after <= Instant::now() + Duration::from_secs(5));
    }

    #[test]
    fn exhausted_resource_search_does_not_repeat_after_cooldown() {
        let (mut engine, _) =
            test_engine(Mission::gather(MissionId(9), "Copper"), Default::default());
        let key = (42, usize::MAX, 0);
        let first = Vec3::new(10.0, 0.0, 0.0);
        let second = Vec3::new(20.0, 0.0, 0.0);
        let candidates = [first, second];
        assert_eq!(
            engine.next_search_destination(key, &candidates, Some(first)),
            Some(second)
        );
        assert_eq!(
            engine.next_search_destination(key, &candidates, Some(second)),
            None
        );
        // Advancing the cooldown must not make the exact same evidence new.
        engine.search_retry_after.insert(key, Instant::now());
        assert_eq!(engine.next_search_destination(key, &candidates, None), None);
        let fresh = Vec3::new(30.0, 0.0, 0.0);
        engine.search_retry_after.insert(key, Instant::now());
        assert_eq!(
            engine.next_search_destination(key, &[second, fresh], None),
            Some(fresh)
        );
    }

    pub(super) fn local_search_fixture() -> (LaneEngine, WorldPosition, QuestWorkRuntime) {
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(100., 100., 10.),
            orientation: 0.,
        };
        state.position.player = Some(origin);
        state.quests.active.insert(
            218,
            wow_state::quests::QuestProgress {
                complete: false,
                objectives: vec![0],
            },
        );
        state.quests.definitions.insert(
            218,
            wow_state::quests::QuestDefinition {
                quest: 218,
                title: "Test local exploration".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![wow_state::quests::QuestTargetObjective {
                    slot: 0,
                    kind: wow_state::quests::QuestTargetKind::Creature,
                    entry: 7,
                    required: 1,
                    item_drop: 0,
                    text: String::new(),
                }],
                items: vec![],
            },
        );
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), state);
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 218,
            objective: 0,
            destination: origin,
        });
        (engine, origin, work)
    }

    #[test]
    fn search_diagnostics_identify_trusted_hint_before_exploration_has_an_origin() {
        let position = WorldPosition {
            map: 1,
            point: Vec3::new(5., 0., 1.),
            orientation: 0.,
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.position.player = Some(position);
        let (mut engine, _) = test_engine(Mission::quest(MissionId(1)), state);
        let destination = WorldPosition {
            point: Vec3::new(25., 0., 1.),
            ..position
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 10,
            objective: 1,
            destination,
        });
        engine.queue_world_movement(
            destination,
            3.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );

        let search = engine.search_diagnostics();
        assert_eq!(search["strategy"], "trusted_hint");
        assert_eq!(
            search["objective"],
            serde_json::json!({"quest":10,"slot":1})
        );
        assert!(
            search["origin"].is_null(),
            "a pending hint is not a reached anchor"
        );
        assert_eq!(
            search["next_action"]["destination"],
            serde_json::json!(destination)
        );
    }

    #[test]
    fn local_search_shares_anchor_rules_and_reset_with_all_supported_objective_kinds() {
        let (mut engine, origin, work) = local_search_fixture();
        let creature = (218, 0, 0);
        let item = (218, usize::MAX, 38);
        let resource = (418, usize::MAX, 0);
        let farther = WorldPosition {
            point: Vec3::new(120., 100., 10.),
            ..origin
        };
        let wrong_floor = WorldPosition {
            point: Vec3::new(100., 100., 22.),
            ..origin
        };
        for key in [creature, item, resource] {
            engine.remember_search_anchor(key, None, &[], 0);
            engine.remember_search_anchor(key, Some(wrong_floor), &[], 0);
            assert!(!engine.local_search.contains_key(&key));
            engine.remember_search_anchor(key, Some(origin), &[origin.point], 0);
            engine.remember_search_anchor(key, Some(farther), &[farther.point], 0);
            assert_eq!(engine.local_search[&key].origin, origin);
        }
        // An anchor alone does not authorize movement without the existing nav meshes.
        assert!(!engine.try_local_exploration(creature, work));
        assert!(engine.pending_movement.is_none());
        assert_eq!(
            LaneEngine::search_blockers(&engine.search_diagnostics())[0]["code"],
            "local_search_navigation_unavailable"
        );
        engine.refresh_item_search_progress(item, 1);
        assert!(!engine.local_search.contains_key(&item));
        engine.clear_quest_search_history(218);
        assert!(!engine.local_search.contains_key(&creature));
        assert!(engine.local_search.contains_key(&resource));
        engine.reset_local_searches();
        assert!(engine.local_search.is_empty());
    }

    #[tokio::test]
    async fn live_same_floor_objective_and_survival_preempt_only_local_exploration() {
        let (mut engine, origin, work) = local_search_fixture();
        let key = (218, 0, 0);
        engine.remember_search_anchor(key, Some(origin), &[origin.point], 0);
        let mut target = wow_state::entities::EntityState {
            id: EntityId(9),
            entry: 7,
            kind: wow_state::entities::EntityKind::Unit,
            hostile: true,
            health: Some((100, 100)),
            position: Some(WorldPosition {
                point: Vec3::new(105., 104., 19.),
                ..origin
            }),
            ..Default::default()
        };
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(target.id, target.clone());
        let destination = WorldPosition {
            point: Vec3::new(125., 100., 10.),
            ..origin
        };
        engine.queue_world_movement(
            destination,
            3.,
            None,
            PlanOrigin::SystemPolicy,
            work.clone(),
            MovementPurpose::LocalExploration,
        );
        let pending = engine.pending_movement.as_ref().unwrap().clone();
        assert_eq!(engine.interrupt_local_exploration(&pending, origin), None);
        target.position.as_mut().unwrap().point.z = 10.;
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(target.id, target.clone());
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert_eq!(
            engine.search_diagnostics()["status"],
            "live_objective_observed"
        );
        target.entry = 8; // a separate attacker, not quest target evidence
        target.target = Some(EntityId(1));
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(target.id, target);
        engine.queue_world_movement(
            destination,
            3.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::LocalExploration,
        );
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
    }

    #[test]
    fn local_search_rejects_actual_route_exposure_between_safe_endpoints() {
        let (mut engine, origin, _) = local_search_fixture();
        let enemy = wow_state::entities::EntityState {
            id: EntityId(9),
            hostile: true,
            kind: wow_state::entities::EntityKind::Unit,
            health: Some((100, 100)),
            position: Some(WorldPosition {
                point: Vec3::new(125., 104., 10.),
                ..origin
            }),
            ..Default::default()
        };
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(enemy.id, enemy);
        let endpoint = Vec3::new(148., 100., 10.);
        assert_eq!(
            engine.local_exploration_route_rejection(origin, origin, &[endpoint]),
            Some("observed_hostile_route_exposure")
        );
        assert_eq!(
            engine.local_exploration_route_rejection(
                origin,
                origin,
                &[
                    Vec3::new(116., 76., 10.),
                    Vec3::new(135., 76., 10.),
                    endpoint
                ]
            ),
            None
        );
    }

    #[test]
    fn incomplete_quest_selection_skips_quests_during_search_retry() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative
            .quests
            .active
            .insert(182, wow_state::quests::QuestProgress::default());
        authoritative
            .quests
            .active
            .insert(3361, wow_state::quests::QuestProgress::default());
        let (mut engine, _proxy_rx) = test_engine(Mission::quest(MissionId(10)), authoritative);
        engine
            .search_retry_after
            .insert((182, 0, 0), Instant::now() + Duration::from_secs(30));

        assert_eq!(engine.next_incomplete_quest(), Some(3361));

        engine
            .search_retry_after
            .insert((3361, 0, 0), Instant::now() + Duration::from_secs(30));
        assert_eq!(engine.next_incomplete_quest(), None);
    }

    #[test]
    fn focused_collection_quest_yields_only_while_deferred() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative
            .quests
            .active
            .insert(182, wow_state::quests::QuestProgress::default());
        authoritative
            .quests
            .active
            .insert(3361, wow_state::quests::QuestProgress::default());
        let (mut engine, _proxy_rx) = test_engine(Mission::quest(MissionId(10)), authoritative);
        let nearby = WorldPosition {
            map: 0,
            point: Vec3::new(-6509.0, 301.0, 0.0),
            orientation: 0.0,
        };
        let far = WorldPosition {
            map: 0,
            point: Vec3::new(-6375.0, 774.0, 0.0),
            orientation: 0.0,
        };
        assert!(nearby.point.distance(far.point) > 400.0);

        engine.set_work(QuestWorkKey::CollectItem {
            quest: 3361,
            item: 10438,
        });
        assert_eq!(engine.next_incomplete_quest(), Some(3361));
        engine.search_retry_after.insert(
            (3361, usize::MAX, 10438),
            Instant::now() + Duration::from_secs(5),
        );

        assert_eq!(engine.next_incomplete_quest(), Some(182));
    }

    #[test]
    fn quest_item_gameobject_uses_the_captured_open_command() {
        let target = EntityId(0xF110_0244_1300_0C92);
        assert_eq!(
            quest_item_gameobject_open_command(target),
            GameplayCommand::CastGameObject {
                spell: QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID,
                target,
                report_use: true,
            }
        );
    }

    #[test]
    fn quest_navigation_position_prefers_controlled_mover_over_player() {
        let (mut engine, _proxy_rx) =
            test_engine(Mission::quest(MissionId(11)), Default::default());
        let player = WorldPosition {
            map: 0,
            point: Vec3::new(10.0, 20.0, 0.0),
            orientation: 0.0,
        };
        let mover = WorldPosition {
            map: 1,
            point: Vec3::new(100.0, 200.0, 5.0),
            orientation: 1.0,
        };
        engine.state.authoritative.position.player = Some(player);
        engine.state.authoritative.control.mover = Some(EntityId(99));
        engine.state.authoritative.control.mover_position = Some(mover);

        assert_eq!(engine.active_mover_position(), Some(mover));
    }

    #[test]
    fn genuine_search_path_failure_clears_focus_and_allows_quest_selection_change() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative
            .quests
            .active
            .insert(182, wow_state::quests::QuestProgress::default());
        authoritative
            .quests
            .active
            .insert(3361, wow_state::quests::QuestProgress::default());
        let (mut engine, _proxy_rx) = test_engine(Mission::quest(MissionId(10)), authoritative);

        let failed_search_work = engine.set_work(QuestWorkKey::CollectItem {
            quest: 3361,
            item: 10438,
        });
        assert_eq!(engine.next_incomplete_quest(), Some(3361));

        // The production no-route branch clears this work after repeated
        // failures. Without that focus, normal quest ordering can choose 182.
        engine.clear_quest_search_focus(failed_search_work.id);
        assert_eq!(engine.next_incomplete_quest(), Some(182));
    }

    #[test]
    fn equal_distance_candidates_keep_first_seen_order_without_duplicates() {
        let point = |x| Vec3::new(x, 0.0, 0.0);
        let input = [6.0, 1.0, -1.0, 1.0, 2.0, 3.0, 4.0].map(point);
        assert_eq!(
            bounded_candidates(input.to_vec(), point(0.0)),
            [1.0, -1.0, 2.0, 3.0, 4.0].map(point)
        );
    }

    #[test]
    fn static_search_candidates_are_distinct_local_and_bounded() {
        let origin = Vec3::new(0.0, 0.0, 0.0);
        let candidates = bounded_candidates(
            vec![
                Vec3::new(9.0, 0.0, 0.0),
                Vec3::new(1.0, 0.0, 0.0),
                Vec3::new(2.0, 0.0, 0.0),
                Vec3::new(3.0, 0.0, 0.0),
                Vec3::new(4.0, 0.0, 0.0),
                Vec3::new(5.0, 0.0, 0.0),
                Vec3::new(5.0, 0.0, 0.0),
                Vec3::new(300.0, 0.0, 0.0),
            ],
            origin,
        );
        assert_eq!(candidates.len(), 5);
        assert_eq!(candidates[0], Vec3::new(1.0, 0.0, 0.0));
        assert!(!candidates.contains(&Vec3::new(300.0, 0.0, 0.0)));
    }

    #[test]
    fn exhausted_combat_approach_is_deferred_without_dispatching_another_step() {
        let (mut engine, mut outgoing) =
            test_engine(Mission::quest(MissionId(1)), Default::default());
        let target = EntityId(121);
        let destination = WorldPosition {
            point: Vec3::new(10., 0., 0.),
            ..Default::default()
        };
        let work = engine.set_work(QuestWorkKey::CombatObjective {
            quest: 3901,
            objective: 0,
            target,
        });
        engine.queue_world_movement(
            destination,
            0.75,
            Some(GameplayCommand::Attack(target)),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::ApproachGroundedTarget,
        );
        let mut movement = engine.pending_movement.take().expect("queued combat work");
        movement.route_failures = 3;
        assert!(engine.record_unreachable_combat_approach(
            &movement,
            &wow_navigation::NavigationError::FloorDiscontinuity
        ));
        assert_eq!(movement.purpose, MovementPurpose::ApproachGroundedTarget);
        assert!(
            engine
                .combat_target_retry_after
                .get(&target)
                .is_some_and(|until| *until > Instant::now())
        );
        assert!(
            outgoing.try_recv().is_err(),
            "rejected approach recovery must not send movement"
        );
    }

    #[test]
    fn navigation_failures_separate_path_errors_from_temporary_planner_errors() {
        for error in [
            wow_navigation::NavigationError::InvalidCoordinate,
            wow_navigation::NavigationError::MissingNavigationData,
            wow_navigation::NavigationError::EmptyRoute,
            wow_navigation::NavigationError::LocalGeometryBlocked,
            wow_navigation::NavigationError::FloorDiscontinuity,
            wow_navigation::NavigationError::RetryExhausted,
        ] {
            assert!(is_terminal_navigation_failure(&error), "{error:?}");
        }
        for error in [
            wow_navigation::NavigationError::LocalGeometryStale,
            wow_navigation::NavigationError::LocalGeometryUnknown,
            wow_navigation::NavigationError::LocalGeometryUnavailable,
            wow_navigation::NavigationError::RouteCursorMissing,
            wow_navigation::NavigationError::RoutePlannerBusy,
            wow_navigation::NavigationError::RoutePlanningCancelled,
            wow_navigation::NavigationError::RoutePlanningDeadlineExceeded,
        ] {
            assert!(!is_terminal_navigation_failure(&error), "{error:?}");
        }
    }

    #[tokio::test]
    async fn unrelated_route_job_does_not_suppress_active_movement_stall() {
        let (mut engine, mut proxy, _) = collection_threshold_fixture();
        let start = engine.state.authoritative.position.player.unwrap();
        let work = engine.set_work(QuestWorkKey::AcquireQuest { quest: None });
        engine.queue_movement(
            Vec3::new(start.point.x + 100., start.point.y, start.point.z),
            1.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        let active = engine.pending_movement.as_mut().unwrap();
        active.awaiting_progress = true;
        active.last_progress_at = Instant::now() - MOVEMENT_STALL_TIMEOUT;
        engine.route_job = Some(RoutePlanJob {
            token: crate::movement::ReplanToken {
                movement: MovementId(active.runtime.id.0 + 1),
                epoch: active.runtime.epoch,
            },
            stamped: crate::runtime::Stamped {
                stamp: engine.state.stamp(),
                value: start,
            },
            cancellation: crate::runtime::CancellationToken::new(),
            started_at: Instant::now(),
            deadline_exceeded: false,
            task: tokio::spawn(async {
                Err(wow_navigation::NavigationError::RoutePlanningCancelled)
            }),
        });
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::StopMovement));
    }

    #[test]
    fn movement_failure_uses_bounded_stall_and_operation_limits() {
        assert_eq!(
            movement_failure(Duration::from_secs(6), MOVEMENT_OPERATION_TIMEOUT, None),
            None
        );
        assert_eq!(
            movement_failure(MOVEMENT_OPERATION_TIMEOUT, MOVEMENT_OPERATION_TIMEOUT, None),
            Some(MovementFailure::TimedOut)
        );
        assert!(route_budget(1839.46) > Duration::from_secs(263));
        assert_eq!(route_budget(1e8), Duration::from_secs(900));
        assert_eq!(
            movement_failure(
                Duration::from_secs(4),
                MOVEMENT_OPERATION_TIMEOUT,
                Some(Duration::from_secs(4))
            ),
            None
        );
        assert_eq!(
            movement_failure(
                Duration::from_secs(5),
                MOVEMENT_OPERATION_TIMEOUT,
                Some(MOVEMENT_STALL_TIMEOUT)
            ),
            Some(MovementFailure::Stalled)
        );
        assert_eq!(
            movement_failure(
                MOVEMENT_OPERATION_TIMEOUT,
                MOVEMENT_OPERATION_TIMEOUT,
                Some(Duration::from_secs(4))
            ),
            Some(MovementFailure::TimedOut)
        );
        assert_eq!(
            movement_failure(
                MOVEMENT_OPERATION_TIMEOUT,
                MOVEMENT_OPERATION_TIMEOUT,
                Some(MOVEMENT_STALL_TIMEOUT)
            ),
            Some(MovementFailure::TimedOut)
        );
    }

    #[test]
    fn distant_quest_objective_can_be_selected_beyond_the_local_search_radius() {
        let origin = Vec3::new(-6176.33, 370.02, 399.19);
        let destination = Vec3::new(-5670.42, 687.54, 387.924);
        assert!(origin.distance(destination) > 590.0);

        let (mut engine, _proxy_rx) =
            test_engine(Mission::quest(MissionId(11)), Default::default());
        let key = (287, 0, 0);
        let (candidates, travel_only) =
            objective_search_candidates(vec![destination], origin, destination);

        assert!(travel_only);
        assert_eq!(
            engine.next_quest_search_destination(key, 0, &candidates, None),
            Some(destination)
        );
        assert_eq!(
            engine.next_quest_search_destination(key, 0, &candidates, Some(destination)),
            None
        );
        assert!(engine.search_retry_after[&key] > Instant::now());
    }

    #[test]
    fn movement_pacing_uses_the_start_of_the_previous_tick() {
        let first_tick = Instant::now();
        let geometry_finished = first_tick + Duration::from_millis(35);
        let next_tick = first_tick + MOVEMENT_STEP_INTERVAL;

        assert!(!movement_step_due(Some(geometry_finished), next_tick));
        assert!(movement_step_due(Some(first_tick), next_tick));
        assert!(!movement_step_due(
            Some(first_tick),
            first_tick + Duration::from_millis(50),
        ));
        assert!((movement_step_distance(7.0, Some(first_tick), next_tick) - 0.7).abs() < 0.001);
    }

    #[test]
    fn failed_quest_route_defers_that_waypoint_and_selects_an_alternative() {
        let (mut engine, _proxy) = test_engine(Mission::quest(MissionId(11)), Default::default());
        let key = (287, 0, 0);
        let point = Vec3::new(600.0, 0.0, 0.0);
        let alternate = Vec3::new(700.0, 0.0, 0.0);
        let destination = WorldPosition {
            map: 0,
            point,
            orientation: 0.0,
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 287,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            QUEST_SEARCH_ARRIVAL_RANGE,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        let movement = engine.pending_movement.take().unwrap();
        engine.release_failed_route(&movement);

        assert!(engine.current_work.is_none());
        assert!(engine.pending_movement.is_none());
        assert_eq!(
            engine.next_quest_search_destination(key, 0, &[point, alternate], None),
            None
        );
        engine.search_retry_after.remove(&key);
        assert_eq!(
            engine.next_quest_search_destination(key, 0, &[point, alternate], None),
            Some(alternate)
        );
        assert!(
            !engine.quest_search_visited[&key].contains(&quest_start_search_point_key(0, point))
        );
    }

    #[tokio::test]
    async fn unsupported_cross_map_travel_releases_work_and_defers_its_destination() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        authoritative.quests.active.insert(287, Default::default());
        authoritative.quests.active.insert(412, Default::default());
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(11)), authoritative);
        let destination = WorldPosition {
            map: 1,
            point: Vec3::new(600.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 287,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            QUEST_SEARCH_ARRIVAL_RANGE,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert!(engine.quest_waypoint_retry_after.contains_key(&(
            (287, 0, 0),
            quest_start_search_point_key(1, destination.point)
        )));
        assert_eq!(engine.next_incomplete_quest(), Some(412));
        assert!(proxy.try_recv().is_err());
    }

    #[test]
    fn exhausted_quest_hints_stay_visited_but_new_hints_and_progress_can_unblock_search() {
        let (mut engine, _proxy) = test_engine(Mission::quest(MissionId(11)), Default::default());
        let key = (287, 0, 0);
        let point = Vec3::new(50.0, 0.0, 0.0);
        let new_point = Vec3::new(60.0, 0.0, 0.0);
        assert_eq!(
            engine.next_quest_search_destination(key, 0, &[point], Some(point)),
            None
        );
        engine.search_retry_after.remove(&key);
        assert_eq!(
            engine.next_quest_search_destination(key, 0, &[point], None),
            None
        );
        engine.search_retry_after.remove(&key);
        assert_eq!(
            engine.next_quest_search_destination(key, 0, &[point, new_point], None),
            Some(new_point)
        );
        engine.clear_quest_search_history(287);
        assert_eq!(
            engine.next_quest_search_destination(key, 0, &[point], None),
            Some(point)
        );
    }

    #[test]
    fn deferred_objective_does_not_promote_unverified_turn_in_over_other_objectives() {
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.quests.active.insert(287, Default::default());
        authoritative.quests.active.insert(
            400,
            wow_state::quests::QuestProgress {
                complete: true,
                ..Default::default()
            },
        );
        authoritative.quests.active.insert(412, Default::default());
        let (mut engine, _proxy) = test_engine(Mission::quest(MissionId(11)), authoritative);
        let now = Instant::now();
        assert_eq!(engine.nearby_quest_turn_in(now, None), None);
        engine
            .search_retry_after
            .insert((287, 0, 0), now + QUEST_SEARCH_RETRY_DELAY);
        assert_eq!(engine.nearby_quest_turn_in(now, None), None);
        assert_eq!(engine.next_incomplete_quest(), Some(412));
    }

    #[test]
    fn objective_search_keeps_local_hints_and_rejects_invalid_distant_goals() {
        let origin = Vec3::default();
        let nearby = Vec3::new(30.0, 0.0, 0.0);
        let distant = Vec3::new(600.0, 0.0, 0.0);
        let invalid = Vec3::new(f32::INFINITY, 0.0, 0.0);
        assert_eq!(
            objective_search_candidates(vec![distant, nearby], origin, distant),
            (vec![nearby], false)
        );
        assert_eq!(
            objective_search_candidates(vec![invalid], origin, invalid),
            (vec![], false)
        );
    }

    #[test]
    fn item_source_search_keeps_same_map_sources_beyond_local_radius() {
        let origin = Vec3::default();
        let distant_source = Vec3::new(280.0, 380.0, 0.0);

        assert!(bounded_candidates(vec![distant_source], origin).is_empty());
        assert_eq!(
            bounded_candidates_within(
                vec![distant_source],
                origin,
                QUEST_ITEM_SOURCE_SEARCH_RADIUS,
            ),
            vec![distant_source]
        );
    }

    #[test]
    fn quest_search_arrival_uses_the_movement_range() {
        let origin = Vec3::new(0.0, 0.0, 0.0);
        assert!(quest_search_arrived(
            origin,
            Vec3::new(QUEST_SEARCH_ARRIVAL_RANGE, 0.0, 0.0)
        ));
        assert!(!quest_search_arrived(
            origin,
            Vec3::new(QUEST_SEARCH_ARRIVAL_RANGE + 0.1, 0.0, 0.0)
        ));
    }

    #[test]
    fn quest_tool_search_arrival_uses_its_movement_range() {
        let origin = Vec3::new(0.0, 0.0, 0.0);
        assert!(quest_tool_search_arrived(
            origin,
            Vec3::new(QUEST_TOOL_SEARCH_RANGE, 0.0, 0.0)
        ));
        assert!(!quest_tool_search_arrived(
            origin,
            Vec3::new(QUEST_TOOL_SEARCH_RANGE + 0.1, 0.0, 0.0)
        ));
    }
}
