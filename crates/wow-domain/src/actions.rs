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
/// A debug hold may delay ordinary work briefly, never suspend safety handling.
pub const MAX_DEBUG_HOLD_SECONDS: u16 = 30;
pub const fn valid_debug_hold_seconds(seconds: u16) -> bool {
    seconds > 0 && seconds <= MAX_DEBUG_HOLD_SECONDS
}

fn deserialize_debug_hold_seconds<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u16, D::Error> {
    let seconds = u16::deserialize(deserializer)?;
    if valid_debug_hold_seconds(seconds) {
        Ok(seconds)
    } else {
        Err(serde::de::Error::custom(format!(
            "hold must be between 1 and {MAX_DEBUG_HOLD_SECONDS} seconds"
        )))
    }
}

/// Raw equivalents of typed debug posture and emote paths are forbidden to automation.
pub const CMSG_STANDSTATECHANGE_OPCODE: u32 = 0x0101;
pub const CMSG_EMOTE_OPCODE: u32 = 0x0102;
pub const CMSG_TEXT_EMOTE_OPCODE: u32 = 0x0104;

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
    /// Last millisecond boundary for authorizing an unsent action. This does
    /// not limit the lifetime of a receipt after dispatch.
    pub expires_unix_ms: u64,
    pub expected_run_id: String,
    pub expected_worker: WorkerGeneration,
    pub action: DebugGameplayAction,
}

impl DebugGameplayRequest {
    pub const OPERATOR_AUTHORIZATION_MS: u64 = 5_000;

    pub fn authorization_current(&self, now_unix_ms: u64) -> bool {
        (1..=60_000).contains(&self.expires_unix_ms.saturating_sub(now_unix_ms))
    }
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
    /// Send one reviewed self emote; there is no target or repetition payload.
    Emote {
        emote: DebugEmote,
    },
    /// Briefly hold ordinary work; urgent safety handling still owns the lane.
    Hold {
        #[serde(deserialize_with = "deserialize_debug_hold_seconds")]
        seconds: u16,
    },
    /// Change only the local player's reviewed posture.
    Posture {
        posture: DebugPosture,
    },
    /// Replan the already-owned route without supplying a new destination.
    ReplanRoute {},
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

/// Reviewed debug-only self emotes. Only these names are representable.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebugEmote {
    Wave,
    Bow,
    Cheer,
    Clap,
    Laugh,
    Salute,
    Dance,
    Shrug,
}

impl DebugEmote {
    pub const ALL: [Self; 8] = [
        Self::Wave,
        Self::Bow,
        Self::Cheer,
        Self::Clap,
        Self::Laugh,
        Self::Salute,
        Self::Dance,
        Self::Shrug,
    ];
}

/// Closed debug-only self posture changes. No raw stand-state value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebugPosture {
    Sit,
    Stand,
}

impl DebugPosture {
    pub const ALL: [Self; 2] = [Self::Sit, Self::Stand];
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum GameplayCommand {
    AuctionInspect(Box<AuctionSurplusWork>),
    AuctionListSurplus(Box<AuctionSurplusWork>),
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
    BankWithdraw {
        banker: EntityId,
        item: u32,
        item_guid: EntityId,
        bank_slot: u8,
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
    /// One reviewed self emote from the bound local debug operator path.
    Emote {
        emote: DebugEmote,
    },
    /// One reviewed self posture change from the bound debug operator path.
    Posture {
        posture: DebugPosture,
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

/// Exact source and configured realm terms; price is derived only from the observed market.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuctionSurplusWork {
    pub auctioneer: EntityId,
    pub item_guid: EntityId,
    pub item: u32,
    pub count: u32,
    pub slot: u8,
    pub created_at: u64,
    pub name: String,
    pub vendor_unit: u32,
    pub realm: String,
    pub house: u32,
    pub deposit_percent: u32,
    pub cut_percent: u32,
    pub minimum_deposit: u32,
    pub wallet: u64,
    pub reserve: u64,
    pub carried_before: u32,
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
                | Self::BankWithdraw { .. }
                | Self::AuctionInspect(_)
                | Self::AuctionListSurplus(_)
                | Self::BindInn { .. }
                | Self::GatherResource { .. }
                | Self::SkinCorpse { .. }
                | Self::ProcessProfessionItem { .. }
                | Self::LearnTalent { .. }
                | Self::Emote { .. }
                | Self::Posture { .. }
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
            // Talent spending, posture and emotes must use typed authorization paths.
            GameplayCommand::Raw {
                opcode:
                    0x0251 | CMSG_STANDSTATECHANGE_OPCODE | CMSG_EMOTE_OPCODE | CMSG_TEXT_EMOTE_OPCODE,
                ..
            } => return false,
            GameplayCommand::Emote { .. } | GameplayCommand::Posture { .. } => {
                return self == Self::Operator;
            }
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
                    | GameplayCommand::AuctionInspect(_)
                    | GameplayCommand::AuctionListSurplus(_)
                    | GameplayCommand::MailTake { .. }
                    | GameplayCommand::BankDeposit { .. }
                    | GameplayCommand::BankWithdraw { .. }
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

/// Physical scope of an automated player stop, captured before route retirement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedStopScope {
    pub player: EntityId,
    pub map: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SendableAction {
    id: ActionId,
    task: TaskId,
    origin: PlanOrigin,
    stamp: ValidityStamp,
    command: GameplayCommand,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owned_stop_scope: Option<Box<OwnedStopScope>>,
}
impl SendableAction {
    pub fn from_validated(value: ValidatedAction) -> Self {
        Self {
            id: value.id,
            task: value.task,
            origin: value.origin,
            stamp: value.stamp,
            command: value.command,
            owned_stop_scope: None,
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
    pub fn with_owned_stop_scope(mut self, scope: OwnedStopScope) -> Self {
        if self.command == GameplayCommand::StopMovement
            && matches!(self.origin, PlanOrigin::SystemPolicy | PlanOrigin::Recovery)
        {
            self.owned_stop_scope = Some(Box::new(scope));
        }
        self
    }

    pub fn owned_stop_scope(&self) -> Option<OwnedStopScope> {
        self.owned_stop_scope.as_deref().copied()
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::value::{Error, MapDeserializer, StrDeserializer, U16Deserializer};

    #[test]
    fn debug_emote_names_are_closed_and_requests_reject_extra_payloads() {
        let names = [
            "wave", "bow", "cheer", "clap", "laugh", "salute", "dance", "shrug",
        ];
        for (name, expected) in names.into_iter().zip(DebugEmote::ALL) {
            assert_eq!(
                DebugEmote::deserialize(StrDeserializer::<Error>::new(name)).unwrap(),
                expected
            );
            let action = DebugGameplayAction::deserialize(MapDeserializer::<_, Error>::new(
                [("type", "emote"), ("emote", name)].into_iter(),
            ))
            .unwrap();
            assert_eq!(action, DebugGameplayAction::Emote { emote: expected });
        }
        for unknown in ["Wave", "123", "unknown", "wave;dance"] {
            assert!(DebugEmote::deserialize(StrDeserializer::<Error>::new(unknown)).is_err());
        }
        for forbidden in ["target", "id", "repeat", "text"] {
            assert!(
                DebugGameplayAction::deserialize(MapDeserializer::<_, Error>::new(
                    [("type", "emote"), ("emote", "wave"), (forbidden, "1"),].into_iter()
                ))
                .is_err(),
                "unexpected field {forbidden}"
            );
        }
    }

    #[test]
    fn local_debug_control_requests_are_closed_and_hold_is_bounded() {
        for seconds in [
            0,
            1,
            MAX_DEBUG_HOLD_SECONDS,
            MAX_DEBUG_HOLD_SECONDS + 1,
            u16::MAX,
        ] {
            let accepted = (1..=MAX_DEBUG_HOLD_SECONDS).contains(&seconds);
            assert_eq!(valid_debug_hold_seconds(seconds), accepted);
            assert_eq!(
                deserialize_debug_hold_seconds(U16Deserializer::<Error>::new(seconds)).is_ok(),
                accepted
            );
        }
        for (name, expected) in [("replan_route", DebugGameplayAction::ReplanRoute {})] {
            assert_eq!(
                DebugGameplayAction::deserialize(MapDeserializer::<_, Error>::new(
                    [("type", name)].into_iter()
                ))
                .unwrap(),
                expected
            );
            for forbidden in ["target", "guid", "name", "destination", "repeat"] {
                assert!(
                    DebugGameplayAction::deserialize(MapDeserializer::<_, Error>::new(
                        [("type", name), (forbidden, "1"),].into_iter()
                    ))
                    .is_err(),
                    "unexpected field {forbidden}"
                );
            }
        }
        // Selected-member follow has no shared movement-lease authority yet.
        assert!(
            DebugGameplayAction::deserialize(MapDeserializer::<_, Error>::new(
                [("type", "follow_selected_group_member")].into_iter()
            ))
            .is_err()
        );
        for (name, expected) in ["sit", "stand"].into_iter().zip(DebugPosture::ALL) {
            assert_eq!(
                DebugPosture::deserialize(StrDeserializer::<Error>::new(name)).unwrap(),
                expected
            );
            assert_eq!(
                DebugGameplayAction::deserialize(MapDeserializer::<_, Error>::new(
                    [("type", "posture"), ("posture", name),].into_iter()
                ))
                .unwrap(),
                DebugGameplayAction::Posture { posture: expected }
            );
        }
        for invalid in ["kneel", "sleep", "1", "Sit"] {
            assert!(DebugPosture::deserialize(StrDeserializer::<Error>::new(invalid)).is_err());
        }
        assert!(
            DebugGameplayAction::deserialize(MapDeserializer::<_, Error>::new(
                [("type", "posture"), ("posture", "sit"), ("target", "1"),].into_iter()
            ))
            .is_err()
        );
    }

    #[test]
    fn posture_is_operator_only_movement_fenced_and_cannot_be_sent_as_raw() {
        let origins = [
            PlanOrigin::Deterministic,
            PlanOrigin::SystemPolicy,
            PlanOrigin::Llm,
            PlanOrigin::Dialogue,
            PlanOrigin::Operator,
            PlanOrigin::Recovery,
            PlanOrigin::GroupPolicy,
        ];
        for posture in DebugPosture::ALL {
            let command = GameplayCommand::Posture { posture };
            assert!(command.requires_movement_fence());
            for origin in origins {
                assert_eq!(origin.permits(&command), origin == PlanOrigin::Operator);
            }
        }
        let raw = GameplayCommand::Raw {
            opcode: CMSG_STANDSTATECHANGE_OPCODE,
            body: vec![],
        };
        assert!(origins.into_iter().all(|origin| !origin.permits(&raw)));
    }

    #[test]
    fn emote_is_operator_only_movement_fenced_and_cannot_be_sent_as_raw() {
        let origins = [
            PlanOrigin::Deterministic,
            PlanOrigin::SystemPolicy,
            PlanOrigin::Llm,
            PlanOrigin::Dialogue,
            PlanOrigin::Operator,
            PlanOrigin::Recovery,
            PlanOrigin::GroupPolicy,
        ];
        for emote in DebugEmote::ALL {
            let command = GameplayCommand::Emote { emote };
            assert!(command.requires_movement_fence());
            for origin in origins {
                assert_eq!(origin.permits(&command), origin == PlanOrigin::Operator);
            }
        }
        for opcode in [CMSG_EMOTE_OPCODE, CMSG_TEXT_EMOTE_OPCODE] {
            let raw = GameplayCommand::Raw {
                opcode,
                body: vec![],
            };
            assert!(origins.into_iter().all(|origin| !origin.permits(&raw)));
        }
        // Unrelated operator raw behavior remains unchanged.
        assert!(PlanOrigin::Operator.permits(&GameplayCommand::Raw {
            opcode: 0x095,
            body: vec![]
        }));
    }
}
