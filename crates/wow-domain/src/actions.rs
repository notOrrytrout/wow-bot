use crate::{ActionId, EntityId, TaskId, ValidityStamp, Vec3, WorkerGeneration, WorldPosition};
use serde::{Deserialize, Serialize};

/// Spell used by the captured WotLK client to open quest-item game objects.
pub const QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID: u32 = 6_478;
/// Verified Frostmane Hold area objective, not a generic trigger capability.
pub const FROSTMANE_HOLD_QUEST_ID: u32 = 287;
pub const FROSTMANE_HOLD_TRIGGER_ID: u32 = 169;
pub const FROSTMANE_HOLD_TRIGGER: WorldPosition = WorldPosition {
    map: 0,
    point: Vec3::new(-5_586.46, 679.298, 384.955),
    orientation: 0.0,
};
pub fn is_inside_frostmane_hold_trigger(position: WorldPosition) -> bool {
    position.map == FROSTMANE_HOLD_TRIGGER.map
        && position.point.is_finite()
        && position.point.distance(FROSTMANE_HOLD_TRIGGER.point) <= 8.0
}

/// Keep this amount of copper after an automatic maintenance purchase.
pub const MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER: u64 = 1_000;
/// Limit each automatic vendor purchase to one server-defined lot.
pub const MAX_MAINTENANCE_VENDOR_BUY_LOTS: u32 = 1;
pub const MAX_DEBUG_VENDOR_QUANTITY: u32 = 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum LootRollChoice {
    Pass,
    Need,
    Greed,
    Disenchant,
}

impl LootRollChoice {
    pub const fn wire_value(self) -> u8 {
        match self {
            Self::Pass => 0,
            Self::Need => 1,
            Self::Greed => 2,
            Self::Disenchant => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PlanOrigin {
    Deterministic,
    SystemPolicy,
    Llm,
    Dialogue,
    Operator,
    Recovery,
    GroupPolicy,
}

/// A bounded request from the local debug operator interface, not an authorization.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DebugGameplayRequest {
    pub request_id: u64,
    pub expires_unix_ms: u64,
    pub expected_run_id: String,
    pub expected_worker: WorkerGeneration,
    pub action: DebugGameplayAction,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DebugGameplayAction {
    GatherProfession {
        profession: DebugGatherProfession,
        resource: Option<String>,
    },
    LevelProfession {
        recipe: u32,
        target_rank: u16,
        max_crafts: u16,
        #[serde(default)]
        max_material_copper: u64,
    },
    /// Recall the currently observed living owned pet.
    PetFollow {
        pet: EntityId,
    },
    /// Cast Fishing once; this does not click a bobber or collect loot.
    Fish,
    Craft {
        recipe: u32,
    },
    ProcessProfessionItem {
        operation: crate::gathering::ProfessionProcess,
        item: u32,
        item_guid: EntityId,
        backpack_slot: u8,
        stack_count: u32,
    },
    /// Apply one reviewed permanent enchant to this exact owned item.
    EnchantEquipment {
        spell: u32,
        item_guid: EntityId,
        expected_current_enchant: u32,
    },
    VendorList {
        vendor: EntityId,
    },
    VendorBuy {
        vendor: EntityId,
        item: u32,
        slot: u32,
        lots: u32,
        max_total_copper: u64,
    },
    VendorSell {
        vendor: EntityId,
        item: u32,
        item_guid: EntityId,
        count: u32,
        min_total_copper: u64,
    },
    CastSelf {
        spell: u32,
    },
    UseBackpackItem {
        item: u32,
        item_guid: EntityId,
        backpack_slot: u8,
        channel_spell: u32,
        arrival: WorldPosition,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebugGatherProfession {
    Mining,
    Herbalism,
    Fishing,
    Skinning,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum GameplayCommand {
    MoveTo(Vec3),
    FaceDirection {
        orientation: f32,
    },
    StopMovement,
    /// Cancel the player's currently active mount aura.
    CancelMount,
    /// Cancel one observed player aura before an on-foot action.
    CancelAura {
        spell: u32,
    },
    ReleaseSpirit,
    /// Use the self-resurrection option currently offered by the server.
    /// The spell is validation evidence; the client request does not choose it.
    SelfResurrect {
        player: EntityId,
        observed_spell: u32,
    },
    QueryCorpse,
    ReclaimCorpse {
        player: EntityId,
    },
    Attack(EntityId),
    Interact(EntityId),
    UseGameObject(EntityId),
    /// Signal entry for one verified quest location; no arbitrary trigger IDs.
    ExploreFrostmaneHold {
        player: EntityId,
    },
    CastGameObject {
        spell: u32,
        target: EntityId,
        report_use: bool,
    },
    Cast {
        spell: u32,
        target: Option<EntityId>,
    },
    EnchantEquipment {
        spell: u32,
        item_guid: EntityId,
        expected_current_enchant: u32,
    },
    CastOnItem {
        spell: u32,
        item_guid: EntityId,
    },
    MaintainBuff {
        spell: u32,
        target: EntityId,
    },
    SummonPet {
        spell: u32,
        player: EntityId,
    },
    EquipItem {
        item_guid: EntityId,
        destination_slot: u8,
    },
    PetSetReaction {
        pet: EntityId,
        reaction: u8,
    },
    /// Recall the confirmed owned pet to its owner without targeting another unit.
    PetFollow {
        pet: EntityId,
    },
    PetAttack {
        pet: EntityId,
        target: EntityId,
    },
    PetSetAutocast {
        pet: EntityId,
        spell: u32,
        enabled: bool,
    },
    Loot(EntityId),
    /// Submit a vote for a currently observed group loot roll.
    LootRollVote {
        item: EntityId,
        item_slot: u32,
        choice: LootRollChoice,
    },
    Gather(EntityId),
    Fish,
    UseItem {
        item: u32,
        target: Option<EntityId>,
    },
    UseItemInstance {
        item: u32,
        item_guid: EntityId,
        backpack_slot: u8,
        spell: u32,
        target: Option<EntityId>,
        cast_count: u8,
    },
    UseItemOnItem {
        item: u32,
        item_guid: EntityId,
        backpack_slot: u8,
        spell: u32,
        target_item_guid: EntityId,
    },
    QueryQuestGivers,
    QueryQuest {
        quest: u32,
    },
    QueryItem {
        item: u32,
    },
    AcceptQuest {
        quest: u32,
        giver: EntityId,
    },
    TurnInQuest {
        quest: u32,
        giver: EntityId,
    },
    RequestQuestReward {
        quest: u32,
        giver: EntityId,
    },
    ChooseQuestReward {
        quest: u32,
        giver: EntityId,
        reward: u32,
    },
    VendorBuy {
        vendor: EntityId,
        item: u32,
        slot: u32,
        count: u32,
    },
    VendorList {
        vendor: EntityId,
    },
    TaxiMenu {
        flightmaster: EntityId,
    },
    TaxiActivate {
        flightmaster: EntityId,
        source: u32,
        destination: u32,
        goal: WorldPosition,
    },
    SetAmmo {
        item: u32,
    },
    TrainerList {
        trainer: EntityId,
    },
    TrainerBuy {
        trainer: EntityId,
        spell: u32,
    },
    VendorSell {
        vendor: EntityId,
        item: u32,
        item_guid: EntityId,
        count: u32,
    },
    RepairEquipment {
        vendor: EntityId,
    },
    BindInn {
        innkeeper: EntityId,
    },
    BankActivate {
        banker: EntityId,
    },
    BankDeposit {
        banker: EntityId,
        item: u32,
        item_guid: EntityId,
        backpack_slot: u8,
    },
    TradeRespond {
        generation: u64,
        open: bool,
    },
    TradeAccept {
        generation: u64,
        gift_only: bool,
    },
    AuctionBuy {
        query_generation: u64,
        listing_id: u64,
        max_buyout: u64,
    },
    MailboxList {
        mailbox: EntityId,
    },
    MailTake {
        mailbox_generation: u64,
        mailbox: EntityId,
        mail_id: u32,
        target: MailTakeTarget,
    },
    EnterVehicle(EntityId),
    VehicleCast {
        spell: u32,
        target: Option<EntityId>,
    },
    /// Request the WotLK random battleground queue.
    BattlegroundJoinRandom,
    /// Refresh server-owned battleground queue state.
    BattlegroundStatus,
    /// Accept or decline a server-reported queue invitation.
    BattlegroundPort {
        battleground_type_id: u32,
        enter: bool,
    },
    /// Leave an active battleground match.
    BattlegroundLeave {
        battleground_type_id: u32,
    },
    Chat {
        channel: u32,
        text: String,
    },
    Raw {
        opcode: u32,
        body: Vec<u8>,
    },
    UseFishingBobber(EntityId),
    CraftRecipe {
        recipe: u32,
    },
    SkinCorpse {
        spell: u32,
        target: EntityId,
    },
    /// Known profession open-lock cast for one observed resource node.
    GatherResource {
        spell: u32,
        target: EntityId,
    },
    ProcessProfessionItem {
        operation: crate::gathering::ProfessionProcess,
        selection: crate::gathering::ProfessionItemSelection,
    },
    /// One zero-based talent rank, tied to the current authoritative group.
    LearnTalent {
        character: EntityId,
        talent: u32,
        rank: u8,
        tree: u8,
        active_group: u8,
        observation_revision: crate::StateRevision,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MailTakeTarget {
    Money,
    Attachment { low_guid: u32 },
}

impl GameplayCommand {
    /// Commands tied to the current movement owner, epoch, and world.
    pub fn requires_movement_fence(&self) -> bool {
        matches!(
            self,
            Self::MoveTo(_)
                | Self::FaceDirection { .. }
                | Self::StopMovement
                | Self::PetFollow { .. }
                | Self::SelfResurrect { .. }
                | Self::ExploreFrostmaneHold { .. }
                | Self::Fish
                | Self::UseFishingBobber(_)
                | Self::CraftRecipe { .. }
                | Self::TaxiMenu { .. }
                | Self::TaxiActivate { .. }
                | Self::VendorBuy { .. }
                | Self::VendorSell { .. }
                | Self::BindInn { .. }
                | Self::GatherResource { .. }
                | Self::SkinCorpse { .. }
                | Self::ProcessProfessionItem { .. }
                | Self::LearnTalent { .. }
                | Self::TradeRespond { .. }
                | Self::TradeAccept { .. }
        )
    }
}

impl PlanOrigin {
    /// Check command classes that are forbidden to an action origin.
    pub fn permits(self, command: &GameplayCommand) -> bool {
        match command {
            GameplayCommand::TaxiMenu { .. } | GameplayCommand::TaxiActivate { .. } => {
                return self == Self::SystemPolicy;
            }
            // Talent spending must use the typed authorization path.
            GameplayCommand::Raw { opcode: 0x0251, .. } => return false,
            GameplayCommand::TradeRespond { .. }
            | GameplayCommand::TradeAccept {
                gift_only: true, ..
            } => return self == Self::SystemPolicy,
            GameplayCommand::TradeAccept {
                gift_only: false, ..
            } => return false,
            GameplayCommand::SelfResurrect { .. } => return self == Self::Recovery,
            GameplayCommand::BindInn { .. } => return self == Self::SystemPolicy,
            GameplayCommand::ExploreFrostmaneHold { .. }
            | GameplayCommand::SkinCorpse { .. }
            | GameplayCommand::GatherResource { .. }
            | GameplayCommand::LearnTalent { .. } => return self == Self::SystemPolicy,
            GameplayCommand::ProcessProfessionItem { .. } => return self == Self::Operator,
            GameplayCommand::CraftRecipe { .. } => {
                return matches!(self, Self::SystemPolicy | Self::Operator);
            }
            _ => {}
        }
        match self {
            Self::Dialogue => matches!(command, GameplayCommand::Chat { .. }),
            Self::Llm => !matches!(
                command,
                GameplayCommand::Raw { .. }
                    | GameplayCommand::Chat { .. }
                    | GameplayCommand::UseFishingBobber(_)
                    | GameplayCommand::Fish
                    | GameplayCommand::CancelMount
                    | GameplayCommand::CancelAura { .. }
                    | GameplayCommand::PetFollow { .. }
                    | GameplayCommand::VendorBuy { .. }
                    | GameplayCommand::VendorSell { .. }
                    | GameplayCommand::TradeAccept { .. }
                    | GameplayCommand::AuctionBuy { .. }
                    | GameplayCommand::MailTake { .. }
                    | GameplayCommand::BankDeposit { .. }
                    | GameplayCommand::BattlegroundJoinRandom
                    | GameplayCommand::BattlegroundStatus
                    | GameplayCommand::BattlegroundPort { .. }
                    | GameplayCommand::BattlegroundLeave { .. }
            ),
            Self::Recovery => !matches!(
                command,
                GameplayCommand::Raw { .. } | GameplayCommand::Chat { .. }
            ),
            Self::Deterministic | Self::SystemPolicy | Self::GroupPolicy => !matches!(
                command,
                GameplayCommand::Raw { .. }
                    | GameplayCommand::Chat { .. }
                    | GameplayCommand::ReleaseSpirit
                    | GameplayCommand::QueryCorpse
                    | GameplayCommand::ReclaimCorpse { .. }
            ),
            Self::Operator => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProposedAction {
    pub id: ActionId,
    pub task: TaskId,
    pub origin: PlanOrigin,
    pub stamp: ValidityStamp,
    pub command: GameplayCommand,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SendableAction {
    id: ActionId,
    task: TaskId,
    origin: PlanOrigin,
    stamp: ValidityStamp,
    command: GameplayCommand,
}
impl SendableAction {
    pub fn from_validated(value: ValidatedAction) -> Self {
        Self {
            id: value.id,
            task: value.task,
            origin: value.origin,
            stamp: value.stamp,
            command: value.command,
        }
    }
    pub fn id(&self) -> ActionId {
        self.id
    }
    pub fn task(&self) -> TaskId {
        self.task
    }
    pub fn origin(&self) -> PlanOrigin {
        self.origin
    }
    pub fn stamp(&self) -> ValidityStamp {
        self.stamp
    }
    pub fn command(&self) -> &GameplayCommand {
        &self.command
    }
    pub fn into_command(self) -> GameplayCommand {
        self.command
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ValidatedAction {
    pub id: ActionId,
    pub task: TaskId,
    pub origin: PlanOrigin,
    pub stamp: ValidityStamp,
    pub command: GameplayCommand,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MovementRequirement {
    pub destination: Vec3,
    pub acceptable_range: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FacingRequirement {
    pub orientation: f32,
    pub tolerance: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineOfSightRequirement {
    pub target: EntityId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ValidationOutcome {
    Sendable(SendableAction),
    NeedsMovement(MovementRequirement),
    NeedsFacing(FacingRequirement),
    NeedsLineOfSight(LineOfSightRequirement),
    Rejected(ActionFailure),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionFailure {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum ActivationStage {
    Observe,
    Maintain,
    Move,
    Act,
}
