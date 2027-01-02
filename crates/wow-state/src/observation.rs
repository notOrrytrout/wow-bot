use crate::position::MovementProvenance;
use serde::{Deserialize, Serialize};
use wow_domain::{ActionId, EntityId, MovementEpoch, OwnershipGeneration, WorldPosition};

/// A successfully written local movement sample. The proxy checks its world
/// fence before forwarding; the worker checks ownership, epoch and active mover
/// again before using the same operational pose reducer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalMovementPrediction {
    pub source: MovementProvenance,
    pub owner: OwnershipGeneration,
    pub epoch: MovementEpoch,
    pub mover: EntityId,
    pub client_time: u32,
    pub observation: ProtocolObservation,
}

impl LocalMovementPrediction {
    /// Restrict the envelope to movement pose data or a correlated bot facing
    /// receipt. No quest, loot, session or control authority can be manufactured.
    pub fn position(&self) -> Option<WorldPosition> {
        if !self.source.is_prediction() || self.mover.0 == 0 {
            return None;
        }
        let position = match &self.observation {
            ProtocolObservation::PlayerPosition {
                position,
                client_time,
                ..
            } if *client_time == self.client_time => *position,
            ProtocolObservation::ManualFallLandWritten {
                position,
                client_time,
                flags,
                ..
            } if self.source == MovementProvenance::PlayerPrediction
                && *client_time == self.client_time
                && !crate::position::has_ground_falling_flag(*flags) =>
            {
                *position
            }
            ProtocolObservation::ControlledMover {
                mover: Some(mover),
                position: Some(position),
                ..
            } if *mover == self.mover && self.source != MovementProvenance::PlayerPrediction => {
                *position
            }
            ProtocolObservation::FacingWritten {
                mover, position, ..
            } if *mover == self.mover && self.source == MovementProvenance::BotPrediction => {
                *position
            }
            ProtocolObservation::StopWritten {
                mover,
                position,
                client_time,
                ..
            } if *mover == self.mover
                && *client_time == self.client_time
                && self.source == MovementProvenance::BotPrediction =>
            {
                *position
            }
            _ => return None,
        };
        (position.point.is_finite() && position.orientation.is_finite()).then_some(position)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LootOwnership {
    Bot,
    Player,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ProtocolObservation {
    ProjectionPerformance(Box<crate::diagnostic_performance::ProjectionPerformance>),
    EnvironmentalDamage(crate::environmental_damage::EnvironmentalDamage),
    SocialChat {
        sender: EntityId,
        character_name: String,
        channel: u8,
        text: String,
    },
    Authenticated {
        realm: Option<String>,
    },
    EnteredWorld {
        character_guid: u64,
        position: Option<WorldPosition>,
    },
    WorldChanged {
        character_guid: u64,
        position: WorldPosition,
    },
    LeftWorld,
    TaxiClientAvailable {
        attended: bool,
        #[serde(default)]
        headless_completion: bool,
    },
    TaxiMenu(crate::taxi::TaxiMenu),
    TaxiActivationReply {
        accepted: bool,
    },
    PlayerPosition {
        position: WorldPosition,
        moving: bool,
        flags: u32,
        client_time: u32,
    },
    /// Local movement is kept distinct from inbound observations throughout the worker pipeline.
    MovementPrediction(Box<LocalMovementPrediction>),
    /// Later successful explicit player FallLand write at the same client
    /// tick, ordered by the current proxy writer. Valid only in the fenced
    /// local prediction envelope, never an inbound server observation.
    ManualFallLandWritten {
        position: WorldPosition,
        moving: bool,
        flags: u32,
        client_time: u32,
    },
    /// Local facing packet was written under the bot movement fence; not a server observation.
    FacingWritten {
        action: ActionId,
        mover: EntityId,
        position: WorldPosition,
    },
    /// Exact bot stop packet written upstream under the movement fence.
    /// This is local evidence, not a server acknowledgement.
    StopWritten {
        action: ActionId,
        mover: EntityId,
        position: WorldPosition,
        flags: u32,
        client_time: u32,
    },
    RunSpeedChanged {
        yards_per_second: f32,
    },
    ControlledMover {
        mover: Option<EntityId>,
        position: Option<WorldPosition>,
        flags: u32,
    },
    Transport {
        state: crate::transport::TransportState,
    },
    ControlledAbilities {
        mover: EntityId,
        spells: Vec<u32>,
    },
    PetControl {
        pet: Option<EntityId>,
        #[serde(default)]
        reaction: Option<u8>,
        #[serde(default)]
        abilities: Vec<crate::pets::PetAbilityState>,
    },
    OwnedTotemCreated {
        owner: EntityId,
        totem: crate::totems::OwnedTotem,
    },
    AutoRepeatCancelled {
        owner: EntityId,
        unit: EntityId,
    },
    CastFailed {
        spell: u32,
        reason: u8,
        target: Option<EntityId>,
    },
    SpellEvaded {
        caster: EntityId,
        target: EntityId,
        spell: u32,
    },
    CastStarted {
        caster: EntityId,
        spell: u32,
        started_at_ms: u64,
        ends_at_ms: u64,
    },
    CastFinished {
        caster: EntityId,
        spell: u32,
    },
    CastUpdated {
        caster: EntityId,
        ends_at_ms: u64,
    },
    CorpseLocation {
        position: Option<WorldPosition>,
    },
    CorpseReclaimDelay {
        ready_at_ms: u64,
    },
    EntityUpsert {
        entity: crate::entities::EntityState,
    },
    EntityRemoved {
        entity: EntityId,
    },
    CreatureKilled {
        killer: EntityId,
        victim: EntityId,
    },
    InventoryCount {
        item: u32,
        count: u32,
    },
    /// Full carried counts, excluding equipped, bank and vendor buyback items.
    /// An empty replacement also revokes previous counts during incomplete hydration.
    InventoryTotalsUnavailable,
    InventoryTotals {
        items: std::collections::BTreeMap<u32, u32>,
    },
    ItemTemplate {
        item: u32,
        metadata: crate::inventory::ItemTemplateMetadata,
    },
    InventoryInstances {
        items: Vec<crate::inventory::InventoryItemInstance>,
    },
    InventoryInstancesUnavailable,
    InventoryFreeSlots {
        count: u16,
    },
    InventoryFreeSlotsUnavailable,
    EquippedRangedItemUnavailable,
    EquippedRangedItem {
        item: Option<u32>,
    },
    EquippedItems {
        items: Option<std::collections::BTreeMap<u8, u32>>,
        #[serde(default)]
        instances: Option<std::collections::BTreeMap<u8, crate::inventory::EquippedItemInstance>>,
    },
    OwnedItemPermanentEnchants {
        slots: std::collections::BTreeMap<EntityId, u32>,
    },
    EquipmentCondition(crate::inventory::EquipmentCondition),
    Money {
        copper: u64,
    },
    MoneyUnavailable,
    LootOpened {
        target: EntityId,
        ownership: LootOwnership,
    },
    LootRejected {
        target: EntityId,
        loot_type: u8,
        error: Option<u8>,
    },
    /// A matching bot lease received a release before any loot response.
    /// Action identifies the local serialized request, not a realm action ID.
    LootReleasedWithoutWindow {
        target: EntityId,
        action: ActionId,
    },
    LootClosed {
        ownership: LootOwnership,
    },
    /// Bot-owned loot ended without confirmed complete collection.
    /// A matching server release is distinct from a local ownership/world abandonment.
    LootInterrupted {
        target: EntityId,
        server_confirmed: bool,
    },
    VendorOpened {
        vendor: EntityId,
    },
    VendorInventory {
        vendor: EntityId,
        offers: Vec<crate::inventory::VendorOffer>,
    },
    VendorStockUpdated {
        vendor: EntityId,
        slot: u32,
        stock: Option<u32>,
        purchased_lots: u32,
    },
    VendorClosed,
    TrainerList {
        trainer: EntityId,
        trainer_type: i32,
        offers: Vec<crate::trainer::TrainerSpellOffer>,
    },
    Trade(crate::inventory::TradeState),
    Auction(crate::inventory::AuctionState),
    Mailbox(crate::inventory::MailboxState),
    MailTakeResult {
        mail_id: u32,
        attachment: bool,
        accepted: bool,
        item_low: Option<u32>,
    },
    HomebindObserved {
        position: WorldPosition,
    },
    NewMailObserved,
    AuctionInspectionObserved(crate::inventory::AuctionInspection),
    AuctionListingConfirmed(crate::inventory::ConfirmedAuctionListing),
    AuctionListingRejected(crate::inventory::RejectedAuctionListing),
    AuctionOwnedObserved {
        items: Vec<crate::inventory::AuctionOwnedEvidence>,
    },
    BankItemsObserved {
        items: Option<Vec<crate::inventory::BankItemInstance>>,
    },
    BankItemTransferRejected {
        item_guid: EntityId,
    },
    BankOpened {
        banker: EntityId,
    },
    QuestGiverStatus {
        giver: EntityId,
        status: u8,
    },
    QuestGiverListReceived {
        giver: EntityId,
        offer_count: u8,
    },
    QuestOffer {
        giver: EntityId,
        quest: u32,
        icon: u32,
    },
    QuestAccepted {
        quest: u32,
    },
    QuestLogFull,
    QuestGiverInvalid {
        reason: u32,
    },
    QuestDefinition {
        definition: crate::quests::QuestDefinition,
    },
    QuestTurnInDialog {
        quest: u32,
        dialog: crate::quests::QuestTurnInDialog,
    },
    QuestJournalObserved,
    QuestProgress {
        quest: u32,
        objectives: Vec<u32>,
        complete: bool,
    },
    QuestRemoved {
        quest: u32,
    },
    QuestCompleted {
        quest: u32,
    },
    SpellKnown {
        spell: u32,
    },
    InitialSpellbook {
        spells: std::collections::BTreeSet<u32>,
        #[serde(default)]
        cooldowns: std::collections::BTreeMap<u32, u64>,
    },
    SpellForgotten {
        spell: u32,
    },
    SpellCooldown {
        spell: u32,
        ready_at_ms: u64,
    },
    SpellGlobalCooldown {
        spell: u32,
        started_at_ms: u64,
    },
    PlayerRunes {
        runes: Option<Vec<crate::capabilities::RuneState>>,
    },
    ComboPoints {
        target: Option<EntityId>,
        points: Option<u8>,
        #[serde(default)]
        observed_at_ms: Option<u64>,
    },
    PlayerClass {
        class_id: u8,
    },
    PlayerTalents {
        #[serde(default)]
        unspent_points: Option<u32>,
        #[serde(default)]
        groups: Option<Vec<crate::capabilities::TalentGroupSnapshot>>,
        group_count: Option<u8>,
        active_group: Option<u8>,
        talents: Vec<crate::capabilities::TalentRank>,
        #[serde(default)]
        glyph_properties: Option<Vec<u16>>,
    },
    AuraSnapshot {
        entity: EntityId,
        auras: Vec<crate::auras::AuraInstance>,
    },
    AuraSlot {
        entity: EntityId,
        slot: u8,
        aura: Option<crate::auras::AuraInstance>,
    },
    Skill {
        skill: u32,
        current: u16,
        max: u16,
    },
    ProfessionSnapshot {
        skills: std::collections::BTreeMap<u32, (u16, u16)>,
        slots: std::collections::BTreeMap<usize, u32>,
    },
    RecipeKnown {
        recipe: u32,
    },
    ProfessionFlags {
        cooking: bool,
        first_aid: bool,
        fishing: bool,
    },
    Group(crate::group::GroupState),
    ObservedGroupRoster(Option<crate::group::ObservedGroupRoster>),
    GroupRosterUncertain,
    GroupRosterLeft {
        group: EntityId,
        counter: u32,
    },
    GroupThreatObserved {
        enemy: EntityId,
        table: crate::group::ObservedThreatTable,
    },
    GroupThreatRemoved {
        enemy: EntityId,
        member: EntityId,
    },
    GroupThreatCleared {
        enemy: EntityId,
    },
    GroupLootMethod(Option<crate::group::GroupLootMethod>),
    GroupLootRollStarted(crate::group::GroupLootRollRequest),
    BattlegroundQueue(crate::battleground::BattlegroundQueueState),
    BattlegroundWorldStatesInitialized {
        map_id: u32,
        zone_id: u32,
        area_id: u32,
        states: Vec<(u32, i32)>,
    },
    BattlegroundWorldStateUpdated {
        variable: u32,
        value: i32,
    },
    Desync {
        reason: String,
    },
    Resynchronized,
    Raw {
        opcode: u32,
        body: Vec<u8>,
    },
    /// The attached player requested a talent change. This is not a claim
    /// of rank, specialization, or successful spending.
    PlayerTalentInput,
    /// An accept-enabled direct details dialog, not yet an actionable offer.
    /// The worker must correlate it with its own current giver interaction.
    QuestDirectOffer {
        giver: EntityId,
        quest: u32,
    },
}
