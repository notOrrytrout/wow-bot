use serde::Deserialize;
use std::{collections::BTreeMap, sync::OnceLock};
use wow_state::Snapshot;

#[derive(Clone, Debug, Deserialize)]
pub struct SpellMetadata {
    pub id: u32,
    pub name: String,
    pub rank: String,
    pub family_id: u32,
    pub classes: Vec<u8>,
    pub power_type: i32,
    pub cost: SpellCost,
    pub cooldown_ms: u32,
    pub category_cooldown_ms: u32,
    pub global_cooldown: GlobalCooldown,
    pub cast_time_ms: Option<u32>,
    pub duration_ms: Option<i32>,
    pub range: Option<SpellRange>,
    pub runes: Option<RuneCost>,
    pub reagents: Vec<ReagentCost>,
    pub equipment: EquipmentRequirement,
    pub requirements: SpellRequirements,
    pub spell_family: u32,
    pub family_flags: [u32; 3],
    pub requires_combo_points: bool,
    pub cost_spell_modifiers: Vec<CostSpellModifier>,
    pub school_mask: u32,
    pub attack_spell: bool,
    pub damage_over_time: bool,
    pub direct_damage: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CostSpellModifier {
    pub aura_type: u32,
    pub base_points: i32,
    pub family_flags: [u32; 3],
    pub percent: bool,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct ItemMetadata {
    #[serde(rename = "class")]
    pub class_id: u32,
    pub subclass: u32,
    pub inventory_type: u32,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct ShapeshiftFormMetadata {
    pub flags: u32,
    pub attack_speed_ms: u32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SpellCost {
    pub base: u32,
    pub per_level: u32,
    pub percent: u32,
    pub per_second: u32,
    pub per_second_per_level: u32,
    pub use_all_power: bool,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct GlobalCooldown {
    pub category: u32,
    pub duration_ms: u32,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct SpellRange {
    pub hostile_min: f32,
    pub friendly_min: f32,
    pub hostile_max: f32,
    pub friendly_max: f32,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct RuneCost {
    pub blood: u32,
    pub frost: u32,
    pub unholy: u32,
    pub runic_power_gain: u32,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct ReagentCost {
    pub item: i32,
    pub count: u32,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct EquipmentRequirement {
    #[serde(rename = "class")]
    pub class_id: i32,
    pub subclass_mask: i32,
    pub inventory_mask: i32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SpellRequirements {
    pub stance_mask: u32,
    pub stance_exclude: u32,
    pub targets: u32,
    pub target_creature_type: u32,
    pub spell_focus: u32,
    pub facing_flags: u32,
    pub caster_aura_state: u32,
    pub target_aura_state: u32,
    pub caster_aura_state_not: u32,
    pub target_aura_state_not: u32,
    pub caster_aura_spell: u32,
    pub target_aura_spell: u32,
    pub exclude_caster_aura_spell: u32,
    pub exclude_target_aura_spell: u32,
    pub attributes: u32,
    pub attributes_ex: u32,
    pub attributes_ex2: u32,
    pub attributes_ex3: u32,
    pub attributes_ex4: u32,
    pub attributes_ex5: u32,
    pub attributes_ex6: u32,
    pub attributes_ex7: u32,
}

/// Travel-only metadata captured from the deployed realm; unknown candidates
/// remain unavailable. Acquisition metadata does not authorize learning spells.
#[derive(Clone, Debug, Deserialize)]
/// Acquisition requirements from the deployed item/trainer export, not cast requirements.
pub struct MountRequirements {
    pub level: u32,
    pub riding_rank: u16,
    pub required_spells: Vec<u32>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct MountTravelMetadata {
    pub ground_speed_percent: u32,
    pub requirements: Vec<MountRequirements>,
    /// DBC Mounts skill-line membership plus verified persistent self-only
    /// ground effects. Allows explicitly known grants with no acquisition row.
    #[serde(default)]
    pub player_mount_skill_line: bool,
}
#[derive(Clone, Debug, Deserialize)]
pub struct FormTravelMetadata {
    /// Acquisition level, not an additional cast restriction on a known spell.
    pub level: u32,
    pub ground_speed_percent: u32,
}
#[derive(Clone, Debug, Deserialize)]
pub struct TravelCatalogSource {
    pub kind: String,
    pub sha256: BTreeMap<String, String>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct TravelMetadata {
    pub format_version: u32,
    pub source: TravelCatalogSource,
    pub mounts: BTreeMap<u32, MountTravelMetadata>,
    pub forms: BTreeMap<u32, FormTravelMetadata>,
    pub environment: wow_navigation::environment::EnvironmentTables,
}

#[derive(Deserialize)]
struct SpellCatalog {
    format_version: u32,
    spells: Vec<SpellMetadata>,
    mount_spell_ids: Vec<u32>,
    spell_families: BTreeMap<u32, Vec<u32>>,
    stealth_required_spells: Vec<u32>,
    stealth_aura_spells: Vec<u32>,
    items: BTreeMap<u32, ItemMetadata>,
    shapeshift_forms: BTreeMap<u8, ShapeshiftFormMetadata>,
    #[serde(default)]
    travel_metadata: Option<TravelMetadata>,
}

struct SpellCatalogIndex {
    spells: BTreeMap<u32, SpellMetadata>,
    mount_spell_ids: Vec<u32>,
    families: BTreeMap<u32, Vec<u32>>,
    stealth_required_spells: Vec<u32>,
    stealth_aura_spells: Vec<u32>,
    items: BTreeMap<u32, ItemMetadata>,
    shapeshift_forms: BTreeMap<u8, ShapeshiftFormMetadata>,
    travel_metadata: Option<TravelMetadata>,
}

static SPELLS: OnceLock<SpellCatalogIndex> = OnceLock::new();

fn catalog() -> &'static SpellCatalogIndex {
    SPELLS.get_or_init(|| {
        let catalog: SpellCatalog =
            serde_json::from_str(include_str!("../../data/spell-catalog.json"))
                .expect("generated spell catalogue");
        assert_eq!(catalog.format_version, 2);
        SpellCatalogIndex {
            spells: catalog
                .spells
                .into_iter()
                .map(|spell| (spell.id, spell))
                .collect(),
            mount_spell_ids: catalog.mount_spell_ids,
            families: catalog.spell_families,
            stealth_required_spells: catalog.stealth_required_spells,
            stealth_aura_spells: catalog.stealth_aura_spells,
            items: catalog.items,
            shapeshift_forms: catalog.shapeshift_forms,
            travel_metadata: catalog.travel_metadata,
        }
    })
}

pub fn metadata(spell: u32) -> Option<&'static SpellMetadata> {
    catalog().spells.get(&spell)
}

/// Return the maximum known cast requirement for each reagent item.
/// Callers share this projection so maintenance and inventory protection use
/// the same authoritative spell metadata and aggregation rules.
pub fn reagent_item_counts(spells: impl IntoIterator<Item = u32>) -> BTreeMap<u32, u32> {
    let mut result = BTreeMap::new();
    for spell_id in spells {
        let Some(spell) = metadata(spell_id) else {
            continue;
        };
        for (item, count) in reagent_totals(&spell.reagents) {
            result
                .entry(item)
                .and_modify(|existing: &mut u32| *existing = (*existing).max(count))
                .or_insert(count);
        }
    }
    result
}

fn reagent_totals(reagents: &[ReagentCost]) -> BTreeMap<u32, u32> {
    let mut totals = BTreeMap::<u32, u32>::new();
    for reagent in reagents {
        if reagent.item > 0 && reagent.count != 0 {
            let total = totals.entry(reagent.item as u32).or_default();
            *total = total.saturating_add(reagent.count);
        }
    }
    totals
}

pub fn family_spells(family_id: u32) -> Option<&'static [u32]> {
    catalog().families.get(&family_id).map(Vec::as_slice)
}

/// Return mount spell IDs detected from WotLK Spell.dbc mount auras.
pub fn travel_metadata() -> Option<&'static TravelMetadata> {
    catalog()
        .travel_metadata
        .as_ref()
        .filter(|data| data.format_version == 1 && data.source.kind == "deployed_world_read_only")
}

pub fn verified_mount_metadata(spell: u32) -> Option<&'static MountTravelMetadata> {
    travel_metadata()?.mounts.get(&spell).filter(|mount| {
        mount.ground_speed_percent > 0
            && (!mount.requirements.is_empty() || mount.player_mount_skill_line)
    })
}

pub fn mount_spell_ids() -> &'static [u32] {
    &catalog().mount_spell_ids
}

pub fn item_metadata(item: u32) -> Option<&'static ItemMetadata> {
    catalog().items.get(&item)
}

pub fn item_ids() -> impl Iterator<Item = u32> {
    catalog().items.keys().copied()
}

pub fn shapeshift_form_metadata(form: u8) -> Option<&'static ShapeshiftFormMetadata> {
    catalog().shapeshift_forms.get(&form)
}

pub fn range_for(spell: u32, hostile_target: bool) -> Option<(f32, f32)> {
    let range = metadata(spell)?.range?;
    let (minimum, maximum) = if hostile_target {
        (range.hostile_min, range.hostile_max)
    } else {
        (range.friendly_min, range.friendly_max)
    };
    (maximum > 0.0 && minimum.is_finite() && maximum.is_finite()).then_some((minimum, maximum))
}

pub fn requires_stealth(spell: u32) -> bool {
    catalog()
        .stealth_required_spells
        .binary_search(&spell)
        .is_ok()
}

pub fn player_has_stealth(snapshot: &Snapshot) -> bool {
    let Some(player) = snapshot
        .state
        .session
        .character_guid
        .map(wow_domain::EntityId)
    else {
        return false;
    };
    snapshot
        .state
        .auras
        .spells(player)
        .iter()
        .any(|spell| catalog().stealth_aura_spells.binary_search(spell).is_ok())
}

#[derive(Clone, Copy, Debug)]
pub struct SpellSemantics {
    pub spell: u32,
    pub max_range: f32,
    pub hostile: bool,
    pub breaks_cc: bool,
    pub interrupt: bool,
}

pub fn knows_spell(state: &Snapshot, spell: u32) -> bool {
    state.state.capabilities.spells.contains(&spell)
}

pub fn mechanically_legal(state: &Snapshot, sem: SpellSemantics, distance: f32) -> bool {
    knows_spell(state, sem.spell) && distance.is_finite() && distance <= sem.max_range
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spell_reagent_totals_sum_duplicate_rows_but_skip_empty_slots() {
        let totals = reagent_totals(&[
            ReagentCost { item: 8, count: 2 },
            ReagentCost { item: 8, count: 1 },
            ReagentCost { item: -1, count: 1 },
            ReagentCost { item: 0, count: 10 },
        ]);
        assert_eq!(totals, BTreeMap::from([(8, 3)]));
    }
}
