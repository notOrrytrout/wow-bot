use crate::gear_profiles;
use wow_domain::EntityId;
use wow_state::{
    Snapshot,
    inventory::{InventoryItemInstance, InventoryState, ItemTemplateMetadata},
};

pub fn score_improves_by_fraction(
    new_score: f32,
    current_score: f32,
    minimum_fraction: f32,
) -> bool {
    if !new_score.is_finite() || !current_score.is_finite() || !minimum_fraction.is_finite() {
        return false;
    }
    let fraction = minimum_fraction.max(0.0);
    let minimum_delta = current_score.abs().max(1.0) * fraction;
    new_score > current_score && new_score >= current_score + minimum_delta
}

#[derive(Clone, Copy)]
pub(crate) enum UpgradePolicy {
    Owned,
    Vendor,
}

#[derive(Clone, Copy)]
pub(crate) struct SlotComparison {
    pub slot: u8,
    current_score: f32,
    candidate_score: f32,
    /// No item is replaced in this slot or displaced from another hand.
    vacant: bool,
}

/// Equipment slots that typically have no normal sub-10 gear (head, neck, shoulders, trinkets).
pub const SUB_10_EXEMPT_SLOTS: &[u8] = &[0, 1, 2, 12, 13];

/// Authoritative observed level of the local player, if known.
pub fn player_level(snapshot: &Snapshot, player: EntityId) -> Option<u32> {
    snapshot
        .state
        .entities
        .0
        .get(&player)
        .and_then(|entity| entity.level)
}

impl SlotComparison {
    pub(crate) fn gain(self) -> f32 {
        self.candidate_score - self.current_score
    }

    pub(crate) fn is_vacant_sub_10_fillable(self, level: Option<u32>) -> bool {
        level.is_some_and(|lvl| lvl < 10)
            && self.vacant
            && self.candidate_score >= 0.0
            && !SUB_10_EXEMPT_SLOTS.contains(&self.slot)
    }

    pub(crate) fn qualifies(self, policy: UpgradePolicy) -> bool {
        match policy {
            // A verified empty slot has no gear to improve on. A usable
            // neutral item may fill it without clearing a percentage floor.
            UpgradePolicy::Owned if self.vacant => self.candidate_score >= 0.0,
            UpgradePolicy::Owned => {
                score_improves_by_fraction(self.candidate_score, self.current_score, 0.01)
            }
            // A vacancy alone does not authorize spending money on gear.
            UpgradePolicy::Vendor => {
                score_improves_by_fraction(self.candidate_score, self.current_score, 0.05)
            }
        }
    }

    fn selection_key(self, policy: Option<UpgradePolicy>) -> (bool, f32) {
        (
            policy.is_some_and(|policy| self.qualifies(policy)),
            self.gain(),
        )
    }
}

const MAIN_HAND: u8 = 15;
const OFF_HAND: u8 = 16;
const DUAL_WIELD_PASSIVE: u32 = 674;
const SHAMAN_DUAL_WIELD_TALENT_SPELL: u32 = 30798;

/// Structural slots only. Use `equipment_slot_allowed` to check observed
/// character and hand restrictions before authorizing a destination.
pub fn destination_slots(metadata: &ItemTemplateMetadata) -> &'static [u8] {
    match metadata.inventory_type {
        1 => &[0],                    // head
        2 => &[1],                    // neck
        3 => &[2],                    // shoulders
        5 | 20 => &[4],               // chest / robe
        6 => &[5],                    // waist
        7 => &[6],                    // legs
        8 => &[7],                    // feet
        9 => &[8],                    // wrists
        10 => &[9],                   // hands
        11 => &[10, 11],              // fingers
        12 => &[12, 13],              // trinkets
        16 => &[14],                  // cloak
        13 => &[MAIN_HAND, OFF_HAND], // one-hand weapon
        17 | 21 => &[MAIN_HAND],      // 2h / main hand
        14 | 22 | 23 => &[OFF_HAND],  // shield / off hand / holdable
        15 | 25 | 26 | 28 => &[17],   // ranged / thrown / ranged-right / relic
        _ => &[],
    }
}

pub(crate) fn observed_destination_slots(
    state: &wow_state::AuthoritativeState,
    metadata: &ItemTemplateMetadata,
) -> &'static [u8] {
    let capabilities = &state.capabilities;
    let knows_dual_wield = match capabilities.class_id {
        Some(1 | 3 | 4 | 6) => capabilities.spells.contains(&DUAL_WIELD_PASSIVE),
        Some(7) => {
            capabilities.spells.contains(&DUAL_WIELD_PASSIVE)
                || capabilities
                    .spells
                    .contains(&SHAMAN_DUAL_WIELD_TALENT_SPELL)
        }
        _ => false,
    };
    match metadata.inventory_type {
        13 if !knows_dual_wield || matches!(metadata.subclass, 6 | 20) => &[MAIN_HAND],
        22 if !knows_dual_wield => &[],
        _ => destination_slots(metadata),
    }
}

// AzerothCore removes an occupied off-hand when the main hand becomes
// two-handed, a polearm, a staff, or a fishing pole. This can include a
// polearm marked one-handed, so checking only INVTYPE_2HWEAPON is not enough.
fn blocks_off_hand(metadata: &ItemTemplateMetadata) -> bool {
    metadata.inventory_type == 17
        || (metadata.item_class == 2 && matches!(metadata.subclass, 6 | 10 | 20))
}

fn displaced_hand(metadata: &ItemTemplateMetadata, slot: u8) -> Option<u8> {
    (slot == MAIN_HAND && blocks_off_hand(metadata)).then_some(OFF_HAND)
}

/// Equipped templates needed to evaluate this candidate, including both
/// hand compatibility and equipment removed by a main-hand change.
pub(crate) fn equipment_comparison_slots(
    state: &wow_state::AuthoritativeState,
    metadata: &ItemTemplateMetadata,
) -> impl Iterator<Item = u8> {
    observed_destination_slots(state, metadata)
        .iter()
        .copied()
        .flat_map(move |slot| {
            let other = if slot == OFF_HAND {
                Some(MAIN_HAND)
            } else {
                displaced_hand(metadata, slot)
            };
            std::iter::once(slot).chain(other)
        })
}

/// A missing worn template prevents proving a candidate is inferior.
/// A verified improvement at another slot remains usable.
fn comparison_metadata_complete(
    state: &wow_state::AuthoritativeState,
    metadata: &ItemTemplateMetadata,
) -> bool {
    equipment_comparison_slots(state, metadata).all(|slot| {
        observed_equipped_item(&state.inventory, slot)
            .is_none_or(|id| state.inventory.item_metadata.contains_key(&id))
    })
}

/// The shared scoring restriction: never trade a tank's shield for damage.
/// Keep this separate from physical equipment-slot legality.
fn comparison_slot_allowed(
    snapshot: &Snapshot,
    metadata: &ItemTemplateMetadata,
    slot: u8,
    class: u8,
) -> bool {
    if !equipment_slot_allowed(&snapshot.state, metadata, slot) {
        return false;
    }
    let shield_slot = if slot == OFF_HAND && metadata.item_class == 2 {
        Some(OFF_HAND)
    } else {
        displaced_hand(metadata, slot)
    };
    !(is_tank_spec(class, snapshot.gear_tree())
        && shield_slot
            .and_then(|slot| observed_equipped_item(&snapshot.state.inventory, slot))
            .and_then(|id| snapshot.state.inventory.item_metadata.get(&id))
            .is_some_and(|item| item.inventory_type == 14))
}

/// Fishing poles are profession tools, not combat equipment candidates.
pub fn is_fishing_pole(metadata: &ItemTemplateMetadata) -> bool {
    metadata.item_class == 2 && metadata.subclass == 20
}

/// A physical item may still appear in a backpack update after a newer
/// equipment update confirms it is worn. Never plan or validate another
/// equip from that conflicting row. Different GUIDs may share a template.
pub fn backpack_equip_candidate(
    inventory: &InventoryState,
    instance: &InventoryItemInstance,
) -> bool {
    inventory.equipment_slots_authoritative
        && crate::economy::inventory::observed_backpack_item(inventory, instance.guid)
            == Some(instance)
        && !inventory
            .equipped_item_instances
            .values()
            .any(|equipped| equipped.guid == instance.guid)
}

/// Physical destination restrictions for both automatic and requested gear
/// changes. Titan's Grip and coordinated two-item swaps are not inferred.
pub fn equipment_slot_allowed(
    state: &wow_state::AuthoritativeState,
    metadata: &ItemTemplateMetadata,
    slot: u8,
) -> bool {
    if !observed_destination_slots(state, metadata).contains(&slot) {
        return false;
    }
    if slot != OFF_HAND {
        return true;
    }
    let inventory = &state.inventory;
    if !inventory.equipment_slots_authoritative {
        return false;
    }
    let Some(main_hand) = inventory
        .equipped_items
        .get(&MAIN_HAND)
        .filter(|id| **id != 0)
    else {
        // Recover the main hand first rather than putting a weapon in the
        // off-hand of an unarmed character.
        return !matches!(metadata.inventory_type, 13 | 22);
    };
    inventory
        .item_metadata
        .get(main_hand)
        .is_some_and(|main| !blocks_off_hand(main))
}

pub fn player_can_use(metadata: &ItemTemplateMetadata, class: u8, level: u8) -> bool {
    if !player_meets_item_requirements(metadata, class, level) {
        return false;
    }
    match metadata.item_class {
        2 => weapon_subclass_allowed(class, metadata.subclass),
        4 => armor_subclass_allowed(class, level, metadata.subclass),
        _ => !destination_slots(metadata).is_empty(),
    }
}

/// Check learned weapon proficiency, not just whether the class could learn it.
const WEAPON_SKILLS: [u32; 21] = [
    44, 172, 45, 46, 54, 160, 229, 43, 55, 0, 136, 0, 0, 473, 0, 173, 176, 253, 226, 228, 356,
];
fn weapon_skill(metadata: &ItemTemplateMetadata) -> Option<u32> {
    // AzerothCore ItemTemplate::GetSkill, indexed by WotLK weapon subclass.
    (metadata.item_class == 2)
        .then(|| WEAPON_SKILLS.get(metadata.subclass as usize).copied())
        .flatten()
        .filter(|s| *s != 0)
}

pub fn unarmed_warrior(state: &wow_state::AuthoritativeState) -> bool {
    state.capabilities.class_id == Some(1)
        && state.inventory.equipment_slots_authoritative
        && state
            .inventory
            .equipped_items
            .get(&15)
            .copied()
            .unwrap_or_default()
            == 0
}

/// Return a stable diagnostic reason. Unknown evidence never authorizes gear.
pub fn equipment_blocker(
    state: &wow_state::AuthoritativeState,
    metadata: &ItemTemplateMetadata,
    class: u8,
    level: u8,
) -> Option<&'static str> {
    if is_fishing_pole(metadata) {
        return Some("profession_tool");
    }
    if metadata.required_level > u32::from(level) {
        return Some("level_too_low");
    }
    if !player_can_use(metadata, class, level) {
        return Some("class_or_subclass_restricted");
    }
    if let Some(skill) = weapon_skill(metadata)
        && state.professions.skill(skill) == 0
    {
        return Some(
            if state.professions.known || state.professions.skills.contains_key(&skill) {
                "proficiency_missing"
            } else {
                "proficiency_unobserved"
            },
        );
    }
    None
}

pub fn equipment_report(state: &wow_state::AuthoritativeState) -> serde_json::Value {
    use serde_json::json;
    let inv = &state.inventory;
    let class = state.capabilities.class_id;
    let level = state
        .session
        .character_guid
        .and_then(|id| state.entities.0.get(&EntityId(id)))
        .and_then(|p| p.level)
        .map(|l| l.min(255) as u8);
    let ids = inv
        .instances
        .values()
        .filter(|i| i.count > 0 && i.backpack_slot >= 23)
        .map(|i| i.item)
        .chain(inv.equipped_items.values().copied())
        .chain(inv.items.iter().filter(|(_, n)| **n > 0).map(|(&id, _)| id))
        .filter(|id| *id != 0)
        .collect::<std::collections::BTreeSet<_>>();
    // List all observed item templates, but only call a weapon recoverable
    // when the same physical-copy check used by selection and validation passes.
    let confirmed_backpack: std::collections::BTreeSet<_> = inv
        .instances
        .values()
        .filter(|instance| backpack_equip_candidate(inv, instance))
        .map(|instance| instance.item)
        .collect();
    let mut rows = Vec::new();
    let mut usable_main_hand = false;
    for id in ids {
        let Some(m) = inv.item_metadata.get(&id) else {
            rows.push(json!({"item":id,"reason":"metadata_unobserved"}));
            continue;
        };
        if destination_slots(m).is_empty() {
            continue;
        }
        let slots: Vec<_> = observed_destination_slots(state, m)
            .iter()
            .copied()
            .filter(|slot| equipment_slot_allowed(state, m, *slot))
            .collect();
        let skill = weapon_skill(m);
        let reason = match (class, level) {
            (Some(c), Some(l)) => equipment_blocker(state, m, c, l)
                .or_else(|| slots.is_empty().then_some("no_confirmed_equipment_slot")),
            _ => Some("character_unobserved"),
        };
        usable_main_hand |= reason.is_none()
            && m.item_class == 2
            && slots.contains(&MAIN_HAND)
            && confirmed_backpack.contains(&id);
        rows.push(json!({"item":id,"weapon":m.item_class==2,"slots":slots,"skill":skill,"rank":skill.and_then(|s|state.professions.skills.get(&s).map(|v|v.0)),"reason":reason}));
    }
    let recovery = if !inv.equipment_slots_authoritative || class.is_none() {
        "unknown"
    } else if !unarmed_warrior(state) {
        "not_required"
    } else if !inv.instances_authoritative {
        "await_inventory"
    } else if usable_main_hand {
        "check_owned_weapon"
    } else {
        "no_confirmed_main_hand"
    };
    let skills = state
        .professions
        .skills
        .iter()
        .filter(|(id, _)| WEAPON_SKILLS.contains(id))
        .collect::<std::collections::BTreeMap<_, _>>();
    json!({"skills":skills,"main_hand":inv.equipped_items.get(&15),"authoritative":inv.equipment_slots_authoritative,
        "skills_known":state.professions.known,"recovery":recovery,"candidates":rows})
}

pub fn container_can_equip(metadata: &ItemTemplateMetadata, class: u8, level: u8) -> bool {
    metadata.inventory_type == 18
        && metadata.container_slots > 0
        && player_meets_item_requirements(metadata, class, level)
}

fn player_meets_item_requirements(metadata: &ItemTemplateMetadata, class: u8, level: u8) -> bool {
    metadata.required_level <= u32::from(level)
        && (metadata.allowable_class == 0
            || metadata.allowable_class == u32::MAX
            || (class > 0 && class <= 32 && metadata.allowable_class & (1u32 << (class - 1)) != 0))
}

/// Separate permanent class restrictions from level gates and trainable skills.
pub fn permanently_unusable_equipment(metadata: &ItemTemplateMetadata, class: u8) -> bool {
    if is_fishing_pole(metadata)
        || !matches!(class, 1..=9 | 11)
        || !matches!(metadata.item_class, 2 | 4)
        || destination_slots(metadata).is_empty()
    {
        return false;
    }
    if metadata.allowable_class != 0
        && metadata.allowable_class != u32::MAX
        && metadata.allowable_class & (1u32 << (class - 1)) == 0
    {
        return true;
    }
    match metadata.item_class {
        2 if weapon_skill(metadata).is_some() => !weapon_subclass_allowed(class, metadata.subclass),
        4 if matches!(metadata.subclass, 1..=4 | 6..=10) => {
            !armor_subclass_allowed(class, u8::MAX, metadata.subclass)
        }
        _ => false,
    }
}

/// Preferred body armor is the highest currently wearable armor tier.
/// Derive it from the same class/level eligibility used for equipment.
pub fn preferred_body_armor_subclass(class: u8, level: u8) -> Option<u32> {
    if !matches!(class, 1..=9 | 11) {
        return None;
    }
    (1..=4)
        .rev()
        .find(|&subclass| armor_subclass_allowed(class, level, subclass))
}

pub fn preferred_body_armor(metadata: &ItemTemplateMetadata, class: u8, level: u8) -> bool {
    metadata.item_class == 4
        && Some(metadata.subclass) == preferred_body_armor_subclass(class, level)
        && destination_slots(metadata)
            .iter()
            .any(|slot| matches!(slot, 0 | 2 | 4 | 5 | 6 | 7 | 8 | 9))
}

fn armor_subclass_allowed(class: u8, level: u8, subclass: u32) -> bool {
    match subclass {
        0 | 1 => true, // misc / cloth
        2 => matches!(class, 1 | 2 | 3 | 4 | 6 | 7 | 11),
        3 => matches!(class, 1 | 2) || (matches!(class, 3 | 7) && level >= 40),
        4 => matches!(class, 1 | 2 | 6) && (level >= 40 || class == 6),
        6 => matches!(class, 1 | 2 | 7), // shield
        7 => class == 2,                 // libram
        8 => class == 11,                // idol
        9 => class == 7,                 // totem
        10 => class == 6,                // sigil
        _ => false,
    }
}

fn weapon_subclass_allowed(class: u8, subclass: u32) -> bool {
    match class {
        1 => matches!(
            subclass,
            0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 10 | 13 | 15 | 16 | 18
        ),
        2 => matches!(subclass, 0 | 1 | 4 | 5 | 6 | 7 | 8),
        3 => matches!(subclass, 0 | 1 | 2 | 3 | 6 | 7 | 8 | 10 | 13 | 15 | 18),
        4 => matches!(subclass, 2 | 3 | 4 | 7 | 13 | 15 | 16 | 18),
        5 => matches!(subclass, 4 | 10 | 15 | 19),
        6 => matches!(subclass, 0 | 1 | 4 | 5 | 6 | 7 | 8),
        7 => matches!(subclass, 0 | 1 | 4 | 5 | 10 | 13 | 15),
        8 => matches!(subclass, 7 | 10 | 15 | 19),
        9 => matches!(subclass, 7 | 10 | 15 | 19),
        11 => matches!(subclass, 4 | 5 | 6 | 10 | 13 | 15),
        _ => false,
    }
}

pub fn item_score_with_spec(
    metadata: &ItemTemplateMetadata,
    class: u8,
    spec_tree: Option<u8>,
) -> f32 {
    item_score_components(metadata, class, spec_tree, true, 1)
}

// Reward comparisons use the same measured combat components without
// assigning an equipment benefit to item level or rarity alone.
fn item_score_components(
    metadata: &ItemTemplateMetadata,
    class: u8,
    spec_tree: Option<u8>,
    include_heuristics: bool,
    level: u32,
) -> f32 {
    let profile = gear_profiles::profile(class, spec_tree);
    let armor = armor_weight(class, spec_tree, metadata.inventory_type);
    let armor_score = metadata.armor as f32 * profile.map_or(armor, |p| armor.max(p.armor));
    // For a warrior's plain gray/white armor, use the protection it
    // actually provides rather than treating item level or color as a stat.
    // Starter gear in an armor-bearing slot can have zero armor; it must
    // use the same scale as its replacement. Keep non-armor items (such as
    // rings) on their existing score when they supply no armor.
    let armor_bearing_slot = matches!(metadata.inventory_type, 1 | 3 | 5..=10 | 14 | 16 | 20);
    if class == 1
        && metadata.item_class == 4
        && metadata.quality <= 1
        && (metadata.armor > 0 || armor_bearing_slot)
        && metadata.use_spell_id == 0
        && metadata.equip_spell_ids.is_empty()
        && metadata.stats.iter().all(|&(_, value)| value == 0)
    {
        return armor_score;
    }
    let mut score = if include_heuristics {
        metadata.item_level as f32 * 0.35 + metadata.quality as f32 * 2.0 + armor_score
    } else {
        armor_score
    };

    for (stat_type, value) in &metadata.stats {
        let weight = profile.map_or_else(
            || inference_stat_weight(class, spec_tree, *stat_type),
            |p| p.weight(*stat_type, level),
        );
        score += *value as f32 * weight;
    }

    score
        + profile.map_or(0.0, |p| p.equip_score(&metadata.equip_spell_ids))
        + weapon_damage_score(metadata, class, spec_tree)
}

fn weapon_damage_score(metadata: &ItemTemplateMetadata, class: u8, spec_tree: Option<u8>) -> f32 {
    if metadata.item_class != 2 || metadata.delay_ms == 0 {
        return 0.0;
    }
    let average_damage = (metadata.damage_min + metadata.damage_max) * 0.5;
    let dps = average_damage * 1000.0 / metadata.delay_ms as f32;
    let base = weapon_weight(class, spec_tree, metadata.inventory_type);
    let ranged = matches!(metadata.inventory_type, 15 | 25 | 26);
    let reference = gear_profiles::profile(class, spec_tree)
        .map_or(0.0, |p| if ranged { p.ranged_dps } else { p.melee_dps });
    dps * base.max(reference)
}

/// Compare a usable item with its best observed equipment slot.
/// Missing equipment, class, level, or item-template facts stay unknown.
pub fn equipment_score_comparison(snapshot: &Snapshot, item_id: u32) -> Option<(f32, f32)> {
    let comparison = equipment_comparison(snapshot, item_id, None)?;
    Some((comparison.current_score, comparison.candidate_score))
}

fn equipment_comparison(
    snapshot: &Snapshot,
    item_id: u32,
    policy: Option<UpgradePolicy>,
) -> Option<SlotComparison> {
    let inventory = &snapshot.state.inventory;
    // The slot snapshot is checked by best_slot; a separate ranged-weapon
    // observation is not evidence about an empty ring or armor slot.
    let metadata = inventory.item_metadata.get(&item_id)?;
    let player = EntityId(snapshot.state.session.character_guid?);
    best_slot(snapshot, player, metadata, policy)
}

/// An outer None means the equipment comparison is not established. A known
/// unusable or non-improving reward is Some(None); a qualified upgrade is
/// Some(Some(gain)), including an independently observed empty slot.
pub(crate) fn equipment_reward_gain(snapshot: &Snapshot, item_id: u32) -> Option<Option<f32>> {
    let state = &snapshot.state;
    let metadata = state.inventory.item_metadata.get(&item_id)?;
    if destination_slots(metadata).is_empty() {
        return Some(None);
    }
    let class = state.capabilities.class_id?;
    let player = EntityId(state.session.character_guid?);
    let level = state.entities.0.get(&player)?.level?;
    if let Some(reason) = equipment_blocker(state, metadata, class, level.min(255) as u8) {
        return if reason == "proficiency_unobserved" {
            None
        } else {
            Some(None)
        };
    }
    if !state.inventory.equipment_slots_authoritative
        || !comparison_metadata_complete(state, metadata)
    {
        return None;
    }
    if !observed_destination_slots(state, metadata)
        .iter()
        .any(|&slot| comparison_slot_allowed(snapshot, metadata, slot, class))
    {
        return Some(None);
    }
    let policy = UpgradePolicy::Owned;
    let comparison = best_slot_with_score(snapshot, player, metadata, Some(policy), false)?;
    Some(comparison.qualifies(policy).then(|| comparison.gain()))
}

/// Share slot conflicts, proficiency and displaced gear costs across
/// inventory, vendors, quest rewards and loot. Only relevant slots need metadata.
pub(crate) fn best_slot(
    snapshot: &Snapshot,
    player: EntityId,
    metadata: &ItemTemplateMetadata,
    policy: Option<UpgradePolicy>,
) -> Option<SlotComparison> {
    best_slot_with_score(snapshot, player, metadata, policy, true)
}

fn best_slot_with_score(
    snapshot: &Snapshot,
    player: EntityId,
    metadata: &ItemTemplateMetadata,
    policy: Option<UpgradePolicy>,
    include_heuristics: bool,
) -> Option<SlotComparison> {
    let inventory = &snapshot.state.inventory;
    if !inventory.equipment_slots_authoritative {
        return None;
    }
    let slots = observed_destination_slots(&snapshot.state, metadata);
    let class = snapshot.state.capabilities.class_id?;
    let level = snapshot.state.entities.0.get(&player)?.level?;
    if equipment_blocker(&snapshot.state, metadata, class, level.min(255) as u8).is_some() {
        return None;
    }
    let spec = snapshot.gear_tree();
    let slot_score = |item: &ItemTemplateMetadata, slot: u8| {
        let score = item_score_components(item, class, spec, include_heuristics, level);
        if slot == OFF_HAND && item.item_class == 2 {
            // Only the damage component is reduced; stats and armor still
            // contribute normally when an item is held in the off-hand.
            score - weapon_damage_score(item, class, spec) * 0.5
        } else {
            score
        }
    };
    let mut best: Option<SlotComparison> = None;
    for &slot in slots {
        if !comparison_slot_allowed(snapshot, metadata, slot, class) {
            continue;
        }
        let mut comparison = SlotComparison {
            slot,
            current_score: 0.0,
            candidate_score: slot_score(metadata, slot),
            vacant: true,
        };
        if let Some(equipped_id) = observed_equipped_item(inventory, slot) {
            let Some(equipped) = inventory.item_metadata.get(&equipped_id) else {
                continue;
            };
            comparison.current_score = slot_score(equipped, slot);
            comparison.vacant = false;
        }
        if let Some(displaced) = displaced_hand(metadata, slot)
            && let Some(offhand_id) = observed_equipped_item(inventory, displaced)
        {
            let Some(offhand) = inventory.item_metadata.get(&offhand_id) else {
                continue;
            };
            comparison.current_score += slot_score(offhand, displaced);
            comparison.vacant = false;
        }
        if comparison.current_score.is_finite()
            && comparison.candidate_score.is_finite()
            && comparison.gain().is_finite()
            && best.is_none_or(|current| {
                comparison.selection_key(policy) > current.selection_key(policy)
            })
        {
            best = Some(comparison);
        }
    }
    // A positive result can establish a usable upgrade even when another
    // relevant slot lacks metadata. A negative result cannot prove inferiority.
    best.filter(|comparison| {
        comparison_metadata_complete(&snapshot.state, metadata)
            || comparison.qualifies(UpgradePolicy::Owned)
    })
}

fn observed_equipped_item(inventory: &InventoryState, slot: u8) -> Option<u32> {
    inventory
        .equipped_items
        .get(&slot)
        .copied()
        .filter(|&id| id != 0)
}

/// Return whether an observed item is a usable equipment upgrade.
/// Missing equipment, class, level, or item-template facts stay unknown.
pub fn usable_equipment_upgrade(snapshot: &Snapshot, item_id: u32) -> Option<bool> {
    let metadata = snapshot.state.inventory.item_metadata.get(&item_id)?;
    if destination_slots(metadata).is_empty() {
        return Some(false);
    }
    let class = snapshot.state.capabilities.class_id?;
    let player = snapshot
        .state
        .session
        .character_guid
        .map(EntityId)
        .and_then(|id| snapshot.state.entities.0.get(&id))?;
    let level = player.level?;
    if equipment_blocker(&snapshot.state, metadata, class, level.min(255) as u8).is_some() {
        return Some(false);
    }
    let policy = UpgradePolicy::Owned;
    let comparison = equipment_comparison(snapshot, item_id, Some(policy))?;
    Some(comparison.qualifies(policy))
}

fn armor_weight(class: u8, spec_tree: Option<u8>, inventory_type: u32) -> f32 {
    if is_tank_spec(class, spec_tree) {
        if inventory_type == 14 { 0.16 } else { 0.07 }
    } else if inventory_type == 14 && matches!(class, 1 | 2 | 7) {
        0.08
    } else {
        0.025
    }
}

fn weapon_weight(class: u8, spec_tree: Option<u8>, inventory_type: u32) -> f32 {
    let ranged = matches!(inventory_type, 15 | 25 | 26);
    if is_healer_spec(class, spec_tree) {
        0.45
    } else if class == 3 && ranged {
        3.2
    } else if matches!(class, 1 | 2 | 4 | 6 | 7 | 11) && !ranged {
        2.7
    } else {
        1.2
    }
}

fn is_tank_spec(class: u8, spec_tree: Option<u8>) -> bool {
    matches!(
        (class, spec_tree),
        (1, Some(2)) | (2, Some(1)) | (6, Some(0)) | (11, Some(1))
    )
}

fn is_healer_spec(class: u8, spec_tree: Option<u8>) -> bool {
    matches!(
        (class, spec_tree),
        (2, Some(0)) | (5, Some(0 | 1)) | (7, Some(2)) | (11, Some(2))
    )
}

/// Legacy discriminative scale used for conservative gear identity inference and
/// unknown-spec ranking. Different source EP reference units cannot establish spec.
fn inference_stat_weight(class: u8, spec_tree: Option<u8>, stat: i32) -> f32 {
    if let Some(weight) = spec_stat_weight(class, spec_tree, stat) {
        return weight;
    }
    // WotLK ItemModType values. Unknown stats get a small positive weight so
    // a higher-level usable item is not discarded only because its stat is new.
    match class {
        1 => match stat {
            4 => 1.8,
            7 => 1.2,
            32 | 36 | 37 | 38 | 44 => 1.0,
            3 => 0.6,
            _ => 0.15,
        },
        2 => match stat {
            4 | 5 => 1.4,
            7 => 1.1,
            32 | 36 | 37 | 38 | 45 => 0.9,
            _ => 0.15,
        },
        3 => match stat {
            3 => 1.8,
            7 => 1.0,
            32 | 36 | 39 | 44 => 1.1,
            5 => 0.4,
            _ => 0.15,
        },
        4 => match stat {
            3 => 1.9,
            7 => 0.8,
            32 | 36 | 37 | 38 | 44 => 1.0,
            _ => 0.1,
        },
        5 => match stat {
            5 => 1.7,
            6 | 7 => 0.8,
            32 | 36 | 43 | 45 => 1.1,
            _ => 0.1,
        },
        6 => match stat {
            4 => 1.7,
            7 => 1.2,
            32 | 36 | 37 | 38 => 1.0,
            _ => 0.1,
        },
        7 => match stat {
            5 => 1.4,
            4 | 3 => 1.0,
            7 => 1.1,
            32 | 36 | 43 | 45 => 0.9,
            _ => 0.15,
        },
        8 | 9 => match stat {
            5 => 1.8,
            7 => 0.8,
            32 | 36 | 43 | 45 => 1.1,
            6 => 0.4,
            _ => 0.1,
        },
        11 => match stat {
            3 | 5 => 1.4,
            4 => 0.9,
            7 => 1.0,
            32 | 36 | 43 | 45 => 0.9,
            _ => 0.15,
        },
        _ => 0.1,
    }
}

fn spec_stat_weight(class: u8, spec_tree: Option<u8>, stat: i32) -> Option<f32> {
    let tree = spec_tree?;
    let weight = match (class, tree) {
        // Paladin: Holy / Protection / Retribution.
        (2, 0) => match stat {
            5 => 2.0,
            6 => 0.7,
            7 => 0.7,
            32 | 36 | 43 | 45 => 1.2,
            4 => 0.2,
            _ => 0.12,
        },
        (2, 1) => match stat {
            7 => 1.8,
            4 => 1.2,
            12 | 13 | 14 | 15 | 16 | 32 => 1.1,
            5 => 0.5,
            _ => 0.12,
        },
        (2, 2) => match stat {
            4 => 2.0,
            7 => 0.9,
            32 | 36 | 37 | 38 | 44 => 1.2,
            5 => 0.25,
            _ => 0.12,
        },
        // Priest: healing trees favor intellect/spirit; Shadow favors caster throughput.
        (5, 0 | 1) => match stat {
            5 => 1.9,
            6 => 1.1,
            7 => 0.7,
            32 | 36 | 43 | 45 => 1.2,
            _ => 0.1,
        },
        (5, 2) => match stat {
            5 => 1.7,
            6 => 0.7,
            32 | 36 | 43 | 45 => 1.35,
            7 => 0.6,
            _ => 0.1,
        },
        // Shaman: Elemental / Enhancement / Restoration.
        (7, 0) => match stat {
            5 => 1.8,
            32 | 36 | 43 | 45 => 1.35,
            7 => 0.7,
            3 | 4 => 0.2,
            _ => 0.1,
        },
        (7, 1) => match stat {
            3 => 1.8,
            4 => 1.5,
            7 => 0.9,
            32 | 36 | 37 | 38 | 44 => 1.2,
            5 => 0.25,
            _ => 0.1,
        },
        (7, 2) => match stat {
            5 => 2.0,
            6 => 0.8,
            32 | 36 | 43 | 45 => 1.15,
            7 => 0.7,
            3 | 4 => 0.15,
            _ => 0.1,
        },
        // Druid: Balance / Feral Bear / Restoration. The embedded Playerbots
        // Feral PvE template is the bear build, so defensive stats matter.
        (11, 0) => match stat {
            5 => 1.8,
            6 => 0.7,
            32 | 36 | 43 | 45 => 1.3,
            3 | 4 => 0.2,
            7 => 0.7,
            _ => 0.1,
        },
        (11, 1) => match stat {
            7 => 1.9,
            3 => 1.5,
            4 => 0.9,
            12..=16 => 1.25,
            32 | 36 | 37 | 38 | 44 => 0.8,
            5 => 0.1,
            _ => 0.1,
        },
        (11, 2) => match stat {
            5 => 1.8,
            6 => 1.4,
            32 | 36 | 43 | 45 => 1.15,
            7 => 0.7,
            3 | 4 => 0.15,
            _ => 0.1,
        },
        // Blood is the tank-oriented Death Knight template used by role logic.
        (6, 0) => match stat {
            7 => 1.9,
            4 => 1.3,
            12..=16 => 1.25,
            32 | 36 | 37 | 38 => 0.85,
            _ => 0.12,
        },
        // Warrior Protection has materially different gear goals.
        (1, 2) => match stat {
            7 => 2.0,
            4 => 1.1,
            12..=16 => 1.35,
            32 | 36 | 37 | 38 => 0.7,
            _ => 0.12,
        },
        _ => return None,
    };
    Some(weight)
}

/// Fully observed worn templates are required before treating absent
/// discriminative equipment as starter/generic evidence.
pub fn worn_templates_known(state: &wow_state::AuthoritativeState) -> bool {
    state.inventory.equipment_slots_authoritative
        && state
            .inventory
            .equipped_items
            .values()
            .all(|id| *id == 0 || state.inventory.item_metadata.contains_key(id))
}

/// Gear is advisory; use only independently informative stats with a
/// uniquely preferred tree on at least two worn items and no conflicting
/// informative item. Generic quality, armor and spell/item level never vote.
pub fn infer_worn_tree(state: &wow_state::AuthoritativeState, class: u8) -> Option<u8> {
    if !worn_templates_known(state) {
        return None;
    }
    let mut votes = [0u32; 3];
    for id in state
        .inventory
        .equipped_items
        .values()
        .filter(|id| **id != 0)
    {
        let item = state.inventory.item_metadata.get(id)?;
        let mut item_votes = [0u32; 3];
        for &(stat, value) in &item.stats {
            if value <= 0 {
                continue;
            }
            let weights = [0, 1, 2].map(|tree| inference_stat_weight(class, Some(tree), stat));
            let highest = weights.into_iter().fold(0.0_f32, f32::max);
            let mut distinct = weights.iter().enumerate().filter(|(_, w)| **w == highest);
            let Some((tree, _)) = distinct.next() else {
                continue;
            };
            if distinct.next().is_some()
                || weights
                    .iter()
                    .enumerate()
                    .any(|(i, w)| i != tree && highest - *w < 0.5)
            {
                continue;
            }
            item_votes[tree] += 1;
        }
        if let Some(tree) = item_votes.iter().position(|&n| n > 0) {
            if item_votes
                .iter()
                .enumerate()
                .any(|(i, n)| i != tree && *n > 0)
            {
                return None;
            }
            votes[tree] += 1;
        }
    }
    let tree = votes.iter().position(|&n| n >= 2)?;
    votes
        .iter()
        .enumerate()
        .all(|(i, n)| i == tree || *n == 0)
        .then_some(tree as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::EntityId;
    use wow_state::{
        AuthoritativeState, Snapshot,
        entities::{EntityKind, EntityState},
    };

    #[test]
    fn worn_tree_uses_independent_discriminative_items_and_never_equipment_quality() {
        let mut state = AuthoritativeState::default();
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(0, 1);
        state.inventory.equipped_items.insert(1, 2);
        state
            .inventory
            .item_metadata
            .insert(1, item(1, 20, (4, 10)));
        assert_eq!(infer_worn_tree(&state, 2), None);
        state
            .inventory
            .item_metadata
            .insert(2, item(5, 20, (4, 10)));
        assert_eq!(infer_worn_tree(&state, 2), Some(2));
        assert_eq!(infer_worn_tree(&state, 8), None);
        state
            .inventory
            .item_metadata
            .insert(2, item(5, 20, (5, 10)));
        assert_eq!(infer_worn_tree(&state, 2), None);
        let mut snapshot = Snapshot::from_state(&state);
        snapshot.intended_specialization_tree = Some(2);
        assert_eq!(snapshot.gear_tree(), Some(2));
        snapshot.state.capabilities.specialization_tree = Some(0);
        assert_eq!(snapshot.gear_tree(), Some(0));
    }

    #[test]
    fn intended_tree_changes_upgrade_scoring_but_actual_tree_wins() {
        let mut state = hand_state();
        state.capabilities.class_id = Some(2);
        state.capabilities.specialization_tree = None;
        state
            .inventory
            .item_metadata
            .insert(801, item(1, 20, (4, 10)));
        state
            .inventory
            .item_metadata
            .insert(802, item(1, 20, (5, 10)));
        let mut snapshot = Snapshot::from_state(&state);
        snapshot.intended_specialization_tree = Some(0);
        let score = |snapshot: &Snapshot, id| equipment_score_comparison(snapshot, id).unwrap().1;
        assert!(score(&snapshot, 802) > score(&snapshot, 801));
        snapshot.intended_specialization_tree = Some(2);
        assert!(score(&snapshot, 801) > score(&snapshot, 802));
        snapshot.state.capabilities.specialization_tree = Some(0);
        assert!(score(&snapshot, 802) > score(&snapshot, 801));
    }

    #[test]
    fn mage_school_bonuses_drive_owned_vendor_and_reward_using_same_profile() {
        let mut state = hand_state();
        state.capabilities.class_id = Some(8);
        state.capabilities.specialization_tree = Some(1); // Fire
        let school_item = |spell| ItemTemplateMetadata {
            item_class: 4,
            subclass: 1,
            inventory_type: 1,
            item_level: 20,
            required_level: 1,
            quality: 2,
            sell_price: 1,
            stats: vec![(45, 4)],
            equip_spell_ids: vec![spell],
            ..Default::default()
        };
        // Same raw spell power and rarity, real DBC effects +10 each.
        for (id, spell) in [(800, 4870), (801, 7689), (802, 13596)] {
            state.inventory.item_metadata.insert(id, school_item(spell));
        }
        state.inventory.equipped_items.insert(0, 800);
        let fire = Snapshot::from_state(&state);
        assert_eq!(usable_equipment_upgrade(&fire, 801), Some(true));
        assert!(crate::maintenance::vendor_gear_upgrade_destination(&fire, 801).is_some());
        assert_eq!(
            crate::questing::rewards::best_reward_index(&fire, &[802, 801], &[1, 1]),
            Some(1)
        );
        let mut frost = fire.clone();
        frost.state.capabilities.specialization_tree = Some(2);
        assert_eq!(usable_equipment_upgrade(&frost, 801), Some(false));
        assert!(crate::maintenance::vendor_gear_upgrade_destination(&frost, 801).is_none());
        let mut arcane = fire.clone();
        arcane.state.capabilities.specialization_tree = Some(0);
        assert_eq!(
            crate::questing::rewards::best_reward_index(&arcane, &[801, 802], &[1, 1]),
            Some(1)
        );
        let mut only_raw = school_item(7689);
        only_raw.equip_spell_ids.clear();
        let baseline = item_score_with_spec(&only_raw, 8, Some(1));
        only_raw.equip_spell_ids = vec![7689, 7689, 999_999];
        // The actual on-equip damage bonus is separate from existing raw SP.
        assert!((item_score_with_spec(&only_raw, 8, Some(1)) - baseline - 9.2).abs() < 0.001);
    }

    fn item(inventory_type: u32, item_level: u32, stat: (i32, i32)) -> ItemTemplateMetadata {
        ItemTemplateMetadata {
            auction_template: None,
            name: String::new(),
            item_class: 4,
            subclass: 2,
            quality: 2,
            sell_price: 1,
            inventory_type,
            allowable_class: u32::MAX,
            item_level,
            required_level: 1,
            container_slots: 0,
            stats: vec![stat],
            armor: item_level * 2,
            damage_min: 0.0,
            damage_max: 0.0,
            delay_ms: 0,
            ammo_type: 0,
            use_spell_id: 0,
            equip_spell_ids: Vec::new(),
        }
    }

    fn weapon(inventory_type: u32, subclass: u32, damage: f32) -> ItemTemplateMetadata {
        ItemTemplateMetadata {
            item_class: 2,
            subclass,
            inventory_type,
            item_level: 20,
            required_level: 1,
            quality: 2,
            damage_min: damage,
            damage_max: damage,
            delay_ms: 2000,
            ..ItemTemplateMetadata::default()
        }
    }

    fn hand_state() -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(1);
        state.capabilities.class_id = Some(1);
        state.capabilities.specialization_tree = Some(1);
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                level: Some(60),
                ..EntityState::default()
            },
        );
        state.inventory.equipment_authoritative = true;
        state.inventory.equipment_slots_authoritative = true;
        state
            .professions
            .skills
            .extend([(43, (30, 300)), (55, (30, 300))]);
        state
            .inventory
            .item_metadata
            .insert(100, weapon(13, 7, 40.0));
        state.inventory.equipped_items.insert(MAIN_HAND, 100);
        state
    }

    #[test]
    fn plain_warrior_armor_scores_zero_protection_on_the_same_scale() {
        let recruits = ItemTemplateMetadata {
            item_class: 4,
            inventory_type: 8,
            quality: 1,
            item_level: 1,
            ..Default::default()
        };
        let chain = ItemTemplateMetadata {
            subclass: 3,
            item_level: 5,
            armor: 46,
            ..recruits.clone()
        };
        for spec in [None, Some(0), Some(2)] {
            let old = item_score_with_spec(&recruits, 1, spec);
            let new = item_score_with_spec(&chain, 1, spec);
            assert_eq!(old, 0.0);
            assert!(score_improves_by_fraction(new, old, 0.05));
        }
        assert!(item_score_with_spec(&recruits, 8, None) > 0.0);
        let ring = ItemTemplateMetadata {
            inventory_type: 11,
            ..recruits.clone()
        };
        assert!(item_score_with_spec(&ring, 1, None) > 0.0);
        let stat_bearing = ItemTemplateMetadata {
            stats: vec![(4, 2)],
            ..recruits.clone()
        };
        assert!(item_score_with_spec(&stat_bearing, 1, None) > 0.0);
        let spell_bearing = ItemTemplateMetadata {
            use_spell_id: 1,
            ..recruits
        };
        assert!(item_score_with_spec(&spell_bearing, 1, None) > 0.0);
    }

    #[test]
    fn equipping_uses_the_same_observed_backpack_identity_as_item_use() {
        let item = InventoryItemInstance {
            guid: EntityId(17),
            item: 100,
            backpack_slot: 24,
            count: 1,
        };
        let mut inventory = InventoryState {
            equipment_slots_authoritative: true,
            instances_authoritative: true,
            ..Default::default()
        };
        inventory.instances.insert(EntityId(18), item.clone());
        assert!(!backpack_equip_candidate(&inventory, &item));

        inventory.instances.insert(item.guid, item.clone());
        assert!(backpack_equip_candidate(&inventory, &item));
        let moved_item = InventoryItemInstance {
            backpack_slot: 25,
            ..item.clone()
        };
        assert!(!backpack_equip_candidate(&inventory, &moved_item));
        inventory.equipped_item_instances.insert(
            10,
            wow_state::inventory::EquippedItemInstance {
                item: item.item,
                guid: item.guid,
                ..Default::default()
            },
        );
        assert!(!backpack_equip_candidate(&inventory, &item));
    }

    #[test]
    fn unarmed_recovery_report_uses_same_confirmed_physical_item_as_equipping() {
        let mut state = hand_state();
        let inventory = &mut state.inventory;
        let guid = EntityId(2);
        inventory.instances_authoritative = true;
        inventory.equipped_items.remove(&MAIN_HAND);
        inventory.instances.insert(
            guid,
            InventoryItemInstance {
                item: 100,
                guid,
                backpack_slot: 23,
                count: 1,
            },
        );
        assert_eq!(equipment_report(&state)["recovery"], "check_owned_weapon");
        state.inventory.equipped_items.insert(OFF_HAND, 100);
        state.inventory.equipped_item_instances.insert(
            OFF_HAND,
            wow_state::inventory::EquippedItemInstance {
                item: 100,
                guid,
                ..Default::default()
            },
        );
        assert_eq!(
            equipment_report(&state)["recovery"],
            "no_confirmed_main_hand"
        );
        assert_eq!(equipment_report(&state)["candidates"][0]["item"], 100);
    }

    #[test]
    fn one_hand_weapons_can_improve_off_hand_only_with_observed_dual_wield() {
        let mut state = hand_state();
        let candidate = weapon(13, 7, 20.0);
        let offhand_only = weapon(22, 7, 20.0);
        let pick = |state: &AuthoritativeState| {
            best_slot(
                &Snapshot::from_state(state),
                EntityId(1),
                &candidate,
                Some(UpgradePolicy::Owned),
            )
            .filter(|comparison| comparison.qualifies(UpgradePolicy::Owned))
            .map(|comparison| comparison.slot)
        };
        assert_eq!(pick(&state), None);
        assert!(!equipment_slot_allowed(&state, &offhand_only, OFF_HAND));
        state.capabilities.spells.insert(DUAL_WIELD_PASSIVE);
        assert_eq!(pick(&state), Some(OFF_HAND));
        assert!(equipment_slot_allowed(&state, &offhand_only, OFF_HAND));

        state
            .inventory
            .item_metadata
            .insert(100, weapon(17, 8, 40.0));
        assert_eq!(pick(&state), None);
        assert!(!equipment_slot_allowed(&state, &offhand_only, OFF_HAND));

        state.inventory.item_metadata.remove(&100);
        assert!(!equipment_slot_allowed(&state, &offhand_only, OFF_HAND));
        state.inventory.equipped_items.remove(&MAIN_HAND);
        assert!(!equipment_slot_allowed(&state, &offhand_only, OFF_HAND));
    }

    #[test]
    fn zero_score_only_qualifies_for_a_confirmed_vacant_loadout_slot() {
        let mut state = hand_state();
        let ring = 501;
        let unknown = 502;
        let item = ItemTemplateMetadata {
            item_class: 4,
            inventory_type: 11,
            ..Default::default()
        };
        state.inventory.item_metadata.insert(ring, item.clone());
        state.inventory.equipped_items.insert(10, unknown);
        state.inventory.equipped_items.insert(11, 0);
        state.inventory.equipment_authoritative = false; // separate ranged observation
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            equipment_score_comparison(&snapshot, ring),
            Some((0.0, 0.0))
        );
        assert_eq!(usable_equipment_upgrade(&snapshot, ring), Some(true));
        // The empty slot proves usefulness, but a reward comparison must
        // still know the other equipped ring to establish the strongest gain.
        assert_eq!(equipment_reward_gain(&snapshot, ring), None);
        state.inventory.item_metadata.insert(unknown, item.clone());
        assert_eq!(
            equipment_reward_gain(&Snapshot::from_state(&state), ring),
            Some(Some(0.0))
        );
        let pick = |state: &AuthoritativeState, policy| {
            best_slot(
                &Snapshot::from_state(state),
                EntityId(1),
                &item,
                Some(policy),
            )
            .filter(|comparison| comparison.qualifies(policy))
            .map(|comparison| comparison.slot)
        };
        assert_eq!(pick(&state, UpgradePolicy::Owned), Some(11));
        assert_eq!(pick(&state, UpgradePolicy::Vendor), None);

        state.inventory.equipment_slots_authoritative = false;
        assert_eq!(
            usable_equipment_upgrade(&Snapshot::from_state(&state), ring),
            None
        );
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(11, ring);
        assert_eq!(
            usable_equipment_upgrade(&Snapshot::from_state(&state), ring),
            Some(false)
        );
        assert_eq!(pick(&state, UpgradePolicy::Owned), None);
    }

    #[test]
    fn empty_main_hand_is_not_a_vacancy_if_the_new_item_displaces_a_shield() {
        let mut state = hand_state();
        state.inventory.equipped_items.remove(&MAIN_HAND);
        state.inventory.equipped_items.insert(OFF_HAND, 502);
        state.inventory.item_metadata.insert(
            502,
            ItemTemplateMetadata {
                item_class: 4,
                inventory_type: 14,
                subclass: 6,
                ..Default::default()
            },
        );
        state.professions.skills.insert(172, (1, 100));
        state.inventory.item_metadata.insert(
            501,
            ItemTemplateMetadata {
                item_class: 2,
                inventory_type: 17,
                subclass: 1,
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(equipment_score_comparison(&snapshot, 501), Some((0.0, 0.0)));
        assert_eq!(usable_equipment_upgrade(&snapshot, 501), Some(false));

        state.inventory.equipped_items.remove(&OFF_HAND);
        assert_eq!(
            usable_equipment_upgrade(&Snapshot::from_state(&state), 501),
            Some(true)
        );
    }

    #[test]
    fn two_hander_must_beat_combined_hands_in_the_shared_upgrade_comparison() {
        let mut state = hand_state();
        let mut shield = item(14, 90, (7, 50));
        shield.subclass = 6;
        state.inventory.item_metadata.insert(200, shield);
        state
            .inventory
            .item_metadata
            .insert(300, weapon(17, 8, 60.0));
        state
            .inventory
            .item_metadata
            .insert(400, weapon(17, 8, 200.0));
        state.inventory.equipped_items.insert(OFF_HAND, 200);
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(usable_equipment_upgrade(&snapshot, 300), Some(false));
        assert_eq!(usable_equipment_upgrade(&snapshot, 400), Some(true));

        // A recently learned proficiency changes the result only after its
        // observed rank is available, even for the strongest item.
        state.professions.skills.remove(&55);
        assert_eq!(
            usable_equipment_upgrade(&Snapshot::from_state(&state), 400),
            Some(false)
        );
        state.professions.skills.insert(55, (1, 300));
        state.inventory.item_metadata.remove(&200);
        assert_eq!(
            usable_equipment_upgrade(&Snapshot::from_state(&state), 400),
            None
        );
    }

    #[test]
    fn one_hand_polearm_costs_displaced_shield_and_does_not_oscillate() {
        let mut state = hand_state();
        let mut shield = item(14, 90, (7, 50));
        shield.subclass = 6;
        state.professions.skills.insert(229, (30, 300));
        state.inventory.item_metadata.insert(200, shield);
        state.inventory.equipped_items.insert(OFF_HAND, 200);
        state
            .inventory
            .item_metadata
            .insert(300, weapon(13, 6, 60.0));
        state
            .inventory
            .item_metadata
            .insert(400, weapon(13, 6, 200.0));
        for _ in 0..2 {
            let snapshot = Snapshot::from_state(&state);
            assert_eq!(usable_equipment_upgrade(&snapshot, 300), Some(false));
            assert_eq!(usable_equipment_upgrade(&snapshot, 400), Some(true));
        }
        state.inventory.equipped_items.remove(&OFF_HAND);
        state.inventory.equipped_items.insert(MAIN_HAND, 400);
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(usable_equipment_upgrade(&snapshot, 100), Some(false));
        assert!(!equipment_slot_allowed(
            &state,
            &state.inventory.item_metadata[&200],
            OFF_HAND
        ));
    }

    #[test]
    fn protection_does_not_trade_a_shield_for_offhand_weapon_damage() {
        let mut state = hand_state();
        state.capabilities.specialization_tree = Some(2);
        state.capabilities.spells.insert(DUAL_WIELD_PASSIVE);
        let mut shield = item(14, 10, (7, 2));
        shield.subclass = 6;
        state.inventory.item_metadata.insert(200, shield);
        state.inventory.equipped_items.insert(OFF_HAND, 200);
        let offhand = weapon(22, 7, 100.0);
        let pick = |state: &AuthoritativeState| {
            best_slot(
                &Snapshot::from_state(state),
                EntityId(1),
                &offhand,
                Some(UpgradePolicy::Owned),
            )
            .filter(|comparison| comparison.qualifies(UpgradePolicy::Owned))
            .map(|comparison| comparison.slot)
        };
        assert_eq!(pick(&state), None);
        state
            .inventory
            .item_metadata
            .insert(300, weapon(17, 8, 150.0));
        assert_eq!(
            usable_equipment_upgrade(&Snapshot::from_state(&state), 300),
            None
        );
        state.capabilities.specialization_tree = Some(1);
        assert_eq!(pick(&state), Some(OFF_HAND));
        assert_eq!(
            usable_equipment_upgrade(&Snapshot::from_state(&state), 300),
            Some(true)
        );
    }

    #[test]
    fn fractional_upgrade_threshold_requires_a_meaningful_improvement() {
        assert!(!score_improves_by_fraction(10.49, 10.0, 0.05));
        assert!(score_improves_by_fraction(10.51, 10.0, 0.05));
        assert!(score_improves_by_fraction(0.05, 0.0, 0.05));
        assert!(score_improves_by_fraction(0.051, 0.0, 0.05));
        assert!(score_improves_by_fraction(10.01, 10.0, -1.0));
        assert!(!score_improves_by_fraction(10.0, 10.0, 0.0));
        assert!(!score_improves_by_fraction(f32::INFINITY, 10.0, 0.01));
        assert!(!score_improves_by_fraction(10.0, f32::NAN, 0.01));
        assert!(!score_improves_by_fraction(10.0, 9.0, f32::NAN));
    }

    #[test]
    fn exact_one_percent_upgrade_is_inclusive() {
        let boundary = 101.0_f32;
        for (candidate, qualifies) in [
            (boundary.next_down(), false),
            (boundary, true),
            (boundary.next_up(), true),
        ] {
            assert_eq!(
                score_improves_by_fraction(candidate, 100.0, 0.01),
                qualifies,
                "candidate score {candidate}"
            );
        }
    }

    #[test]
    fn loot_upgrade_evidence_requires_authoritative_equipment_and_known_templates() {
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(1);
        state.capabilities.class_id = Some(1);
        state.capabilities.specialization_tree = Some(0);
        state.inventory.equipment_authoritative = true;
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(0, 100);
        state
            .inventory
            .item_metadata
            .insert(100, item(1, 10, (4, 2)));
        state
            .inventory
            .item_metadata
            .insert(200, item(1, 80, (4, 20)));
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                level: Some(60),
                ..EntityState::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(usable_equipment_upgrade(&snapshot, 200), Some(true));

        state.inventory.item_metadata.remove(&100);
        assert_eq!(
            usable_equipment_upgrade(&Snapshot::from_state(&state), 200),
            None
        );
        state.inventory.equipment_slots_authoritative = false;
        assert_eq!(
            usable_equipment_upgrade(&Snapshot::from_state(&state), 200),
            None
        );
    }

    #[test]
    fn warrior_values_strength_more_than_intellect() {
        let strength = item(1, 20, (4, 10));
        let intellect = item(1, 20, (5, 10));
        assert!(
            item_score_with_spec(&strength, 1, Some(0))
                > item_score_with_spec(&intellect, 1, Some(0))
        );
    }

    #[test]
    fn ring_and_trinket_have_two_destination_slots() {
        assert_eq!(destination_slots(&item(11, 10, (4, 1))), &[10, 11]);
        assert_eq!(destination_slots(&item(12, 10, (4, 1))), &[12, 13]);
    }

    #[test]
    fn class_and_level_restrictions_fail_closed() {
        let mut plate = item(5, 40, (4, 10));
        plate.subclass = 4;
        plate.required_level = 40;
        assert!(!player_can_use(&plate, 1, 39));
        assert!(player_can_use(&plate, 1, 40));
        assert!(!player_can_use(&plate, 8, 80));
    }

    #[test]
    fn gear_and_bag_eligibility_share_level_and_class_requirements() {
        for (class, level, allowable_class, required_level, expected) in [
            (1, 9, u32::MAX, 10, false),
            (1, 10, u32::MAX, 10, true),
            (1, 10, 1, 1, true),
            (2, 10, 1, 1, false),
            (0, 10, 1, 1, false),
            (33, 10, 1, 1, false),
            (33, 10, 0, 1, true),
        ] {
            let mut gear = item(1, 10, (4, 1));
            gear.item_class = 0;
            gear.allowable_class = allowable_class;
            gear.required_level = required_level;

            let mut bag = gear.clone();
            bag.inventory_type = 18;
            bag.container_slots = 1;

            assert_eq!(player_can_use(&gear, class, level), expected);
            assert_eq!(container_can_equip(&bag, class, level), expected);
        }
    }

    #[test]
    fn spec_changes_gear_priority() {
        let stamina = item(5, 60, (7, 20));
        let intellect = item(5, 60, (5, 20));
        assert!(
            item_score_with_spec(&stamina, 2, Some(1))
                > item_score_with_spec(&intellect, 2, Some(1))
        );
        assert!(
            item_score_with_spec(&intellect, 2, Some(0))
                > item_score_with_spec(&stamina, 2, Some(0))
        );
    }
    #[test]
    fn tank_spec_detection_matches_role_profiles() {
        assert!(is_tank_spec(1, Some(2)));
        assert!(is_tank_spec(2, Some(1)));
        assert!(is_tank_spec(6, Some(0)));
        assert!(is_tank_spec(11, Some(1)));
        assert!(!is_tank_spec(8, Some(0)));
    }

    #[test]
    fn shaman_spec_changes_primary_stat_preference() {
        let agility = item(1, 30, (3, 10));
        let intellect = item(1, 30, (5, 10));
        assert!(
            item_score_with_spec(&agility, 7, Some(1))
                > item_score_with_spec(&intellect, 7, Some(1))
        );
        assert!(
            item_score_with_spec(&intellect, 7, Some(2))
                > item_score_with_spec(&agility, 7, Some(2))
        );
    }
}
