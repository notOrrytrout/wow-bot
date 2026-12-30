use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
    time::Instant,
};
use wow_domain::{EntityId, WorldPosition, percentage::whole_percent, time::Millis};
use wow_state::{Snapshot, group::GroupLifecycle};

use crate::economy::vendor::{copper_after_maintenance_reserve, standard_lot_affordable};

mod warlock_stones;
pub use warlock_stones::{SOUL_SHARD, warlock_stone_creation_allowed, warlock_stone_shard_cost};

#[derive(Clone, Debug, Deserialize)]
struct Catalog {
    policies: Vec<BuffFamilyPolicy>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct BuffFamilyPolicy {
    pub class_id: u8,
    pub family: String,
    pub party: bool,
    pub spells: Vec<RankedSpell>,
    #[serde(default)]
    pub satisfying_auras: Vec<u32>,
    #[serde(default)]
    pub confirmed_self: bool,
    #[serde(default)]
    pub max_default_level_exclusive: Option<u32>,
}
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct RankedSpell {
    pub spell: u32,
    pub rank: u32,
    pub level: u32,
    pub strength: u32,
    #[serde(default)]
    pub chain_root: Option<u32>,
    #[serde(default)]
    pub min_target_level: Option<u32>,
}

static CATALOG: OnceLock<Catalog> = OnceLock::new();
pub const REPAIR_DURABILITY_THRESHOLD_PERCENT: u8 = 25;
pub const QUEST_OFFER_PRIORITY_RADIUS_YARDS: f32 = 60.0;
const ETERNAL_WATER_GLYPH_SPELL: u32 = 70_937;
const MAGE_WATER_ELEMENTAL_SPELL: u32 = 31_687;
const PLAYER_RECOVERY_HEALTH_TRIGGER_PERCENT: u32 = 55;
const PLAYER_RECOVERY_MANA_TRIGGER_PERCENT: u32 = 35;
const PLAYER_RECOVERY_HEALTH_TARGET_PERCENT: u32 = 90;
const PLAYER_RECOVERY_MANA_TARGET_PERCENT: u32 = 85;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlayerRecoveryKind {
    Food,
    Drink,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlayerRecoveryItem {
    pub kind: PlayerRecoveryKind,
    pub item: u32,
    pub item_guid: EntityId,
    pub backpack_slot: u8,
    pub spell: u32,
    pub player: EntityId,
}

/// Select food or drink only when authoritative player and inventory state prove a need.
/// Food has priority when both resources are low, matching the old recovery policy.
pub fn select_player_recovery_item(snapshot: &Snapshot) -> Option<PlayerRecoveryItem> {
    let player = EntityId(snapshot.state.session.character_guid?);
    if !snapshot.state.session.in_world
        || !snapshot.state.auras.by_entity.contains_key(&player)
        || !crate::safety::player_can_do_stationary_work(snapshot)
    {
        return None;
    }
    let player_entity = snapshot.state.entities.0.get(&player)?;
    if player_entity.is_dead() || player_entity.in_combat() != Some(false) {
        return None;
    }
    let (health, max_health) = player_entity.health?;
    let health_low =
        whole_percent(health, max_health)? <= u64::from(PLAYER_RECOVERY_HEALTH_TRIGGER_PERCENT);
    let mana = if crate::combat::consumables::observed_mana_resource(snapshot) {
        player_entity.power
    } else {
        None
    };
    let mana_low = mana
        .and_then(|(current, maximum)| whole_percent(current, maximum))
        .is_some_and(|percent| percent <= u64::from(PLAYER_RECOVERY_MANA_TRIGGER_PERCENT));
    if !health_low && !mana_low {
        return None;
    }
    crate::economy::inventory::observed_backpack_items(&snapshot.state.inventory)
        .filter_map(|instance| {
            let metadata = snapshot.state.inventory.item_metadata.get(&instance.item)?;
            let [food, drink, _, _, _] = recovery_supply_usable_mask(snapshot, metadata);
            let kind = if health_low && food {
                PlayerRecoveryKind::Food
            } else if mana_low && drink {
                PlayerRecoveryKind::Drink
            } else {
                return None;
            };
            Some((
                metadata.required_level,
                metadata.item_level,
                PlayerRecoveryItem {
                    kind,
                    item: instance.item,
                    item_guid: instance.guid,
                    backpack_slot: instance.backpack_slot,
                    spell: metadata.use_spell_id,
                    player,
                },
            ))
        })
        // Known item tier is a proxy, not an invented health/mana amount.
        .max_by_key(|(level, item_level, item)| {
            (
                item.kind == PlayerRecoveryKind::Food,
                *level,
                *item_level,
                std::cmp::Reverse((item.backpack_slot, item.item_guid)),
            )
        })
        .map(|(_, _, item)| item)
}

/// Return the old recovery completion threshold for this resource.
pub fn player_recovery_target_reached(
    kind: PlayerRecoveryKind,
    current: u32,
    maximum: u32,
) -> bool {
    let target = match kind {
        PlayerRecoveryKind::Food => PLAYER_RECOVERY_HEALTH_TARGET_PERCENT,
        PlayerRecoveryKind::Drink => PLAYER_RECOVERY_MANA_TARGET_PERCENT,
    };
    whole_percent(current, maximum).is_some_and(|percent| percent >= u64::from(target))
}

pub fn equipment_needs_repair(condition: wow_state::inventory::EquipmentCondition) -> bool {
    condition.observed
        && (condition.broken_items > 0
            || condition
                .lowest_durability_percent
                .is_some_and(|percent| percent < REPAIR_DURABILITY_THRESHOLD_PERCENT))
}

/// AzerothCore WotLK uses bit 0x10 for trainer service and bit 0x40 to mark a
/// profession trainer. Both bits must be present (0x50); 0x40 alone is not a trainer.
pub fn is_profession_trainer_flags(flags: u32) -> bool {
    flags & 0x50 == 0x50
}

fn catalog() -> &'static Catalog {
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("../../data/buff-families.json"))
            .expect("embedded buff catalog must parse")
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MaintenanceDecision {
    Satisfied,
    Cast {
        family: String,
        spell: u32,
        target: EntityId,
    },
    SummonPet {
        spell: u32,
        player: EntityId,
    },
    EquipItem {
        item: u32,
        item_guid: EntityId,
        destination_slot: u8,
        player: EntityId,
    },
    UseItemInstance {
        item: u32,
        item_guid: EntityId,
        backpack_slot: u8,
        spell: u32,
        target: EntityId,
    },
    CastOnItem {
        spell: u32,
        item_guid: EntityId,
    },
    UseItemOnItem {
        item: u32,
        item_guid: EntityId,
        backpack_slot: u8,
        spell: u32,
        target_item_guid: EntityId,
    },
    VendorList {
        vendor: EntityId,
    },
    VendorBuy {
        vendor: EntityId,
        item: u32,
        slot: u32,
        lots: u32,
    },
    GearVendorList {
        vendor: EntityId,
    },
    GearVendorBuy {
        vendor: EntityId,
        item: u32,
        slot: u32,
    },
    RecoveryVendorBuy {
        vendor: EntityId,
        item: u32,
        slot: u32,
        lots: u32,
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
    QueryItem {
        item: u32,
    },
    PetReaction {
        pet: EntityId,
        reaction: u8,
    },
    PetAutocast {
        pet: EntityId,
        spell: u32,
        enabled: bool,
    },
    Deferred {
        family: String,
        reason: &'static str,
    },
}

pub fn decide_next(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
    include_party: bool,
) -> MaintenanceDecision {
    decide_next_with_nearby_services(snapshot, retry_after, now, include_party, None, None, true)
}

pub fn decide_next_with_nearby_vendor(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
    include_party: bool,
    nearby_sell_vendor: Option<EntityId>,
) -> MaintenanceDecision {
    decide_next_with_nearby_services(
        snapshot,
        retry_after,
        now,
        include_party,
        nearby_sell_vendor,
        None,
        true,
    )
}

pub fn decide_next_with_nearby_services(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
    include_party: bool,
    nearby_sell_vendor: Option<EntityId>,
    nearby_class_trainer: Option<EntityId>,
    can_spend_warlock_shards: bool,
) -> MaintenanceDecision {
    decide_next_with_vendor_context(
        snapshot,
        retry_after,
        now,
        include_party,
        NearbyVendorContext {
            sell: nearby_sell_vendor,
            gear: nearby_sell_vendor,
        },
        nearby_class_trainer,
        can_spend_warlock_shards,
    )
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NearbyVendorContext {
    pub sell: Option<EntityId>,
    pub gear: Option<EntityId>,
}

pub fn decide_next_with_vendor_context(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
    include_party: bool,
    nearby_vendors: NearbyVendorContext,
    nearby_class_trainer: Option<EntityId>,
    can_spend_warlock_shards: bool,
) -> MaintenanceDecision {
    let training = class_training(snapshot, retry_after, now, nearby_class_trainer, |_| true);
    decide_next_with_class_training(
        snapshot,
        retry_after,
        now,
        include_party,
        nearby_vendors,
        training,
        can_spend_warlock_shards,
    )
}

/// The engine may supply a class decision filtered by its authoritative
/// purchase lifecycle. Keep all other maintenance priority in this selector.
pub fn decide_next_with_class_training(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
    include_party: bool,
    nearby_vendors: NearbyVendorContext,
    training: Option<MaintenanceDecision>,
    can_spend_warlock_shards: bool,
) -> MaintenanceDecision {
    let NearbyVendorContext {
        sell: nearby_sell_vendor,
        gear: nearby_gear_vendor,
    } = nearby_vendors;
    let Some(class_id) = snapshot.state.capabilities.class_id else {
        return MaintenanceDecision::Deferred {
            family: "player_class".into(),
            reason: "class_not_authoritative",
        };
    };
    let Some(player_raw) = snapshot.state.session.character_guid else {
        return MaintenanceDecision::Deferred {
            family: "player".into(),
            reason: "player_guid_not_authoritative",
        };
    };
    let player = EntityId(player_raw);
    if !snapshot.state.session.in_world {
        return MaintenanceDecision::Deferred {
            family: "session".into(),
            reason: "not_in_world",
        };
    }
    if !snapshot.state.auras.by_entity.contains_key(&player) {
        return MaintenanceDecision::Deferred {
            family: "auras".into(),
            reason: "player_auras_not_authoritative",
        };
    }
    if snapshot
        .state
        .entities
        .0
        .get(&player)
        .is_some_and(wow_state::entities::EntityState::is_dead)
    {
        return MaintenanceDecision::Deferred {
            family: "life".into(),
            reason: "player_dead",
        };
    }
    if snapshot.state.control.mover.is_some() {
        return MaintenanceDecision::Deferred {
            family: "control".into(),
            reason: "controlled_mover_active",
        };
    }
    if snapshot.state.position.moving {
        return MaintenanceDecision::Deferred {
            family: "movement".into(),
            reason: "player_moving",
        };
    }
    if battle_stance_missing(snapshot, player)
        && snapshot
            .state
            .capabilities
            .spells
            .contains(&BATTLE_STANCE_SPELL)
        && let Some(decision @ MaintenanceDecision::Cast { .. }) = cast_decision(
            snapshot,
            "battle_stance",
            BATTLE_STANCE_SPELL,
            player,
            retry_after,
            now,
        )
    {
        return decision;
    }
    if let Some(pet_decision) = hunter_pet_care(snapshot, player, retry_after, now) {
        return pet_decision;
    }
    if let Some(pet_decision) = death_knight_pet_care(snapshot, class_id, player, retry_after, now)
    {
        return pet_decision;
    }
    if let Some(pet_decision) =
        mage_water_elemental_care(snapshot, class_id, player, retry_after, now)
    {
        return pet_decision;
    }
    if let Some(pet_decision) = warlock_pet_care(snapshot, class_id, player, retry_after, now) {
        return pet_decision;
    }
    if let Some(pet_decision) = pet_setup(snapshot, retry_after, now) {
        return pet_decision;
    }
    if let Some(decision) =
        equipment_decision(snapshot, player, retry_after, now, nearby_gear_vendor)
        && (matches!(decision, MaintenanceDecision::EquipItem { .. })
            || training.is_none()
            || snapshot.state.group.lifecycle != GroupLifecycle::Solo
            || !snapshot.state.group.members.is_empty())
    {
        return decision;
    }
    if class_id == 7
        && let Some(decision) = shaman_weapon_imbue(snapshot, retry_after, now)
    {
        return decision;
    }
    if class_id == 4
        && let Some(decision) = rogue_weapon_poison(snapshot, retry_after, now)
    {
        return decision;
    }
    if class_id == 4
        && let Some(decision) = rogue_poison_restock(snapshot, retry_after, now, nearby_sell_vendor)
    {
        return decision;
    }
    if let Some(decision) = spell_reagent_restock(snapshot, retry_after, now, nearby_sell_vendor) {
        return decision;
    }
    if class_id == 8
        && let Some(decision) = mage_supplies(snapshot, player, retry_after, now)
    {
        return decision;
    }
    if class_id == 9
        && let Some(decision) =
            warlock_stones::decide(snapshot, player, retry_after, now, can_spend_warlock_shards)
    {
        return decision;
    }
    if gear_ready_for_recovery_purchase_with_context(
        snapshot,
        player,
        now,
        nearby_sell_vendor,
        nearby_gear_vendor,
    ) && let Some(decision) =
        recovery_supply_restock(snapshot, retry_after, now, nearby_sell_vendor)
    {
        return decision;
    }
    if let Some(decision) =
        ranged_ammo_maintenance(snapshot, retry_after, now, nearby_sell_vendor, player)
    {
        return decision;
    }
    let player_position = snapshot
        .state
        .entities
        .0
        .get(&player)
        .and_then(|entity| entity.position)
        .or(snapshot.state.position.player);

    let solo = snapshot.state.group.lifecycle == GroupLifecycle::Solo
        && snapshot.state.group.members.is_empty();
    let mut first_deferred = None;
    for family in catalog()
        .policies
        .iter()
        .filter(|policy| policy.class_id == class_id)
    {
        let Some(desired) = eligible_buff_family(snapshot, player, family) else {
            continue;
        };
        let spell = desired.spell;
        if !has_same_or_better(snapshot, player, family, desired.strength) {
            let Some(decision) =
                cast_decision(snapshot, &family.family, spell, player, retry_after, now)
            else {
                continue;
            };
            // A spell cooldown can mask a global cooldown or an active cast.
            if solo
                && matches!(
                    decision,
                    MaintenanceDecision::Deferred {
                        reason: SPELL_COOLDOWN,
                        ..
                    }
                )
                && crate::combat::readiness::check_shared_cast_readiness(
                    snapshot,
                    spell,
                    Millis::wall_clock_now().0,
                )
                .is_ok()
            {
                first_deferred.get_or_insert(decision);
                continue;
            }
            return decision;
        }
        if include_party && family.party {
            for member in crate::group::state::online_members_except(snapshot, Some(player)) {
                if !snapshot.state.auras.by_entity.contains_key(&member) {
                    continue;
                }
                if !party_member_nearby(snapshot, player_position, member) {
                    continue;
                }
                // Unknown target level permits only ranks safe even at level one.
                let target_level = snapshot
                    .state
                    .entities
                    .0
                    .get(&member)
                    .and_then(|e| e.level)
                    .unwrap_or(1);
                let Some(recipient) = highest_known_matching(snapshot, family, |r| {
                    r.min_target_level.is_some_and(|min| min <= target_level)
                }) else {
                    continue;
                };
                if has_same_or_better(snapshot, member, family, recipient.strength) {
                    continue;
                }
                if let Some(decision) = cast_decision(
                    snapshot,
                    &family.family,
                    recipient.spell,
                    member,
                    retry_after,
                    now,
                ) {
                    return decision;
                }
            }
        }
    }
    if let Some(decision) = training {
        return decision;
    }
    first_deferred.unwrap_or(MaintenanceDecision::Satisfied)
}

/// Reuse the ordinary gear and supply selectors for a bounded nearby vendor
/// visit. The caller still checks the observed vendor and stationary work.
pub fn nearby_vendor_maintenance_decision(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
    vendor: EntityId,
) -> Option<MaintenanceDecision> {
    nearby_vendor_maintenance_decision_with_gear(snapshot, retry_after, now, vendor, Some(vendor))
}

pub fn nearby_vendor_maintenance_decision_with_gear(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
    vendor: EntityId,
    gear_vendor: Option<EntityId>,
) -> Option<MaintenanceDecision> {
    let player = EntityId(snapshot.state.session.character_guid?);
    let class = snapshot.state.capabilities.class_id?;
    let inventory = &snapshot.state.inventory;
    if !snapshot.state.session.in_world
        || !inventory.instances_authoritative
        || !inventory.money_authoritative
        || !inventory.free_slots_authoritative
        || inventory.free_slots == 0
        || inventory.trade.open
        || !crate::safety::player_can_do_stationary_work(snapshot)
        || snapshot
            .state
            .entities
            .0
            .get(&player)
            .is_none_or(|unit| unit.is_dead() || unit.in_combat() != Some(false))
    {
        return None;
    }
    if let Some(decision) = equipment_decision(snapshot, player, retry_after, now, gear_vendor) {
        return Some(decision);
    }
    if class == 4
        && let Some(decision) = rogue_poison_restock(snapshot, retry_after, now, Some(vendor))
    {
        return Some(decision);
    }
    if let Some(decision) = spell_reagent_restock(snapshot, retry_after, now, Some(vendor)) {
        return Some(decision);
    }
    if gear_ready_for_recovery_purchase_with_context(
        snapshot,
        player,
        now,
        Some(vendor),
        gear_vendor,
    ) && let Some(decision) = recovery_supply_restock(snapshot, retry_after, now, Some(vendor))
    {
        return Some(decision);
    }
    ranged_ammo_maintenance(snapshot, retry_after, now, Some(vendor), player)
}

pub fn is_vendor_maintenance_decision(decision: &MaintenanceDecision) -> bool {
    matches!(
        decision,
        MaintenanceDecision::VendorList { .. }
            | MaintenanceDecision::VendorBuy { .. }
            | MaintenanceDecision::GearVendorList { .. }
            | MaintenanceDecision::GearVendorBuy { .. }
            | MaintenanceDecision::RecoveryVendorBuy { .. }
            | MaintenanceDecision::QueryItem { .. }
    )
}

/// Only a live, friendly/nonhostile, interactable class service is actionable.
pub fn observed_class_trainer_entity(entity: &wow_state::entities::EntityState) -> bool {
    entity.kind == wow_state::entities::EntityKind::Unit
        && entity.interactable
        && !entity.is_dead()
        && !entity.hostile
        && entity.npc_flags.is_some_and(is_class_trainer_flags)
}

pub fn nearby_observed_class_trainer(snapshot: &Snapshot, trainer: EntityId) -> bool {
    snapshot
        .state
        .position
        .player
        .zip(snapshot.state.entities.0.get(&trainer))
        .is_some_and(|(pose, entity)| {
            observed_class_trainer_entity(entity)
                && crate::interaction::is_nearby_interactable_unit(entity, pose, 5.)
        })
}

pub fn class_training(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
    nearby_trainer: Option<EntityId>,
    allowed: impl Fn(u32) -> bool,
) -> Option<MaintenanceDecision> {
    let trainer = nearby_trainer?;
    if !nearby_observed_class_trainer(snapshot, trainer) {
        return None;
    }
    let list_matches = snapshot.state.trainer.trainer == Some(trainer);
    if !list_matches {
        return (!retry_after.contains(&(0, trainer)))
            .then_some(MaintenanceDecision::TrainerList { trainer });
    }
    if snapshot.state.trainer.trainer_type != Some(0) {
        return None;
    }
    if retry_after.contains(&(u32::MAX, trainer)) {
        return None;
    }
    let money = class_training_authoritative_money(snapshot)?;
    let player_level = class_training_player_level(snapshot)?;
    let mut offers = snapshot
        .state
        .trainer
        .offers
        .iter()
        .filter(|offer| {
            allowed(offer.spell)
                && class_training_offer_is_eligible(snapshot, offer, player_level)
                && class_training_required_budget(offer, player_level) <= money
                && !retry_after.contains(&(offer.spell, trainer))
        })
        .collect::<Vec<_>>();
    offers.sort_by_key(|offer| {
        (
            std::cmp::Reverse(offer.required_level),
            offer.cost_copper,
            offer.spell,
        )
    });
    offers.first().map(|offer| MaintenanceDecision::TrainerBuy {
        trainer,
        spell: offer.spell,
    })
}

pub fn class_training_has_eligible_offer(snapshot: &Snapshot) -> bool {
    if snapshot.state.trainer.trainer_type != Some(0) {
        return false;
    }
    let Some(player_level) = class_training_player_level(snapshot) else {
        return false;
    };
    snapshot
        .state
        .trainer
        .offers
        .iter()
        .any(|offer| class_training_offer_is_eligible(snapshot, offer, player_level))
}

pub fn class_training_has_affordable_offer(snapshot: &Snapshot) -> bool {
    class_training_authoritative_money(snapshot)
        .zip(class_training_minimum_budget(snapshot))
        .is_some_and(|(money, budget)| money >= budget)
}

fn class_training_authoritative_money(snapshot: &Snapshot) -> Option<u64> {
    let state = &snapshot.state;
    (state.session.in_world && !state.desync.suspect && state.inventory.money_authoritative)
        .then_some(state.inventory.money)
}

/// Maximum character level exempt from the class-training cash reserve.
pub const CLASS_TRAINING_NO_RESERVE_MAX_LEVEL: u32 = 9;

/// Required copper budget to buy a class-trainer offer:
/// - Levels 1–9: actual trainer price only (no minimum money reserve).
/// - Level 10+: trainer price plus `MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER`.
pub fn class_training_required_budget(
    offer: &wow_state::trainer::TrainerSpellOffer,
    player_level: u32,
) -> u64 {
    let cost = u64::from(offer.cost_copper);
    if (1..=CLASS_TRAINING_NO_RESERVE_MAX_LEVEL).contains(&player_level) {
        cost
    } else {
        cost.saturating_add(wow_domain::MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER)
    }
}

/// Cheapest currently learnable class spell, using the level-appropriate reserve rule.
pub fn class_training_minimum_budget(snapshot: &Snapshot) -> Option<u64> {
    class_training_minimum_budget_matching(snapshot, |_| true)
}

pub fn class_training_minimum_budget_matching(
    snapshot: &Snapshot,
    allowed: impl Fn(u32) -> bool,
) -> Option<u64> {
    if snapshot.state.trainer.trainer_type != Some(0) {
        return None;
    }
    let player_level = class_training_player_level(snapshot)?;
    snapshot
        .state
        .trainer
        .offers
        .iter()
        .filter(|offer| {
            allowed(offer.spell) && class_training_offer_is_eligible(snapshot, offer, player_level)
        })
        .map(|offer| class_training_required_budget(offer, player_level))
        .min()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClassTrainingStatus {
    TrainerUnknown,
    TrainerListUnknown,
    TrainerTypeUnknown,
    NotClassTrainer,
    PlayerLevelUnknown,
    Observed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClassTrainingOfferStatus {
    Known,
    Eligible,
    SkillUnknown,
    NotEligible,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ClassTrainingOfferReport {
    pub spell: u32,
    pub status: ClassTrainingOfferStatus,
    pub cost_copper: u32,
    pub required_level: u8,
    pub required_skill_line: u32,
    pub required_skill_rank: u32,
    /// None when the offer isn't eligible or money has not been observed.
    pub affordable_with_reserve: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ClassTrainingReport {
    pub status: ClassTrainingStatus,
    pub trainer: Option<EntityId>,
    pub money_copper: Option<u64>,
    /// Absent until the current matching class trainer list can be evaluated.
    pub offers: Option<Vec<ClassTrainingOfferReport>>,
}

/// Explain currently observed training offers without proposing an action.
/// Only learned spells in the capability state count as confirmed; a trainer's
/// offer or purchase request is not proof that a spell was learned.
pub fn class_training_report(
    snapshot: &Snapshot,
    nearby_trainer: Option<EntityId>,
) -> ClassTrainingReport {
    let state = &snapshot.state;
    let mut report = ClassTrainingReport {
        status: ClassTrainingStatus::TrainerUnknown,
        trainer: None,
        money_copper: class_training_authoritative_money(snapshot),
        offers: None,
    };
    let Some(trainer) = nearby_trainer.filter(|id| {
        state.session.in_world
            && !state.desync.suspect
            && id.0 != 0
            && state.entities.0.get(id).is_some_and(|entity| {
                entity.kind == wow_state::entities::EntityKind::Unit
                    && entity.interactable
                    && entity.npc_flags.is_some_and(is_class_trainer_flags)
            })
    }) else {
        return report;
    };
    report.trainer = Some(trainer);
    if state.trainer.trainer != Some(trainer) {
        report.status = ClassTrainingStatus::TrainerListUnknown;
        return report;
    }
    match state.trainer.trainer_type {
        None => {
            report.status = ClassTrainingStatus::TrainerTypeUnknown;
            return report;
        }
        Some(0) => {}
        Some(_) => {
            report.status = ClassTrainingStatus::NotClassTrainer;
            return report;
        }
    }
    let Some(level) = class_training_player_level(snapshot).filter(|&level| level > 0) else {
        report.status = ClassTrainingStatus::PlayerLevelUnknown;
        return report;
    };
    let mut offers: Vec<_> = state
        .trainer
        .offers
        .iter()
        .map(|offer| {
            let status = if offer.spell != 0 && state.capabilities.spells.contains(&offer.spell) {
                ClassTrainingOfferStatus::Known
            } else if class_training_offer_is_eligible(snapshot, offer, level) {
                ClassTrainingOfferStatus::Eligible
            } else if offer.usable == 0
                && offer.spell != 0
                && u32::from(offer.required_level) <= level
                && offer.required_skill_line != 0
                && !state.professions.known
            {
                ClassTrainingOfferStatus::SkillUnknown
            } else {
                ClassTrainingOfferStatus::NotEligible
            };
            let affordable_with_reserve = (status == ClassTrainingOfferStatus::Eligible)
                .then_some(report.money_copper)
                .flatten()
                .map(|money| money >= class_training_required_budget(offer, level));
            ClassTrainingOfferReport {
                spell: offer.spell,
                status,
                cost_copper: offer.cost_copper,
                required_level: offer.required_level,
                required_skill_line: offer.required_skill_line,
                required_skill_rank: offer.required_skill_rank,
                affordable_with_reserve,
            }
        })
        .collect();
    offers.sort_by_key(|offer| {
        (
            std::cmp::Reverse(offer.required_level),
            offer.cost_copper,
            offer.spell,
        )
    });
    report.status = ClassTrainingStatus::Observed;
    report.offers = Some(offers);
    report
}

fn class_training_player_level(snapshot: &Snapshot) -> Option<u32> {
    snapshot
        .state
        .session
        .character_guid
        .map(EntityId)
        .and_then(|player| snapshot.state.entities.0.get(&player))
        .and_then(|player| player.level)
}

fn class_training_offer_is_eligible(
    snapshot: &Snapshot,
    offer: &wow_state::trainer::TrainerSpellOffer,
    player_level: u32,
) -> bool {
    offer.usable == 0
        && offer.spell != 0
        && u32::from(offer.required_level) <= player_level
        && !snapshot.state.capabilities.spells.contains(&offer.spell)
        && (offer.required_skill_line == 0
            || (snapshot.state.professions.known
                && u32::from(snapshot.state.professions.skill(offer.required_skill_line))
                    >= offer.required_skill_rank))
}

pub fn is_class_trainer_flags(flags: u32) -> bool {
    flags & 0x20 != 0 || (flags & 0x10 != 0 && flags & 0x40 == 0)
}

/// Keep the Mage's old ten item reserve using current inventory and spell state.
fn mage_supplies(
    snapshot: &Snapshot,
    player: EntityId,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
) -> Option<MaintenanceDecision> {
    let (food, drink) = mage_food_and_drink(snapshot)?;
    let ready_spell = |needle: &str| {
        snapshot
            .state
            .capabilities
            .spells
            .iter()
            .filter_map(|spell| {
                let metadata = crate::combat::spells::metadata(*spell)?;
                let name = metadata.name.to_ascii_lowercase();
                (name.contains(needle) || name.contains("conjure refreshment")).then_some(*spell)
            })
            .filter(|spell| !retry_after.contains(&(*spell, player)))
            .filter(|spell| {
                crate::combat::readiness::check_spell_readiness(
                    snapshot,
                    *spell,
                    Some(player),
                    Millis::wall_clock_now().0,
                )
                .is_ok()
            })
            .max()
    };
    if drink < 10
        && crate::combat::consumables::observed_mana_resource(snapshot)
        && let Some(spell) = ready_spell("conjure water")
    {
        return Some(MaintenanceDecision::Cast {
            family: "mage_water".into(),
            spell,
            target: player,
        });
    }
    if food < 10
        && let Some(spell) = ready_spell("conjure food")
    {
        return Some(MaintenanceDecision::Cast {
            family: "mage_food".into(),
            spell,
            target: player,
        });
    }
    None
}

/// Return None until all backpack item templates are authoritative.
fn mage_food_and_drink(snapshot: &Snapshot) -> Option<(u32, u32)> {
    let counts = recovery_supply_counts(snapshot)?;
    Some((counts[0], counts[1]))
}

fn shaman_weapon_imbue(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
) -> Option<MaintenanceDecision> {
    let specialization = snapshot.state.capabilities.specialization_tree;
    let main_hand_names: &[&str] = match specialization {
        Some(0) => &["flametongue weapon"],
        Some(1) => &["windfury weapon", "flametongue weapon"],
        Some(2) => &["earthliving weapon", "flametongue weapon"],
        _ => &["flametongue weapon", "rockbiter weapon"],
    };
    let off_hand_names: &[&str] = if specialization == Some(1) {
        &["flametongue weapon"]
    } else {
        &[]
    };
    for (slot, names) in [(15, main_hand_names), (16, off_hand_names)] {
        let Some(item) = snapshot
            .state
            .inventory
            .equipped_item_instances
            .get(&slot)
            .filter(|item| item.temporary_enchanted == Some(false))
        else {
            continue;
        };
        for name in names {
            let spell = snapshot
                .state
                .capabilities
                .spells
                .iter()
                .filter_map(|spell| {
                    let metadata = crate::combat::spells::metadata(*spell)?;
                    metadata
                        .name
                        .to_ascii_lowercase()
                        .contains(name)
                        .then_some(*spell)
                })
                .filter(|spell| !retry_after.contains(&(*spell, item.guid)))
                .filter(|spell| {
                    crate::combat::readiness::check_spell_readiness(
                        snapshot,
                        *spell,
                        snapshot.state.session.character_guid.map(EntityId),
                        Millis::wall_clock_now().0,
                    )
                    .is_ok()
                })
                .max();
            if let Some(spell) = spell {
                return Some(MaintenanceDecision::CastOnItem {
                    spell,
                    item_guid: item.guid,
                });
            }
        }
    }
    None
}

fn rogue_weapon_poison(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
) -> Option<MaintenanceDecision> {
    // Keep the legacy PvE default behind this policy seam. Poison choice can
    // later vary by spec or user configuration without changing item actions.
    for (slot, family) in [(15, "instant poison"), (16, "deadly poison")] {
        let Some(weapon) = snapshot
            .state
            .inventory
            .equipped_item_instances
            .get(&slot)
            .filter(|weapon| weapon.temporary_enchanted == Some(false))
        else {
            continue;
        };
        let poison = snapshot
            .state
            .inventory
            .instances
            .values()
            .filter(|instance| instance.backpack_slot >= 23 && instance.count > 0)
            .filter_map(|instance| {
                let metadata = snapshot.state.inventory.item_metadata.get(&instance.item)?;
                let name = metadata.name.to_ascii_lowercase();
                let rank = poison_name_rank(&name, family)?;
                (metadata.item_class == 0 && metadata.subclass == 6 && metadata.use_spell_id != 0)
                    .then_some((rank, instance.item, instance, metadata.use_spell_id))
            })
            .max_by_key(|(rank, item, _, _)| (*rank, *item));
        let Some((_, item, instance, spell)) = poison else {
            continue;
        };
        if retry_after.contains(&(spell, weapon.guid)) {
            continue;
        }
        return Some(MaintenanceDecision::UseItemOnItem {
            item,
            item_guid: instance.guid,
            backpack_slot: instance.backpack_slot,
            spell,
            target_item_guid: weapon.guid,
        });
    }
    None
}

fn poison_name_rank(name: &str, family: &str) -> Option<u8> {
    let suffix = name.strip_prefix(family)?.trim();
    if suffix.is_empty() {
        return Some(1);
    }
    match suffix {
        "ii" => Some(2),
        "iii" => Some(3),
        "iv" => Some(4),
        "v" => Some(5),
        "vi" => Some(6),
        "vii" => Some(7),
        "viii" => Some(8),
        "ix" => Some(9),
        _ => None,
    }
}

fn can_spend_at_vendor(inventory: &wow_state::inventory::InventoryState) -> bool {
    copper_after_maintenance_reserve(inventory.money) > 0
}

fn rogue_poison_restock(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
    nearby_sell_vendor: Option<EntityId>,
) -> Option<MaintenanceDecision> {
    const MINIMUM_POISON_COUNT: u32 = 5;
    let main_count = poison_count(snapshot, "instant poison");
    let off_count = poison_count(snapshot, "deadly poison");
    if main_count >= MINIMUM_POISON_COUNT && off_count >= MINIMUM_POISON_COUNT {
        return None;
    }

    let vendor = nearby_sell_vendor?;
    if !can_spend_at_vendor(&snapshot.state.inventory) {
        return None;
    }
    if snapshot.state.inventory.vendor != Some(vendor) {
        if retry_after.contains(&(0, vendor)) {
            return None;
        }
        return Some(MaintenanceDecision::VendorList { vendor });
    }

    let inventory = snapshot
        .state
        .inventory
        .vendor_inventory
        .as_ref()
        .filter(|inventory| inventory.vendor == vendor);
    let Some(inventory) = inventory else {
        if retry_after.contains(&(0, vendor)) {
            return None;
        }
        return Some(MaintenanceDecision::VendorList { vendor });
    };

    if let Some(offer) = inventory
        .offers
        .iter()
        .take(4)
        .filter(|offer| offer.extended_cost == 0)
        .find(|offer| {
            !snapshot
                .state
                .inventory
                .item_metadata
                .contains_key(&offer.item)
                && !retry_after.contains(&(offer.item, EntityId(0)))
        })
    {
        return Some(MaintenanceDecision::QueryItem { item: offer.item });
    }

    let level = snapshot
        .state
        .session
        .character_guid
        .map(EntityId)
        .and_then(|player| snapshot.state.entities.0.get(&player))
        .and_then(|player| player.level)
        .unwrap_or(0);
    let class_id = u32::from(snapshot.state.capabilities.class_id.unwrap_or_default());
    let spendable = copper_after_maintenance_reserve(snapshot.state.inventory.money);
    let mut needed = [("instant poison", main_count), ("deadly poison", off_count)];
    needed.sort_by_key(|(_, count)| *count);
    for (family, count) in needed {
        if count >= MINIMUM_POISON_COUNT {
            continue;
        }
        let candidate = inventory
            .offers
            .iter()
            .filter(|offer| standard_lot_affordable(offer, spendable))
            .filter(|_| !retry_after.contains(&(u32::MAX, vendor)))
            .filter_map(|offer| {
                let metadata = snapshot.state.inventory.item_metadata.get(&offer.item)?;
                let rank = poison_name_rank(&metadata.name.to_ascii_lowercase(), family)?;
                let class_allowed = metadata.allowable_class == 0
                    || metadata.allowable_class == u32::MAX
                    || ((1..=32).contains(&class_id)
                        && metadata.allowable_class & (1 << (class_id - 1)) != 0);
                (metadata.item_class == 0
                    && metadata.subclass == 6
                    && metadata.required_level <= level
                    && class_allowed)
                    .then_some((rank, metadata.required_level, offer.item, offer))
            })
            .max_by_key(|(rank, required_level, item, _)| (*rank, *required_level, *item));
        if let Some((_, _, item, offer)) = candidate {
            return Some(MaintenanceDecision::VendorBuy {
                vendor,
                item,
                slot: offer.slot,
                lots: wow_domain::MAX_MAINTENANCE_VENDOR_BUY_LOTS,
            });
        }
    }
    None
}

/// Refill known combat and class-utility spell reagents from an already nearby vendor.
fn spell_reagent_restock(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
    nearby_vendor: Option<EntityId>,
) -> Option<MaintenanceDecision> {
    const SOLO_USES: u32 = 5;
    const GROUP_USES: u32 = 10;

    let mut per_item = BTreeMap::<u32, u32>::new();
    for spell_id in &snapshot.state.capabilities.spells {
        let Some(spell) = crate::combat::spells::metadata(*spell_id) else {
            continue;
        };
        let spell_name = spell.name.to_ascii_lowercase();
        let automated_utility = spell.cost.base > 0
            || spell.cost.per_level > 0
            || spell.cost.percent > 0
            || spell.cost.per_second > 0
            || spell.cost.per_second_per_level > 0
            || spell.cost.use_all_power
            || spell.attack_spell
            || [
                "reincarnation",
                "soulstone",
                "ritual",
                "portal",
                "teleport",
                "rebirth",
                "divine intervention",
            ]
            .iter()
            .any(|needle| spell_name.contains(needle));
        if !automated_utility {
            continue;
        }
        for (item, count) in crate::combat::spells::reagent_item_counts([*spell_id]) {
            if item == SOUL_SHARD {
                continue;
            }
            per_item
                .entry(item)
                .and_modify(|existing| *existing = (*existing).max(count))
                .or_insert(count);
        }
    }
    if per_item.is_empty() {
        return None;
    }

    let grouped = snapshot.state.group.lifecycle != GroupLifecycle::Solo
        || !snapshot.state.group.members.is_empty();
    let desired_uses = if grouped { GROUP_USES } else { SOLO_USES };
    let mut low_reagents = per_item
        .into_iter()
        .map(|(item, per_cast)| {
            let count = snapshot.state.inventory.count(item);
            (item, per_cast, count, per_cast.saturating_mul(desired_uses))
        })
        .filter(|(_, _, count, target)| count < target)
        .collect::<Vec<_>>();
    low_reagents.sort_by_key(|(item, per_cast, count, _)| {
        (*count >= per_cast.saturating_mul(SOLO_USES), *count, *item)
    });
    if low_reagents.is_empty() {
        return None;
    }
    let vendor = nearby_vendor?;
    let inventory = &snapshot.state.inventory;
    if !can_spend_at_vendor(inventory) {
        return None;
    }
    let offers = inventory
        .vendor_inventory
        .as_ref()
        .filter(|offers| offers.vendor == vendor);
    if inventory.vendor != Some(vendor) || offers.is_none() {
        if retry_after.contains(&(0, vendor)) {
            return None;
        }
        return Some(MaintenanceDecision::VendorList { vendor });
    }
    let offers = offers?;
    for (item, _, _, _) in &low_reagents {
        if !inventory.item_metadata.contains_key(item)
            && offers
                .offers
                .iter()
                .any(|offer| offer.item == *item && !retry_after.contains(&(*item, EntityId(0))))
        {
            return Some(MaintenanceDecision::QueryItem { item: *item });
        }
    }
    if retry_after.contains(&(u32::MAX, vendor)) {
        return None;
    }
    let spendable = copper_after_maintenance_reserve(inventory.money);
    let offer = low_reagents
        .iter()
        .flat_map(|(item, _, _, _)| {
            offers
                .offers
                .iter()
                .filter(move |offer| offer.item == *item)
        })
        .filter(|offer| inventory.item_metadata.contains_key(&offer.item))
        .filter(|offer| standard_lot_affordable(offer, spendable))
        .min_by_key(|offer| (offer.price_copper, offer.slot))?;
    Some(MaintenanceDecision::RecoveryVendorBuy {
        vendor,
        item: offer.item,
        slot: offer.slot,
        lots: wow_domain::MAX_MAINTENANCE_VENDOR_BUY_LOTS,
    })
}

fn poison_count(snapshot: &Snapshot, family: &str) -> u32 {
    snapshot
        .state
        .inventory
        .instances
        .values()
        .filter(|instance| {
            crate::economy::bank::BACKPACK_SLOT_RANGE.contains(&instance.backpack_slot)
                && instance.count > 0
        })
        .filter_map(|instance| {
            let metadata = snapshot.state.inventory.item_metadata.get(&instance.item)?;
            (metadata.item_class == 0
                && metadata.subclass == 6
                && poison_name_rank(&metadata.name.to_ascii_lowercase(), family).is_some())
            .then_some(instance.count)
        })
        .fold(0_u32, u32::saturating_add)
}

const RANGED_EQUIPMENT_SLOT: u8 = 17;

fn equipped_ranged_template(
    snapshot: &Snapshot,
) -> Option<&wow_state::inventory::ItemTemplateMetadata> {
    let inventory = &snapshot.state.inventory;
    if !inventory.equipment_slots_authoritative {
        return None;
    }
    let item = inventory
        .equipped_items
        .get(&RANGED_EQUIPMENT_SLOT)
        .filter(|item| **item != 0)?;
    inventory.item_metadata.get(item)
}

fn ranged_ammo_maintenance(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
    nearby_vendor: Option<EntityId>,
    player: EntityId,
) -> Option<MaintenanceDecision> {
    let inventory = &snapshot.state.inventory;
    if !inventory.equipment_slots_authoritative || !inventory.instances_authoritative {
        return None;
    }
    let ranged_item = *inventory.equipped_items.get(&RANGED_EQUIPMENT_SLOT)?;
    if ranged_item == 0 {
        return None;
    }
    let Some(ranged) = inventory.item_metadata.get(&ranged_item) else {
        return (!retry_after.contains(&(ranged_item, EntityId(0))))
            .then_some(MaintenanceDecision::QueryItem { item: ranged_item });
    };
    if ranged.ammo_type == 0 || ranged.delay_ms == 0 {
        return None;
    }
    snapshot.state.entities.0.get(&player)?.level?;

    // Unknown bag templates can hide compatible ammo, so wait until the
    // authoritative inventory snapshot is fully classified before restocking.
    if let Some(instance) = inventory
        .instances
        .values()
        .filter(|instance| instance.backpack_slot >= 23 && instance.count > 0)
        .find(|instance| !inventory.item_metadata.contains_key(&instance.item))
    {
        return (!retry_after.contains(&(instance.item, EntityId(0)))).then_some(
            MaintenanceDecision::QueryItem {
                item: instance.item,
            },
        );
    }

    let compatible = |item: u32| ranged_ammo_item_is_compatible(snapshot, item);
    let current_count = inventory
        .instances
        .values()
        .filter(|instance| instance.backpack_slot >= 23 && compatible(instance.item))
        .map(|instance| instance.count)
        .fold(0_u32, u32::saturating_add);
    let (_, target_count) = ranged_ammo_target_counts(ranged.delay_ms)?;

    if current_count < target_count
        && can_spend_at_vendor(inventory)
        && let Some(vendor) = nearby_vendor
    {
        let offers = inventory
            .vendor_inventory
            .as_ref()
            .filter(|offers| offers.vendor == vendor);
        if inventory.vendor != Some(vendor) || offers.is_none() {
            if !retry_after.contains(&(0, vendor)) {
                return Some(MaintenanceDecision::VendorList { vendor });
            }
        } else if let Some(offers) = offers {
            if let Some(offer) = offers.offers.iter().find(|offer| {
                offer.extended_cost == 0
                    && offer.buy_count > 0
                    && !inventory.item_metadata.contains_key(&offer.item)
                    && !retry_after.contains(&(offer.item, EntityId(0)))
            }) {
                return Some(MaintenanceDecision::QueryItem { item: offer.item });
            }
            if !retry_after.contains(&(u32::MAX, vendor)) {
                let spendable = copper_after_maintenance_reserve(inventory.money);
                if let Some(offer) = offers
                    .offers
                    .iter()
                    .filter(|offer| standard_lot_affordable(offer, spendable))
                    .filter(|offer| compatible(offer.item))
                    .min_by_key(|offer| (offer.price_copper, offer.slot))
                {
                    return Some(MaintenanceDecision::RecoveryVendorBuy {
                        vendor,
                        item: offer.item,
                        slot: offer.slot,
                        lots: wow_domain::MAX_MAINTENANCE_VENDOR_BUY_LOTS,
                    });
                }
            }
        }
    }

    // The protocol has no reliable selected-ammo observation. Use a long
    // per-item retry bound and only send after an authoritative bag snapshot
    // proves that the compatible projectile stack exists.
    if current_count > 0
        && let Some(item) = inventory
            .instances
            .values()
            .filter(|instance| instance.backpack_slot >= 23 && instance.count > 0)
            .filter(|instance| compatible(instance.item))
            .max_by_key(|instance| (instance.count, std::cmp::Reverse(instance.item)))
            .map(|instance| instance.item)
        && !retry_after.contains(&(item, player))
    {
        return Some(MaintenanceDecision::SetAmmo { item });
    }
    None
}

fn ranged_ammo_target_counts(delay_ms: u32) -> Option<(u32, u32)> {
    if delay_ms == 0 {
        return None;
    }
    let shots_per_minute = 60_000_u32.checked_div(delay_ms)?.max(1);
    let minimum = shots_per_minute.saturating_mul(5);
    let target = minimum.max(shots_per_minute.saturating_mul(15));
    Some((minimum, target))
}

/// Return whether authoritative item templates prove the item is usable with
/// the currently equipped ranged weapon.
pub fn ranged_ammo_item_is_compatible(snapshot: &Snapshot, item: u32) -> bool {
    let inventory = &snapshot.state.inventory;
    let Some(ranged) = equipped_ranged_template(snapshot) else {
        return false;
    };
    let Some(metadata) = inventory.item_metadata.get(&item) else {
        return false;
    };
    let Some(level) = snapshot
        .state
        .session
        .character_guid
        .map(EntityId)
        .and_then(|player| snapshot.state.entities.0.get(&player))
        .and_then(|entity| entity.level)
    else {
        return false;
    };
    let Some(class) = snapshot.state.capabilities.class_id else {
        return false;
    };
    metadata.item_class == 6
        && ranged.ammo_type != 0
        && ranged.delay_ms != 0
        && metadata.subclass == ranged.ammo_type
        && metadata.required_level <= level
        && (metadata.allowable_class == 0
            || metadata.allowable_class == u32::MAX
            || ((1..=32).contains(&class) && metadata.allowable_class & (1 << (class - 1)) != 0))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct RecoveryKinds {
    food: bool,
    drink: bool,
    bandage: bool,
    health_potion: bool,
    mana_potion: bool,
}

fn recovery_kinds(metadata: &wow_state::inventory::ItemTemplateMetadata) -> RecoveryKinds {
    if metadata.item_class != 0 || metadata.use_spell_id == 0 {
        return RecoveryKinds::default();
    }
    match metadata.subclass {
        7 => RecoveryKinds {
            bandage: true,
            ..Default::default()
        },
        5 => {
            const DRINK_TERMS: &[&str] =
                &["water", "drink", "milk", "juice", "nectar", "dew", "cider"];
            const FOOD_TERMS: &[&str] = &[
                "food",
                "bread",
                "biscuit",
                "jerky",
                "meat",
                "fish",
                "cheese",
                "mild",
                "cheddar",
                "swiss",
                "gouda",
                "muffin",
                "rye",
                "pumpernickel",
                "sourdough",
                "roll",
                "cake",
                "pie",
                "apple",
                "melon",
                "banana",
                "berry",
                "mushroom",
                "boar",
                "ham",
                "steak",
                "rib",
                "sausage",
                "egg",
                "stew",
                "soup",
                "crab",
                "clam",
                "lobster",
                "mackerel",
                "snapper",
                "trout",
                "salmon",
                "mutton",
                "venison",
                "poultry",
                "turkey",
                "haunch",
            ];
            let name = metadata.name.to_ascii_lowercase();
            let dual = name.contains("refreshment") || name.contains("strudel");
            let tea = name
                .split(|c: char| !c.is_alphanumeric())
                .any(|word| word == "tea");
            let is_drink = dual || tea || DRINK_TERMS.iter().any(|term| name.contains(term));
            let is_food = dual || (!is_drink && FOOD_TERMS.iter().any(|term| name.contains(term)));
            RecoveryKinds {
                food: is_food,
                drink: is_drink,
                ..Default::default()
            }
        }
        1 => {
            let potion = crate::combat::consumables::potion_kinds(metadata);
            RecoveryKinds {
                health_potion: potion.health,
                mana_potion: potion.mana,
                ..Default::default()
            }
        }
        _ => RecoveryKinds::default(),
    }
}

/// Ordered category mask: food, drink, bandage, health potion, mana potion.
pub(crate) fn recovery_supply_kind_mask(
    metadata: &wow_state::inventory::ItemTemplateMetadata,
) -> [bool; 5] {
    let kinds = recovery_kinds(metadata);
    [
        kinds.food,
        kinds.drink,
        kinds.bandage,
        kinds.health_potion,
        kinds.mana_potion,
    ]
}

/// Reserve ownership uses the same class categories as automatic restock.
/// Keep a larger health reserve for sale decisions than the purchase floor.
pub(crate) fn recovery_supply_reserve_targets(snapshot: &Snapshot) -> Option<[u32; 5]> {
    let mana = crate::combat::consumables::class_uses_mana(snapshot)?;
    Some([
        10,
        if mana { 10 } else { 0 },
        0,
        5,
        if mana { 3 } else { 0 },
    ])
}

fn recovery_player_requirements_known(snapshot: &Snapshot) -> bool {
    crate::combat::consumables::class_uses_mana(snapshot).is_some()
        && snapshot
            .state
            .session
            .character_guid
            .map(EntityId)
            .and_then(|player| crate::gear::player_level(snapshot, player))
            .is_some_and(|level| level > 0)
}

pub(crate) fn recovery_supply_usable_mask(
    snapshot: &Snapshot,
    metadata: &wow_state::inventory::ItemTemplateMetadata,
) -> [bool; 5] {
    if !recovery_player_requirements_known(snapshot)
        || !crate::combat::consumables::consumable_usable(snapshot, metadata)
    {
        return [false; 5];
    }
    let [food, drink, _, health, mana] = recovery_supply_kind_mask(metadata);
    let mana_resource = crate::combat::consumables::observed_mana_resource(snapshot);
    // Bandage skill and recently-bandaged eligibility are not available to
    // automatic use. Retain manually owned bandages but do not purchase them.
    [
        food,
        drink && mana_resource,
        false,
        health,
        mana && mana_resource,
    ]
}

/// Recheck metadata and actual resource eligibility when a purchase is sent.
pub fn recovery_supply_item_is_eligible(
    snapshot: &Snapshot,
    metadata: &wow_state::inventory::ItemTemplateMetadata,
) -> bool {
    recovery_supply_usable_mask(snapshot, metadata)
        .into_iter()
        .any(|usable| usable)
}

fn recovery_supply_counts(snapshot: &Snapshot) -> Option<[u32; 5]> {
    let inventory = &snapshot.state.inventory;
    if !inventory.instances_authoritative {
        return None;
    }
    let mut counts = [0_u32; 5];
    for instance in crate::economy::inventory::observed_backpack_items(inventory) {
        let metadata = inventory.item_metadata.get(&instance.item)?;
        for (count, usable) in counts
            .iter_mut()
            .zip(recovery_supply_usable_mask(snapshot, metadata))
        {
            if usable {
                *count = count.saturating_add(instance.count);
            }
        }
    }
    Some(counts)
}

fn recovery_supply_restock(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
    nearby_vendor: Option<EntityId>,
) -> Option<MaintenanceDecision> {
    let inventory = &snapshot.state.inventory;
    if !inventory.money_authoritative || !recovery_player_requirements_known(snapshot) {
        return None;
    }
    let mage_conjures_recovery = snapshot.state.capabilities.class_id == Some(8);
    let counts = recovery_supply_counts(snapshot)?;
    let mut targets = recovery_supply_reserve_targets(snapshot)?;
    // Preserve the established three-potion purchase floor. Sales preserve
    // five health potions, so the two policies cannot create a buy/sell loop.
    targets[3] = 3;
    if mage_conjures_recovery {
        targets[0] = 0;
        targets[1] = 0;
    }
    if !crate::combat::consumables::observed_mana_resource(snapshot) {
        targets[1] = 0;
        targets[4] = 0;
    }
    let low_kinds: Vec<_> = targets
        .into_iter()
        .zip(counts)
        .enumerate()
        .filter_map(|(index, (target, count))| (count < target).then_some(index))
        .collect();
    if low_kinds.is_empty() {
        return None;
    }
    let vendor = nearby_vendor?;
    if !can_spend_at_vendor(inventory) {
        return None;
    }
    let offer_list = inventory
        .vendor_inventory
        .as_ref()
        .filter(|offers| offers.vendor == vendor);
    if inventory.vendor != Some(vendor) || offer_list.is_none() {
        return (!retry_after.contains(&(0, vendor)))
            .then_some(MaintenanceDecision::VendorList { vendor });
    }
    let offer_list = offer_list?;
    if let Some(offer) = offer_list.offers.iter().find(|offer| {
        offer.extended_cost == 0
            && offer.buy_count > 0
            && !inventory.item_metadata.contains_key(&offer.item)
            && !retry_after.contains(&(offer.item, EntityId(0)))
    }) {
        return Some(MaintenanceDecision::QueryItem { item: offer.item });
    }
    if retry_after.contains(&(u32::MAX, vendor)) {
        return None;
    }
    let spendable = copper_after_maintenance_reserve(inventory.money);
    for index in low_kinds {
        let candidate = offer_list
            .offers
            .iter()
            .filter(|offer| standard_lot_affordable(offer, spendable))
            .filter_map(|offer| {
                let metadata = inventory.item_metadata.get(&offer.item)?;
                recovery_supply_usable_mask(snapshot, metadata)[index].then_some((
                    metadata.required_level,
                    metadata.item_level,
                    offer.item,
                    offer,
                ))
            })
            .max_by_key(|(required_level, item_level, item, _)| {
                (*required_level, *item_level, *item)
            });
        if let Some((_, _, item, offer)) = candidate {
            return Some(MaintenanceDecision::RecoveryVendorBuy {
                vendor,
                item,
                slot: offer.slot,
                lots: wow_domain::MAX_MAINTENANCE_VENDOR_BUY_LOTS,
            });
        }
    }
    None
}

/// Apply the old pet defaults after SMSG_PET_SPELLS confirms a control bar.
fn pet_setup(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
) -> Option<MaintenanceDecision> {
    let pet = snapshot.state.pet.guid?;
    let reaction = snapshot.state.pet.reaction?;
    if reaction != 1 && !retry_after.contains(&(0, pet)) {
        return Some(MaintenanceDecision::PetReaction { pet, reaction: 1 });
    }
    let grouped = snapshot.state.group.lifecycle != GroupLifecycle::Solo
        || !snapshot.state.group.members.is_empty();
    const ALWAYS_MANUAL: &[u32] = &[
        1742, 24450, 24452, 24453, 47482, 19244, 19647, 19505, 19731, 19734, 19736, 27276, 27277,
        48011, 58867,
    ];
    const TAUNTS: &[u32] = &[2649, 3716, 17735, 33698];
    snapshot.state.pet.abilities.iter().find_map(|ability| {
        let current = ability.autocast?;
        let desired = if ALWAYS_MANUAL.contains(&ability.spell) {
            false
        } else if TAUNTS.contains(&ability.spell) {
            !grouped
        } else {
            true
        };
        (current != desired && !retry_after.contains(&(ability.spell, pet))).then_some(
            MaintenanceDecision::PetAutocast {
                pet,
                spell: ability.spell,
                enabled: desired,
            },
        )
    })
}

// Only rank candidates after eligibility, proficiency and budget checks.
fn fills_warrior_main_hand(snapshot: &Snapshot, slot: u8) -> bool {
    slot == 15 && crate::gear::unarmed_warrior(&snapshot.state)
}

fn equipment_decision(
    snapshot: &Snapshot,
    player: EntityId,
    retry: &BTreeSet<(u32, EntityId)>,
    now: Instant,
    vendor: Option<EntityId>,
) -> Option<MaintenanceDecision> {
    // Use a free upgrade before spending. Do not pay for a second weapon
    // while the selected one is waiting for a slot observation.
    if let Some(owned) = gear_upgrade(snapshot, player, retry, now) {
        return Some(owned);
    }
    let inv = &snapshot.state.inventory;

    if crate::gear::unarmed_warrior(&snapshot.state)
        && inv.instances.values().any(|i| {
            crate::gear::backpack_equip_candidate(inv, i)
                && retry.contains(&(i.item, player))
                && inv
                    .item_metadata
                    .get(&i.item)
                    .is_some_and(|m| crate::gear::destination_slots(m).contains(&15))
        })
    {
        return None;
    }
    gear_vendor_upgrade(snapshot, player, retry, now, vendor)
}

/// Discretionary recovery purchases follow the same observed gear policy.
/// A deferred action is not evidence that a known usable upgrade has been handled.
fn gear_ready_for_recovery_purchase(
    snapshot: &Snapshot,
    player: EntityId,
    now: Instant,
    vendor: Option<EntityId>,
) -> bool {
    gear_ready_for_recovery_purchase_inner(snapshot, player, now, vendor, vendor)
}

fn gear_ready_for_recovery_purchase_with_context(
    snapshot: &Snapshot,
    player: EntityId,
    now: Instant,
    vendor: Option<EntityId>,
    gear_vendor: Option<EntityId>,
) -> bool {
    if vendor == gear_vendor {
        gear_ready_for_recovery_purchase(snapshot, player, now, vendor)
    } else {
        gear_ready_for_recovery_purchase_inner(snapshot, player, now, vendor, gear_vendor)
    }
}

fn gear_ready_for_recovery_purchase_inner(
    snapshot: &Snapshot,
    player: EntityId,
    now: Instant,
    vendor: Option<EntityId>,
    gear_vendor: Option<EntityId>,
) -> bool {
    let inventory = &snapshot.state.inventory;
    let Some(vendor) = vendor else {
        return false;
    };
    let irrelevant_gear = nearby_low_level_vendor_affinity(snapshot, vendor)
        == Some(GearVendorAffinity::Irrelevant)
        || (low_level_gear_vendor_policy(snapshot) && gear_vendor != Some(vendor));
    inventory.money_authoritative
        && inventory.free_slots_authoritative
        && snapshot.state.capabilities.class_id.is_some()
        && crate::gear::player_level(snapshot, player).is_some()
        && vendor_gear_purchase_allowed(snapshot, player)
        && inventory
            .equipped_items
            .values()
            .all(|item| *item == 0 || inventory.item_metadata.contains_key(item))
        && (irrelevant_gear
            || (inventory.vendor == Some(vendor)
                && inventory
                    .vendor_inventory
                    .as_ref()
                    .is_some_and(|list| list.vendor == vendor)))
        && equipment_decision(
            snapshot,
            player,
            &BTreeSet::new(),
            now,
            if irrelevant_gear { None } else { Some(vendor) },
        )
        .is_none()
}

/// Reused for regular equipment maintenance and urgent full-bag relief.
pub fn empty_bag_slot_upgrade(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
) -> Option<MaintenanceDecision> {
    let inventory = &snapshot.state.inventory;
    if !snapshot.state.session.in_world
        || !inventory.instances_authoritative
        || !inventory.equipment_slots_authoritative
        || !crate::safety::player_can_do_stationary_work(snapshot)
    {
        return None;
    }
    let player = EntityId(snapshot.state.session.character_guid?);
    let level = snapshot.state.entities.0.get(&player)?.level?;
    let class = snapshot.state.capabilities.class_id?;
    if let Some(destination_slot) = (19u8..=22).find(|slot| {
        inventory
            .equipped_items
            .get(slot)
            .is_none_or(|item| *item == 0)
    }) && let Some(candidate) = inventory
        .instances
        .values()
        .filter(|instance| crate::gear::backpack_equip_candidate(inventory, instance))
        .filter_map(|instance| {
            let metadata = inventory.item_metadata.get(&instance.item)?;
            (crate::gear::container_can_equip(metadata, class, level.min(255) as u8)
                && !retry_after.contains(&(instance.item, player)))
            .then_some((metadata.container_slots, instance))
        })
        .max_by_key(|(slots, _)| *slots)
    {
        return Some(MaintenanceDecision::EquipItem {
            item: candidate.1.item,
            item_guid: candidate.1.guid,
            destination_slot,
            player,
        });
    }
    None
}

/// Select an eligible owned upgrade without starting a vendor transaction.
pub fn gear_upgrade(
    snapshot: &Snapshot,
    player: EntityId,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
) -> Option<MaintenanceDecision> {
    let inventory = &snapshot.state.inventory;
    if !inventory.equipment_slots_authoritative {
        return None;
    }
    snapshot.state.entities.0.get(&player)?.level?;
    snapshot.state.capabilities.class_id?;
    if let Some(bag) = empty_bag_slot_upgrade(snapshot, retry_after, now) {
        return Some(bag);
    }
    let mut best: Option<(f32, u32, EntityId, u8)> = None;
    for instance in inventory
        .instances
        .values()
        .filter(|instance| crate::gear::backpack_equip_candidate(inventory, instance))
    {
        let Some(metadata) = inventory.item_metadata.get(&instance.item) else {
            continue;
        };
        let Some((slot, delta)) = best_gear_destination(
            snapshot,
            player,
            metadata,
            crate::gear::UpgradePolicy::Owned,
        ) else {
            continue;
        };
        if retry_after.contains(&(instance.item, player)) {
            continue;
        }
        if best.as_ref().is_none_or(|(known, _, _, previous)| {
            (fills_warrior_main_hand(snapshot, slot), delta)
                > (fills_warrior_main_hand(snapshot, *previous), *known)
        }) {
            best = Some((delta, instance.item, instance.guid, slot));
        }
    }
    best.map(
        |(_, item, item_guid, destination_slot)| MaintenanceDecision::EquipItem {
            item,
            item_guid,
            destination_slot,
            player,
        },
    )
}

/// Return true when a nearby quest offer should preempt optional service work.
pub fn nearby_quest_offer(snapshot: &Snapshot, position: WorldPosition) -> bool {
    snapshot.state.quests.offers.values().any(|offer| {
        snapshot
            .state
            .entities
            .0
            .get(&offer.giver)
            .and_then(|entity| entity.position)
            .is_some_and(|giver| {
                giver.map == position.map
                    && giver.point.distance(position.point) <= QUEST_OFFER_PRIORITY_RADIUS_YARDS
            })
    })
}

/// Return whether optional gear buying still passes its shared safety gates.
pub fn vendor_gear_purchase_allowed(snapshot: &Snapshot, player: EntityId) -> bool {
    let inventory = &snapshot.state.inventory;
    let Some(position) = snapshot
        .state
        .control
        .active_position(snapshot.state.position.player)
    else {
        return false;
    };
    inventory.instances_authoritative
        && inventory.free_slots > 0
        && inventory.equipment_slots_authoritative
        && crate::safety::player_can_do_stationary_work(snapshot)
        && !snapshot
            .state
            .entities
            .0
            .get(&player)
            .and_then(wow_state::entities::EntityState::in_combat)
            .unwrap_or(false)
        && !nearby_quest_offer(snapshot, position)
}

fn already_owns_gear(inventory: &wow_state::inventory::InventoryState, item: u32) -> bool {
    inventory
        .equipped_items
        .values()
        .any(|&equipped| equipped == item)
        || inventory.items.get(&item).is_some_and(|&count| count > 0)
        || inventory
            .instances
            .values()
            .any(|row| row.item == item && row.count > 0)
}

/// Return the best valid equipment destination and score gain for a vendor item.
pub fn vendor_gear_upgrade_destination(snapshot: &Snapshot, item: u32) -> Option<(u8, f32)> {
    let player = snapshot.state.session.character_guid.map(EntityId)?;
    let inventory = &snapshot.state.inventory;
    // A failed or delayed equip must not turn a usable item already owned
    // into another purchase. Manual purchases use their own explicit policy.
    if already_owns_gear(inventory, item) {
        return None;
    }
    let metadata = inventory.item_metadata.get(&item)?;
    best_gear_destination(
        snapshot,
        player,
        metadata,
        crate::gear::UpgradePolicy::Vendor,
    )
}

/// Keep vendor gear spending within the legacy percentage cap and lane reserve.
pub fn vendor_gear_purchase_budget(money_copper: u64) -> u64 {
    copper_after_maintenance_reserve(money_copper).min(money_copper / 4)
}

/// Reserve kept while a level < 10 bot actively fills empty non-exempt gear slots.
pub const SUB_10_GEAR_RESERVE_COPPER: u64 = 100;

/// Budget for vendor gear purchases; levels `< 10` may spend above a 1-silver
/// reserve to fill empty non-exempt gear slots.
pub fn vendor_gear_purchase_budget_for_level(money_copper: u64, level: Option<u32>) -> u64 {
    let budget = if level.is_some_and(|lvl| lvl < 10) {
        money_copper.saturating_sub(SUB_10_GEAR_RESERVE_COPPER)
    } else {
        vendor_gear_purchase_budget(money_copper)
    };
    // The shared action validator requires the maintenance reserve for every
    // system purchase. Low-level gear may exceed the percentage cap, but not
    // that reserve. Use the same effective budget for hints and actual quotes.
    budget.min(copper_after_maintenance_reserve(money_copper))
}

fn best_gear_destination(
    snapshot: &Snapshot,
    player: EntityId,
    metadata: &wow_state::inventory::ItemTemplateMetadata,
    policy: crate::gear::UpgradePolicy,
) -> Option<(u8, f32)> {
    let comparison = crate::gear::best_slot(snapshot, player, metadata, Some(policy))?;
    let level = crate::gear::player_level(snapshot, player);
    let sub_10_fill = matches!(policy, crate::gear::UpgradePolicy::Vendor)
        && comparison.is_vacant_sub_10_fillable(level);
    (comparison.qualifies(policy) || sub_10_fill).then(|| (comparison.slot, comparison.gain()))
}

/// Buy an optional gear upgrade only from a current nearby seller and within a small wallet cap.
/// Separate discretionary quote deferral from vendor-open deferral,
/// so bag sales, repairs, and essential supplies can remain eligible.
pub const SOLO_GEAR_PRICE_CHECK_RETRY_KEY: u32 = u32::MAX - 1;

/// Advisory low-level discretionary gear relevance. An unknown quote or
/// unresolved stock template is not evidence of incompatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum GearVendorAffinity {
    Irrelevant,
    Unknown,
    Compatible,
    PreferredBodyArmor,
    NeededMainHand,
}

/// Only solo sub-10 gear selection uses advisory stock preferences.
pub fn low_level_gear_vendor_policy(snapshot: &Snapshot) -> bool {
    snapshot.state.group.lifecycle == GroupLifecycle::Solo
        && snapshot.state.capabilities.class_id.is_some()
        && snapshot
            .state
            .session
            .character_guid
            .map(EntityId)
            .and_then(|player| crate::gear::player_level(snapshot, player))
            .is_some_and(|level| level < 10)
}

/// Exact quote maintenance uses the same owned-upgrade and purchase selector.
pub fn nearby_gear_quote_decision(
    snapshot: &Snapshot,
    retry: &BTreeSet<(u32, EntityId)>,
    now: Instant,
    vendor: EntityId,
) -> Option<MaintenanceDecision> {
    let player = EntityId(snapshot.state.session.character_guid?);
    equipment_decision(snapshot, player, retry, now, Some(vendor))
}

/// A current matching vendor list always overrides base-SQL hints. Hints
/// only guide the next quote; they cannot authorize a purchase.
pub fn low_level_gear_vendor_affinity(
    snapshot: &Snapshot,
    entry: u32,
    vendor: Option<EntityId>,
) -> Option<GearVendorAffinity> {
    use GearVendorAffinity::*;
    let state = &snapshot.state;
    if state.group.lifecycle != GroupLifecycle::Solo {
        return None;
    }
    let player = EntityId(state.session.character_guid?);
    let class = state.capabilities.class_id?;
    let level = crate::gear::player_level(snapshot, player)?;
    if level >= 10 {
        return None;
    }
    let level = level as u8;
    let inventory = &state.inventory;
    if !inventory.money_authoritative || !inventory.equipment_slots_authoritative {
        return Some(Unknown);
    }
    let budget = vendor_gear_purchase_budget_for_level(inventory.money, Some(u32::from(level)));
    if budget == 0 {
        return Some(Irrelevant);
    }
    let baseline_known = inventory
        .equipped_items
        .values()
        .all(|item| *item == 0 || inventory.item_metadata.contains_key(item));
    let rank = |metadata: &wow_state::inventory::ItemTemplateMetadata, slot: u8| {
        if fills_warrior_main_hand(snapshot, slot) {
            NeededMainHand
        } else if crate::gear::preferred_body_armor(metadata, class, level) {
            PreferredBodyArmor
        } else {
            Compatible
        }
    };
    let blocker_rank = |metadata: &wow_state::inventory::ItemTemplateMetadata| {
        crate::gear::equipment_blocker(state, metadata, class, level).map(|reason| {
            if reason == "proficiency_unobserved" {
                Unknown
            } else {
                Irrelevant
            }
        })
    };
    let observed_rank = |item, metadata: &wow_state::inventory::ItemTemplateMetadata| {
        if let Some(blocked) = blocker_rank(metadata) {
            return blocked;
        }
        if baseline_known {
            vendor_gear_upgrade_destination(snapshot, item)
                .map_or(Irrelevant, |(slot, _)| rank(metadata, slot))
        } else if crate::gear::player_can_use(metadata, class, level)
            && !crate::gear::destination_slots(metadata).is_empty()
        {
            Unknown
        } else {
            Irrelevant
        }
    };
    if let Some(vendor) = vendor
        && let Some(list) = inventory
            .vendor_inventory
            .as_ref()
            .filter(|list| list.vendor == vendor && inventory.vendor == Some(vendor))
    {
        return Some(
            list.offers
                .iter()
                .filter(|offer| {
                    offer.buy_count == 1
                        && standard_lot_affordable(offer, budget)
                        && !already_owns_gear(inventory, offer.item)
                })
                .map(|offer| {
                    inventory
                        .item_metadata
                        .get(&offer.item)
                        .map_or(Unknown, |metadata| observed_rank(offer.item, metadata))
                })
                .max()
                .unwrap_or(Irrelevant),
        );
    }
    let Some(stock) =
        wow_infra::world_knowledge::embedded_azerothcore_catalog().vendor_gear_stock(entry)
    else {
        return Some(Unknown);
    };
    Some(
        stock
            .iter()
            .filter(|hint| {
                hint.buy_count == 1
                    && standard_lot_affordable(
                        &wow_state::inventory::VendorOffer {
                            item: hint.item_id,
                            price_copper: hint.price_copper,
                            buy_count: hint.buy_count,
                            extended_cost: hint.extended_cost,
                            ..Default::default()
                        },
                        budget,
                    )
                    && !already_owns_gear(inventory, hint.item_id)
            })
            .map(|hint| {
                if let Some(metadata) = inventory.item_metadata.get(&hint.item_id) {
                    return observed_rank(hint.item_id, metadata);
                }
                let metadata = wow_state::inventory::ItemTemplateMetadata {
                    item_class: hint.item_class,
                    subclass: hint.subclass,
                    inventory_type: hint.inventory_type,
                    allowable_class: hint.allowable_class,
                    required_level: hint.required_level,
                    ..Default::default()
                };
                if let Some(blocked) = blocker_rank(&metadata) {
                    return blocked;
                }
                crate::gear::destination_slots(&metadata)
                    .iter()
                    .copied()
                    .filter(|slot| crate::gear::equipment_slot_allowed(state, &metadata, *slot))
                    .map(|slot| rank(&metadata, slot))
                    .max()
                    .unwrap_or(Irrelevant)
            })
            .max()
            .unwrap_or(Irrelevant),
    )
}

fn nearby_low_level_vendor_affinity(
    snapshot: &Snapshot,
    vendor: EntityId,
) -> Option<GearVendorAffinity> {
    let entry = snapshot.state.entities.0.get(&vendor)?.entry;
    low_level_gear_vendor_affinity(snapshot, entry, Some(vendor))
}

fn gear_vendor_upgrade(
    snapshot: &Snapshot,
    player: EntityId,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
    nearby_vendor: Option<EntityId>,
) -> Option<MaintenanceDecision> {
    let inventory = &snapshot.state.inventory;
    let vendor = nearby_vendor?;
    if nearby_low_level_vendor_affinity(snapshot, vendor) == Some(GearVendorAffinity::Irrelevant) {
        return None;
    }
    if !vendor_gear_purchase_allowed(snapshot, player) {
        return None;
    }
    let solo = snapshot.state.group.lifecycle == GroupLifecycle::Solo;
    if solo && (!inventory.money_authoritative || !inventory.free_slots_authoritative) {
        return None;
    }
    let money = inventory.money;
    let budget =
        vendor_gear_purchase_budget_for_level(money, crate::gear::player_level(snapshot, player));
    if budget == 0 {
        return None;
    }

    // Only the exact low-level quote path may act on a newly observed list
    // while its open-request deferral remains. Preserve ordinary eligibility.
    if !low_level_gear_vendor_policy(snapshot) && retry_after.contains(&(0, vendor)) {
        return None;
    }
    let offers = inventory
        .vendor_inventory
        .as_ref()
        .filter(|offers| offers.vendor == vendor && inventory.vendor == Some(vendor));
    let Some(offers) = offers else {
        if retry_after.contains(&(0, vendor)) {
            return None;
        }
        if solo && retry_after.contains(&(SOLO_GEAR_PRICE_CHECK_RETRY_KEY, vendor)) {
            return None;
        }
        return Some(MaintenanceDecision::GearVendorList { vendor });
    };
    let affordable_gear_lot = |offer: &wow_state::inventory::VendorOffer| {
        offer.buy_count == 1 && standard_lot_affordable(offer, budget)
    };
    if let Some(offer) = offers.offers.iter().find(|offer| {
        affordable_gear_lot(offer)
            && !inventory.item_metadata.contains_key(&offer.item)
            && !retry_after.contains(&(offer.item, EntityId(0)))
    }) {
        return Some(MaintenanceDecision::QueryItem { item: offer.item });
    }

    if retry_after.contains(&(u32::MAX, vendor)) {
        return None;
    }
    offers
        .offers
        .iter()
        .filter(|offer| affordable_gear_lot(offer))
        .filter_map(|offer| {
            let (destination_slot, score_delta) =
                vendor_gear_upgrade_destination(snapshot, offer.item)?;
            Some((
                score_delta,
                offer.price_copper,
                offer.item,
                offer.slot,
                destination_slot,
            ))
        })
        .max_by(|left, right| {
            fills_warrior_main_hand(snapshot, left.4)
                .cmp(&fills_warrior_main_hand(snapshot, right.4))
                .then_with(|| left.0.total_cmp(&right.0))
                .then_with(|| right.1.cmp(&left.1))
                .then_with(|| right.2.cmp(&left.2))
        })
        .map(|(_, _, item, slot, _)| MaintenanceDecision::GearVendorBuy { vendor, item, slot })
}

const HUNTER_CALL_PET: u32 = 883;
const HUNTER_REVIVE_PET: u32 = 982;

pub fn is_hunter_pet_recovery_spell(spell: u32) -> bool {
    matches!(spell, HUNTER_CALL_PET | HUNTER_REVIVE_PET)
}

/// Reuse the same decision for planning and dispatch: only restore a known
/// missing pet or a visibly dead controlled Unit in a safe stationary window.
pub fn ready_hunter_pet_recovery(
    snapshot: &Snapshot,
    player: EntityId,
    now_ms: u64,
) -> Option<u32> {
    let state = &snapshot.state;
    if state.capabilities.class_id != Some(3)
        || state.desync.suspect
        || !state.pet.control_known
        || !state.auras.by_entity.contains_key(&player)
        || !companion_recovery_window_is_safe(snapshot, player)
    {
        return None;
    }
    let spell = match state.pet.guid {
        None => HUNTER_CALL_PET,
        Some(pet) => {
            let entity = crate::combat::pets::observed_controlled_pet(snapshot, player, pet)?;
            if !entity
                .health
                .is_some_and(|(current, max)| current == 0 && max > 0)
                || !entity.position.is_some_and(|position| {
                    position.point.is_finite()
                        && Some(position.map) == state.position.player.map(|owner| owner.map)
                })
            {
                return None;
            }
            HUNTER_REVIVE_PET
        }
    };
    crate::combat::readiness::check_spell_readiness(snapshot, spell, Some(player), now_ms).ok()?;
    Some(spell)
}

fn hunter_pet_care(
    snapshot: &Snapshot,
    player: EntityId,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
) -> Option<MaintenanceDecision> {
    let spell = ready_hunter_pet_recovery(snapshot, player, Millis::wall_clock_now().0)?;
    if retry_after.contains(&(spell, player)) {
        return None;
    }
    Some(MaintenanceDecision::Cast {
        family: if spell == HUNTER_CALL_PET {
            "call_pet"
        } else {
            "revive_pet"
        }
        .into(),
        spell,
        target: player,
    })
}

/// Confirm the stationary, threat-free window shared by companion recovery.
/// Independent observed ownership can contradict the control bar; an empty
/// bar must not cause us to replace an already observed living companion.
fn companion_recovery_window_is_safe(snapshot: &Snapshot, player: EntityId) -> bool {
    use wow_state::entities::EntityKind;

    let state = &snapshot.state;
    let Some(position) = state.position.player.filter(|p| p.point.is_finite()) else {
        return false;
    };
    let Some(caster) = state.entities.0.get(&player) else {
        return false;
    };
    state.session.in_world
        && state.session.character_guid == Some(player.0)
        && crate::safety::player_can_do_stationary_work(snapshot)
        && caster.health.is_some_and(|(health, _)| health > 0)
        && caster.in_combat() == Some(false)
        && caster.mounted() == Some(false)
        && !state
            .auras
            .has_any(player, &[wow_state::life::GHOST_AURA_SPELL_ID])
        && crate::combat::engagement::attackers(snapshot).is_empty()
        && !state.entities.0.values().any(|entity| {
            if entity.is_dead() {
                return false;
            }
            if entity.kind == EntityKind::Unit && entity.summoned_by == Some(player) {
                return true;
            }
            entity.hostile
                && matches!(entity.kind, EntityKind::Unit | EntityKind::Player)
                && entity.position.is_some_and(|enemy| {
                    enemy.map == position.map && enemy.point.distance(position.point) <= 18.0
                })
        })
}

/// Confirm a safe stationary window and missing (or visibly dead) demon.
/// A pet GUID without a visible unit is not proof of death or absence.
pub fn warlock_companion_recovery_is_safe(snapshot: &Snapshot, player: EntityId) -> bool {
    let state = &snapshot.state;
    state.capabilities.class_id == Some(9)
        && state.pet.has_active_pet(&state.entities) == Some(false)
        && companion_recovery_window_is_safe(snapshot, player)
}

pub fn select_confirmed_warlock_summon(
    snapshot: &Snapshot,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
) -> Option<(u32, EntityId)> {
    let player = EntityId(snapshot.state.session.character_guid?);
    if !warlock_companion_recovery_is_safe(snapshot, player) {
        return None;
    }
    match warlock_pet_care(snapshot, 9, player, retry_after, now)? {
        MaintenanceDecision::SummonPet { spell, player } => Some((spell, player)),
        _ => None,
    }
}

/// Restore an absent or dead Warlock demon before ordinary buffs.
fn warlock_pet_care(
    snapshot: &Snapshot,
    class_id: u8,
    player: EntityId,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
) -> Option<MaintenanceDecision> {
    if class_id != 9 {
        return None;
    }
    if let Some(pet) = snapshot.state.pet.guid {
        let entity = snapshot.state.entities.0.get(&pet)?;
        if !entity.is_dead() {
            return None;
        }
    }

    if WARLOCK_PET_SUMMONS
        .iter()
        .any(|spell| retry_after.contains(&(*spell, player)))
    {
        return None;
    }

    let spell = preferred_warlock_demon_spells(snapshot)
        .iter()
        .find(|spell| {
            snapshot.state.capabilities.spells.contains(spell)
                && crate::combat::readiness::check_spell_readiness(
                    snapshot,
                    **spell,
                    None,
                    Millis::wall_clock_now().0,
                )
                .is_ok()
        })?;

    Some(MaintenanceDecision::SummonPet {
        spell: *spell,
        player,
    })
}

const WARLOCK_PET_SUMMONS: [u32; 5] = [688, 697, 712, 691, 30146];
const DEATH_KNIGHT_PERSISTENT_PET: u32 = 46584;

pub fn is_warlock_persistent_demon_summon(spell: u32) -> bool {
    WARLOCK_PET_SUMMONS.contains(&spell)
}

pub fn is_persistent_pet_summon(spell: u32) -> bool {
    is_warlock_persistent_demon_summon(spell)
        || spell == DEATH_KNIGHT_PERSISTENT_PET
        || spell == MAGE_WATER_ELEMENTAL_SPELL
}

/// Restore a Death Knight's permanent ghoul only with Master of Ghouls.
fn death_knight_pet_care(
    snapshot: &Snapshot,
    class_id: u8,
    player: EntityId,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
) -> Option<MaintenanceDecision> {
    if class_id != 6
        || !snapshot
            .state
            .capabilities
            .active_talents
            .iter()
            .any(|talent| talent.talent_id == 1984)
        || !snapshot
            .state
            .capabilities
            .spells
            .contains(&DEATH_KNIGHT_PERSISTENT_PET)
    {
        return None;
    }
    persistent_pet_summon(
        snapshot,
        player,
        DEATH_KNIGHT_PERSISTENT_PET,
        retry_after,
        now,
    )
}

/// Restore the Eternal Water elemental only when its glyph is proven active.
fn mage_water_elemental_care(
    snapshot: &Snapshot,
    class_id: u8,
    player: EntityId,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
) -> Option<MaintenanceDecision> {
    if class_id != 8
        || !snapshot
            .state
            .capabilities
            .spells
            .contains(&MAGE_WATER_ELEMENTAL_SPELL)
        || !crate::glyphs::has_active_spell(snapshot, ETERNAL_WATER_GLYPH_SPELL)?
    {
        return None;
    }
    persistent_pet_summon(
        snapshot,
        player,
        MAGE_WATER_ELEMENTAL_SPELL,
        retry_after,
        now,
    )
}

fn persistent_pet_summon(
    snapshot: &Snapshot,
    player: EntityId,
    spell: u32,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
) -> Option<MaintenanceDecision> {
    if let Some(pet) = snapshot.state.pet.guid {
        let entity = snapshot.state.entities.0.get(&pet)?;
        if !entity.is_dead() {
            return None;
        }
    }
    if retry_after.contains(&(spell, player)) {
        return None;
    }
    crate::combat::readiness::check_spell_readiness(
        snapshot,
        spell,
        None,
        Millis::wall_clock_now().0,
    )
    .ok()?;
    Some(MaintenanceDecision::SummonPet { spell, player })
}

fn preferred_warlock_demon_spells(snapshot: &Snapshot) -> &'static [u32] {
    const DEMONOLOGY: &[u32] = &[30146, 697, 688];
    const DESTRUCTION: &[u32] = &[688, 691];
    const AFFLICTION_GROUP: &[u32] = &[691, 688];
    const AFFLICTION_SOLO: &[u32] = &[697, 688];
    const UNKNOWN_SPEC: &[u32] = &[688, 697];
    let grouped = snapshot.state.group.lifecycle != GroupLifecycle::Solo
        || !snapshot.state.group.members.is_empty();
    match snapshot.state.capabilities.specialization_tree {
        Some(1) => DEMONOLOGY,
        Some(2) => DESTRUCTION,
        Some(0) if grouped => AFFLICTION_GROUP,
        Some(0) => AFFLICTION_SOLO,
        _ => UNKNOWN_SPEC,
    }
}

pub const BATTLE_STANCE_SPELL: u32 = 2457;

pub fn battle_stance_missing(snapshot: &Snapshot, player: EntityId) -> bool {
    let state = &snapshot.state;
    state.session.in_world
        && state.session.character_guid == Some(player.0)
        && state.capabilities.class_id == Some(1)
        && crate::safety::player_can_do_stationary_work(snapshot)
        && state.auras.by_entity.contains_key(&player)
        && !state
            .auras
            .has_any(player, &[BATTLE_STANCE_SPELL, 71, 2458])
        && state.entities.0.get(&player).is_some_and(|entity| {
            entity.shapeshift_form == Some(0)
                && entity.in_combat() == Some(false)
                && entity.health.is_some_and(|(current, _)| current > 0)
        })
}

/// Stock SpellInfo::GetSpellSpecific classifies these Hunter family bits as
/// mutually exclusive aspects. Use that classification, not aura names or
/// the current spellbook, so manually selected aspects are always preserved.
fn is_hunter_aspect(spell: u32) -> bool {
    const HUNTER_SPELL_FAMILY: u32 = 9;
    const ASPECT_FLAGS: [u32; 3] = [0x0038_0000, 0x0044_0000, 0x0000_1010];
    crate::combat::spells::metadata(spell).is_some_and(|spell| {
        spell.spell_family == HUNTER_SPELL_FAMILY
            && spell
                .family_flags
                .into_iter()
                .zip(ASPECT_FLAGS)
                .any(|(flags, mask)| flags & mask != 0)
    })
}

const HUNTER_RANGED_ASPECT_FAMILY: &str = "aspect_of_the_hawk";

/// Fill a confirmed missing aspect for a ranged Hunter; never upgrade,
/// replace, or cycle an active aspect. Out-of-combat maintenance only.
fn hunter_ranged_aspect_can_fill_empty_slot(snapshot: &Snapshot, player: EntityId) -> bool {
    let state = &snapshot.state;
    if !state.session.in_world
        || state.session.character_guid != Some(player.0)
        || state.capabilities.class_id != Some(3)
        || state.desync.suspect
        || !crate::safety::player_can_do_stationary_work(snapshot)
        || !state.auras.full_snapshot_revision.contains_key(&player)
        || state
            .auras
            .has_any(player, &[wow_state::life::GHOST_AURA_SPELL_ID])
    {
        return false;
    }
    let Some(unit) = state.entities.0.get(&player) else {
        return false;
    };
    let mana_sufficient = unit.power_type == Some(0)
        && unit.power.is_some_and(|(mana, max)| {
            mana <= max
                && whole_percent(mana, max)
                    .is_some_and(|pct| pct > u64::from(PLAYER_RECOVERY_MANA_TRIGGER_PERCENT))
        });
    if unit.in_combat() != Some(false)
        || unit.mounted() != Some(false)
        || !unit
            .health
            .is_some_and(|(health, max)| 0 < health && health <= max)
        || !mana_sufficient
        || !state
            .auras
            .by_entity
            .get(&player)
            .is_some_and(|auras| auras.values().all(|aura| !is_hunter_aspect(aura.spell)))
        || !crate::combat::engagement::attackers(snapshot).is_empty()
    {
        return false;
    }
    equipped_ranged_template(snapshot).is_some_and(|weapon| {
        // Bows, guns, and crossbows are the stock Hunter ranged weapon subclasses.
        weapon.item_class == 2 && matches!(weapon.subclass, 2 | 3 | 18) && weapon.delay_ms > 0
    })
}

/// Recheck an automatic Hawk/Dragonhawk request against the current state.
/// None leaves maintenance of every unrelated spell on its existing path.
pub fn hunter_ranged_aspect_maintenance_ready(
    snapshot: &Snapshot,
    player: EntityId,
    spell: u32,
    now_ms: u64,
) -> Option<bool> {
    let is_default_aspect = catalog().policies.iter().any(|family| {
        family.family == HUNTER_RANGED_ASPECT_FAMILY
            && family.spells.iter().any(|rank| rank.spell == spell)
    });
    is_default_aspect.then(|| {
        hunter_ranged_aspect_can_fill_empty_slot(snapshot, player)
            && crate::combat::readiness::check_spell_readiness(
                snapshot,
                spell,
                Some(player),
                now_ms,
            )
            .is_ok()
    })
}

fn cast_decision(
    snapshot: &Snapshot,
    family: &str,
    spell: u32,
    target: EntityId,
    retry_after: &BTreeSet<(u32, EntityId)>,
    _now: Instant,
) -> Option<MaintenanceDecision> {
    if retry_after.contains(&(spell, target)) {
        return None;
    }
    if let Err(reason) = crate::combat::readiness::check_spell_readiness(
        snapshot,
        spell,
        Some(target),
        Millis::wall_clock_now().0,
    ) {
        return Some(MaintenanceDecision::Deferred {
            family: family.to_owned(),
            reason: readiness_reason(reason),
        });
    }
    Some(MaintenanceDecision::Cast {
        family: family.to_owned(),
        spell,
        target,
    })
}

const SPELL_COOLDOWN: &str = "spell_cooldown";

fn readiness_reason(reason: crate::combat::readiness::SpellUnavailableReason) -> &'static str {
    use crate::combat::readiness::SpellUnavailableReason::*;
    match reason {
        Unknown => "spell_unknown",
        UnknownMetadata => "spell_metadata_unknown",
        UnknownState => "required_state_unknown",
        WrongClass => "spell_wrong_class",
        Cooldown => SPELL_COOLDOWN,
        GlobalCooldown => "global_cooldown",
        CastInProgress => "cast_in_progress",
        InsufficientPower => "insufficient_power",
        InsufficientRunes => "insufficient_runes",
        MissingComboPoints => "missing_combo_points",
        MissingReagent => "missing_reagent",
        MissingEquipment => "missing_equipment",
        RequirementNotMet => "spell_requirement_not_met",
        UnsupportedRequirement => "spell_requirement_unsupported",
        TargetNotAuthoritative => "target_not_authoritative",
        NotInWorld => "not_in_world",
    }
}

fn highest_known<'a>(snapshot: &Snapshot, family: &'a BuffFamilyPolicy) -> Option<&'a RankedSpell> {
    highest_known_matching(snapshot, family, |_| true)
}

/// Only the server's exact rank chain, never the broader mutually satisfying buff family.
pub fn verified_lower_party_buff_rank(requested: u32, actual: u32) -> bool {
    catalog().policies.iter().filter(|p| p.party).any(|p| {
        let Some(request) = p.spells.iter().find(|s| s.spell == requested) else {
            return false;
        };
        request.chain_root.is_some()
            && p.spells.iter().any(|s| {
                s.spell == actual && s.chain_root == request.chain_root && s.rank < request.rank
            })
    })
}

fn highest_known_matching<'a>(
    snapshot: &Snapshot,
    family: &'a BuffFamilyPolicy,
    eligible: impl Fn(&RankedSpell) -> bool,
) -> Option<&'a RankedSpell> {
    family
        .spells
        .iter()
        .filter(|s| eligible(s))
        .filter(|ranked| snapshot.state.capabilities.spells.contains(&ranked.spell))
        .max_by_key(|ranked| (ranked.strength, ranked.level, ranked.rank, ranked.spell))
}

fn eligible_buff_family<'a>(
    snapshot: &Snapshot,
    player: EntityId,
    family: &'a BuffFamilyPolicy,
) -> Option<&'a RankedSpell> {
    if (family.family == HUNTER_RANGED_ASPECT_FAMILY
        && !hunter_ranged_aspect_can_fill_empty_slot(snapshot, player))
        || (family.confirmed_self && !confirmed_self_buff_context(snapshot, player, family))
    {
        return None;
    }
    highest_known(snapshot, family)
}

/// Membership in the shared routine buff catalog, not a pet/supply/manual action.
pub fn routine_self_family_spell(snapshot: &Snapshot, spell: u32) -> bool {
    catalog().policies.iter().any(|family| {
        Some(family.class_id) == snapshot.state.capabilities.class_id
            && family.spells.iter().any(|rank| rank.spell == spell)
    })
}

/// Current actual aura evidence, including mutually exclusive manual alternatives.
pub fn routine_self_family_satisfied(snapshot: &Snapshot, player: EntityId, spell: u32) -> bool {
    catalog().policies.iter().any(|family| {
        Some(family.class_id) == snapshot.state.capabilities.class_id
            && family.spells.iter().any(|rank| {
                rank.spell == spell && has_same_or_better(snapshot, player, family, rank.strength)
            })
    })
}

/// Select only self-family work during an already started stationary maintenance
/// window. A finite observed transient wait is useful only if the candidate is
/// otherwise ready at its existing end time. Never authorize a send early.
pub fn self_family_continuation(
    snapshot: &Snapshot,
    player: EntityId,
    retry_after: &BTreeSet<(u32, EntityId)>,
    now: Instant,
    observed_ready_at_ms: Option<u64>,
) -> Option<MaintenanceDecision> {
    let state = &snapshot.state;
    let class = state.capabilities.class_id?;
    if !state.auras.full_snapshot_revision.contains_key(&player)
        || !state.auras.by_entity.contains_key(&player)
    {
        return None;
    }
    let mut waiting = None;
    for family in catalog()
        .policies
        .iter()
        .filter(|family| family.class_id == class)
    {
        let Some(desired) = eligible_buff_family(snapshot, player, family) else {
            continue;
        };
        if has_same_or_better(snapshot, player, family, desired.strength) {
            continue;
        }
        let Some(decision) = cast_decision(
            snapshot,
            &family.family,
            desired.spell,
            player,
            retry_after,
            now,
        ) else {
            continue;
        };
        match decision {
            MaintenanceDecision::Cast { .. } => return Some(decision),
            MaintenanceDecision::Deferred {
                reason: "global_cooldown" | "cast_in_progress",
                ..
            } if observed_ready_at_ms.is_some_and(|at| {
                crate::combat::readiness::check_spell_readiness(
                    snapshot,
                    desired.spell,
                    Some(player),
                    at,
                )
                .is_ok()
            }) =>
            {
                waiting.get_or_insert(decision);
            }
            _ => {}
        }
    }
    waiting
}

fn has_same_or_better(
    snapshot: &Snapshot,
    target: EntityId,
    family: &BuffFamilyPolicy,
    desired_strength: u32,
) -> bool {
    let active = snapshot.state.auras.spells(target);
    family
        .satisfying_auras
        .iter()
        .any(|spell| active.contains(spell))
        || family
            .spells
            .iter()
            .any(|ranked| active.contains(&ranked.spell) && ranked.strength >= desired_strength)
}

fn confirmed_self_buff_context(
    snapshot: &Snapshot,
    player: EntityId,
    family: &BuffFamilyPolicy,
) -> bool {
    let state = &snapshot.state;
    state.session.in_world
        && state.session.character_guid == Some(player.0)
        && state.capabilities.class_id == Some(family.class_id)
        && !state.desync.suspect
        && crate::safety::player_can_do_stationary_work(snapshot)
        && state.auras.full_snapshot_revision.contains_key(&player)
        && state.auras.by_entity.contains_key(&player)
        && !state
            .auras
            .has_any(player, &[wow_state::life::GHOST_AURA_SPELL_ID])
        && state.entities.0.get(&player).is_some_and(|unit| {
            unit.in_combat() == Some(false)
                && unit
                    .health
                    .is_some_and(|(health, max)| 0 < health && health <= max)
                && family
                    .max_default_level_exclusive
                    .is_none_or(|max| unit.level.is_some_and(|level| level < max))
        })
        && crate::combat::engagement::attackers(snapshot).is_empty()
}

/// Recheck the new observed self-only families at actual dispatch, including
/// a deferred command resumed after travel cleanup. Existing unrelated spells
/// retain their current validators. A known alternate aura is not a spell to cast.
fn confirmed_self_buff_family(spell: u32) -> Option<&'static BuffFamilyPolicy> {
    catalog().policies.iter().find(|family| {
        family.confirmed_self && family.spells.iter().any(|ranked| ranked.spell == spell)
    })
}

pub fn is_confirmed_self_buff_spell(spell: u32) -> bool {
    confirmed_self_buff_family(spell).is_some()
}

pub fn confirmed_self_buff_maintenance_ready(
    snapshot: &Snapshot,
    player: EntityId,
    spell: u32,
    now_ms: u64,
) -> Option<bool> {
    let family = confirmed_self_buff_family(spell)?;
    Some(
        confirmed_self_buff_context(snapshot, player, family)
            && highest_known(snapshot, family).is_some_and(|desired| {
                desired.spell == spell
                    && !has_same_or_better(snapshot, player, family, desired.strength)
            })
            && crate::combat::readiness::check_spell_readiness(
                snapshot,
                spell,
                Some(player),
                now_ms,
            )
            .is_ok(),
    )
}

fn party_member_nearby(
    snapshot: &Snapshot,
    player_pos: Option<WorldPosition>,
    member: EntityId,
) -> bool {
    let member_pos = snapshot
        .state
        .entities
        .0
        .get(&member)
        .and_then(|entity| entity.position);
    player_pos
        .zip(member_pos)
        .is_some_and(|(player_pos, member_pos)| {
            player_pos.map == member_pos.map && player_pos.point.distance(member_pos.point) <= 20.0
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn player_recovery_state(health: (u32, u32), mana: Option<(u32, u32)>) -> AuthoritativeState {
        let player = EntityId(7);
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(if mana.is_some() { 2 } else { 1 });
        state.auras.by_entity.insert(player, BTreeMap::new());
        state.entities.0.insert(
            player,
            wow_state::entities::EntityState {
                health: Some(health),
                power: mana,
                power_type: mana.map(|_| 0),
                level: Some(10),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        state.inventory.instances_authoritative = true;
        for (item, name, spell, slot) in [
            (201, "Conjured Food", 301, 24),
            (202, "Conjured Water", 302, 25),
        ] {
            state.inventory.instances.insert(
                EntityId(item.into()),
                wow_state::inventory::InventoryItemInstance {
                    item,
                    guid: EntityId(item.into()),
                    backpack_slot: slot,
                    count: 1,
                },
            );
            state.inventory.item_metadata.insert(
                item,
                wow_state::inventory::ItemTemplateMetadata {
                    name: name.into(),
                    item_class: 0,
                    subclass: 5,
                    allowable_class: 0,
                    required_level: 1,
                    use_spell_id: spell,
                    ..Default::default()
                },
            );
        }
        state
    }

    #[test]
    fn player_recovery_uses_low_health_food_before_low_mana_drink() {
        let state = player_recovery_state((50, 100), Some((20, 100)));
        let selected = select_player_recovery_item(&Snapshot::from_state(&state)).unwrap();
        assert_eq!(selected.kind, PlayerRecoveryKind::Food);
        assert_eq!((selected.item, selected.spell), (201, 301));
    }

    #[test]
    fn recovery_kinds_recognizes_common_starter_food_and_drink() {
        let meta = |name: &str| wow_state::inventory::ItemTemplateMetadata {
            name: name.to_string(),
            item_class: 0,
            subclass: 5,
            use_spell_id: 433,
            ..Default::default()
        };
        for name in [
            "Tough Hunk of Bread",
            "Tough Jerky",
            "Dwarven Mild",
            "Shiny Red Apple",
            "Forest Mushroom Cap",
            "Conjured Muffin",
            "Slitherskin Mackerel",
            "Roasted Boar Meat",
            "Bear Steak",
            "Roasted Quail Steak",
        ] {
            let kinds = recovery_kinds(&meta(name));
            assert!(kinds.food && !kinds.drink, "{name} should be food only");
        }
        for name in [
            "Refreshing Spring Water",
            "Ice Cold Milk",
            "Moonberry Juice",
            "Sweet Nectar",
            "Morning Glory Dew",
            "Goldthorn Tea",
        ] {
            let kinds = recovery_kinds(&meta(name));
            assert!(kinds.drink && !kinds.food, "{name} should be drink only");
        }
        for name in ["Mana Strudel", "Conjured Mana Strudel"] {
            let kinds = recovery_kinds(&meta(name));
            assert!(kinds.food && kinds.drink, "{name} should be food and drink");
        }
    }

    #[test]
    fn low_health_does_not_block_drinking_when_no_food_is_available() {
        let mut state = player_recovery_state((50, 100), Some((20, 100)));
        state.inventory.instances.remove(&EntityId(201));
        let selected = select_player_recovery_item(&Snapshot::from_state(&state)).unwrap();
        assert_eq!(selected.kind, PlayerRecoveryKind::Drink);
    }

    #[test]
    fn player_recovery_selects_drink_only_for_authoritative_low_mana() {
        let state = player_recovery_state((100, 100), Some((30, 100)));
        let selected = select_player_recovery_item(&Snapshot::from_state(&state)).unwrap();
        assert_eq!(selected.kind, PlayerRecoveryKind::Drink);
        assert_eq!((selected.item, selected.spell), (202, 302));
    }

    #[test]
    fn player_recovery_requires_authoritative_safe_state_and_usable_item_data() {
        let mut state = player_recovery_state((50, 100), Some((90, 100)));
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(select_player_recovery_item(&snapshot).unwrap().item, 201);

        state.position.moving = true;
        assert!(select_player_recovery_item(&Snapshot::from_state(&state)).is_none());
        state.position.moving = false;
        state.control.mover = Some(EntityId(9));
        assert!(select_player_recovery_item(&Snapshot::from_state(&state)).is_none());
        state.control.mover = None;
        state.transport.attached = Some(true);
        assert!(select_player_recovery_item(&Snapshot::from_state(&state)).is_none());
        state.transport.attached = Some(false);
        state.entities.0.get_mut(&EntityId(7)).unwrap().unit_flags = None;
        assert!(select_player_recovery_item(&Snapshot::from_state(&state)).is_none());
        state.entities.0.get_mut(&EntityId(7)).unwrap().unit_flags = Some(0);
        state
            .inventory
            .item_metadata
            .get_mut(&201)
            .unwrap()
            .allowable_class = 1 << 0;
        assert!(select_player_recovery_item(&Snapshot::from_state(&state)).is_none());
        let food = state.inventory.item_metadata.get_mut(&201).unwrap();
        food.allowable_class = 0;
        food.required_level = 11;
        assert!(select_player_recovery_item(&Snapshot::from_state(&state)).is_none());
        state
            .inventory
            .item_metadata
            .get_mut(&201)
            .unwrap()
            .required_level = 1;
        state.inventory.item_metadata.remove(&201);
        assert!(select_player_recovery_item(&Snapshot::from_state(&state)).is_none());
        state.inventory.instances_authoritative = false;
        assert!(select_player_recovery_item(&Snapshot::from_state(&state)).is_none());
    }

    #[test]
    fn player_recovery_target_uses_old_food_and_drink_completion_gates() {
        assert!(!player_recovery_target_reached(
            PlayerRecoveryKind::Food,
            89,
            100
        ));
        assert!(player_recovery_target_reached(
            PlayerRecoveryKind::Food,
            90,
            100
        ));
        assert!(!player_recovery_target_reached(
            PlayerRecoveryKind::Drink,
            84,
            100
        ));
        assert!(player_recovery_target_reached(
            PlayerRecoveryKind::Drink,
            85,
            100
        ));
    }

    #[test]
    fn profession_trainer_flag_requires_both_trainer_and_profession_bits() {
        assert!(is_profession_trainer_flags(0x50));
        assert!(!is_profession_trainer_flags(0x40));
        assert!(!is_profession_trainer_flags(0x10));
        assert!(!is_profession_trainer_flags(0x30));
    }

    #[test]
    fn repair_requires_observed_broken_or_yellow_equipment() {
        assert!(!equipment_needs_repair(
            wow_state::inventory::EquipmentCondition::default()
        ));
        assert!(!equipment_needs_repair(
            wow_state::inventory::EquipmentCondition {
                observed: true,
                lowest_durability_percent: Some(25),
                broken_items: 0,
            }
        ));
        assert!(equipment_needs_repair(
            wow_state::inventory::EquipmentCondition {
                observed: true,
                lowest_durability_percent: Some(24),
                broken_items: 0,
            }
        ));
        assert!(equipment_needs_repair(
            wow_state::inventory::EquipmentCondition {
                observed: true,
                lowest_durability_percent: None,
                broken_items: 1,
            }
        ));
    }

    fn recovery_vendor_state() -> (AuthoritativeState, EntityId) {
        let vendor = EntityId(55);
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(1);
        state.inventory.money = 5_000;
        state.inventory.money_authoritative = true;
        state.inventory.instances_authoritative = true;
        state.inventory.vendor = Some(vendor);
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![wow_state::inventory::VendorOffer {
                slot: 2,
                item: 117,
                stock: Some(10),
                price_copper: 100,
                buy_count: 5,
                extended_cost: 0,
            }],
        });
        state.inventory.item_metadata.insert(
            117,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Tough Jerky".into(),
                item_class: 0,
                subclass: 5,
                use_spell_id: 1,
                allowable_class: 0,
                required_level: 1,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(7),
            wow_state::entities::EntityState {
                level: Some(10),
                ..Default::default()
            },
        );
        (state, vendor)
    }

    fn ranged_ammo_state(count: u32) -> (AuthoritativeState, EntityId) {
        let vendor = EntityId(56);
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(3);
        state.entities.0.insert(
            EntityId(7),
            wow_state::entities::EntityState {
                level: Some(20),
                ..Default::default()
            },
        );
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(17, 10_001);
        state.inventory.item_metadata.insert(
            10_001,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 2,
                ammo_type: 2,
                delay_ms: 3_000,
                ..Default::default()
            },
        );
        state.inventory.instances_authoritative = true;
        state.inventory.instances.insert(
            EntityId(90),
            wow_state::inventory::InventoryItemInstance {
                item: 2512,
                guid: EntityId(90),
                backpack_slot: 23,
                count,
            },
        );
        state.inventory.item_metadata.insert(
            2512,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 6,
                subclass: 2,
                required_level: 1,
                ..Default::default()
            },
        );
        state.inventory.money = 5_000;
        state.inventory.vendor = Some(vendor);
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![wow_state::inventory::VendorOffer {
                slot: 4,
                item: 2512,
                stock: Some(200),
                price_copper: 150,
                buy_count: 100,
                extended_cost: 0,
            }],
        });
        (state, vendor)
    }

    fn hunter_aspect_state() -> AuthoritativeState {
        let (mut state, _) = ranged_ammo_state(0);
        let player = EntityId(7);
        authoritative_caster(&mut state, player);
        let entity = state.entities.0.get_mut(&player).unwrap();
        entity.unit_flags = Some(0);
        entity.mount_display_id = Some(0);
        entity.level = Some(80);
        state
            .inventory
            .item_metadata
            .get_mut(&10_001)
            .unwrap()
            .subclass = 2; // Bow
        state
            .capabilities
            .spells
            .extend([13_165, 27_044, 61_846, 61_847]);
        state
    }

    fn observe_self_aura_snapshot(state: &mut AuthoritativeState, spell: Option<u32>) {
        wow_state::reducer::reduce(
            state,
            wow_state::observation::ProtocolObservation::AuraSnapshot {
                entity: EntityId(7),
                auras: spell
                    .map(|spell| AuraInstance {
                        slot: 0,
                        spell,
                        positive: Some(true),
                        caster: None,
                        max_duration_ms: None,
                        remaining_ms: None,
                        observed_at_ms: None,
                    })
                    .into_iter()
                    .collect(),
            },
        );
    }

    #[test]
    fn hunter_aspect_fills_only_an_observed_empty_slot_with_the_best_known_ranged_rank() {
        let mut state = hunter_aspect_state();
        let player = EntityId(7);
        let now = Instant::now();
        let select = |state: &AuthoritativeState, retry| {
            decide_next(&Snapshot::from_state(state), retry, now, false)
        };
        let expected = |spell| MaintenanceDecision::Cast {
            family: HUNTER_RANGED_ASPECT_FAMILY.into(),
            spell,
            target: player,
        };
        let no_retry = BTreeSet::new();
        state.auras.by_entity.entry(player).or_default(); // partial is not authoritative
        assert_ne!(select(&state, &no_retry), expected(61_847));
        observe_self_aura_snapshot(&mut state, None);
        assert_eq!(select(&state, &no_retry), expected(61_847));
        let retry = BTreeSet::from([(61_847, player)]);
        assert_eq!(select(&state, &retry), MaintenanceDecision::Satisfied);
        state.capabilities.spell_cooldowns.insert(61_847, u64::MAX);
        assert_eq!(
            select(&state, &no_retry),
            MaintenanceDecision::Deferred {
                family: HUNTER_RANGED_ASPECT_FAMILY.into(),
                reason: "spell_cooldown",
            }
        );
        state.capabilities.spell_cooldowns.clear();
        state.capabilities.spells.remove(&61_847);
        assert_eq!(select(&state, &no_retry), expected(61_846));
        state.capabilities.spells.remove(&61_846);
        state.capabilities.spells.insert(61_848); // unranked spell not a stock aspect
        assert_eq!(select(&state, &no_retry), expected(27_044));

        // Do not replace lower-ranked or manually selected utility aspects,
        // whether or not the spell is part of the current spellbook.
        for active in [
            13_165, 61_846, 34_074, 13_163, 13_161, 5_118, 13_159, 49_071,
        ] {
            observe_self_aura_snapshot(&mut state, Some(active));
            assert_eq!(select(&state, &no_retry), MaintenanceDecision::Satisfied);
        }
    }

    #[test]
    fn hunter_aspect_requires_stationary_ranged_role_and_healthy_mana_evidence() {
        let mut baseline = hunter_aspect_state();
        let player = EntityId(7);
        observe_self_aura_snapshot(&mut baseline, None);
        let candidate = |state: &AuthoritativeState| {
            hunter_ranged_aspect_can_fill_empty_slot(&Snapshot::from_state(state), player)
        };
        assert!(candidate(&baseline));
        for power in [
            None,
            Some((3_500, 10_000)),
            Some((1, 0)),
            Some((10_001, 10_000)),
        ] {
            let mut changed = baseline.clone();
            changed.entities.0.get_mut(&player).unwrap().power = power;
            assert!(!candidate(&changed));
        }
        for flags in [None, Some(0x0008_0000)] {
            let mut changed = baseline.clone();
            changed.entities.0.get_mut(&player).unwrap().unit_flags = flags;
            assert!(!candidate(&changed));
        }
        let mut changed = baseline.clone();
        changed.position.moving = true;
        assert!(!candidate(&changed));
        let mut changed = baseline.clone();
        changed
            .entities
            .0
            .get_mut(&player)
            .unwrap()
            .mount_display_id = Some(101);
        assert!(!candidate(&changed));
        let mut changed = baseline.clone();
        changed.inventory.equipment_slots_authoritative = false;
        assert!(!candidate(&changed));
        let mut changed = baseline.clone();
        changed
            .inventory
            .item_metadata
            .get_mut(&10_001)
            .unwrap()
            .subclass = 19; // Wand
        assert!(!candidate(&changed));
        let mut changed = baseline.clone();
        changed.capabilities.class_id = Some(1);
        assert!(!candidate(&changed));
    }

    #[test]
    fn ranged_ammo_uses_five_minute_floor_and_fifteen_minute_target() {
        assert_eq!(ranged_ammo_target_counts(3_000), Some((100, 300)));
        assert_eq!(ranged_ammo_target_counts(0), None);
    }

    #[test]
    fn ranged_ammo_buys_one_safe_observed_lot_and_sets_only_present_ammo() {
        let (mut state, vendor) = ranged_ammo_state(100);
        assert_eq!(
            ranged_ammo_maintenance(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
                EntityId(7),
            ),
            Some(MaintenanceDecision::RecoveryVendorBuy {
                vendor,
                item: 2512,
                slot: 4,
                lots: 1,
            })
        );

        state
            .inventory
            .instances
            .get_mut(&EntityId(90))
            .unwrap()
            .count = 300;
        assert_eq!(
            ranged_ammo_maintenance(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                None,
                EntityId(7),
            ),
            Some(MaintenanceDecision::SetAmmo { item: 2512 }),
            "ammo selection requires an observed compatible bag stack"
        );
        state.inventory.instances_authoritative = false;
        assert_eq!(
            ranged_ammo_maintenance(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                None,
                EntityId(7),
            ),
            None,
            "a default or stale instance map is not proof of bag contents"
        );
    }

    #[test]
    fn ranged_ammo_rejects_wrong_subclass_and_unaffordable_offer() {
        let (mut state, vendor) = ranged_ammo_state(0);
        state
            .inventory
            .item_metadata
            .get_mut(&2512)
            .unwrap()
            .subclass = 3;
        assert_eq!(
            ranged_ammo_maintenance(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
                EntityId(7),
            ),
            None,
            "ammunition must match the ranged weapon subclass"
        );
        state
            .inventory
            .item_metadata
            .get_mut(&2512)
            .unwrap()
            .subclass = 2;
        state.inventory.money = 1_149;
        assert_eq!(
            ranged_ammo_maintenance(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
                EntityId(7),
            ),
            None,
            "the purchase must preserve the 1,000-copper reserve"
        );
    }

    #[test]
    fn ranged_ammo_waits_for_unknown_backpack_templates() {
        let (mut state, vendor) = ranged_ammo_state(0);
        state.inventory.instances.insert(
            EntityId(91),
            wow_state::inventory::InventoryItemInstance {
                item: 9876,
                guid: EntityId(91),
                backpack_slot: 24,
                count: 1,
            },
        );
        assert_eq!(
            ranged_ammo_maintenance(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
                EntityId(7),
            ),
            Some(MaintenanceDecision::QueryItem { item: 9876 }),
            "unknown occupied slots could already contain compatible ammo"
        );
    }

    fn reagent_vendor_state() -> (AuthoritativeState, EntityId) {
        let vendor = EntityId(77);
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(8);
        state.capabilities.spells.insert(130); // Slow Fall uses one Light Feather.
        state.inventory.money = 5_000;
        state.inventory.vendor = Some(vendor);
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![wow_state::inventory::VendorOffer {
                slot: 3,
                item: 17_056,
                stock: Some(20),
                price_copper: 100,
                buy_count: 5,
                extended_cost: 0,
            }],
        });
        state.inventory.item_metadata.insert(
            17_056,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Light Feather".into(),
                ..Default::default()
            },
        );
        (state, vendor)
    }

    #[test]
    fn reagent_restock_uses_known_spell_cost_and_one_affordable_vendor_lot() {
        let (state, vendor) = reagent_vendor_state();
        assert_eq!(
            spell_reagent_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            Some(MaintenanceDecision::RecoveryVendorBuy {
                vendor,
                item: 17_056,
                slot: 3,
                lots: wow_domain::MAX_MAINTENANCE_VENDOR_BUY_LOTS,
            })
        );
    }

    #[test]
    fn reagent_restock_is_local_advisory_and_keeps_the_money_reserve() {
        let (mut state, vendor) = reagent_vendor_state();
        assert_eq!(
            spell_reagent_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                None
            ),
            None,
            "a reagent shortage must not trigger travel"
        );
        state.inventory.money = 1_099;
        assert_eq!(
            spell_reagent_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            None,
            "the purchase must preserve 1,000 copper"
        );
        state.inventory.money = 5_000;
        state.inventory.items.insert(17_056, 5);
        assert_eq!(
            spell_reagent_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            None,
            "five casts of the reagent satisfy the solo reserve"
        );
        state.group.lifecycle = GroupLifecycle::Active;
        assert_eq!(
            spell_reagent_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            )
            .map(|decision| match decision {
                MaintenanceDecision::RecoveryVendorBuy { item, .. } => item,
                _ => 0,
            }),
            Some(17_056),
            "grouped play keeps ten casts when practical"
        );
        state.inventory.items.insert(17_056, 10);
        assert_eq!(
            spell_reagent_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            None
        );
    }

    #[test]
    fn reagent_restock_rejects_unsafe_offers_and_soul_shards() {
        let (mut state, vendor) = reagent_vendor_state();
        let now = Instant::now();
        for (stock, extended_cost) in [(Some(4), 0), (Some(20), 1)] {
            let offer = &mut state.inventory.vendor_inventory.as_mut().unwrap().offers[0];
            offer.stock = stock;
            offer.extended_cost = extended_cost;
            assert_eq!(
                spell_reagent_restock(
                    &Snapshot::from_state(&state),
                    &BTreeSet::new(),
                    now,
                    Some(vendor),
                ),
                None
            );
        }
        state.capabilities.class_id = Some(9);
        state.capabilities.spells.clear();
        state.capabilities.spells.insert(691); // Summon Felhunter consumes a Soul Shard.
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].item = 6_265;
        state.inventory.item_metadata.insert(
            6_265,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Soul Shard".into(),
                ..Default::default()
            },
        );
        assert_eq!(
            spell_reagent_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                now,
                Some(vendor),
            ),
            None,
            "Soul Shards are created from combat and must not be bought"
        );
    }

    #[test]
    fn reagent_restock_queries_unknown_offer_templates_before_buying() {
        let (mut state, vendor) = reagent_vendor_state();
        state.inventory.item_metadata.remove(&17_056);
        assert_eq!(
            spell_reagent_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            Some(MaintenanceDecision::QueryItem { item: 17_056 })
        );
        let retrying = [(17_056, EntityId(0))].into_iter().collect();
        assert_eq!(
            spell_reagent_restock(
                &Snapshot::from_state(&state),
                &retrying,
                Instant::now(),
                Some(vendor),
            ),
            None,
            "a deferred item metadata query does not authorize purchase"
        );
    }

    #[test]
    fn recovery_restock_buys_one_affordable_lot_from_observed_nearby_offer() {
        let (state, vendor) = recovery_vendor_state();
        let decision = recovery_supply_restock(
            &Snapshot::from_state(&state),
            &BTreeSet::new(),
            Instant::now(),
            Some(vendor),
        );
        assert_eq!(
            decision,
            Some(MaintenanceDecision::RecoveryVendorBuy {
                vendor,
                item: 117,
                slot: 2,
                lots: 1,
            })
        );

        let mut state = state;
        state.inventory.money = 1_099;
        assert_eq!(
            recovery_supply_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            None,
            "purchase must preserve the 1,000-copper reserve"
        );
    }

    #[test]
    fn recovery_restock_rejects_unsafe_or_incomplete_vendor_evidence() {
        let (mut state, vendor) = recovery_vendor_state();
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            recovery_supply_restock(&snapshot, &BTreeSet::new(), Instant::now(), None),
            None,
            "no vendor means no travel or purchase"
        );

        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].stock = Some(4);
        assert_eq!(
            recovery_supply_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            None,
            "partial stock cannot satisfy one lot"
        );
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].stock = Some(10);
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].extended_cost = 1;
        assert_eq!(
            recovery_supply_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            None,
            "extended currency offers are rejected"
        );
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].extended_cost = 0;

        state.inventory.instances.insert(
            EntityId(91),
            wow_state::inventory::InventoryItemInstance {
                item: 999,
                guid: EntityId(91),
                backpack_slot: 23,
                count: 1,
            },
        );
        assert_eq!(
            recovery_supply_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            None,
            "unknown backpack metadata blocks purchases"
        );
    }

    #[test]
    fn potion_restock_targets_three_and_uses_exact_nearby_offer() {
        let (mut state, vendor) = recovery_vendor_state();
        let offer = &mut state.inventory.vendor_inventory.as_mut().unwrap().offers[0];
        offer.item = 119;
        offer.slot = 7;
        offer.buy_count = 2;
        offer.stock = Some(4);
        offer.price_copper = 300;
        state.inventory.item_metadata.remove(&117);
        state.inventory.item_metadata.insert(
            119,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Lesser Healing Potion".into(),
                item_class: 0,
                subclass: 1,
                use_spell_id: 112,
                allowable_class: 0,
                required_level: 1,
                ..Default::default()
            },
        );
        let decision = recovery_supply_restock(
            &Snapshot::from_state(&state),
            &BTreeSet::new(),
            Instant::now(),
            Some(vendor),
        );
        assert_eq!(
            decision,
            Some(MaintenanceDecision::RecoveryVendorBuy {
                vendor,
                item: 119,
                slot: 7,
                lots: 1,
            })
        );

        for guid in 120..123 {
            state.inventory.instances.insert(
                EntityId(guid),
                wow_state::inventory::InventoryItemInstance {
                    item: 120,
                    guid: EntityId(guid),
                    backpack_slot: 23 + guid as u8 - 120,
                    count: 1,
                },
            );
        }
        state.inventory.item_metadata.insert(
            120,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Health Potion".into(),
                item_class: 0,
                subclass: 1,
                use_spell_id: 113,
                ..Default::default()
            },
        );
        assert_eq!(
            recovery_supply_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            None,
            "do not buy health potions when the backpack count reaches three"
        );
        state
            .inventory
            .vendor_inventory
            .as_mut()
            .unwrap()
            .offers
            .push(wow_state::inventory::VendorOffer {
                slot: 8,
                item: 121,
                stock: Some(2),
                price_copper: 250,
                buy_count: 1,
                extended_cost: 0,
            });
        state.inventory.item_metadata.insert(
            121,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Minor Mana Potion".into(),
                item_class: 0,
                subclass: 1,
                use_spell_id: 114,
                ..Default::default()
            },
        );
        assert_eq!(
            recovery_supply_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor)
            ),
            None,
            "non-mana warrior never restocks mana potions"
        );
        state.capabilities.class_id = Some(2);
        let player = state.entities.0.get_mut(&EntityId(7)).unwrap();
        player.power_type = Some(0);
        player.power = Some((50, 100));
        assert_eq!(
            recovery_supply_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            Some(MaintenanceDecision::RecoveryVendorBuy {
                vendor,
                item: 121,
                slot: 8,
                lots: 1,
            }),
            "mana potions have their own reserve target"
        );
    }

    #[test]
    fn potion_restock_rejects_wrong_class_level_and_name_cues() {
        let (mut state, vendor) = recovery_vendor_state();
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].item = 119;
        state.inventory.item_metadata.remove(&117);
        state.inventory.item_metadata.insert(
            119,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Healing Potion".into(),
                item_class: 0,
                subclass: 1,
                use_spell_id: 112,
                allowable_class: 1 << 1,
                required_level: 11,
                ..Default::default()
            },
        );
        assert_eq!(
            recovery_supply_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            None
        );
        state
            .inventory
            .item_metadata
            .get_mut(&119)
            .unwrap()
            .required_level = 1;
        state.inventory.item_metadata.get_mut(&119).unwrap().name = "Unrelated Consumable".into();
        assert_eq!(
            recovery_supply_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            None
        );
    }

    #[test]
    fn unusable_health_potions_do_not_satisfy_the_usable_restock_floor() {
        let (mut state, vendor) = recovery_vendor_state();
        let mut potion = ItemTemplateMetadata {
            name: "Healing Potion".into(),
            item_class: 0,
            subclass: 1,
            use_spell_id: 123,
            required_level: 5,
            ..Default::default()
        };
        state.inventory.item_metadata.insert(117, potion.clone());
        potion.required_level = 60;
        state.inventory.item_metadata.insert(902, potion);
        state.inventory.instances.insert(
            EntityId(92),
            InventoryItemInstance {
                item: 902,
                guid: EntityId(92),
                backpack_slot: 23,
                count: 10,
            },
        );
        let decide = |state: &AuthoritativeState| {
            recovery_supply_restock(
                &Snapshot::from_state(state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            )
        };
        assert!(matches!(
            decide(&state),
            Some(MaintenanceDecision::RecoveryVendorBuy { item: 117, .. })
        ));
        state
            .inventory
            .item_metadata
            .get_mut(&902)
            .unwrap()
            .required_level = 10;
        assert_eq!(decide(&state), None);
        state.inventory.instances.clear();
        state.inventory.money_authoritative = false;
        assert_eq!(decide(&state), None);
        state.inventory.money_authoritative = true;
        assert!(matches!(
            decide(&state),
            Some(MaintenanceDecision::RecoveryVendorBuy { item: 117, .. })
        ));
        state.entities.0.get_mut(&EntityId(7)).unwrap().level = None;
        assert_eq!(decide(&state), None);
    }

    #[test]
    fn recovery_counts_ignore_unusable_stacks_and_non_mana_drinks() {
        let (mut state, vendor) = recovery_vendor_state();
        let inv = &mut state.inventory;
        let mut high_food = inv.item_metadata[&117].clone();
        high_food.required_level = 60;
        inv.item_metadata.insert(901, high_food);
        inv.instances.insert(
            EntityId(91),
            InventoryItemInstance {
                item: 901,
                guid: EntityId(91),
                backpack_slot: 23,
                count: 20,
            },
        );
        let decide = |state: &AuthoritativeState| {
            recovery_supply_restock(
                &Snapshot::from_state(state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            )
        };
        assert!(matches!(
            decide(&state),
            Some(MaintenanceDecision::RecoveryVendorBuy { item: 117, .. })
        ));
        let inv = &mut state.inventory;
        inv.item_metadata.get_mut(&901).unwrap().required_level = 1;
        inv.item_metadata.get_mut(&901).unwrap().allowable_class = 1 << 1;
        assert!(matches!(
            decide(&state),
            Some(MaintenanceDecision::RecoveryVendorBuy { item: 117, .. })
        ));
        let inv = &mut state.inventory;
        inv.item_metadata.get_mut(&901).unwrap().allowable_class = 0;
        assert_eq!(decide(&state), None);
        let inv = &mut state.inventory;
        inv.item_metadata.insert(
            901,
            ItemTemplateMetadata {
                name: "Refreshing Spring Water".into(),
                item_class: 0,
                subclass: 5,
                use_spell_id: 1,
                ..Default::default()
            },
        );
        inv.vendor_inventory.as_mut().unwrap().offers[0].item = 901;
        assert_eq!(decide(&state), None, "warrior must not buy water");
        assert!(!recovery_supply_item_is_eligible(
            &Snapshot::from_state(&state),
            &state.inventory.item_metadata[&901]
        ));
        state.capabilities.class_id = Some(2);
        let player = state.entities.0.get_mut(&EntityId(7)).unwrap();
        player.power_type = Some(0);
        player.power = Some((50, 100));
        assert!(recovery_supply_item_is_eligible(
            &Snapshot::from_state(&state),
            &state.inventory.item_metadata[&901]
        ));
        assert_eq!(
            decide(&state),
            None,
            "twenty usable drinks already satisfy reserve"
        );
        state.inventory.instances.clear();
        assert!(matches!(
            decide(&state),
            Some(MaintenanceDecision::RecoveryVendorBuy { item: 901, .. })
        ));
        state.inventory.instances_authoritative = false;
        assert_eq!(decide(&state), None);
    }

    #[test]
    fn refreshment_counts_as_both_food_and_drink_for_shared_maintenance() {
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(8);
        state.inventory.instances_authoritative = true;
        authoritative_caster(&mut state, EntityId(7));
        state.entities.0.get_mut(&EntityId(7)).unwrap().level = Some(10);
        state.inventory.instances.insert(
            EntityId(81),
            wow_state::inventory::InventoryItemInstance {
                item: 456,
                guid: EntityId(81),
                backpack_slot: 23,
                count: 4,
            },
        );
        state.inventory.item_metadata.insert(
            456,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Conjured Refreshment".into(),
                item_class: 0,
                subclass: 5,
                use_spell_id: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            mage_food_and_drink(&Snapshot::from_state(&state)),
            Some((4, 4))
        );
    }

    #[test]
    fn bandage_offer_does_not_create_an_unsupported_automatic_purchase() {
        let (mut state, vendor) = recovery_vendor_state();
        state
            .inventory
            .vendor_inventory
            .as_mut()
            .unwrap()
            .offers
            .push(wow_state::inventory::VendorOffer {
                slot: 3,
                item: 118,
                stock: Some(10),
                price_copper: 100,
                buy_count: 1,
                extended_cost: 0,
            });
        state.inventory.item_metadata.insert(
            118,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Linen Bandage".into(),
                item_class: 0,
                subclass: 7,
                use_spell_id: 1,
                allowable_class: 0,
                required_level: 1,
                ..Default::default()
            },
        );
        for (item, name, spell) in [(201, "Conjured Food", 1), (202, "Conjured Water", 2)] {
            state.inventory.instances.insert(
                EntityId(item as u64),
                wow_state::inventory::InventoryItemInstance {
                    item,
                    guid: EntityId(item as u64),
                    backpack_slot: 23,
                    count: 10,
                },
            );
            state.inventory.item_metadata.insert(
                item,
                wow_state::inventory::ItemTemplateMetadata {
                    name: name.into(),
                    item_class: 0,
                    subclass: 5,
                    use_spell_id: spell,
                    ..Default::default()
                },
            );
        }
        assert_eq!(
            recovery_supply_restock(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            ),
            None,
            "automatic bandage use is not implemented"
        );
    }

    #[test]
    fn shaman_applies_highest_known_spec_weapon_imbue_only_to_observed_unenchanted_weapon() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(7);
        state.capabilities.specialization_tree = Some(0);
        state.capabilities.spells.extend([8024, 16342]);
        state.inventory.equipped_item_instances.insert(
            15,
            wow_state::inventory::EquippedItemInstance {
                item: 19019,
                guid: EntityId(19),
                temporary_enchanted: Some(false),
            },
        );
        authoritative_caster(&mut state, EntityId(7));
        state.auras.by_entity.entry(EntityId(7)).or_default();
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(15, 19019);

        assert_eq!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false,
            ),
            MaintenanceDecision::CastOnItem {
                spell: 16342,
                item_guid: EntityId(19),
            }
        );

        state
            .inventory
            .equipped_item_instances
            .get_mut(&15)
            .unwrap()
            .temporary_enchanted = Some(true);
        assert_eq!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false,
            ),
            MaintenanceDecision::Satisfied
        );
    }

    #[test]
    fn rogue_applies_highest_inventory_poison_to_each_unenchanted_weapon() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(4);
        state.inventory.equipped_item_instances.insert(
            15,
            wow_state::inventory::EquippedItemInstance {
                item: 19019,
                guid: EntityId(19),
                temporary_enchanted: Some(false),
            },
        );
        state.inventory.equipped_item_instances.insert(
            16,
            wow_state::inventory::EquippedItemInstance {
                item: 19019,
                guid: EntityId(20),
                temporary_enchanted: Some(false),
            },
        );
        for (item, guid, name) in [
            (100, EntityId(100), "Instant Poison V"),
            (101, EntityId(101), "Instant Poison IX"),
            (102, EntityId(102), "Deadly Poison VIII"),
        ] {
            state.inventory.instances.insert(
                guid,
                InventoryItemInstance {
                    item,
                    guid,
                    backpack_slot: 23 + (item - 100) as u8,
                    count: 1,
                },
            );
            state.inventory.item_metadata.insert(
                item,
                ItemTemplateMetadata {
                    name: name.into(),
                    item_class: 0,
                    subclass: 6,
                    use_spell_id: 5000 + item,
                    ..Default::default()
                },
            );
        }
        authoritative_caster(&mut state, EntityId(7));
        state.auras.by_entity.entry(EntityId(7)).or_default();

        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            decide_next(&snapshot, &BTreeSet::new(), Instant::now(), false),
            MaintenanceDecision::UseItemOnItem {
                item: 101,
                item_guid: EntityId(101),
                backpack_slot: 24,
                spell: 5101,
                target_item_guid: EntityId(19),
            }
        );
        let retry = [(5101, EntityId(19))].into_iter().collect();
        assert_eq!(
            decide_next(&snapshot, &retry, Instant::now(), false),
            MaintenanceDecision::UseItemOnItem {
                item: 102,
                item_guid: EntityId(102),
                backpack_slot: 25,
                spell: 5102,
                target_item_guid: EntityId(20),
            }
        );
    }

    #[test]
    fn rogue_poison_restock_lists_queries_and_buys_only_safe_observed_offers() {
        let vendor = EntityId(55);
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(4);
        state.inventory.money = 1_500;
        state.entities.0.insert(
            EntityId(7),
            EntityState {
                id: EntityId(7),
                level: Some(80),
                ..Default::default()
            },
        );
        state.auras.by_entity.entry(EntityId(7)).or_default();
        let now = Instant::now();

        assert_eq!(
            decide_next_with_nearby_vendor(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                now,
                false,
                Some(vendor),
            ),
            MaintenanceDecision::VendorList { vendor }
        );

        state.inventory.vendor = Some(vendor);
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![wow_state::inventory::VendorOffer {
                slot: 3,
                item: 6947,
                stock: Some(20),
                price_copper: 120,
                buy_count: 5,
                extended_cost: 0,
            }],
        });
        assert_eq!(
            decide_next_with_nearby_vendor(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                now,
                false,
                Some(vendor),
            ),
            MaintenanceDecision::QueryItem { item: 6947 }
        );

        state.inventory.item_metadata.insert(
            6947,
            ItemTemplateMetadata {
                name: "Instant Poison IX".into(),
                item_class: 0,
                subclass: 6,
                allowable_class: 1 << 3,
                required_level: 60,
                ..Default::default()
            },
        );
        assert_eq!(
            decide_next_with_nearby_vendor(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                now,
                false,
                Some(vendor),
            ),
            MaintenanceDecision::VendorBuy {
                vendor,
                item: 6947,
                slot: 3,
                lots: 1,
            }
        );

        let retry = [(u32::MAX, vendor)].into_iter().collect();
        assert_ne!(
            decide_next_with_nearby_vendor(
                &Snapshot::from_state(&state),
                &retry,
                now,
                false,
                Some(vendor),
            ),
            MaintenanceDecision::VendorBuy {
                vendor,
                item: 6947,
                slot: 3,
                lots: 1,
            }
        );

        state.inventory.money = 1_119;
        assert_ne!(
            decide_next_with_nearby_vendor(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                now,
                false,
                Some(vendor),
            ),
            MaintenanceDecision::VendorBuy {
                vendor,
                item: 6947,
                slot: 3,
                lots: 1,
            }
        );
    }

    #[test]
    fn class_training_report_preserves_unknown_and_requires_learned_spell_evidence() {
        let trainer = EntityId(55);
        let player = EntityId(7);
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                level: Some(40),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            trainer,
            EntityState {
                id: trainer,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                npc_flags: Some(0x30),
                ..Default::default()
            },
        );
        state.inventory.money = 500_000; // Retained amount is not authoritative yet.
        let report = |state: &AuthoritativeState, nearby| {
            class_training_report(&Snapshot::from_state(state), nearby)
        };
        let unknown = report(&state, None);
        assert_eq!(unknown.status, ClassTrainingStatus::TrainerUnknown);
        assert_eq!(unknown.money_copper, None);
        assert_eq!(unknown.offers, None);
        assert_eq!(
            report(&state, Some(trainer)).status,
            ClassTrainingStatus::TrainerListUnknown
        );
        state.trainer = wow_state::trainer::TrainerState {
            trainer: Some(trainer),
            trainer_type: Some(0),
            offers: vec![
                wow_state::trainer::TrainerSpellOffer {
                    spell: 200,
                    cost_copper: 1,
                    ..Default::default()
                },
                wow_state::trainer::TrainerSpellOffer {
                    spell: 300,
                    cost_copper: 2,
                    required_skill_line: 43,
                    required_skill_rank: 1,
                    ..Default::default()
                },
            ],
        };
        let rows = report(&state, Some(trainer)).offers.unwrap();
        assert_eq!(rows[0].status, ClassTrainingOfferStatus::Eligible);
        assert_eq!(rows[0].affordable_with_reserve, None);
        assert_eq!(rows[1].status, ClassTrainingOfferStatus::SkillUnknown);
        state.inventory.money_authoritative = true;
        assert_eq!(
            report(&state, Some(trainer)).offers.unwrap()[0].affordable_with_reserve,
            Some(true)
        );
        state.capabilities.spells.insert(200);
        let row = &report(&state, Some(trainer)).offers.unwrap()[0];
        assert_eq!(row.status, ClassTrainingOfferStatus::Known);
        assert_eq!(row.affordable_with_reserve, None);
    }

    #[test]
    fn class_training_queries_nearby_trainer_then_buys_one_eligible_spell() {
        let trainer = EntityId(55);
        let position = wow_domain::WorldPosition {
            map: 1,
            point: wow_domain::Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(8);
        state.inventory.money = 50_000;
        state.position.player = Some(position);
        state.auras.by_entity.entry(EntityId(7)).or_default();
        state.entities.0.insert(
            EntityId(7),
            EntityState {
                id: EntityId(7),
                level: Some(40),
                position: Some(position),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            trainer,
            EntityState {
                id: trainer,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                npc_flags: Some(0x30),
                position: Some(position),
                ..Default::default()
            },
        );
        let now = Instant::now();
        let decide = |state: &AuthoritativeState, retry: &BTreeSet<(u32, EntityId)>| {
            decide_next_with_nearby_services(
                &Snapshot::from_state(state),
                retry,
                now,
                false,
                None,
                Some(trainer),
                true,
            )
        };
        assert_eq!(
            decide(&state, &BTreeSet::new()),
            MaintenanceDecision::TrainerList { trainer }
        );

        state.trainer = wow_state::trainer::TrainerState {
            trainer: Some(trainer),
            trainer_type: Some(0),
            offers: vec![
                wow_state::trainer::TrainerSpellOffer {
                    spell: 100,
                    usable: 0,
                    cost_copper: 1_000,
                    required_level: 20,
                    required_skill_line: 0,
                    required_skill_rank: 0,
                },
                wow_state::trainer::TrainerSpellOffer {
                    spell: 200,
                    usable: 0,
                    cost_copper: 15_000,
                    required_level: 40,
                    required_skill_line: 0,
                    required_skill_rank: 0,
                },
                wow_state::trainer::TrainerSpellOffer {
                    spell: 300,
                    usable: 1,
                    cost_copper: 1,
                    required_level: 1,
                    required_skill_line: 0,
                    required_skill_rank: 0,
                },
            ],
        };
        assert_eq!(
            decide(&state, &BTreeSet::new()),
            MaintenanceDecision::Satisfied,
            "a retained amount is not authority to spend"
        );
        assert!(!class_training_has_affordable_offer(&Snapshot::from_state(
            &state
        )));
        state.inventory.money_authoritative = true;
        state.desync.suspect = true;
        assert_eq!(
            decide(&state, &BTreeSet::new()),
            MaintenanceDecision::Satisfied,
            "suspect observations cannot authorize a purchase"
        );
        assert!(!class_training_has_affordable_offer(&Snapshot::from_state(
            &state
        )));
        state.desync.suspect = false;
        assert!(class_training_has_affordable_offer(&Snapshot::from_state(
            &state
        )));
        assert_eq!(
            decide(&state, &BTreeSet::new()),
            MaintenanceDecision::TrainerBuy {
                trainer,
                spell: 200,
            }
        );
        let purchase_pending = [(u32::MAX, trainer)].into_iter().collect();
        assert_eq!(
            decide(&state, &purchase_pending),
            MaintenanceDecision::Satisfied
        );

        state.capabilities.spells.insert(200);
        state.inventory.money = 1_999;
        assert_eq!(
            decide(&state, &BTreeSet::new()),
            MaintenanceDecision::Satisfied
        );
        state.inventory.money = 2_000;
        assert_eq!(
            decide(&state, &BTreeSet::new()),
            MaintenanceDecision::TrainerBuy {
                trainer,
                spell: 100,
            },
            "an exact remaining reserve is allowed"
        );
        state.inventory.money = 50_000;
        state.trainer.trainer_type = Some(2);
        assert_eq!(
            decide(&state, &BTreeSet::new()),
            MaintenanceDecision::Satisfied
        );
    }

    #[test]
    fn class_training_reserve_exempts_levels_1_to_9_and_enforces_at_level_10() {
        let trainer = EntityId(17379390977860436595);
        let player = EntityId(3178);
        let position = wow_domain::WorldPosition {
            map: 0,
            point: wow_domain::Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(8);
        state.inventory.money_authoritative = true;
        state.position.player = Some(position);
        state.auras.by_entity.entry(player).or_default();
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                level: Some(3),
                position: Some(position),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            trainer,
            EntityState {
                id: trainer,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                npc_flags: Some(0x30),
                position: Some(position),
                ..Default::default()
            },
        );
        let now = Instant::now();
        let decide = |state: &AuthoritativeState| {
            decide_next_with_nearby_services(
                &Snapshot::from_state(state),
                &BTreeSet::new(),
                now,
                false,
                None,
                Some(trainer),
                true,
            )
        };
        let offer = wow_state::trainer::TrainerSpellOffer {
            spell: 1459,
            usable: 0,
            cost_copper: 9,
            required_level: 1,
            required_skill_line: 0,
            required_skill_rank: 0,
        };
        state.trainer = wow_state::trainer::TrainerState {
            trainer: Some(trainer),
            trainer_type: Some(0),
            offers: vec![offer.clone()],
        };

        // Level 3 Mage with 108c buying a 9c spell (no reserve below level 10).
        state.inventory.money = 108;
        assert_eq!(class_training_required_budget(&offer, 3), 9);
        assert_eq!(
            class_training_minimum_budget(&Snapshot::from_state(&state)),
            Some(9)
        );
        assert!(class_training_has_affordable_offer(&Snapshot::from_state(
            &state
        )));
        assert_eq!(
            class_training_report(&Snapshot::from_state(&state), Some(trainer))
                .offers
                .unwrap()[0]
                .affordable_with_reserve,
            Some(true)
        );
        assert_eq!(
            decide(&state),
            MaintenanceDecision::TrainerBuy {
                trainer,
                spell: 1459,
            }
        );

        // Insufficient funds at level 3 (8c < 9c).
        state.inventory.money = 8;
        assert!(!class_training_has_affordable_offer(&Snapshot::from_state(
            &state
        )));
        assert_eq!(
            class_training_report(&Snapshot::from_state(&state), Some(trainer))
                .offers
                .unwrap()[0]
                .affordable_with_reserve,
            Some(false)
        );
        assert_eq!(decide(&state), MaintenanceDecision::Satisfied);

        // Level 9 exact boundary (no reserve).
        state.entities.0.get_mut(&player).unwrap().level = Some(9);
        let offer_50 = wow_state::trainer::TrainerSpellOffer {
            spell: 2000,
            usable: 0,
            cost_copper: 50,
            required_level: 8,
            required_skill_line: 0,
            required_skill_rank: 0,
        };
        state.trainer.offers = vec![offer_50.clone()];
        assert_eq!(class_training_required_budget(&offer_50, 9), 50);
        state.inventory.money = 49;
        assert!(!class_training_has_affordable_offer(&Snapshot::from_state(
            &state
        )));
        assert_eq!(decide(&state), MaintenanceDecision::Satisfied);
        state.inventory.money = 50;
        assert!(class_training_has_affordable_offer(&Snapshot::from_state(
            &state
        )));
        assert_eq!(
            class_training_report(&Snapshot::from_state(&state), Some(trainer))
                .offers
                .unwrap()[0]
                .affordable_with_reserve,
            Some(true)
        );
        assert_eq!(
            decide(&state),
            MaintenanceDecision::TrainerBuy {
                trainer,
                spell: 2000,
            }
        );

        // Level 10 exact boundary (1,000c reserve applies).
        state.entities.0.get_mut(&player).unwrap().level = Some(10);
        let reserve = wow_domain::MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER;
        assert_eq!(class_training_required_budget(&offer_50, 10), reserve + 50);
        state.inventory.money = reserve + 49;
        assert_eq!(
            class_training_minimum_budget(&Snapshot::from_state(&state)),
            Some(reserve + 50)
        );
        assert!(!class_training_has_affordable_offer(&Snapshot::from_state(
            &state
        )));
        assert_eq!(
            class_training_report(&Snapshot::from_state(&state), Some(trainer))
                .offers
                .unwrap()[0]
                .affordable_with_reserve,
            Some(false)
        );
        assert_eq!(decide(&state), MaintenanceDecision::Satisfied);
        state.inventory.money = reserve + 50;
        assert!(class_training_has_affordable_offer(&Snapshot::from_state(
            &state
        )));
        assert_eq!(
            class_training_report(&Snapshot::from_state(&state), Some(trainer))
                .offers
                .unwrap()[0]
                .affordable_with_reserve,
            Some(true)
        );
        assert_eq!(
            decide(&state),
            MaintenanceDecision::TrainerBuy {
                trainer,
                spell: 2000,
            }
        );

        // Authoritative learned-spell confirmation still governs completion.
        state.capabilities.spells.insert(2000);
        let row = &class_training_report(&Snapshot::from_state(&state), Some(trainer))
            .offers
            .unwrap()[0];
        assert_eq!(row.status, ClassTrainingOfferStatus::Known);
        assert_eq!(row.affordable_with_reserve, None);
        assert_eq!(decide(&state), MaintenanceDecision::Satisfied);
    }
    use wow_state::{
        AuthoritativeState, Snapshot,
        auras::AuraInstance,
        entities::EntityState,
        inventory::{InventoryItemInstance, ItemTemplateMetadata},
    };

    fn authoritative_caster(state: &mut AuthoritativeState, entity: EntityId) {
        state.entities.0.insert(
            entity,
            EntityState {
                id: entity,
                power_type: Some(0),
                power: Some((10_000, 10_000)),
                health: Some((10_000, 10_000)),
                base_health: Some(10_000),
                base_mana: Some(10_000),
                power_cost_modifiers: Some([0; 7]),
                power_cost_multipliers: Some([0.0; 7]),
                shapeshift_form: Some(0),
                aura_state: Some(0),
                ..Default::default()
            },
        );
    }

    #[test]
    fn battle_stance_only_fills_a_confirmed_empty_warrior_stance() {
        let player = EntityId(7);
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(1);
        state.capabilities.spells.insert(BATTLE_STANCE_SPELL);
        authoritative_caster(&mut state, player);
        let entity = state.entities.0.get_mut(&player).unwrap();
        entity.power_type = Some(1);
        entity.unit_flags = Some(0);
        state.auras.by_entity.entry(player).or_default();
        let now = Instant::now();
        let select = |state: &AuthoritativeState, retry| {
            decide_next(&Snapshot::from_state(state), retry, now, false)
        };
        let no_retry = BTreeSet::new();
        assert_eq!(
            select(&state, &no_retry),
            MaintenanceDecision::Cast {
                family: "battle_stance".into(),
                spell: BATTLE_STANCE_SPELL,
                target: player,
            }
        );
        let retry = BTreeSet::from([(BATTLE_STANCE_SPELL, player)]);
        assert_eq!(select(&state, &retry), MaintenanceDecision::Satisfied);
        for form in [None, Some(17), Some(18), Some(19)] {
            state.entities.0.get_mut(&player).unwrap().shapeshift_form = form;
            assert_eq!(select(&state, &no_retry), MaintenanceDecision::Satisfied);
        }
        state.entities.0.get_mut(&player).unwrap().shapeshift_form = Some(0);
        state.position.moving = true;
        assert!(!matches!(
            select(&state, &no_retry),
            MaintenanceDecision::Cast { .. }
        ));
        state.position.moving = false;
        state.capabilities.spells.clear();
        assert_eq!(select(&state, &no_retry), MaintenanceDecision::Satisfied);
    }

    fn hunter_state() -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(3);
        state
            .capabilities
            .spells
            .extend([HUNTER_CALL_PET, HUNTER_REVIVE_PET]);
        authoritative_caster(&mut state, EntityId(7));
        let caster = state.entities.0.get_mut(&EntityId(7)).unwrap();
        caster.unit_flags = Some(0);
        caster.mount_display_id = Some(0);
        state.position.player = Some(WorldPosition::default());
        state.auras.by_entity.entry(EntityId(7)).or_default();
        state.pet.control_known = true;
        state
    }

    fn warlock_state() -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(9);
        state.capabilities.specialization_tree = Some(0);
        state.capabilities.spells.extend([687, 688, 697]);
        state.inventory.items.insert(SOUL_SHARD, 2);
        state.inventory.totals_authoritative = true;
        state.inventory.instances_authoritative = true;
        authoritative_caster(&mut state, EntityId(7));
        state.auras.by_entity.entry(EntityId(7)).or_default();
        state.pet.control_known = true;
        state
    }

    fn warlock_with_active_pet() -> AuthoritativeState {
        let mut state = warlock_state();
        state.pet.guid = Some(EntityId(9));
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        state
    }

    #[test]
    fn pet_care_fails_closed_for_unknown_or_unobserved_pet_state() {
        let mut state = hunter_state();
        state.pet.control_known = false;
        assert!(
            hunter_pet_care(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                Instant::now()
            )
            .is_none()
        );
        state.pet.control_known = true;
        state.pet.guid = Some(EntityId(9));
        assert!(
            hunter_pet_care(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                Instant::now()
            )
            .is_none()
        );
    }

    #[test]
    fn pet_care_calls_a_confirmed_absent_pet_and_revives_a_confirmed_dead_pet() {
        let mut state = hunter_state();
        let now = Instant::now();
        assert!(matches!(
            hunter_pet_care(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                now
            ),
            Some(MaintenanceDecision::Cast { spell: 883, .. })
        ));
        let mut dead = EntityState {
            id: EntityId(9),
            kind: wow_state::entities::EntityKind::Unit,
            position: state.position.player,
            health: Some((0, 100)),
            ..Default::default()
        };
        dead.mark_dead();
        state.pet.guid = Some(EntityId(9));
        state.entities.0.insert(EntityId(9), dead);
        assert!(matches!(
            hunter_pet_care(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                now
            ),
            Some(MaintenanceDecision::Cast { spell: 982, .. })
        ));
        state.entities.0.get_mut(&EntityId(9)).unwrap().health = Some((50, 100));
        assert!(
            hunter_pet_care(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                now
            )
            .is_none()
        );
    }

    #[test]
    fn hunter_pet_recovery_waits_for_safety_and_rejects_contradictory_corpse_evidence() {
        use wow_state::entities::EntityKind;

        let player = EntityId(7);
        let pet = EntityId(9);
        let mut state = hunter_state();
        let select = |state: &AuthoritativeState| {
            ready_hunter_pet_recovery(&Snapshot::from_state(state), player, 0)
        };
        assert_eq!(select(&state), Some(HUNTER_CALL_PET));
        let ready = state.clone();
        state.position.moving = true;
        assert_eq!(select(&state), None);
        state = ready.clone();
        state.transport.attached = Some(true);
        assert_eq!(select(&state), None);
        state = ready.clone();
        state.entities.0.get_mut(&player).unwrap().unit_flags = Some(0x0008_0000);
        assert_eq!(select(&state), None);
        state = ready.clone();
        state.entities.0.get_mut(&player).unwrap().unit_flags = None;
        assert_eq!(select(&state), None);
        state = ready;
        state.entities.0.insert(
            pet,
            EntityState {
                id: pet,
                kind: EntityKind::Unit,
                summoned_by: Some(player),
                position: state.position.player,
                health: Some((1, 100)),
                ..Default::default()
            },
        );
        assert_eq!(
            select(&state),
            None,
            "an observed living owned unit contradicts an empty bar"
        );
        state.pet.guid = Some(pet);
        let corpse = state.entities.0.get_mut(&pet).unwrap();
        corpse.health = Some((0, 100));
        assert_eq!(select(&state), Some(HUNTER_REVIVE_PET));
        let ready = state.clone();
        state.entities.0.get_mut(&pet).unwrap().summoned_by = Some(EntityId(55));
        assert_eq!(select(&state), None);
        state = ready.clone();
        state.entities.0.get_mut(&pet).unwrap().kind = EntityKind::Player;
        assert_eq!(select(&state), None);
        state = ready.clone();
        state.entities.0.get_mut(&pet).unwrap().health = Some((0, 0));
        assert_eq!(select(&state), None);
        state = ready;
        state.entities.0.get_mut(&pet).unwrap().position = Some(WorldPosition {
            map: 1,
            ..Default::default()
        });
        assert_eq!(select(&state), None);
    }

    #[test]
    fn death_knight_restores_only_the_talented_persistent_ghoul() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(6);
        state.capabilities.spells.insert(46584);
        state
            .capabilities
            .active_talents
            .push(wow_state::capabilities::TalentRank {
                talent_id: 1984,
                rank: 0,
            });
        authoritative_caster(&mut state, EntityId(7));
        state.auras.by_entity.entry(EntityId(7)).or_default();
        state.pet.control_known = true;
        assert_eq!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::SummonPet {
                spell: 46584,
                player: EntityId(7)
            }
        );

        state.pet.guid = Some(EntityId(9));
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        assert_ne!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::SummonPet {
                spell: 46584,
                player: EntityId(7)
            }
        );

        state.capabilities.active_talents.clear();
        state.pet.guid = None;
        assert_ne!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::SummonPet {
                spell: 46584,
                player: EntityId(7)
            }
        );
    }

    #[test]
    fn mage_restores_water_elemental_only_with_proven_eternal_water_glyph() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(8);
        state.capabilities.spells.insert(MAGE_WATER_ELEMENTAL_SPELL);
        state.capabilities.active_glyph_properties = Some(vec![871]);
        authoritative_caster(&mut state, EntityId(7));
        state.auras.by_entity.entry(EntityId(7)).or_default();
        state.pet.control_known = true;
        assert_eq!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::SummonPet {
                spell: MAGE_WATER_ELEMENTAL_SPELL,
                player: EntityId(7)
            }
        );

        state.capabilities.active_glyph_properties = None;
        assert_ne!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::SummonPet {
                spell: MAGE_WATER_ELEMENTAL_SPELL,
                player: EntityId(7)
            }
        );
        state.capabilities.active_glyph_properties = Some(vec![u16::MAX]);
        assert_ne!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::SummonPet {
                spell: MAGE_WATER_ELEMENTAL_SPELL,
                player: EntityId(7)
            }
        );
    }

    #[test]
    fn pet_setup_sets_defensive_then_enables_default_autocast() {
        let mut state = hunter_state();
        state.pet.guid = Some(EntityId(9));
        state.pet.reaction = Some(2);
        state.pet.abilities.push(wow_state::pets::PetAbilityState {
            spell: 2641,
            autocast: Some(false),
        });
        let now = Instant::now();
        assert_eq!(
            pet_setup(&Snapshot::from_state(&state), &BTreeSet::new(), now),
            Some(MaintenanceDecision::PetReaction {
                pet: EntityId(9),
                reaction: 1
            })
        );
        state.pet.reaction = Some(1);
        assert_eq!(
            pet_setup(&Snapshot::from_state(&state), &BTreeSet::new(), now),
            Some(MaintenanceDecision::PetAutocast {
                pet: EntityId(9),
                spell: 2641,
                enabled: true
            })
        );
    }

    #[test]
    fn pet_setup_keeps_manual_control_spells_off_and_taunts_solo_only() {
        let mut state = hunter_state();
        state.pet.guid = Some(EntityId(9));
        state.pet.reaction = Some(1);
        state.pet.abilities = vec![
            wow_state::pets::PetAbilityState {
                spell: 19505,
                autocast: Some(true),
            },
            wow_state::pets::PetAbilityState {
                spell: 2649,
                autocast: Some(false),
            },
        ];
        let now = Instant::now();
        assert_eq!(
            pet_setup(&Snapshot::from_state(&state), &BTreeSet::new(), now),
            Some(MaintenanceDecision::PetAutocast {
                pet: EntityId(9),
                spell: 19505,
                enabled: false
            })
        );
        state.pet.abilities.remove(0);
        assert_eq!(
            pet_setup(&Snapshot::from_state(&state), &BTreeSet::new(), now),
            Some(MaintenanceDecision::PetAutocast {
                pet: EntityId(9),
                spell: 2649,
                enabled: true
            })
        );
        state.group.lifecycle = GroupLifecycle::Active;
        assert_eq!(
            pet_setup(&Snapshot::from_state(&state), &BTreeSet::new(), now),
            None
        );
    }

    #[test]
    fn gear_maintenance_selects_a_scored_bag_upgrade() {
        let mut state = hunter_state();
        state.inventory.instances_authoritative = true;
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.instances.insert(
            EntityId(44),
            InventoryItemInstance {
                item: 100,
                guid: EntityId(44),
                backpack_slot: 23,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            100,
            ItemTemplateMetadata {
                item_class: 4,
                inventory_type: 1,
                quality: 2,
                item_level: 10,
                ..Default::default()
            },
        );
        state.inventory.equipped_items.insert(0, 101);
        state
            .entities
            .0
            .get_mut(&EntityId(7))
            .expect("player")
            .level = Some(10);
        assert_eq!(
            gear_upgrade(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                Instant::now()
            ),
            None
        );
        state.inventory.item_metadata.insert(
            101,
            ItemTemplateMetadata {
                item_class: 4,
                inventory_type: 1,
                item_level: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            gear_upgrade(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                Instant::now()
            ),
            Some(MaintenanceDecision::EquipItem {
                item: 100,
                item_guid: EntityId(44),
                destination_slot: 0,
                player: EntityId(7)
            })
        );
    }

    #[test]
    fn equipment_maintenance_does_not_reselect_a_confirmed_equipped_instance() {
        let (mut state, _, _) = gear_vendor_state();
        let now = Instant::now();
        let player = EntityId(7);
        let ring = EntityId(44);
        let spare = EntityId(45);
        state.inventory.item_metadata.insert(
            100,
            ItemTemplateMetadata {
                item_class: 4,
                inventory_type: 11,
                item_level: 20,
                quality: 2,
                ..Default::default()
            },
        );
        let row = |guid, backpack_slot| InventoryItemInstance {
            item: 100,
            guid,
            backpack_slot,
            count: 1,
        };
        state.inventory.instances.insert(ring, row(ring, 23));
        let pick = |state: &AuthoritativeState| {
            gear_upgrade(&Snapshot::from_state(state), player, &BTreeSet::new(), now)
        };
        assert!(matches!(pick(&state), Some(MaintenanceDecision::EquipItem {
            item_guid, destination_slot: 10, ..
        }) if item_guid == ring));

        // Equipment confirmation can precede the backpack update. The stale
        // row would otherwise look like an upgrade for the empty other slot.
        state.inventory.equipped_items.insert(10, 100);
        state.inventory.equipped_item_instances.insert(
            10,
            wow_state::inventory::EquippedItemInstance {
                item: 100,
                guid: ring,
                ..Default::default()
            },
        );
        assert!(pick(&state).is_none());
        assert!(pick(&state).is_none());

        state.inventory.instances.insert(spare, row(spare, 24));
        assert!(matches!(pick(&state), Some(MaintenanceDecision::EquipItem {
            item_guid, destination_slot: 11, ..
        }) if item_guid == spare));
        state.inventory.instances_authoritative = false;
        assert!(pick(&state).is_none());
    }

    #[test]
    fn gear_maintenance_equips_exact_one_percent_upgrade() {
        let (mut state, _, _) = gear_vendor_state();
        let player = EntityId(7);
        let item_guid = EntityId(44);
        state.capabilities.class_id = Some(1);
        state.inventory.equipment_authoritative = true;
        state.inventory.equipped_items.insert(0, 101);
        state.inventory.instances.insert(
            item_guid,
            InventoryItemInstance {
                item: 100,
                guid: item_guid,
                backpack_slot: 23,
                count: 1,
            },
        );
        let armor = |armor| ItemTemplateMetadata {
            item_class: 4,
            subclass: 3,
            inventory_type: 1,
            quality: 1,
            armor,
            ..Default::default()
        };
        // Plain warrior armor is scored by protection alone; 4000 armor is 100 points.
        state.inventory.item_metadata.insert(101, armor(4000));
        let retry = BTreeSet::new();
        let now = Instant::now();
        for (protection, equips) in [(4039, false), (4040, true), (4041, true)] {
            state.inventory.item_metadata.insert(100, armor(protection));
            assert_eq!(
                gear_upgrade(&Snapshot::from_state(&state), player, &retry, now),
                equips.then_some(MaintenanceDecision::EquipItem {
                    item: 100,
                    item_guid,
                    destination_slot: 0,
                    player,
                }),
                "candidate armor {protection}"
            );
        }
    }

    fn gear_vendor_state() -> (AuthoritativeState, EntityId, WorldPosition) {
        let vendor = EntityId(55);
        let position = WorldPosition {
            map: 1,
            point: wow_domain::Vec3::new(10.0, 20.0, 0.0),
            orientation: 0.0,
        };
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.position.player = Some(position);
        state.capabilities.class_id = Some(8);
        state.inventory.instances_authoritative = true;
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.free_slots = 2;
        state.inventory.free_slots_authoritative = true;
        state.inventory.money = 10_000;
        state.inventory.money_authoritative = true;
        state.inventory.vendor = Some(vendor);
        state.entities.0.insert(
            EntityId(7),
            wow_state::entities::EntityState {
                id: EntityId(7),
                level: Some(20),
                ..Default::default()
            },
        );
        (state, vendor, position)
    }

    fn gear_offer(item: u32, slot: u32, price_copper: u32) -> wow_state::inventory::VendorOffer {
        wow_state::inventory::VendorOffer {
            slot,
            item,
            stock: Some(1),
            price_copper,
            buy_count: 1,
            extended_cost: 0,
        }
    }

    fn gear_metadata(item_level: u32) -> wow_state::inventory::ItemTemplateMetadata {
        wow_state::inventory::ItemTemplateMetadata {
            item_class: 4,
            inventory_type: 1,
            quality: 1,
            item_level,
            required_level: 1,
            ..Default::default()
        }
    }

    #[test]
    fn class_spell_precedes_optional_gear_list_query_purchase_but_free_equipment_wins() {
        use wow_state::inventory::{InventoryItemInstance, VendorInventory};
        let (mut state, vendor, position) = gear_vendor_state();
        let player = EntityId(7);
        let trainer = EntityId(56);
        state.entities.0.get_mut(&player).unwrap().level = Some(5);
        state.auras.by_entity.entry(player).or_default();
        state.entities.0.insert(
            trainer,
            EntityState {
                id: trainer,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                npc_flags: Some(0x30),
                position: Some(position),
                ..Default::default()
            },
        );
        state.trainer = wow_state::trainer::TrainerState {
            trainer: Some(trainer),
            trainer_type: Some(0),
            offers: vec![wow_state::trainer::TrainerSpellOffer {
                spell: 116,
                cost_copper: 100,
                required_level: 4,
                ..Default::default()
            }],
        };
        let now = Instant::now();
        let retry = BTreeSet::new();
        let decide = |state: &AuthoritativeState| {
            decide_next_with_nearby_services(
                &Snapshot::from_state(state),
                &retry,
                now,
                false,
                Some(vendor),
                Some(trainer),
                true,
            )
        };
        // With no trainer offer, existing vendor-list path is still viable.
        state.capabilities.spells.insert(116);
        assert_eq!(
            decide(&state),
            MaintenanceDecision::GearVendorList { vendor }
        );
        state.capabilities.spells.remove(&116);
        assert_eq!(
            decide(&state),
            MaintenanceDecision::TrainerBuy {
                trainer,
                spell: 116
            }
        );
        state.inventory.vendor_inventory = Some(VendorInventory {
            vendor,
            offers: vec![gear_offer(100, 3, 50)],
        });
        assert_eq!(
            decide(&state),
            MaintenanceDecision::TrainerBuy {
                trainer,
                spell: 116
            }
        );
        state.inventory.item_metadata.insert(
            100,
            wow_state::inventory::ItemTemplateMetadata {
                subclass: 1,
                ..gear_metadata(5)
            },
        );
        assert_eq!(
            decide(&state),
            MaintenanceDecision::TrainerBuy {
                trainer,
                spell: 116
            }
        );
        state.capabilities.spells.insert(116);
        assert!(matches!(
            decide(&state),
            MaintenanceDecision::GearVendorBuy { item: 100, .. }
        ));
        state.capabilities.spells.remove(&116);
        state.inventory.instances.insert(
            EntityId(10),
            InventoryItemInstance {
                item: 100,
                guid: EntityId(10),
                count: 1,
                backpack_slot: 23,
            },
        );
        assert!(matches!(
            decide(&state),
            MaintenanceDecision::EquipItem { item: 100, .. }
        ));
    }

    #[test]
    fn low_level_vendor_affinity_uses_shared_armor_tier_and_real_base_stock() {
        use GearVendorAffinity::*;
        let (mut state, vendor, _) = gear_vendor_state();
        state.entities.0.get_mut(&EntityId(7)).unwrap().level = Some(5);
        state.inventory.money = 2_000;
        for (class, cloth_leather, chainmail) in [
            (8, PreferredBodyArmor, Irrelevant),
            (5, PreferredBodyArmor, Irrelevant),
            (9, PreferredBodyArmor, Irrelevant),
            (1, Compatible, PreferredBodyArmor),
            (2, Compatible, PreferredBodyArmor),
            (3, PreferredBodyArmor, Irrelevant),
            (4, PreferredBodyArmor, Irrelevant),
            (7, PreferredBodyArmor, Compatible),
            (11, PreferredBodyArmor, Irrelevant),
        ] {
            state.capabilities.class_id = Some(class);
            let snapshot = Snapshot::from_state(&state);
            assert_eq!(
                low_level_gear_vendor_affinity(&snapshot, 190, Some(vendor)),
                Some(cloth_leather),
                "class {class}"
            );
            assert_eq!(
                low_level_gear_vendor_affinity(&snapshot, 1213, Some(vendor)),
                Some(chainmail),
                "class {class}"
            );
        }
        state.capabilities.class_id = Some(8);
        state.professions.skills.insert(136, (1, 25));
        assert_eq!(
            low_level_gear_vendor_affinity(&Snapshot::from_state(&state), 78, Some(vendor)),
            Some(Compatible)
        );
        assert_eq!(
            low_level_gear_vendor_affinity(&Snapshot::from_state(&state), u32::MAX, Some(vendor)),
            Some(Unknown)
        );
        state.inventory.money = wow_domain::MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER;
        assert_eq!(
            low_level_gear_vendor_affinity(&Snapshot::from_state(&state), 190, Some(vendor)),
            Some(Irrelevant)
        );
        assert_eq!(crate::gear::preferred_body_armor_subclass(3, 39), Some(2));
        assert_eq!(crate::gear::preferred_body_armor_subclass(3, 40), Some(3));
        assert_eq!(crate::gear::preferred_body_armor_subclass(1, 40), Some(4));
    }

    #[test]
    fn gear_vendor_open_retry_bypass_is_only_current_solo_low_level_quote() {
        let (mut state, vendor, _) = gear_vendor_state();
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![gear_offer(100, 3, 50)],
        });
        state.inventory.item_metadata.insert(
            100,
            wow_state::inventory::ItemTemplateMetadata {
                subclass: 1,
                ..gear_metadata(5)
            },
        );
        let now = Instant::now();
        let retry = BTreeSet::from([(0, vendor)]);
        assert_eq!(
            gear_vendor_upgrade(
                &Snapshot::from_state(&state),
                EntityId(7),
                &retry,
                now,
                Some(vendor)
            ),
            None
        );
        state.entities.0.get_mut(&EntityId(7)).unwrap().level = Some(5);
        assert_eq!(
            gear_vendor_upgrade(
                &Snapshot::from_state(&state),
                EntityId(7),
                &retry,
                now,
                Some(vendor)
            ),
            Some(MaintenanceDecision::GearVendorBuy {
                vendor,
                item: 100,
                slot: 3
            })
        );
        state.group.lifecycle = GroupLifecycle::Active;
        assert_eq!(
            gear_vendor_upgrade(
                &Snapshot::from_state(&state),
                EntityId(7),
                &retry,
                now,
                Some(vendor)
            ),
            None
        );
    }

    #[test]
    fn low_level_vendor_affinity_distinguishes_unobserved_and_absent_weapon_proficiency() {
        use GearVendorAffinity::*;
        let (mut state, vendor, position) = gear_vendor_state();
        state.entities.0.get_mut(&EntityId(7)).unwrap().level = Some(5);
        state.entities.0.insert(
            vendor,
            wow_state::entities::EntityState {
                id: vendor,
                entry: 78,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                position: Some(position),
                ..Default::default()
            },
        );
        state.inventory.money = 2_000;
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![gear_offer(100, 3, 50)],
        });
        state.inventory.item_metadata.insert(
            100,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 2,
                subclass: 10,
                inventory_type: 17,
                damage_min: 1.0,
                damage_max: 2.0,
                delay_ms: 1000,
                ..gear_metadata(5)
            },
        );
        let snap = Snapshot::from_state(&state);
        assert_eq!(
            low_level_gear_vendor_affinity(&snap, 78, Some(vendor)),
            Some(Unknown)
        );
        assert_eq!(
            gear_vendor_upgrade(
                &snap,
                EntityId(7),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor)
            ),
            None
        );
        state.professions.known = true;
        let snap = Snapshot::from_state(&state);
        assert_eq!(
            low_level_gear_vendor_affinity(&snap, 78, Some(vendor)),
            Some(Irrelevant)
        );
        assert_eq!(
            gear_vendor_upgrade(
                &snap,
                EntityId(7),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor)
            ),
            None
        );
    }

    #[test]
    fn low_level_vendor_affinity_live_quote_overrides_base_hint_and_purchase_stays_validated() {
        use GearVendorAffinity::*;
        let (mut state, vendor, position) = gear_vendor_state();
        state.entities.0.get_mut(&EntityId(7)).unwrap().level = Some(5);
        state.entities.0.insert(
            vendor,
            wow_state::entities::EntityState {
                id: vendor,
                entry: 1213,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                position: Some(position),
                ..Default::default()
            },
        );
        state.inventory.money = 2_000;
        let now = Instant::now();
        let snap = Snapshot::from_state(&state);
        assert_eq!(
            low_level_gear_vendor_affinity(&snap, 1213, Some(vendor)),
            Some(Irrelevant)
        );
        assert_eq!(
            gear_vendor_upgrade(&snap, EntityId(7), &BTreeSet::new(), now, Some(vendor)),
            None
        );
        assert!(gear_ready_for_recovery_purchase(
            &snap,
            EntityId(7),
            now,
            Some(vendor)
        ));
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![gear_offer(100, 3, 50)],
        });
        let snap = Snapshot::from_state(&state);
        assert_eq!(
            low_level_gear_vendor_affinity(&snap, 1213, Some(vendor)),
            Some(Unknown)
        );
        state.inventory.item_metadata.insert(
            100,
            wow_state::inventory::ItemTemplateMetadata {
                subclass: 1,
                ..gear_metadata(5)
            },
        );
        let snap = Snapshot::from_state(&state);
        assert_eq!(
            low_level_gear_vendor_affinity(&snap, 1213, Some(vendor)),
            Some(PreferredBodyArmor)
        );
        assert_eq!(
            gear_vendor_upgrade(&snap, EntityId(7), &BTreeSet::new(), now, Some(vendor)),
            Some(MaintenanceDecision::GearVendorBuy {
                vendor,
                item: 100,
                slot: 3
            })
        );
        state
            .inventory
            .item_metadata
            .get_mut(&100)
            .unwrap()
            .subclass = 3;
        let snap = Snapshot::from_state(&state);
        assert_eq!(
            low_level_gear_vendor_affinity(&snap, 190, Some(vendor)),
            Some(Irrelevant)
        );
        assert_eq!(
            gear_vendor_upgrade(&snap, EntityId(7), &BTreeSet::new(), now, Some(vendor)),
            None
        );
        state.group.lifecycle = GroupLifecycle::Active;
        assert_eq!(
            low_level_gear_vendor_affinity(&Snapshot::from_state(&state), 1213, Some(vendor)),
            None
        );
    }

    #[test]
    fn recovery_purchases_wait_for_observed_gear_and_then_use_existing_stock_budget() {
        let (mut state, vendor, _) = gear_vendor_state();
        let player = EntityId(7);
        let now = Instant::now();
        state.inventory.money_authoritative = true;
        state.inventory.free_slots_authoritative = true;
        state.auras.by_entity.entry(player).or_default();
        state.inventory.item_metadata.insert(100, gear_metadata(10));
        state.inventory.item_metadata.insert(
            119,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Lesser Healing Potion".into(),
                item_class: 0,
                subclass: 1,
                use_spell_id: 112,
                required_level: 1,
                ..Default::default()
            },
        );
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![gear_offer(100, 3, 500), gear_offer(119, 4, 100)],
        });
        let snapshot = Snapshot::from_state(&state);
        assert!(!gear_ready_for_recovery_purchase(
            &snapshot,
            player,
            now,
            Some(vendor)
        ));
        assert_eq!(
            decide_next_with_nearby_services(
                &snapshot,
                &BTreeSet::new(),
                now,
                false,
                Some(vendor),
                None,
                false
            ),
            MaintenanceDecision::GearVendorBuy {
                vendor,
                item: 100,
                slot: 3
            }
        );
        state.inventory.equipped_items.insert(0, 100);
        let snapshot = Snapshot::from_state(&state);
        assert!(gear_ready_for_recovery_purchase(
            &snapshot,
            player,
            now,
            Some(vendor)
        ));
        assert_eq!(
            decide_next_with_nearby_services(
                &snapshot,
                &BTreeSet::new(),
                now,
                false,
                Some(vendor),
                None,
                false
            ),
            MaintenanceDecision::RecoveryVendorBuy {
                vendor,
                item: 119,
                slot: 4,
                lots: 1
            }
        );
        state.inventory.money = 1_099;
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            recovery_supply_restock(&snapshot, &BTreeSet::new(), now, Some(vendor)),
            None
        );
    }

    #[test]
    fn solo_price_checks_require_wallet_and_reserve_and_defer_per_vendor() {
        let (mut state, vendor, _) = gear_vendor_state();
        let player = EntityId(7);
        let now = Instant::now();
        let retry = BTreeSet::from([(SOLO_GEAR_PRICE_CHECK_RETRY_KEY, vendor)]);
        let decide = |state: &AuthoritativeState, deferred: &BTreeSet<_>, at| {
            gear_vendor_upgrade(
                &Snapshot::from_state(state),
                player,
                deferred,
                at,
                Some(vendor),
            )
        };
        state.inventory.money_authoritative = false;
        assert_eq!(decide(&state, &BTreeSet::new(), now), None);
        state.inventory.money_authoritative = true;
        state.inventory.money = 1;
        assert_eq!(decide(&state, &BTreeSet::new(), now), None);
        state.inventory.money = 10_000;
        assert_eq!(decide(&state, &retry, now), None);
        assert_eq!(
            decide(&state, &retry, now + Duration::from_secs(86_400)),
            None
        );
        assert_eq!(
            decide(&state, &BTreeSet::new(), now),
            Some(MaintenanceDecision::GearVendorList { vendor })
        );
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![gear_offer(100, 3, 500)],
        });
        state.inventory.item_metadata.insert(100, gear_metadata(10));
        assert_eq!(
            decide(&state, &retry, now),
            Some(MaintenanceDecision::GearVendorBuy {
                vendor,
                item: 100,
                slot: 3,
            }),
            "existing observed affordable and substantial upgrade remains eligible"
        );
        state.inventory.vendor_inventory = None;
        state.group.lifecycle = GroupLifecycle::Active;
        assert_eq!(
            decide(&state, &retry, now),
            Some(MaintenanceDecision::GearVendorList { vendor }),
            "solo discretionary deferral does not change group behavior"
        );
    }

    #[test]
    fn vendor_gear_lists_queries_and_buys_only_a_bounded_usable_upgrade() {
        let (mut state, vendor, _) = gear_vendor_state();
        let now = Instant::now();
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            gear_vendor_upgrade(&snapshot, EntityId(7), &BTreeSet::new(), now, Some(vendor)),
            Some(MaintenanceDecision::GearVendorList { vendor })
        );

        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![gear_offer(100, 3, 500)],
        });
        assert_eq!(
            gear_vendor_upgrade(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                now,
                Some(vendor)
            ),
            Some(MaintenanceDecision::QueryItem { item: 100 })
        );
        state.inventory.item_metadata.insert(100, gear_metadata(10));
        assert_eq!(
            gear_vendor_upgrade(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                now,
                Some(vendor)
            ),
            Some(MaintenanceDecision::GearVendorBuy {
                vendor,
                item: 100,
                slot: 3,
            })
        );
    }

    #[test]
    fn warrior_vendor_boots_upgrade_occupied_zero_armor_starter_slot() {
        use wow_state::inventory::{ItemTemplateMetadata, VendorInventory};
        let (mut state, vendor, _) = gear_vendor_state();
        state.capabilities.class_id = Some(1);
        state.entities.0.get_mut(&EntityId(7)).unwrap().level = Some(5);
        state.inventory.money = 2_187;
        state.inventory.equipped_items.insert(7, 40);
        state.inventory.item_metadata.insert(
            40,
            ItemTemplateMetadata {
                name: "Recruit's Boots".into(),
                item_class: 4,
                subclass: 0,
                inventory_type: 8,
                item_level: 1,
                quality: 1,
                armor: 0,
                ..Default::default()
            },
        );
        state.inventory.item_metadata.insert(
            2383,
            ItemTemplateMetadata {
                name: "Tarnished Chain Boots".into(),
                item_class: 4,
                subclass: 3,
                inventory_type: 8,
                item_level: 5,
                quality: 1,
                required_level: 1,
                armor: 46,
                ..Default::default()
            },
        );
        state.inventory.vendor_inventory = Some(VendorInventory {
            vendor,
            offers: vec![gear_offer(2383, 5, 55)],
        });
        let now = Instant::now();
        let decide = |state: &AuthoritativeState| {
            gear_vendor_upgrade(
                &Snapshot::from_state(state),
                EntityId(7),
                &BTreeSet::new(),
                now,
                Some(vendor),
            )
        };
        let snapshot = Snapshot::from_state(&state);
        let (old, new) = crate::gear::equipment_score_comparison(&snapshot, 2383).unwrap();
        assert_eq!(old, 0.0);
        assert!(new > old);
        assert_eq!(
            vendor_gear_upgrade_destination(&snapshot, 2383),
            Some((7, new))
        );
        let expected = Some(MaintenanceDecision::GearVendorBuy {
            vendor,
            item: 2383,
            slot: 5,
        });
        assert_eq!(decide(&state), expected);
        state.inventory.equipped_items.remove(&7);
        assert_eq!(decide(&state), expected);
        state.inventory.equipped_items.insert(7, 2383);
        assert_eq!(
            decide(&state),
            None,
            "no duplicate purchase of equipped item"
        );
        state.inventory.equipped_items.insert(7, 40);
        state.inventory.money = wow_domain::MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER + 54;
        assert_eq!(decide(&state), None, "preserve the validator reserve");
        state.inventory.money = 2_187;
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].stock = Some(0);
        assert_eq!(decide(&state), None, "respect observed stock");
    }

    #[test]
    fn warrior_equips_higher_armor_bracers_despite_lower_quality_and_item_level() {
        use wow_state::inventory::InventoryItemInstance;
        let (mut state, _, _) = gear_vendor_state();
        state.capabilities.class_id = Some(1);
        state.entities.0.get_mut(&EntityId(7)).unwrap().level = Some(5);
        state.inventory.equipped_items.insert(8, 2124);
        state.inventory.item_metadata.insert(
            2124,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Cracked Leather Bracers".into(),
                item_class: 4,
                subclass: 2,
                inventory_type: 9,
                item_level: 5,
                quality: 1,
                armor: 15,
                required_level: 1,
                ..Default::default()
            },
        );
        state.inventory.instances.insert(
            EntityId(44),
            InventoryItemInstance {
                item: 2651,
                guid: EntityId(44),
                backpack_slot: 23,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            2651,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Flimsy Chain Bracers".into(),
                item_class: 4,
                subclass: 3,
                inventory_type: 9,
                item_level: 4,
                quality: 0,
                armor: 25,
                required_level: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            gear_upgrade(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                Instant::now()
            ),
            Some(MaintenanceDecision::EquipItem {
                item: 2651,
                item_guid: EntityId(44),
                destination_slot: 8,
                player: EntityId(7)
            }),
        );
    }

    #[test]
    fn unarmed_warrior_prioritizes_usable_weapon_without_skipping_training() {
        let (mut state, vendor, _) = gear_vendor_state();
        state.capabilities.class_id = Some(1);
        state.professions.skills.insert(43, (1, 15));
        let inventory = &mut state.inventory;
        inventory.item_metadata.insert(100, gear_metadata(100));
        for (item, subclass, inventory_type, level) in [(49778, 8, 17, 200), (101, 7, 13, 1)] {
            inventory.item_metadata.insert(
                item,
                wow_state::inventory::ItemTemplateMetadata {
                    item_class: 2,
                    subclass,
                    inventory_type,
                    ..gear_metadata(level)
                },
            );
        }
        inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![
                gear_offer(100, 1, 100),
                gear_offer(49778, 2, 100),
                gear_offer(101, 3, 100),
            ],
        });
        let now = Instant::now();
        let player = EntityId(7);
        let retry = BTreeSet::new();
        let buy = |state: &AuthoritativeState| {
            gear_vendor_upgrade(
                &Snapshot::from_state(state),
                player,
                &retry,
                now,
                Some(vendor),
            )
        };
        assert!(matches!(
            buy(&state),
            Some(MaintenanceDecision::GearVendorBuy { item: 101, .. })
        ));
        for (backpack_slot, item) in [(23, 100), (24, 49778), (25, 101)] {
            let guid = EntityId(backpack_slot as u64);
            state.inventory.instances.insert(
                guid,
                wow_state::inventory::InventoryItemInstance {
                    guid,
                    item,
                    count: 1,
                    backpack_slot,
                },
            );
        }
        // Reproduce the initial backpack, then add an armor alternative.
        let weapon = state.inventory.instances.remove(&EntityId(25)).unwrap();
        let armor = state.inventory.instances.remove(&EntityId(23)).unwrap();
        let decide = |state: &AuthoritativeState, vendor| {
            equipment_decision(&Snapshot::from_state(state), player, &retry, now, vendor)
        };
        assert!(decide(&state, None).is_none());
        let report = crate::gear::equipment_report(&state);
        assert_eq!(report["candidates"][0]["reason"], "proficiency_unobserved");
        state.professions.known = true;
        assert_eq!(
            crate::gear::equipment_report(&state)["candidates"][0]["reason"],
            "proficiency_missing"
        );
        assert!(matches!(
            decide(&state, Some(vendor)),
            Some(MaintenanceDecision::GearVendorBuy { item: 101, .. })
        ));
        let cash = state.inventory.money;
        state.inventory.money = wow_domain::MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER;
        assert!(decide(&state, Some(vendor)).is_none());
        state.inventory.instances.insert(EntityId(23), armor);
        assert!(matches!(
            decide(&state, Some(vendor)),
            Some(MaintenanceDecision::EquipItem { item: 100, .. })
        ));
        state.inventory.instances.insert(EntityId(25), weapon);
        state.inventory.money = 0;
        state.inventory.equipped_items.insert(9, 9999); // unrelated gloves still loading
        assert!(matches!(
            decide(&state, Some(vendor)),
            Some(MaintenanceDecision::EquipItem { item: 101, .. })
        ));
        state.inventory.money = cash;
        let pending = BTreeSet::from([(101, player), (100, player)]);
        assert!(
            equipment_decision(
                &Snapshot::from_state(&state),
                player,
                &pending,
                now,
                Some(vendor)
            )
            .is_none()
        );
        let equip = |state: &AuthoritativeState| {
            gear_upgrade(&Snapshot::from_state(state), player, &retry, now)
        };
        assert!(matches!(
            equip(&state),
            Some(MaintenanceDecision::EquipItem {
                item: 101,
                destination_slot: 15,
                ..
            })
        ));
        state.inventory.instances.remove(&EntityId(25));
        state.inventory.equipped_items.insert(15, 101);
        assert!(matches!(
            equip(&state),
            Some(MaintenanceDecision::EquipItem { item: 100, .. })
        ));
        state.professions.skills.insert(55, (1, 15));
        assert!(matches!(
            equip(&state),
            Some(MaintenanceDecision::EquipItem { item: 49778, .. })
        ));
    }

    #[test]
    fn vendor_gear_does_not_buy_a_weapon_before_training_or_buy_it_twice() {
        use wow_state::inventory::InventoryItemInstance;

        let (mut state, vendor, _) = gear_vendor_state();
        state.capabilities.class_id = Some(1);
        state.entities.0.get_mut(&EntityId(7)).unwrap().level = Some(5);
        let gun = 2509;
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![gear_offer(gun, 1, 500)],
        });
        state.inventory.item_metadata.insert(
            gun,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 2,
                subclass: 3,
                inventory_type: 26,
                ..gear_metadata(10)
            },
        );
        let now = Instant::now();
        let decide = |state: &AuthoritativeState| {
            gear_vendor_upgrade(
                &Snapshot::from_state(state),
                EntityId(7),
                &BTreeSet::new(),
                now,
                Some(vendor),
            )
        };
        assert_eq!(decide(&state), None);
        state.professions.skills.insert(46, (1, 25));
        assert!(matches!(
            decide(&state),
            Some(MaintenanceDecision::GearVendorBuy { item: 2509, .. })
        ));
        state.inventory.items.insert(gun, 1);
        assert_eq!(
            decide(&state),
            None,
            "counts may arrive before item-instance details"
        );
        state.inventory.items.remove(&gun);
        state.inventory.instances.insert(
            EntityId(44),
            InventoryItemInstance {
                guid: EntityId(44),
                item: gun,
                count: 1,
                backpack_slot: 23,
            },
        );
        assert_eq!(
            decide(&state),
            None,
            "keep an owned copy even if the equip never completed"
        );
        assert!(matches!(
            gear_upgrade(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                now
            ),
            Some(MaintenanceDecision::EquipItem {
                item: 2509,
                destination_slot: 17,
                ..
            })
        ));
        state.professions.skills.remove(&46);
        assert_eq!(
            gear_upgrade(
                &Snapshot::from_state(&state),
                EntityId(7),
                &BTreeSet::new(),
                now
            ),
            None
        );
    }

    #[test]
    fn vendor_gear_requires_authoritative_free_space_budget_and_safe_offer() {
        let (mut state, vendor, _) = gear_vendor_state();
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![gear_offer(100, 3, 500)],
        });
        state.inventory.item_metadata.insert(100, gear_metadata(10));
        let now = Instant::now();
        let decide = |state: &AuthoritativeState| {
            gear_vendor_upgrade(
                &Snapshot::from_state(state),
                EntityId(7),
                &BTreeSet::new(),
                now,
                Some(vendor),
            )
        };
        assert!(matches!(
            decide(&state),
            Some(MaintenanceDecision::GearVendorBuy { .. })
        ));

        state.inventory.free_slots = 0;
        assert_eq!(decide(&state), None);
        state.inventory.free_slots = 1;
        state.inventory.instances_authoritative = false;
        assert_eq!(decide(&state), None);
        state.inventory.instances_authoritative = true;
        state.inventory.money = 1_999;
        assert_eq!(decide(&state), None);
        state.inventory.money = 10_000;
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].stock = Some(0);
        assert_eq!(decide(&state), None);
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].stock = Some(1);
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].extended_cost = 1;
        assert_eq!(decide(&state), None);
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].extended_cost = 0;
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].price_copper = 2_501;
        assert_eq!(decide(&state), None);
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].price_copper = 500;
        state.entities.0.get_mut(&EntityId(7)).unwrap().unit_flags = Some(0x0008_0000);
        assert_eq!(decide(&state), None);
        state.entities.0.get_mut(&EntityId(7)).unwrap().unit_flags = Some(0);
        state.transport.attached = Some(true);
        assert_eq!(decide(&state), None);
    }

    #[test]
    fn vendor_gear_skips_nearby_quest_offers_and_small_upgrades() {
        let (mut state, vendor, position) = gear_vendor_state();
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![gear_offer(100, 3, 100)],
        });
        state.inventory.item_metadata.insert(100, gear_metadata(10));
        let giver = EntityId(22);
        state.entities.0.insert(
            giver,
            wow_state::entities::EntityState {
                id: giver,
                position: Some(WorldPosition {
                    point: wow_domain::Vec3::new(position.point.x + 39.0, position.point.y, 0.0),
                    ..position
                }),
                ..Default::default()
            },
        );
        state
            .quests
            .offers
            .insert(12, wow_state::quests::QuestOffer { giver, icon: 0 });
        let decide = |state: &AuthoritativeState| {
            gear_vendor_upgrade(
                &Snapshot::from_state(state),
                EntityId(7),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            )
        };
        assert_eq!(decide(&state), None);

        state.quests.offers.clear();
        state.inventory.item_metadata.insert(
            101,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 4,
                inventory_type: 1,
                quality: 1,
                item_level: 10,
                ..Default::default()
            },
        );
        state.inventory.equipped_items.insert(0, 101);
        state.inventory.item_metadata.insert(
            101,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 4,
                inventory_type: 1,
                quality: 1,
                item_level: 10,
                ..Default::default()
            },
        );
        state.inventory.item_metadata.insert(100, gear_metadata(10));
        // Equal gear score does not reach the required five percent improvement.
        assert_eq!(decide(&state), None);
    }

    #[test]
    fn vendor_gear_ranks_by_gain_then_price_then_item_id() {
        let (mut state, vendor, _) = gear_vendor_state();
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![
                gear_offer(102, 1, 200),
                gear_offer(101, 2, 200),
                gear_offer(103, 3, 100),
            ],
        });
        state.inventory.item_metadata.insert(102, gear_metadata(10));
        state.inventory.item_metadata.insert(101, gear_metadata(10));
        state.inventory.item_metadata.insert(103, gear_metadata(20));
        let decide = |state: &AuthoritativeState| {
            gear_vendor_upgrade(
                &Snapshot::from_state(state),
                EntityId(7),
                &BTreeSet::new(),
                Instant::now(),
                Some(vendor),
            )
        };
        assert_eq!(
            decide(&state),
            Some(MaintenanceDecision::GearVendorBuy {
                vendor,
                item: 103,
                slot: 3,
            })
        );

        state.inventory.item_metadata.insert(103, gear_metadata(10));
        state.inventory.vendor_inventory.as_mut().unwrap().offers[2].price_copper = 200;
        assert_eq!(
            decide(&state),
            Some(MaintenanceDecision::GearVendorBuy {
                vendor,
                item: 101,
                slot: 2,
            })
        );
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].price_copper = 100;
        assert_eq!(
            decide(&state),
            Some(MaintenanceDecision::GearVendorBuy {
                vendor,
                item: 102,
                slot: 1,
            })
        );
    }

    #[test]
    fn warlock_pet_care_uses_affliction_solo_preference_before_buffs() {
        let state = warlock_state();

        assert_eq!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::SummonPet {
                spell: 697,
                player: EntityId(7)
            }
        );
    }

    #[test]
    fn warlock_pet_care_uses_group_preference_and_falls_back_when_shard_is_missing() {
        let mut state = warlock_state();
        state.group.lifecycle = GroupLifecycle::Active;
        state.capabilities.spells.insert(691);
        state.inventory.items.clear();
        let decision = decide_next(
            &Snapshot::from_state(&state),
            &BTreeSet::new(),
            Instant::now(),
            false,
        );
        assert!(matches!(
            decision,
            MaintenanceDecision::SummonPet { spell: 688, .. }
        ));
    }

    #[test]
    fn warlock_pet_care_uses_demonology_and_destruction_preferences() {
        let mut state = warlock_state();
        state.capabilities.specialization_tree = Some(1);
        state.capabilities.spells.extend([30146, 691]);
        assert!(matches!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::SummonPet { spell: 30146, .. }
        ));

        state.capabilities.specialization_tree = Some(2);
        assert!(matches!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::SummonPet { spell: 688, .. }
        ));
    }

    #[test]
    fn warlock_pet_care_can_probe_unknown_pet_control_and_obeys_retry_window() {
        let mut state = warlock_state();
        state.pet.control_known = false;
        let now = Instant::now();
        let snap = Snapshot::from_state(&state);
        assert!(matches!(
            decide_next(&snap, &BTreeSet::new(), now, false),
            MaintenanceDecision::SummonPet { spell: 697, .. }
        ));
        let retry = BTreeSet::from([(697, EntityId(7))]);
        assert!(!matches!(
            decide_next(&snap, &retry, now, false),
            MaintenanceDecision::SummonPet { .. }
        ));
    }

    #[test]
    fn warlock_pet_care_does_not_replace_a_live_pet() {
        let mut state = warlock_state();
        state.pet.guid = Some(EntityId(9));
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                health: Some((50, 100)),
                ..Default::default()
            },
        );

        assert!(matches!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::Cast {
                family,
                spell: 687,
                target: EntityId(7)
            } if family == "warlock_armor"
        ));
    }

    #[test]
    fn warlock_pet_care_uses_a_lower_ready_summon_without_a_soul_shard() {
        let mut state = warlock_state();
        state.inventory.items.clear();

        assert!(matches!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::SummonPet {
                spell: 688,
                player: EntityId(7)
            }
        ));
    }

    fn confirmed_buff_state(
        class: u8,
        level: u32,
        spells: &[u32],
        active: Option<u32>,
    ) -> AuthoritativeState {
        let player = EntityId(7);
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(class);
        state.capabilities.spells.extend(spells.iter().copied());
        authoritative_caster(&mut state, player);
        let unit = state.entities.0.get_mut(&player).unwrap();
        unit.level = Some(level);
        unit.unit_flags = Some(0);
        unit.mount_display_id = Some(0);
        if class == 1 {
            unit.power_type = Some(1);
            unit.power = Some((1000, 1000));
        }
        observe_self_aura_snapshot(&mut state, active);
        state
    }

    #[test]
    fn confirmed_low_level_self_buff_families_require_exact_aura_need_and_readiness() {
        let player = EntityId(7);
        let now = Instant::now();
        for (class, spell, level, alternate, family) in [
            (8, 168, 1, 6117, "mage_frost_armor"),
            (1, 6673, 1, 469, "battle_shout"),
            (2, 465, 1, 7294, "devotion_aura"),
            (2, 19740, 4, 19742, "blessing_of_might"),
            (2, 21084, 1, 20165, "seal_of_righteousness"),
            (11, 467, 6, 467, "thorns"),
        ] {
            let mut state = confirmed_buff_state(class, level, &[spell], None);
            let select = |state: &AuthoritativeState| {
                decide_next(&Snapshot::from_state(state), &BTreeSet::new(), now, true)
            };
            let expected = MaintenanceDecision::Cast {
                family: family.into(),
                spell,
                target: player,
            };
            assert_eq!(select(&state), expected, "class {class}: {spell}");
            assert_eq!(
                confirmed_self_buff_maintenance_ready(
                    &Snapshot::from_state(&state),
                    player,
                    spell,
                    Millis::wall_clock_now().0
                ),
                Some(true)
            );
            assert_eq!(
                confirmed_self_buff_maintenance_ready(
                    &Snapshot::from_state(&state),
                    EntityId(8),
                    spell,
                    Millis::wall_clock_now().0
                ),
                Some(false)
            );
            assert_ne!(
                decide_next(
                    &Snapshot::from_state(&state),
                    &BTreeSet::from([(spell, player)]),
                    now,
                    true
                ),
                expected
            );
            state.auras.full_snapshot_revision.clear();
            assert_ne!(
                select(&state),
                expected,
                "partial/unknown aura cannot trigger maintenance"
            );
            observe_self_aura_snapshot(&mut state, Some(alternate));
            assert_ne!(select(&state), expected, "preserve active alternatives");
            assert_eq!(
                confirmed_self_buff_maintenance_ready(
                    &Snapshot::from_state(&state),
                    player,
                    spell,
                    Millis::wall_clock_now().0
                ),
                Some(false)
            );
            observe_self_aura_snapshot(&mut state, Some(spell));
            assert_ne!(select(&state), expected, "no recast while retained");
            observe_self_aura_snapshot(&mut state, None);
            state.position.moving = true;
            assert_ne!(select(&state), expected);
            state.position.moving = false;
            state.entities.0.get_mut(&player).unwrap().unit_flags = Some(0x0008_0000);
            assert_ne!(select(&state), expected, "combat has priority");
            state.entities.0.get_mut(&player).unwrap().unit_flags = Some(0);
            if class == 1 || class == 2 {
                state.entities.0.get_mut(&player).unwrap().level = Some(10);
                assert_ne!(
                    select(&state),
                    expected,
                    "no high-level automatic role or spec choice"
                );
            }
        }
    }

    #[test]
    fn solo_maintenance_selects_ready_later_family_after_leaf_cooldown() {
        let player = EntityId(7);
        let now = Instant::now();
        let mut state = confirmed_buff_state(8, 5, &[1459, 168], None);
        let retry = BTreeSet::new();
        let decide = |state: &AuthoritativeState| {
            decide_next(&Snapshot::from_state(state), &retry, now, true)
        };
        let arcane = MaintenanceDecision::Cast {
            family: "arcane_intellect".into(),
            spell: 1459,
            target: player,
        };
        let frost = MaintenanceDecision::Cast {
            family: "mage_frost_armor".into(),
            spell: 168,
            target: player,
        };
        assert_eq!(decide(&state), arcane);
        state.capabilities.spell_cooldowns.insert(1459, u64::MAX);
        let snap = Snapshot::from_state(&state);
        let at = Millis::wall_clock_now().0;
        assert_eq!(
            crate::combat::readiness::check_spell_readiness(&snap, 1459, Some(player), at),
            Err(crate::combat::readiness::SpellUnavailableReason::Cooldown)
        );
        assert!(
            crate::combat::readiness::check_spell_readiness(&snap, 168, Some(player), at).is_ok()
        );
        assert_eq!(decide(&state), frost);
        state.capabilities.spell_cooldowns.clear();
        assert_eq!(decide(&state), arcane);
        assert!(retry.is_empty());
    }

    #[test]
    fn solo_maintenance_leaf_deferred_does_not_shadow_authoritative_class_training() {
        let player = EntityId(7);
        let trainer = EntityId(55);
        let mut state = confirmed_buff_state(8, 5, &[1459], None);
        let position = wow_domain::WorldPosition::default();
        state.position.player = Some(position);
        state.entities.0.get_mut(&player).unwrap().position = Some(position);
        state.entities.0.insert(
            trainer,
            EntityState {
                id: trainer,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                npc_flags: Some(0x30),
                position: Some(position),
                ..Default::default()
            },
        );
        state.capabilities.spell_cooldowns.insert(1459, u64::MAX);
        let now = Instant::now();
        let retry = BTreeSet::new();
        let decide = |state: &AuthoritativeState| {
            decide_next_with_nearby_services(
                &Snapshot::from_state(state),
                &retry,
                now,
                true,
                None,
                Some(trainer),
                true,
            )
        };
        assert_eq!(decide(&state), MaintenanceDecision::TrainerList { trainer });
        state.inventory.money = 5000;
        state.inventory.money_authoritative = true;
        state.trainer = wow_state::trainer::TrainerState {
            trainer: Some(trainer),
            trainer_type: Some(0),
            offers: vec![wow_state::trainer::TrainerSpellOffer {
                spell: 116,
                usable: 0,
                cost_copper: 100,
                required_level: 4,
                required_skill_line: 0,
                required_skill_rank: 0,
            }],
        };
        assert_eq!(
            decide(&state),
            MaintenanceDecision::TrainerBuy {
                trainer,
                spell: 116
            }
        );
        assert!(!state.capabilities.spells.contains(&116));
        state.inventory.money_authoritative = false;
        assert_eq!(
            decide(&state),
            MaintenanceDecision::Deferred {
                family: "arcane_intellect".into(),
                reason: "spell_cooldown"
            }
        );
    }

    #[test]
    fn solo_maintenance_all_unavailable_and_group_keep_existing_deferred_priority() {
        let player = EntityId(7);
        let mut state = confirmed_buff_state(8, 5, &[1459, 168], None);
        let now = Instant::now();
        let retry = BTreeSet::new();
        let decide = |state: &AuthoritativeState| {
            decide_next(&Snapshot::from_state(state), &retry, now, true)
        };
        let deferred = MaintenanceDecision::Deferred {
            family: "arcane_intellect".into(),
            reason: "spell_cooldown",
        };
        state
            .capabilities
            .spell_cooldowns
            .extend([(1459, u64::MAX), (168, u64::MAX)]);
        assert_eq!(decide(&state), deferred);
        state.capabilities.spell_cooldowns.remove(&168);
        state.group.lifecycle = wow_state::group::GroupLifecycle::Active;
        state.group.roster_identity = Some((EntityId(100), 1));
        state.group.members.push(wow_state::group::GroupMember {
            entity: EntityId(8),
            online: true,
            ..Default::default()
        });
        assert_eq!(
            decide(&state),
            deferred,
            "existing group order is unchanged"
        );
        state.group = Default::default();
        state.capabilities.spell_cooldowns.clear();
        let player_state = state.entities.0.get_mut(&player).unwrap();
        player_state.power = Some((0, 10000));
        assert_eq!(
            decide(&state),
            MaintenanceDecision::Deferred {
                family: "arcane_intellect".into(),
                reason: "insufficient_power"
            }
        );
        state.entities.0.get_mut(&player).unwrap().power = Some((10000, 10000));
        state.capabilities.global_cooldown_spell = Some(1459);
        state.capabilities.global_cooldown_started_at_ms = Some(Millis::wall_clock_now().0);
        assert_eq!(
            decide(&state),
            MaintenanceDecision::Deferred {
                family: "arcane_intellect".into(),
                reason: "global_cooldown"
            }
        );
    }

    #[test]
    fn solo_maintenance_global_or_active_cast_wait_does_not_dispatch_training() {
        let trainer = EntityId(55);
        let player = EntityId(7);
        let mut state = confirmed_buff_state(8, 5, &[1459], None);
        state.entities.0.insert(
            trainer,
            EntityState {
                id: trainer,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                npc_flags: Some(0x30),
                ..Default::default()
            },
        );
        let now = Instant::now();
        let retry = BTreeSet::new();
        let decide = |state: &AuthoritativeState| {
            decide_next_with_nearby_services(
                &Snapshot::from_state(state),
                &retry,
                now,
                true,
                None,
                Some(trainer),
                true,
            )
        };
        state.capabilities.global_cooldown_spell = Some(1459);
        state.capabilities.global_cooldown_started_at_ms = Some(Millis::wall_clock_now().0);
        assert_eq!(
            decide(&state),
            MaintenanceDecision::Deferred {
                family: "arcane_intellect".into(),
                reason: "global_cooldown"
            }
        );
        state.capabilities.spell_cooldowns.insert(1459, u64::MAX);
        // The earlier leaf cooldown can mask the actual shared GCD in readiness.
        assert_eq!(
            decide(&state),
            MaintenanceDecision::Deferred {
                family: "arcane_intellect".into(),
                reason: "spell_cooldown"
            }
        );
        state.capabilities.global_cooldown_spell = None;
        state.capabilities.global_cooldown_started_at_ms = None;
        let at = Millis::wall_clock_now().0;
        state.active_casts.insert(
            player,
            wow_state::authoritative::ActiveCastState {
                spell: 133,
                started_at_ms: at,
                ends_at_ms: at + 60000,
            },
        );
        assert_eq!(
            decide(&state),
            MaintenanceDecision::Deferred {
                family: "arcane_intellect".into(),
                reason: "spell_cooldown"
            }
        );
    }

    #[test]
    fn mage_armor_progression_manual_alternatives_and_resource_backoff() {
        let player = EntityId(7);
        let now = Instant::now();
        let mut state = confirmed_buff_state(8, 20, &[168, 7300, 7302], Some(168));
        let select = |state: &AuthoritativeState| {
            decide_next(&Snapshot::from_state(state), &BTreeSet::new(), now, false)
        };
        assert_eq!(
            select(&state),
            MaintenanceDecision::Cast {
                family: "mage_frost_armor".into(),
                spell: 7302,
                target: player
            }
        );
        assert_eq!(
            confirmed_self_buff_maintenance_ready(
                &Snapshot::from_state(&state),
                player,
                7300,
                Millis::wall_clock_now().0
            ),
            Some(false)
        );
        observe_self_aura_snapshot(&mut state, Some(30482));
        assert_eq!(select(&state), MaintenanceDecision::Satisfied);
        observe_self_aura_snapshot(&mut state, None);
        state.capabilities.spells.clear();
        state.capabilities.spells.insert(6117);
        assert_eq!(
            select(&state),
            MaintenanceDecision::Satisfied,
            "no automatic alternative choice"
        );
        state.capabilities.spells.insert(168);
        let now_ms = Millis::wall_clock_now().0;
        state.capabilities.global_cooldown_spell = Some(168);
        state.capabilities.global_cooldown_started_at_ms = Some(now_ms);
        assert_eq!(
            confirmed_self_buff_maintenance_ready(
                &Snapshot::from_state(&state),
                player,
                168,
                now_ms
            ),
            Some(false)
        );
        state.capabilities.global_cooldown_spell = None;
        state.capabilities.global_cooldown_started_at_ms = None;
        state.active_casts.insert(
            player,
            wow_state::authoritative::ActiveCastState {
                spell: 133,
                started_at_ms: now_ms,
                ends_at_ms: now_ms + 1000,
            },
        );
        assert_eq!(
            confirmed_self_buff_maintenance_ready(
                &Snapshot::from_state(&state),
                player,
                168,
                now_ms
            ),
            Some(false)
        );
        state.active_casts.clear();
        assert_eq!(
            confirmed_self_buff_maintenance_ready(
                &Snapshot::from_state(&state),
                player,
                168,
                now_ms
            ),
            Some(true)
        );
        state.entities.0.get_mut(&player).unwrap().power = Some((0, 10000));
        assert_eq!(
            confirmed_self_buff_maintenance_ready(
                &Snapshot::from_state(&state),
                player,
                168,
                Millis::wall_clock_now().0
            ),
            Some(false)
        );
        let mut warrior = confirmed_buff_state(1, 1, &[6673], None);
        warrior.entities.0.get_mut(&player).unwrap().power = Some((0, 1000));
        assert_eq!(
            confirmed_self_buff_maintenance_ready(
                &Snapshot::from_state(&warrior),
                player,
                6673,
                Millis::wall_clock_now().0
            ),
            Some(false)
        );
    }

    #[test]
    fn hunter_monkey_fallback_preserves_existing_aspect_gate() {
        let mut state = hunter_aspect_state();
        let player = EntityId(7);
        state.entities.0.get_mut(&player).unwrap().level = Some(4);
        state
            .capabilities
            .spells
            .retain(|spell| !is_hunter_aspect(*spell));
        state.capabilities.spells.insert(13163);
        observe_self_aura_snapshot(&mut state, None);
        let select = |state: &AuthoritativeState| {
            decide_next(
                &Snapshot::from_state(state),
                &BTreeSet::new(),
                Instant::now(),
                false,
            )
        };
        assert_eq!(
            select(&state),
            MaintenanceDecision::Cast {
                family: HUNTER_RANGED_ASPECT_FAMILY.into(),
                spell: 13163,
                target: player
            }
        );
        observe_self_aura_snapshot(&mut state, Some(13163));
        state.capabilities.spells.insert(13165);
        assert_eq!(select(&state), MaintenanceDecision::Satisfied);
        observe_self_aura_snapshot(&mut state, None);
        assert_eq!(
            select(&state),
            MaintenanceDecision::Cast {
                family: HUNTER_RANGED_ASPECT_FAMILY.into(),
                spell: 13165,
                target: player
            }
        );
    }

    #[test]
    fn mage_chooses_highest_known_intellect_and_stops_when_family_present() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(8);
        state.capabilities.spells.extend([1459, 1460, 42995]);
        authoritative_caster(&mut state, EntityId(7));
        state.auras.by_entity.entry(EntityId(7)).or_default();
        let snap = Snapshot::from_state(&state);
        let now = Instant::now();
        let retry = BTreeSet::new();
        assert_eq!(
            decide_next(&snap, &retry, now, false),
            MaintenanceDecision::Cast {
                family: "arcane_intellect".into(),
                spell: 42995,
                target: EntityId(7)
            }
        );
        state
            .auras
            .by_entity
            .entry(EntityId(7))
            .or_default()
            .insert(
                1,
                AuraInstance {
                    slot: 1,
                    spell: 42995,
                    positive: Some(true),
                    caster: Some(EntityId(7)),
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: None,
                },
            );
        assert_eq!(
            decide_next(&Snapshot::from_state(&state), &retry, now, false),
            MaintenanceDecision::Satisfied
        );
    }

    #[test]
    fn mage_restocks_drink_before_food_from_authoritative_backpack_state() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(8);
        state.capabilities.spells.extend([5504, 587]);
        authoritative_caster(&mut state, EntityId(7));
        state.entities.0.get_mut(&EntityId(7)).unwrap().level = Some(10);
        state.inventory.instances_authoritative = true;
        state.auras.by_entity.entry(EntityId(7)).or_default();
        state.inventory.instances.insert(
            EntityId(70),
            wow_state::inventory::InventoryItemInstance {
                item: 700,
                guid: EntityId(70),
                backpack_slot: 23,
                count: 10,
            },
        );
        state.inventory.item_metadata.insert(
            700,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Conjured Sweet Roll".into(),
                item_class: 0,
                subclass: 5,
                use_spell_id: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::Cast {
                family: "mage_water".into(),
                spell: 5504,
                target: EntityId(7)
            }
        );
        state
            .inventory
            .instances
            .get_mut(&EntityId(70))
            .unwrap()
            .count = 1;
        let now = Instant::now();
        let retry = BTreeSet::from([(5504, EntityId(7))]);
        assert_eq!(
            decide_next(&Snapshot::from_state(&state), &retry, now, false),
            MaintenanceDecision::Cast {
                family: "mage_food".into(),
                spell: 587,
                target: EntityId(7)
            }
        );
    }

    #[test]
    fn mage_supply_count_waits_for_backpack_templates_and_counts_refreshments_both_ways() {
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(8);
        state.inventory.instances_authoritative = true;
        authoritative_caster(&mut state, EntityId(7));
        state.entities.0.get_mut(&EntityId(7)).unwrap().level = Some(10);
        state.inventory.instances.insert(
            EntityId(71),
            wow_state::inventory::InventoryItemInstance {
                item: 701,
                guid: EntityId(71),
                backpack_slot: 23,
                count: 10,
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(mage_food_and_drink(&snapshot), None);
        state.inventory.item_metadata.insert(
            701,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Conjured Refreshment".into(),
                item_class: 0,
                subclass: 5,
                use_spell_id: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            mage_food_and_drink(&Snapshot::from_state(&state)),
            Some((10, 10))
        );
    }

    #[test]
    fn optional_warlock_stones_keep_the_observed_recovery_shard() {
        let mut state = warlock_with_active_pet();
        state.capabilities.spells.extend([6202, 20752]);
        let now = Instant::now();
        let no_retry = BTreeSet::new();
        let decide = |state: &AuthoritativeState| {
            decide_next(&Snapshot::from_state(state), &no_retry, now, false)
        };
        let has_optional_creation = |decision| {
            matches!(
                decision,
                MaintenanceDecision::Cast {
                    spell: 6202 | 20752,
                    ..
                }
            )
        };

        state.inventory.items.insert(SOUL_SHARD, 1);
        assert!(!has_optional_creation(decide(&state)));
        state.inventory.items.insert(SOUL_SHARD, 2);
        state.inventory.totals_authoritative = false;
        assert!(!has_optional_creation(decide(&state)));
        state.inventory.totals_authoritative = true;
        state.inventory.instances_authoritative = false;
        assert!(!has_optional_creation(decide(&state)));
        state.inventory.instances_authoritative = true;
        assert!(has_optional_creation(decide(&state)));

        state.pet.guid = None;
        state.inventory.items.insert(SOUL_SHARD, 1);
        assert_eq!(
            decide(&state),
            MaintenanceDecision::SummonPet {
                spell: 697,
                player: EntityId(7)
            }
        );
    }

    #[test]
    fn warlock_creates_a_missing_healthstone_before_other_supplies() {
        let mut state = warlock_with_active_pet();
        state.capabilities.spells.insert(6202);
        assert_eq!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::Cast {
                family: "warlock_create_healthstone".into(),
                spell: 6202,
                target: EntityId(7)
            }
        );
    }

    #[test]
    fn warlock_creates_and_applies_soulstone_through_typed_item_work() {
        let mut state = warlock_with_active_pet();
        state.capabilities.spells.insert(20752);
        assert_eq!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::Cast {
                family: "warlock_create_soulstone".into(),
                spell: 20752,
                target: EntityId(7)
            }
        );

        state.inventory.items.insert(SOUL_SHARD, 1);
        state.inventory.instances.insert(
            EntityId(81),
            wow_state::inventory::InventoryItemInstance {
                item: 810,
                guid: EntityId(81),
                backpack_slot: 23,
                count: 1,
            },
        );
        state.inventory.item_metadata.insert(
            810,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Minor Soulstone".into(),
                item_class: 0,
                subclass: 5,
                use_spell_id: 20707,
                ..Default::default()
            },
        );
        assert_eq!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::UseItemInstance {
                item: 810,
                item_guid: EntityId(81),
                backpack_slot: 23,
                spell: 20707,
                target: EntityId(7)
            }
        );
        state.auras.by_entity.get_mut(&EntityId(7)).unwrap().insert(
            1,
            AuraInstance {
                slot: 1,
                spell: 20707,
                positive: Some(true),
                caster: Some(EntityId(7)),
                max_duration_ms: None,
                remaining_ms: None,
                observed_at_ms: None,
            },
        );
        assert_ne!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::UseItemInstance {
                item: 810,
                item_guid: EntityId(81),
                backpack_slot: 23,
                spell: 20707,
                target: EntityId(7)
            }
        );
    }
    #[test]
    fn deferred_cast_remains_ineligible_until_owner_removes_key() {
        let state = confirmed_buff_state(8, 5, &[1459], None);
        let snap = Snapshot::from_state(&state);
        let now = Instant::now();
        let mut retry = BTreeSet::new();
        retry.insert((1459, EntityId(7)));
        assert_eq!(
            decide_next(&snap, &retry, now, false),
            MaintenanceDecision::Satisfied
        );
        assert_eq!(
            decide_next(&snap, &retry, now + Duration::from_secs(86400), false),
            MaintenanceDecision::Satisfied
        );
        retry.remove(&(1459, EntityId(7)));
        assert!(matches!(
            decide_next(&snap, &retry, now, false),
            MaintenanceDecision::Cast { spell: 1459, .. }
        ));
    }

    #[test]
    fn controlled_mover_suspends_normal_player_maintenance() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(8);
        state.capabilities.spells.insert(1459);
        state.auras.by_entity.entry(EntityId(7)).or_default();
        state.control.mover = Some(EntityId(99));
        assert!(matches!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::Deferred {
                reason: "controlled_mover_active",
                ..
            }
        ));
    }

    #[test]
    fn persistent_pet_retry_classification_covers_all_supported_companions() {
        assert!(is_persistent_pet_summon(688));
        assert!(is_persistent_pet_summon(DEATH_KNIGHT_PERSISTENT_PET));
        assert!(is_persistent_pet_summon(MAGE_WATER_ELEMENTAL_SPELL));
        assert!(!is_persistent_pet_summon(30146 + 1));
    }

    #[test]
    fn low_level_warlock_maintains_demon_skin_before_demon_armor_is_known() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(9);
        state.capabilities.spells.insert(687);
        authoritative_caster(&mut state, EntityId(7));
        state.auras.by_entity.entry(EntityId(7)).or_default();
        assert_eq!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                false
            ),
            MaintenanceDecision::Cast {
                family: "warlock_armor".into(),
                spell: 687,
                target: EntityId(7)
            }
        );
    }

    #[test]
    fn party_buff_rank_uses_recipient_level_and_exact_rank_chain() {
        use wow_state::{
            entities::EntityKind,
            group::{GroupMember, GroupState},
        };
        let (player, member) = (EntityId(7), EntityId(8));
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(8);
        state.capabilities.spells.extend([1459, 1460]);
        authoritative_caster(&mut state, player);
        for (id, level) in [(player, 14), (member, 1)] {
            let e = state.entities.0.entry(id).or_default();
            e.id = id;
            e.kind = EntityKind::Player;
            e.position = Some(wow_domain::WorldPosition::default());
            e.unit_flags = Some(0);
            e.level = Some(level);
            e.health = Some((120, 120));
            state.auras.by_entity.entry(id).or_default();
        }
        let aura = AuraInstance {
            slot: 1,
            spell: 1460,
            positive: Some(true),
            caster: Some(player),
            max_duration_ms: None,
            remaining_ms: None,
            observed_at_ms: None,
        };
        state
            .auras
            .by_entity
            .get_mut(&player)
            .unwrap()
            .insert(1, aura.clone());
        state.group = GroupState {
            members: vec![GroupMember {
                entity: member,
                online: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let decide = |state: &AuthoritativeState| {
            decide_next(
                &Snapshot::from_state(state),
                &BTreeSet::new(),
                Instant::now(),
                true,
            )
        };
        for (level, expected) in [
            (None, 1459),
            (Some(1), 1459),
            (Some(3), 1459),
            (Some(4), 1460),
        ] {
            state.entities.0.get_mut(&member).unwrap().level = level;
            assert!(
                matches!(decide(&state),MaintenanceDecision::Cast{spell,target,..} if spell==expected && target==member)
            );
        }
        state.entities.0.get_mut(&member).unwrap().level = Some(1);
        state.auras.by_entity.get_mut(&member).unwrap().insert(
            1,
            AuraInstance {
                spell: 1459,
                ..aura
            },
        );
        assert_eq!(decide(&state), MaintenanceDecision::Satisfied);
        assert!(verified_lower_party_buff_rank(1460, 1459));
        assert!(!verified_lower_party_buff_rank(27127, 1459));
        assert!(!verified_lower_party_buff_rank(1459, 1460));
    }

    #[test]
    fn party_member_out_of_range_or_already_satisfied_is_skipped() {
        use wow_domain::{Vec3, WorldPosition};
        use wow_state::{
            entities::{EntityKind, EntityState},
            group::{GroupMember, GroupState},
        };
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(8);
        state.capabilities.spells.insert(1459);
        state
            .auras
            .by_entity
            .entry(EntityId(7))
            .or_default()
            .insert(
                1,
                AuraInstance {
                    slot: 1,
                    spell: 1459,
                    positive: Some(true),
                    caster: Some(EntityId(7)),
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: None,
                },
            );
        state.entities.0.insert(
            EntityId(7),
            EntityState {
                id: EntityId(7),
                kind: EntityKind::Player,
                position: Some(WorldPosition {
                    map: 0,
                    point: Vec3::new(0.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(8),
            EntityState {
                id: EntityId(8),
                kind: EntityKind::Player,
                position: Some(WorldPosition {
                    map: 0,
                    point: Vec3::new(100.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        state.auras.by_entity.entry(EntityId(8)).or_default();
        state.group = GroupState {
            members: vec![GroupMember {
                entity: EntityId(8),
                online: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            decide_next(
                &Snapshot::from_state(&state),
                &BTreeSet::new(),
                Instant::now(),
                true
            ),
            MaintenanceDecision::Satisfied
        );
    }
}
