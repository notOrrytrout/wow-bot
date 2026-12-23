//! Validate and simulate typed proposals over a developer-owned synthetic fixture.
//! This module has no live transport or runtime registration.
use super::{emit, need, read_json};
use anyhow::{Context, Result, ensure};
use clap::ArgMatches;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use wow_domain::{
    ActionId, ActivationStage, EntityId, GameplayCommand, MissionRevision, MovementEpoch,
    OwnershipGeneration, PermissionRevision, PermissionSet, PlanOrigin, ProposedAction,
    StateRevision, TaskId, ValidationOutcome, ValidityStamp, Vec3, WorkerGeneration, WorldPosition,
};
use wow_engine::action::{ActionValidator, ValidationContext};
use wow_state::{
    AuthoritativeState, ProtocolObservation, Snapshot, inventory::InventoryItemInstance, reduce,
};

const VERSION: u8 = 1;
const MAX_ACTIONS: usize = 64;
const FIXTURE_CASTER: EntityId = EntityId(1);
const MAX_CHANNEL_MS: u64 = 60_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    version: u8,
    revision: u64,
    in_world: bool,
    stage: Stage,
    #[serde(default)]
    desynchronized: bool,
    #[serde(default)]
    allow_movement: bool,
    #[serde(default)]
    allow_cast: bool,
    #[serde(default)]
    allow_item: bool,
    #[serde(default)]
    known_spells: Vec<u32>,
    #[serde(default)]
    backpack: Vec<Slot>,
    position: Option<WorldPosition>,
    home: Option<Home>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Home {
    item: u32,
    destination: WorldPosition,
    channel: HomeChannel,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct HomeChannel {
    spell: u32,
    duration_ms: u64,
    outcome: ChannelOutcome,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChannelOutcome {
    Interrupted,
    FinishedNoArrival,
    Arrived,
}

struct FixtureEffect {
    detail: Value,
    completed: bool,
}

impl FixtureEffect {
    fn completed(detail: Value) -> Self {
        Self {
            detail,
            completed: true,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Script {
    version: u8,
    actions: Vec<Proposal>,
}

struct FixtureSession {
    state: AuthoritativeState,
    stage: ActivationStage,
    permissions: PermissionSet,
    allow_item: bool,
    home: Option<Home>,
}

enum Evaluation {
    Accepted(GameplayCommand),
    Blocked(Value),
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Observe,
    Maintain,
    Move,
    Act,
}

impl From<Stage> for ActivationStage {
    fn from(stage: Stage) -> Self {
        match stage {
            Stage::Observe => Self::Observe,
            Stage::Maintain => Self::Maintain,
            Stage::Move => Self::Move,
            Stage::Act => Self::Act,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    item: u32,
    guid: u64,
    slot: u8,
    count: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    version: u8,
    observed_revision: u64,
    action: PreviewAction,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum PreviewAction {
    MoveTo { x: f32, y: f32, z: f32 },
    StopMovement {},
    CastSelf { spell: u32 },
    UseBackpackItem { item: u32, guid: u64, slot: u8 },
}

impl PreviewAction {
    fn command(self) -> Result<GameplayCommand> {
        Ok(match self {
            Self::MoveTo { x, y, z } => {
                ensure!(
                    [x, y, z].into_iter().all(f32::is_finite),
                    "invalid_coordinates"
                );
                GameplayCommand::MoveTo(Vec3::new(x, y, z))
            }
            Self::StopMovement {} => GameplayCommand::StopMovement,
            Self::CastSelf { spell } => {
                ensure!(spell != 0, "invalid_spell");
                GameplayCommand::Cast {
                    spell,
                    target: None,
                }
            }
            Self::UseBackpackItem { item, guid, slot } => {
                ensure!(item != 0 && guid != 0, "invalid_item");
                GameplayCommand::UseItemInstance {
                    item,
                    item_guid: EntityId(guid),
                    backpack_slot: slot,
                    spell: 0,
                    target: None,
                    cast_count: 0,
                }
            }
        })
    }
}

fn stamp(revision: u64) -> ValidityStamp {
    ValidityStamp {
        state: StateRevision(revision),
        mission: MissionRevision(1),
        permission: PermissionRevision(1),
        worker: WorkerGeneration(1),
        ownership: OwnershipGeneration(1),
        movement: MovementEpoch(1),
    }
}

impl FixtureSession {
    fn new(fixture: Fixture) -> Result<Self> {
        ensure!(fixture.version == VERSION, "unsupported_preview_version");
        ensure!(
            fixture.known_spells.len() <= 1024 && fixture.backpack.len() <= 256,
            "fixture_too_large"
        );
        // The reducer advances the revision for each observation.
        ensure!(
            fixture.revision <= u64::MAX - 3 * MAX_ACTIONS as u64 - MAX_CHANNEL_MS,
            "invalid_fixture_revision"
        );
        if let Some(position) = fixture.position {
            validate_position(position)?;
        }
        if let Some(home) = &fixture.home {
            ensure!(home.item != 0, "invalid_home_item");
            ensure!(
                home.channel.spell != 0 && (1..=MAX_CHANNEL_MS).contains(&home.channel.duration_ms),
                "invalid_home_channel"
            );
            validate_position(home.destination)?;
        }
        let mut state = AuthoritativeState {
            revision: StateRevision(fixture.revision),
            ..Default::default()
        };
        state.session.in_world = fixture.in_world;
        state.desync.suspect = fixture.desynchronized;
        state.capabilities.spells.extend(fixture.known_spells);
        let mut occupied = std::collections::HashSet::new();
        for slot in fixture.backpack {
            ensure!(
                slot.item != 0 && slot.guid != 0 && slot.count != 0,
                "invalid_backpack_fixture"
            );
            let guid = EntityId(slot.guid);
            ensure!(
                occupied.insert(slot.slot) && !state.inventory.instances.contains_key(&guid),
                "duplicate_backpack_fixture"
            );
            state.inventory.instances.insert(
                guid,
                InventoryItemInstance {
                    item: slot.item,
                    guid,
                    backpack_slot: slot.slot,
                    count: slot.count,
                },
            );
        }
        let mut permissions = PermissionSet::empty();
        permissions.set(PermissionSet::MOVE, fixture.allow_movement);
        permissions.set(PermissionSet::COMBAT, fixture.allow_cast);

        state.position.player = fixture.position;
        Ok(Self {
            state,
            stage: fixture.stage.into(),
            permissions,
            allow_item: fixture.allow_item,
            home: fixture.home,
        })
    }

    fn evaluate(&self, proposal: Proposal) -> Result<Evaluation> {
        ensure!(proposal.version == VERSION, "unsupported_preview_version");
        if matches!(proposal.action, PreviewAction::UseBackpackItem { .. }) && !self.allow_item {
            return Ok(Evaluation::Blocked(result(
                "rejected",
                json!({"code":"item_preview_not_enabled"}),
            )));
        }
        let outcome = ActionValidator::validate(
            &Snapshot::from_state(&self.state),
            ValidationContext {
                current: stamp(self.state.revision.get()),
                stage: self.stage,
                permissions: self.permissions,
                bank_keep_item_ids: Vec::new(),
                auto_professions_enabled: false,
                professions: Default::default(),
                battleground_pvp_authorized: false,
                named_grind_creature: None,
                authorized_talent_tree: None,
                fresh_group_loot_rolls: Vec::new(),
            },
            ProposedAction {
                id: ActionId(1),
                task: TaskId(1),
                origin: PlanOrigin::Llm,
                stamp: stamp(proposal.observed_revision),
                command: proposal.action.command()?,
            },
        );
        Ok(match outcome {
            ValidationOutcome::Sendable(action) => Evaluation::Accepted(action.into_command()),
            ValidationOutcome::Rejected(f) => Evaluation::Blocked(result(
                "rejected",
                json!({"code":f.code,"retryable":f.retryable}),
            )),
            ValidationOutcome::NeedsMovement(_) => {
                Evaluation::Blocked(result("needs_movement", Value::Null))
            }
            ValidationOutcome::NeedsFacing(_) => {
                Evaluation::Blocked(result("needs_facing", Value::Null))
            }
            ValidationOutcome::NeedsLineOfSight(_) => {
                Evaluation::Blocked(result("needs_line_of_sight", Value::Null))
            }
        })
    }

    fn observe_position(&mut self, position: WorldPosition) {
        reduce(
            &mut self.state,
            ProtocolObservation::PlayerPosition {
                position,
                moving: false,
                flags: 0,
                client_time: 0,
            },
        );
    }

    // Only accepts a command extracted from a successful LLM validation in this fixture.
    fn simulate(&mut self, command: GameplayCommand) -> Option<FixtureEffect> {
        match command {
            GameplayCommand::MoveTo(point) => {
                self.observe_position(WorldPosition {
                    point,
                    ..self.state.position.player?
                });
                Some(FixtureEffect::completed(
                    json!({"type":"position_observed","simulated":true}),
                ))
            }
            GameplayCommand::StopMovement => {
                self.observe_position(self.state.position.player?);
                Some(FixtureEffect::completed(
                    json!({"type":"movement_stopped","simulated":true}),
                ))
            }
            GameplayCommand::Cast {
                spell,
                target: None,
            } => {
                let when_ms = self.state.revision.get();
                reduce(
                    &mut self.state,
                    ProtocolObservation::CastStarted {
                        caster: FIXTURE_CASTER,
                        spell,
                        started_at_ms: when_ms,
                        ends_at_ms: when_ms + 1,
                    },
                );
                reduce(
                    &mut self.state,
                    ProtocolObservation::CastFinished {
                        caster: FIXTURE_CASTER,
                        spell,
                    },
                );
                Some(FixtureEffect::completed(
                    json!({"type":"cast_finished","spell":spell,"simulated":true}),
                ))
            }
            GameplayCommand::UseItemInstance { item, .. } => self.simulate_home(item),
            _ => None,
        }
    }

    fn simulate_home(&mut self, item: u32) -> Option<FixtureEffect> {
        let prior = self.state.position.player?;
        let home = self.home.as_ref().filter(|home| home.item == item)?;
        let destination = home.destination;
        let channel = home.channel;
        let started_at_ms = self.state.revision.get();
        reduce(
            &mut self.state,
            ProtocolObservation::CastStarted {
                caster: FIXTURE_CASTER,
                spell: channel.spell,
                started_at_ms,
                ends_at_ms: started_at_ms + channel.duration_ms,
            },
        );
        let mut detail = json!({"type":"home_channel","simulated":true,"spell":channel.spell,
            "configured_duration_ms":channel.duration_ms,"channel_started":true,
            "channel_finished":false,"arrival_observed":false,"position_changed":false});
        if matches!(channel.outcome, ChannelOutcome::Interrupted) {
            reduce(
                &mut self.state,
                ProtocolObservation::CastUpdated {
                    caster: FIXTURE_CASTER,
                    ends_at_ms: 0,
                },
            );
            detail["outcome"] = json!("interrupted");
            return Some(FixtureEffect {
                detail,
                completed: false,
            });
        }
        reduce(
            &mut self.state,
            ProtocolObservation::CastFinished {
                caster: FIXTURE_CASTER,
                spell: channel.spell,
            },
        );
        detail["channel_finished"] = json!(true);
        if matches!(channel.outcome, ChannelOutcome::FinishedNoArrival) {
            detail["outcome"] = json!("finished_no_arrival");
            return Some(FixtureEffect {
                detail,
                completed: false,
            });
        }
        self.observe_position(destination);
        detail["outcome"] = json!("arrived");
        detail["arrival_observed"] = json!(true);
        detail["position_changed"] =
            json!(prior.map != destination.map || prior.point != destination.point);
        Some(FixtureEffect::completed(detail))
    }

    fn view(&self) -> Value {
        json!({"revision":self.state.revision.get(),"position":self.state.position.player,"moving":self.state.position.moving})
    }

    fn run_script(&mut self, script: Script) -> Result<Value> {
        ensure!(script.version == VERSION, "unsupported_preview_version");
        ensure!(
            !script.actions.is_empty() && script.actions.len() <= MAX_ACTIONS,
            "invalid_action_count"
        );
        let initial = self.view();
        let count = script.actions.len();
        let mut outcomes = Vec::with_capacity(count);
        let mut applied = 0;
        for (step, proposal) in script.actions.into_iter().enumerate() {
            let (action_result, ok) = match self.evaluate(proposal)? {
                Evaluation::Accepted(command) => match self.simulate(command) {
                    Some(effect) => (
                        result(
                            if effect.completed {
                                "simulated"
                            } else {
                                "incomplete"
                            },
                            effect.detail,
                        ),
                        effect.completed,
                    ),
                    None => (
                        result("rejected", json!({"code":"fixture_effect_unavailable"})),
                        false,
                    ),
                },
                Evaluation::Blocked(value) => (value, false),
            };
            outcomes.push(json!({"step":step+1,"result":action_result,"state":self.view()}));
            if !ok {
                break;
            }
            applied += 1;
        }
        Ok(
            json!({"format_version":VERSION,"mode":"offline_fixture","dispatched":false,
            "completed":applied == count,"initial":initial,"steps":outcomes,"final":self.view()}),
        )
    }
}

fn validate_position(position: WorldPosition) -> Result<()> {
    let Vec3 { x, y, z } = position.point;
    ensure!(
        [x, y, z, position.orientation]
            .into_iter()
            .all(f32::is_finite),
        "invalid_fixture_position"
    );
    Ok(())
}

fn result(outcome: &str, detail: Value) -> Value {
    json!({"format_version": VERSION, "mode":"offline_fixture", "outcome":outcome, "detail":detail, "dispatched":false})
}

pub fn schema(simulate: bool) -> Value {
    json!({
        "format_version": VERSION,
        "topic":if simulate {"debug.action_run"} else {"debug.action_preview"},
        "script":if simulate {json!({"version":VERSION,"actions":"1 to 64 proposals; stops at first rejected action"})} else {Value::Null},
        "mode":"offline_fixture", "requires_offline":true,
        "proposal":{"version":VERSION,"observed_revision": "fixture revision", "action":"one of the typed actions"},
        "actions":{
            "move_to":["x","y","z"],
            "stop_movement":[],
            "cast_self":["spell"],
            "use_backpack_item":["item","guid","slot"]
        },
        "required_fixture_fields":["version","revision","in_world","stage"],
        "optional_fixture_fields":["desynchronized","allow_movement","allow_cast","allow_item","known_spells","backpack","position","home"],
        "home_channel_outcomes":["interrupted","finished_no_arrival","arrived"],
        "dispatch":false,
    })
}

pub fn run(args: &ArgMatches, simulate: bool) -> Result<()> {
    ensure!(args.get_flag("offline"), "invalid_arguments");
    let fixture = serde_json::from_value(read_json(Path::new(need(args, "fixture")?))?)
        .context("invalid_debug_fixture")?;
    let input = read_json(Path::new(need(args, "input")?))?;
    let mut session = FixtureSession::new(fixture)?;
    let data = if simulate {
        let script = serde_json::from_value(input).context("invalid_debug_script")?;
        session.run_script(script)?
    } else {
        let proposal = serde_json::from_value(input).context("invalid_debug_proposal")?;
        match session.evaluate(proposal)? {
            Evaluation::Accepted(_) => result("would_accept", Value::Null),
            Evaluation::Blocked(value) => value,
        }
    };
    emit(args, &data)
}
