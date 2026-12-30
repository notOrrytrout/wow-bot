use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};
use wow_domain::{EntityId, GameplayCommand, time::Millis};
use wow_state::{Snapshot, capabilities::OVERPOWER_SPELL};

const CAST_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);
const DEFAULT_COMBAT_CYCLE: std::time::Duration = std::time::Duration::from_secs(3);
const SLOW_FALLBACK_CYCLE: std::time::Duration = std::time::Duration::from_secs(12);

#[derive(Clone, Debug, Deserialize)]
struct CombatCatalog {
    format_version: u32,
    classes: BTreeMap<u8, ClassPolicy>,
}

#[derive(Clone, Debug, Deserialize)]
struct ClassPolicy {
    trees: BTreeMap<u8, TreePolicy>,
}

#[derive(Clone, Debug, Deserialize)]
struct TreePolicy {
    power_policies: BTreeMap<u8, Vec<u32>>,
}

#[derive(Clone, Debug, Deserialize)]
struct WandCatalog {
    wand_items: Vec<u32>,
}

static COMBAT: OnceLock<CombatCatalog> = OnceLock::new();
static WANDS: OnceLock<WandCatalog> = OnceLock::new();

fn combat_catalog() -> &'static CombatCatalog {
    COMBAT.get_or_init(|| {
        let catalog: CombatCatalog =
            serde_json::from_str(include_str!("../../data/combat-priorities.json"))
                .expect("combat priority catalog");
        assert_eq!(catalog.format_version, 2);
        catalog
    })
}

fn wand_catalog() -> &'static WandCatalog {
    WANDS.get_or_init(|| {
        serde_json::from_str(include_str!("../../data/wands.json")).expect("wand catalog")
    })
}

#[derive(Clone, Debug, PartialEq)]
pub enum CombatDecision {
    Cast { spell: u32, target: EntityId },
    Wand { target: EntityId },
    Melee { target: EntityId },
    Deferred { reason: &'static str },
}

#[derive(Clone, Debug, PartialEq)]
pub struct CombatAction {
    pub command: GameplayCommand,
    pub cycle: std::time::Duration,
}

pub fn select(snapshot: &Snapshot, target: EntityId) -> CombatDecision {
    select_with_next_swing_guard(snapshot, target, false)
}

/// The stock Warrior's Heroic Strike and Cleave rank families replace
/// the next main-hand swing. This does not add them to any priority list.
pub fn is_warrior_next_swing(spell: u32) -> bool {
    crate::combat::spells::metadata(spell)
        .is_some_and(|data| matches!(data.family_id, 78 | 845) && data.classes.contains(&1))
}

fn select_with_next_swing_guard(
    snapshot: &Snapshot,
    target: EntityId,
    next_swing_blocked: bool,
) -> CombatDecision {
    if super::engagement::pve_target_explicitly_disqualified(&snapshot.state, target) {
        return deferred("pve_target_disqualified");
    }
    let (class_id, tree, priorities) = match rotation_profile(snapshot) {
        Ok(profile) => profile,
        // A warrior can start auto-attacking before the first rage sample.
        // Do not fabricate resource state or enter the spell rotation.
        Err("combat_resource_state_unknown") if warrior_can_basic_attack_without_rage(snapshot) => {
            return CombatDecision::Melee { target };
        }
        Err(reason) => return deferred(reason),
    };

    // Honor the established petless close-range fallback before trying a
    // known shot, not only after the ranged priority list has failed.
    if hunter_prefers_melee_weapon_attack(snapshot, class_id, target) {
        return CombatDecision::Melee { target };
    }

    for family_id in priorities {
        let Some(spell) = highest_known_rank(snapshot, family_id) else {
            continue;
        };
        if (class_id == 1 && next_swing_blocked && is_warrior_next_swing(spell))
            || (spell == OVERPOWER_SPELL && !overpower_in_range(snapshot, target))
        {
            continue;
        }
        if crate::combat::spells::metadata(spell)
            .is_some_and(|metadata| pure_dot_refresh_blocked(snapshot, target, metadata))
        {
            continue;
        }
        if crate::combat::readiness::check_spell_readiness(
            snapshot,
            spell,
            Some(target),
            Millis::wall_clock_now().0,
        )
        .is_ok()
            && rotation_reserve_preserved(snapshot, class_id, tree, spell)
        {
            return CombatDecision::Cast { spell, target };
        }
    }

    let now_ms = Millis::wall_clock_now().0;
    if let Some(spell) = select_ranged_attack_fallback(snapshot, class_id, target, now_ms) {
        return CombatDecision::Cast { spell, target };
    }
    if is_wand_caster(class_id) && has_equipped_wand(snapshot) {
        return CombatDecision::Wand { target };
    }
    if melee_fallback_allowed(snapshot, class_id, tree) {
        CombatDecision::Melee { target }
    } else {
        deferred("no_safe_offensive_fallback")
    }
}

fn warrior_can_basic_attack_without_rage(snapshot: &Snapshot) -> bool {
    let state = &snapshot.state;
    state.capabilities.class_id == Some(1)
        && state.session.in_world
        && state.control.mover.is_none()
        && state
            .session
            .character_guid
            .and_then(|id| state.entities.0.get(&EntityId(id)))
            .is_some_and(|player| {
                player
                    .health
                    .is_some_and(|(health, max)| health > 0 && max > 0)
                    && player.level.is_some_and(|level| level > 0)
                    && matches!(player.power_type, None | Some(1))
            })
}

fn rotation_profile(snapshot: &Snapshot) -> Result<(u8, Option<u8>, Vec<u32>), &'static str> {
    let class_id = snapshot
        .state
        .capabilities
        .class_id
        .ok_or("class_not_authoritative")?;
    let policy = combat_catalog()
        .classes
        .get(&class_id)
        .ok_or("class_specialization_policy_unavailable")?;
    let tree = snapshot.state.capabilities.specialization_tree;
    if tree.is_none() && !player_level_is_authoritative(snapshot) {
        return Err("specialization_not_authoritative");
    }
    if tree.is_some_and(|tree| !policy.trees.contains_key(&tree)) {
        return Err("class_specialization_policy_unavailable");
    }
    let (power_type, _) = player_power(snapshot).ok_or("combat_resource_state_unknown")?;
    let priorities = match tree {
        Some(tree) => policy
            .trees
            .get(&tree)
            .and_then(|tree| tree.power_policies.get(&power_type))
            .cloned(),
        None => {
            // With authoritative level but no specialization, merge this class's
            // priorities. The server-known spell list still controls each cast.
            let mut priorities = Vec::new();
            for tree_policy in policy.trees.values() {
                if let Some(families) = tree_policy.power_policies.get(&power_type) {
                    for family in families {
                        if !priorities.contains(family) {
                            priorities.push(*family);
                        }
                    }
                }
            }
            (!priorities.is_empty()).then_some(priorities)
        }
    }
    .ok_or("combat_resource_type_mismatch")?;
    Ok((class_id, tree, priorities))
}

#[derive(Debug, Serialize)]
pub struct RotationEvidence {
    pub stage: &'static str,
    pub selected: Option<RotationSelection>,
    pub candidates: Vec<RotationCandidate>,
    pub decision_reason: &'static str,
    pub fallback_reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct RotationSelection {
    pub kind: &'static str,
    pub spell: Option<u32>,
    pub target: Option<EntityId>,
}

#[derive(Debug, Serialize)]
pub struct RotationCandidate {
    pub family: u32,
    pub spell: Option<u32>,
    pub status: &'static str,
    pub reason: Option<String>,
}

/// Optional evidence for a decision the caller has already made on this
/// snapshot. `selected` is a proposal, not proof of dispatch or of a cast.
/// Only the ordinary rotation priorities are exhaustively listed.
pub fn rotation_evidence(
    snapshot: &Snapshot,
    target: EntityId,
    decision: &Result<CombatAction, &'static str>,
) -> RotationEvidence {
    rotation_evidence_with_next_swing_guard(snapshot, target, decision, false)
}

pub fn rotation_evidence_with_next_swing_guard(
    snapshot: &Snapshot,
    target: EntityId,
    decision: &Result<CombatAction, &'static str>,
    next_swing_blocked: bool,
) -> RotationEvidence {
    let (kind, spell, selected_target, reason, fallback) = match decision {
        Ok(action) => match action.command {
            GameplayCommand::Cast {
                spell: 5019,
                target,
            } => ("wand", Some(5019), target, "action_selected", Some("wand")),
            GameplayCommand::Cast { spell, target } => {
                ("cast", Some(spell), target, "action_selected", None)
            }
            GameplayCommand::Attack(target) => (
                "melee",
                None,
                Some(target),
                "action_selected",
                Some(
                    if hunter_prefers_melee_weapon_attack(
                        snapshot,
                        snapshot.state.capabilities.class_id.unwrap_or_default(),
                        target,
                    ) {
                        "hunter_petless_close_range"
                    } else {
                        "basic_attack"
                    },
                ),
            ),
            _ => ("other", None, None, "action_selected", None),
        },
        Err(reason) => ("deferred", None, None, *reason, None),
    };
    let selected = decision.is_ok().then_some(RotationSelection {
        kind,
        spell,
        target: selected_target,
    });
    let now_ms = Millis::wall_clock_now().0;
    let mut candidates = Vec::new();
    if let Ok((class_id, tree, families)) = rotation_profile(snapshot) {
        for family in families {
            let known = highest_known_rank(snapshot, family);
            let (status, reason) = match known {
                Some(candidate) if Some(candidate) == spell && selected_target == Some(target) => {
                    ("selected", None)
                }
                Some(candidate)
                    if class_id == 1 && next_swing_blocked && is_warrior_next_swing(candidate) =>
                {
                    ("rejected", Some("waiting_for_next_swing_evidence".into()))
                }
                Some(candidate) => match ordinary_candidate_rejection(
                    snapshot, target, class_id, tree, candidate, now_ms,
                ) {
                    Some(reason) => ("rejected", Some(reason)),
                    None => ("eligible", None),
                },
                None => ("rejected", Some("no_known_rank".into())),
            };
            candidates.push(RotationCandidate {
                family,
                spell: known,
                status,
                reason,
            });
        }
    }
    // Reactive or off-profile casts are still visible without claiming that
    // every possible utility, heal or ranged fallback was evaluated here.
    if let Some(spell) = spell
        && let Some(metadata) = crate::combat::spells::metadata(spell)
        && !candidates
            .iter()
            .any(|candidate| candidate.status == "selected")
    {
        candidates.push(RotationCandidate {
            family: metadata.family_id,
            spell: Some(spell),
            status: "selected",
            reason: None,
        });
    }
    RotationEvidence {
        stage: kind,
        selected,
        candidates,
        decision_reason: reason,
        fallback_reason: fallback,
    }
}

fn ordinary_candidate_rejection(
    snapshot: &Snapshot,
    target: EntityId,
    class_id: u8,
    tree: Option<u8>,
    spell: u32,
    now_ms: u64,
) -> Option<String> {
    if hunter_prefers_melee_weapon_attack(snapshot, class_id, target) {
        return Some("hunter_petless_close_range".into());
    }
    if spell == OVERPOWER_SPELL && !overpower_in_range(snapshot, target) {
        return Some("overpower_range_unconfirmed".into());
    }
    if crate::combat::spells::metadata(spell)
        .is_some_and(|metadata| pure_dot_refresh_blocked(snapshot, target, metadata))
    {
        return Some("owned_dot_still_active".into());
    }
    match crate::combat::readiness::check_spell_readiness(snapshot, spell, Some(target), now_ms) {
        Err(reason) => Some(format!("{reason:?}")),
        Ok(_) if !rotation_reserve_preserved(snapshot, class_id, tree, spell) => {
            Some("mana_reserve_not_preserved_or_unknown".into())
        }
        Ok(_) => None,
    }
}

/// Describe why known offensive spells cannot produce an action. Call this
/// only after selection fails so normal combat ticks do not add log output.
pub fn deferred_diagnostics(snapshot: &Snapshot, target: EntityId) -> String {
    let class_id = snapshot.state.capabilities.class_id;
    let tree = snapshot.state.capabilities.specialization_tree;
    let player = snapshot
        .state
        .session
        .character_guid
        .map(EntityId)
        .and_then(|player| snapshot.state.entities.0.get(&player));
    let level = player.and_then(|player| player.level);
    let power = player.and_then(|player| Some((player.power_type?, player.power?.0)));
    let now_ms = Millis::wall_clock_now().0;
    let mut priority_candidates = Vec::new();
    let mut missing_families = Vec::new();

    if let (Some(class_id), Some((power_type, _))) = (class_id, power)
        && let Some(policy) = combat_catalog().classes.get(&class_id)
    {
        let priorities = match tree {
            Some(tree) => policy
                .trees
                .get(&tree)
                .and_then(|tree| tree.power_policies.get(&power_type))
                .cloned()
                .unwrap_or_default(),
            None => policy
                .trees
                .values()
                .filter_map(|tree| tree.power_policies.get(&power_type))
                .flatten()
                .copied()
                .collect(),
        };
        let mut seen_families = BTreeSet::new();

        for family in priorities {
            if !seen_families.insert(family) {
                continue;
            }
            let Some(spell) = highest_known_rank(snapshot, family) else {
                missing_families.push(family);
                continue;
            };
            let result =
                ordinary_candidate_rejection(snapshot, target, class_id, tree, spell, now_ms)
                    .unwrap_or_else(|| "ready".into());
            priority_candidates.push(format!("{family}:{spell}={result}"));
        }
    }

    let ranged_candidates = snapshot
        .state
        .capabilities
        .spells
        .iter()
        .filter_map(|spell| crate::combat::spells::metadata(*spell))
        .filter(|spell| class_id.is_some_and(|class_id| spell.classes.contains(&class_id)))
        .filter(|spell| spell.attack_spell && spell.id != 5019)
        .filter_map(|spell| {
            let (_, maximum) = crate::combat::spells::range_for(spell.id, true)?;
            (maximum > 5.5).then_some((spell.id, maximum))
        })
        .take(12)
        .map(|(spell, _)| {
            let readiness = crate::combat::readiness::check_spell_readiness(
                snapshot,
                spell,
                Some(target),
                now_ms,
            );
            let result = match readiness {
                Ok(_)
                    if class_id.is_some_and(|class_id| {
                        rotation_reserve_preserved(snapshot, class_id, tree, spell)
                    }) =>
                {
                    "ready".into()
                }
                Ok(_) => "mana_reserve_not_preserved_or_unknown".into(),
                Err(reason) => format!("{reason:?}"),
            };
            format!("{spell}={result}")
        })
        .collect::<Vec<_>>();

    let wand_equipped = is_wand_caster(class_id.unwrap_or_default()) && has_equipped_wand(snapshot);
    let melee_allowed =
        class_id.is_some_and(|class_id| melee_fallback_allowed(snapshot, class_id, tree));
    format!(
        "class={class_id:?} tree={tree:?} level={level:?} power={power:?} known_spell_count={} priority_candidates=[{}] missing_priority_families={missing_families:?} ranged_candidates=[{}] wand_equipped={wand_equipped} melee_fallback_allowed={melee_allowed}",
        snapshot.state.capabilities.spells.len(),
        priority_candidates.join(","),
        ranged_candidates.join(",")
    )
}

/// Keep a small, bounded mana reserve for reactive actions. Interrupts and
/// emergency heals are selected before this ordinary rotation path, so these
/// points remain available for the next combat decision when possible.
fn rotation_reserve_preserved(
    snapshot: &Snapshot,
    class_id: u8,
    tree: Option<u8>,
    spell: u32,
) -> bool {
    let Some(metadata) = crate::combat::spells::metadata(spell) else {
        return false;
    };
    if metadata.power_type != 0 {
        return true;
    }
    let Some(player) = snapshot
        .state
        .session
        .character_guid
        .map(EntityId)
        .and_then(|id| snapshot.state.entities.0.get(&id))
    else {
        return false;
    };
    let Some(current) = player
        .power
        .filter(|_| player.power_type == Some(0))
        .map(|power| power.0)
    else {
        return false;
    };
    let Some(maximum) = player.base_mana else {
        return false;
    };
    // A class with a known interrupt retains 10% mana; healing specializations
    // retain 20% for emergency care. Other classes spend mana normally.
    let reserve_percent = if matches!(
        (class_id, tree),
        (2, Some(0)) | (5, Some(0 | 1)) | (7, Some(2)) | (11, Some(2))
    ) {
        20
    } else if matches!(class_id, 1 | 2 | 3 | 4 | 6 | 7 | 8) {
        10
    } else {
        0
    };
    let reserve = maximum.saturating_mul(reserve_percent) / 100;
    let cost = metadata
        .cost
        .base
        .saturating_add(
            metadata
                .cost
                .per_level
                .saturating_mul(player.level.unwrap_or_default()),
        )
        .saturating_add(maximum.saturating_mul(metadata.cost.percent) / 100);
    current.saturating_sub(cost) >= reserve
}

fn select_ranged_attack_fallback(
    snapshot: &Snapshot,
    class_id: u8,
    target: EntityId,
    now_ms: u64,
) -> Option<u32> {
    const MIN_RANGED_ATTACK_RANGE_YARDS: f32 = 5.5;
    let mut candidates = snapshot
        .state
        .capabilities
        .spells
        .iter()
        .filter_map(|spell| crate::combat::spells::metadata(*spell))
        .filter(|spell| spell.classes.contains(&class_id))
        .filter(|spell| spell.attack_spell)
        .filter(|spell| !pure_dot_refresh_blocked(snapshot, target, spell))
        .filter(|spell| spell.id != 5019)
        .filter_map(|spell| {
            let (_, maximum) = crate::combat::spells::range_for(spell.id, true)?;
            (maximum > MIN_RANGED_ATTACK_RANGE_YARDS).then_some((spell, maximum))
        })
        .filter(|(spell, _)| {
            crate::combat::readiness::check_spell_readiness(
                snapshot,
                spell.id,
                Some(target),
                now_ms,
            )
            .is_ok()
        })
        .filter(|(spell, _)| {
            rotation_reserve_preserved(
                snapshot,
                class_id,
                snapshot.state.capabilities.specialization_tree,
                spell.id,
            )
        })
        .collect::<Vec<_>>();

    candidates.sort_by(|(left, left_max), (right, right_max)| {
        is_basic_ranged_attack(&left.name)
            .cmp(&is_basic_ranged_attack(&right.name))
            .then_with(|| left_max.total_cmp(right_max))
            .then_with(|| spell_rank(&right.rank).cmp(&spell_rank(&left.rank)))
            .then_with(|| left.id.cmp(&right.id))
    });
    candidates.first().map(|(spell, _)| spell.id)
}

fn is_basic_ranged_attack(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "shoot"
        || name.starts_with("shoot ")
        || name == "throw"
        || name.starts_with("throw ")
        || name == "auto shot"
}

fn spell_rank(rank: &str) -> u32 {
    rank.strip_prefix("Rank ")
        .and_then(|value| value.parse().ok())
        .unwrap_or_default()
}

fn melee_fallback_allowed(snapshot: &Snapshot, class_id: u8, tree: Option<u8>) -> bool {
    let player = snapshot.state.session.character_guid.map(EntityId);
    let assigned_tank = player.is_some_and(|player| {
        snapshot.state.group.members.iter().any(|member| {
            member.entity == player
                && member
                    .role
                    .as_deref()
                    .is_some_and(crate::group::state::role_is_tank)
        })
    });
    let starter_solo_paladin = class_id == 2
        && tree.is_none()
        && snapshot.state.group.lifecycle == wow_state::group::GroupLifecycle::Solo
        && snapshot.state.group.members.is_empty()
        && player
            .and_then(|id| snapshot.state.entities.0.get(&id))
            .and_then(|player| player.level)
            .is_some_and(|level| (1..10).contains(&level));
    assigned_tank
        || starter_solo_paladin
        || matches!(class_id, 1 | 4 | 6)
        || matches!(
            (class_id, tree),
            (2, Some(2)) | (7, Some(1)) | (11, Some(1))
        )
}

fn hunter_prefers_melee_weapon_attack(snapshot: &Snapshot, class_id: u8, target: EntityId) -> bool {
    const HUNTER_MELEE_SWITCH_RANGE_YARDS: f32 = 5.5;
    if class_id != 3 || snapshot.state.pet.has_active_pet(&snapshot.state.entities) != Some(false) {
        return false;
    }
    let Some(player) = snapshot.state.position.player else {
        return false;
    };
    let Some(target) = snapshot
        .state
        .entities
        .0
        .get(&target)
        .and_then(|entity| entity.position)
    else {
        return false;
    };
    player.map == target.map
        && player.point.is_finite()
        && target.point.is_finite()
        && player.point.distance(target.point) <= HUNTER_MELEE_SWITCH_RANGE_YARDS
}

fn player_level_is_authoritative(snapshot: &Snapshot) -> bool {
    snapshot
        .state
        .session
        .character_guid
        .map(EntityId)
        .and_then(|player| snapshot.state.entities.0.get(&player))
        .and_then(|player| player.level)
        .is_some()
}

/// Convert the policy decision to the one shared action shape used by every engine combat path.
pub fn select_action(snapshot: &Snapshot, target: EntityId) -> Result<CombatAction, &'static str> {
    select_action_with_next_swing_guard(snapshot, target, false)
}

pub fn select_action_with_next_swing_guard(
    snapshot: &Snapshot,
    target: EntityId,
    next_swing_blocked: bool,
) -> Result<CombatAction, &'static str> {
    if let Some(spell) = select_interrupt(snapshot, target, Millis::wall_clock_now().0) {
        return Ok(cast_action(spell, target, CAST_POLL_INTERVAL));
    }
    select_action_with_combat_history(snapshot, target, false, next_swing_blocked, |_| false)
}

/// Explicitly authorized legacy grind pulls allowed a basic attack before
/// class data arrived. Preserve that case only; a known caster must use its
/// normal rotation and cannot fall back to melee solely because it is blocked.
pub fn authorized_pull_fallback(
    decision: Result<CombatAction, &'static str>,
    target: EntityId,
) -> Result<CombatAction, &'static str> {
    match decision {
        Err("class_not_authoritative") => Ok(CombatAction {
            command: GameplayCommand::Attack(target),
            cycle: SLOW_FALLBACK_CYCLE,
        }),
        other => other,
    }
}

/// Use the ordinary combat rotation after the caller has handled urgent casts.
pub fn select_action_without_interrupt(
    snapshot: &Snapshot,
    target: EntityId,
) -> Result<CombatAction, &'static str> {
    select_action_with_disease_openers(snapshot, target, |_| false)
}

/// The caller owns the observe/act history for this combat target. Read-only
/// previews and callers without that history keep the ordinary rotation.
pub fn select_action_with_disease_openers(
    snapshot: &Snapshot,
    target: EntityId,
    can_open_with: impl FnMut(DeathKnightDisease) -> bool,
) -> Result<CombatAction, &'static str> {
    select_action_with_combat_history(snapshot, target, false, false, can_open_with)
}

/// Ordinary PvE callers may authorize an already-positioned stealth opener.
pub fn select_action_with_combat_history(
    snapshot: &Snapshot,
    target: EntityId,
    allow_rogue_opener: bool,
    next_swing_blocked: bool,
    can_open_with: impl FnMut(DeathKnightDisease) -> bool,
) -> Result<CombatAction, &'static str> {
    if let Some((spell, heal_target)) = select_heal(snapshot) {
        return Ok(cast_action(spell, heal_target, combat_cycle(snapshot)));
    }

    if let Some((spell, player)) = select_self_defense(snapshot, target, Millis::wall_clock_now().0)
    {
        return Ok(cast_action(spell, player, combat_cycle(snapshot)));
    }

    if let Some((spell, utility_target)) = select_combat_utility(snapshot, target) {
        return Ok(cast_action(spell, utility_target, combat_cycle(snapshot)));
    }

    // Heal, self-defense and allied dispel remain available against raw
    // pressure; no offensive rotation or fallback may target an invalid NPC.
    if super::engagement::pve_target_explicitly_disqualified(&snapshot.state, target) {
        return Err("pve_target_disqualified");
    }

    if allow_rogue_opener && rogue_cheap_shot_ready(snapshot, target, Millis::wall_clock_now().0) {
        return Ok(cast_action(
            ROGUE_CHEAP_SHOT,
            target,
            combat_cycle(snapshot),
        ));
    }

    if let Some(spell) = select_class_opportunity(snapshot, target) {
        return Ok(cast_action(spell, target, combat_cycle(snapshot)));
    }

    let now_ms = Millis::wall_clock_now().0;
    if let Some(spell) = select_disease_refresh(snapshot, target, now_ms) {
        return Ok(cast_action(spell, target, combat_cycle(snapshot)));
    }
    if let Some(spell) = select_disease_opener(snapshot, target, now_ms, can_open_with) {
        return Ok(cast_action(spell, target, combat_cycle(snapshot)));
    }

    if let Some((spell, tank)) = super::druid::select_rejuvenation_refresh(snapshot, target, now_ms)
    {
        // Don't poll an optional HoT on the shorter active-cast cadence.
        return Ok(cast_action(spell, tank, DEFAULT_COMBAT_CYCLE));
    }

    if let Some(spell) = select_damage_over_time(snapshot, target) {
        return Ok(cast_action(spell, target, combat_cycle(snapshot)));
    }

    let cycle = combat_cycle(snapshot);
    match select_with_next_swing_guard(snapshot, target, next_swing_blocked) {
        CombatDecision::Cast { spell, target } => Ok(cast_action(spell, target, cycle)),
        CombatDecision::Wand { target } => Ok(cast_action(5019, target, fallback_cycle(cycle))),
        CombatDecision::Melee { target } => Ok(CombatAction {
            command: GameplayCommand::Attack(target),
            cycle: fallback_cycle(cycle),
        }),
        CombatDecision::Deferred { reason } => Err(reason),
    }
}

const SHIELD_WALL: u32 = 871;
const DIVINE_PROTECTION: u32 = 498;
const DIVINE_SHIELD: u32 = 642;
const FORBEARANCE: u32 = 25771;
const ICE_BARRIER_FAMILY: u32 = 11426;
const MANA_SHIELD_FAMILY: u32 = 1463;
const ICE_BLOCK: u32 = 45438;

/// Select damage mitigation only for verified direct PvE pressure. Tank
/// cooldowns still require a current tank assignment; Frost's absorb does not.
fn select_self_defense(
    snapshot: &Snapshot,
    target: EntityId,
    now_ms: u64,
) -> Option<(u32, EntityId)> {
    const TANK_EMERGENCY_PERCENT: u64 = 35;
    // Apply the absorb before the lower-health retreat rules can take over.
    const FROST_BARRIER_PERCENT: u64 = 50;
    const NEARBY_PRESSURE_YARDS: f32 = 8.0;

    let state = &snapshot.state;
    let class = state.capabilities.class_id?;
    let (spell, health_percent, tank_only) = match (class, state.capabilities.specialization_tree) {
        (1, Some(2)) => (SHIELD_WALL, TANK_EMERGENCY_PERCENT, true),
        (2, Some(1)) => (DIVINE_PROTECTION, TANK_EMERGENCY_PERCENT, true),
        (8, Some(2)) => (
            highest_known_rank(snapshot, ICE_BARRIER_FAMILY)?,
            FROST_BARRIER_PERCENT,
            false,
        ),
        _ => return None,
    };
    let player_id = state.session.character_guid.map(EntityId)?;
    if state.desync.suspect
        || !state.capabilities.spells.contains(&spell)
        || tank_only
            && (state.group.roster_identity.is_none()
                || !state.group.members.iter().any(|member| {
                    member.entity == player_id
                        && member.online
                        && member
                            .role
                            .as_deref()
                            .is_some_and(crate::group::state::role_is_tank)
                }))
        || !state.auras.full_snapshot_revision.contains_key(&player_id)
        || state.control.mover.is_some()
        || state.transport.attached == Some(true)
    {
        return None;
    }

    let player = state.entities.0.get(&player_id)?;
    let (health, maximum) = player.health?;
    if health == 0
        || u64::from(health) * 100 > u64::from(maximum) * health_percent
        || player.in_combat() != Some(true)
        || player.mounted() != Some(false)
        || state.auras.by_entity.get(&player_id)?.values().any(|aura| {
            aura.spell == spell
                || match class {
                    2 => matches!(aura.spell, DIVINE_SHIELD | FORBEARANCE),
                    // Existing lower-rank absorbs (even with no duration)
                    // protect us already; don't overwrite or stack them.
                    8 => {
                        aura.spell == ICE_BLOCK
                            || crate::combat::spells::metadata(aura.spell).is_some_and(|metadata| {
                                matches!(
                                    metadata.family_id,
                                    ICE_BARRIER_FAMILY | MANA_SHIELD_FAMILY
                                )
                            })
                    }
                    _ => false,
                }
        })
    {
        return None;
    }

    let enemy = state.entities.0.get(&target)?;
    let from = state.position.player?;
    let to = enemy.position?;
    if !enemy.hostile
        || !super::engagement::is_attacking_player_or_group(snapshot, target)
        || enemy.target != Some(player_id)
        || enemy.in_combat() != Some(true)
        || !enemy.health.is_some_and(|(hp, max)| hp > 0 && hp <= max)
        || wow_domain::distance::Yards::between_world(from, to)
            .is_none_or(|distance| distance.0 > NEARBY_PRESSURE_YARDS)
    {
        return None;
    }

    crate::combat::readiness::check_spell_readiness(snapshot, spell, Some(player_id), now_ms)
        .ok()?;
    Some((spell, player_id))
}

pub const ROGUE_CHEAP_SHOT: u32 = 1833;

fn rogue_cheap_shot_ready(snapshot: &Snapshot, target: EntityId, now_ms: u64) -> bool {
    use wow_state::entities::{EntityKind, EntityState};
    let state = &snapshot.state;
    let player = state.session.character_guid.map(EntityId);
    let opponent = state.entities.0.get(&target);
    state.capabilities.class_id == Some(4)
        && state.control.mover.is_none()
        && player
            .and_then(|id| state.entities.0.get(&id))
            .and_then(EntityState::in_combat)
            == Some(false)
        && opponent.is_some_and(|entity| {
            entity.kind == EntityKind::Unit
                && entity.hostile
                && entity.health.is_some_and(|(hp, max)| hp > 0 && hp <= max)
                && entity.in_combat() == Some(false)
        })
        && crate::combat::spells::player_has_stealth(snapshot)
        && crate::combat::pull::voluntary_pull_is_safe(snapshot, target)
        && state
            .position
            .player
            .zip(opponent.and_then(|entity| entity.position))
            .is_some_and(|(from, to)| {
                from.map == to.map
                    && crate::combat::spells::range_for(ROGUE_CHEAP_SHOT, true).is_some_and(
                        |(min, max)| (min..=max).contains(&from.point.distance(to.point)),
                    )
            })
        && crate::combat::readiness::check_spell_readiness(
            snapshot,
            ROGUE_CHEAP_SHOT,
            Some(target),
            now_ms,
        )
        .is_ok()
}

/// Only mobile self-protection. Actual mitigation comes from later server state.
pub fn moving_protection(snapshot: &Snapshot, now_ms: u64) -> Option<u32> {
    let state = &snapshot.state;
    let me = EntityId(state.session.character_guid?);
    let (hp, max) = state.entities.0.get(&me)?.health?;
    if hp == 0 || hp > max || !state.auras.full_snapshot_revision.contains_key(&me) {
        return None;
    }
    // Instant heals, absorbs, periodic heals and mobile immunity families.
    [
        20473,
        17,
        ICE_BARRIER_FAMILY,
        MANA_SHIELD_FAMILY,
        139,
        774,
        22419,
        642,
    ]
    .into_iter()
    .find_map(|family| {
        let spell = highest_known_rank(snapshot, family)?;
        let meta = crate::combat::spells::metadata(spell)?;
        if meta.cast_time_ms != Some(0)
            || meta.attack_spell
            || (matches!(family, 20473 | 22419) && hp == max)
            || (family == 17 && state.auras.has_any(me, &[wow_state::auras::WEAKENED_SOUL]))
            || (family == 642 && state.auras.has_any(me, &[25771]))
            || state
                .auras
                .has_any(me, crate::combat::spells::family_spells(family)?)
        {
            return None;
        }
        crate::combat::readiness::check_spell_readiness(snapshot, spell, Some(me), now_ms).ok()?;
        Some(spell)
    })
}

pub(super) fn highest_known_rank(snapshot: &Snapshot, family: u32) -> Option<u32> {
    crate::combat::spells::family_spells(family)?
        .iter()
        .find(|spell| snapshot.state.capabilities.spells.contains(spell))
        .copied()
}

/// Opportunistic actions precede ordinary damage but never replace the
/// caller's urgent interrupts, healing or existing control utilities.
fn select_class_opportunity(snapshot: &Snapshot, target: EntityId) -> Option<u32> {
    let state = &snapshot.state;
    if state.control.mover.is_some() {
        return None;
    }
    let opponent = state.entities.0.get(&target)?;
    if !opponent.hostile || !opponent.health.is_some_and(|(hp, max)| hp > 0 && hp <= max) {
        return None;
    }
    let player_id = state.session.character_guid.map(EntityId)?;
    let player = state.entities.0.get(&player_id)?;
    let now_ms = Millis::wall_clock_now().0;
    let class_id = state.capabilities.class_id?;
    if class_id == 1
        && let Some(spell) = select_overpower(snapshot, target, now_ms)
    {
        return Some(spell);
    }
    let family = match class_id {
        // The readiness gate already requires the observed target aura state
        // plus stance, weapon and rage. Do not infer availability from health %
        // or from a talent merely being learned.
        1 => 5308,  // Execute
        2 => 24239, // Hammer of Wrath; same observed execute aura gate
        4 if (4..=5).contains(state.capabilities.combo_points.get(&target)?) => {
            2098 // Eviscerate, on this target only
        }
        6 => {
            let (hp, max) = player.health?;
            if hp == 0
                || max == 0
                || u64::from(hp) * 100 > u64::from(max) * 55
                || !death_knight_disease_target(snapshot, target)
                || !DeathKnightDisease::BOTH.into_iter().any(|disease| {
                    owned_disease_remaining(snapshot, target, disease.aura(), now_ms)
                        .is_some_and(|remaining| remaining > 1_000)
                })
            {
                return None;
            }
            45463 // Death Strike heals for diseases applied by this caster.
        }
        9 => {
            let (hp, max) = player.health?;
            if hp == 0 || max == 0 || u64::from(hp) * 100 > u64::from(max) * 35 {
                return None;
            }
            6789 // Death Coil
        }
        _ => return None,
    };
    let spell = highest_known_rank(snapshot, family)?;
    if matches!(family, 45463 | 24239 | 6789) {
        // Opportunistic ranged casts should not displace normal movement
        // choices. Let the engine retain final spatial authority.
        if !in_known_hostile_range(snapshot, opponent, spell) {
            return None;
        }
    }
    if family == 24239
        && !rotation_reserve_preserved(snapshot, 2, state.capabilities.specialization_tree, spell)
    {
        return None;
    }
    crate::combat::readiness::check_spell_readiness(snapshot, spell, Some(target), now_ms).ok()?;
    Some(spell)
}

/// The existing combat target may react while its normal damage cycle waits.
pub fn select_overpower(snapshot: &Snapshot, target: EntityId, now_ms: u64) -> Option<u32> {
    (overpower_in_range(snapshot, target)
        && crate::combat::readiness::check_spell_readiness(
            snapshot,
            OVERPOWER_SPELL,
            Some(target),
            now_ms,
        )
        .is_ok())
    .then_some(OVERPOWER_SPELL)
}

fn overpower_in_range(snapshot: &Snapshot, target: EntityId) -> bool {
    snapshot
        .state
        .entities
        .0
        .get(&target)
        .is_some_and(|opponent| in_known_hostile_range(snapshot, opponent, OVERPOWER_SPELL))
}

pub(super) fn in_known_hostile_range(
    snapshot: &Snapshot,
    opponent: &wow_state::entities::EntityState,
    spell: u32,
) -> bool {
    let (Some(from), Some(to), Some((min, max))) = (
        snapshot.state.position.player,
        opponent.position,
        crate::combat::spells::range_for(spell, true),
    ) else {
        return false;
    };
    from.map == to.map && (min..=max).contains(&from.point.distance(to.point))
}

pub(super) fn death_knight_disease_target(snapshot: &Snapshot, target: EntityId) -> bool {
    snapshot.state.session.in_world
        && snapshot.state.capabilities.class_id == Some(6)
        && snapshot.state.control.mover.is_none()
        && !snapshot.state.desync.suspect
        && snapshot.state.session.character_guid.is_some_and(|player| {
            snapshot
                .state
                .entities
                .0
                .get(&EntityId(player))
                .is_some_and(|unit| unit.health.is_some_and(|(hp, max)| hp > 0 && hp <= max))
        })
        && snapshot.state.entities.0.get(&target).is_some_and(|unit| {
            unit.hostile && unit.health.is_some_and(|(hp, max)| hp > 0 && hp <= max)
        })
        && crate::combat::engagement::is_attacking_player_or_group(snapshot, target)
}

pub(super) fn owned_disease_remaining(
    snapshot: &Snapshot,
    target: EntityId,
    spell: u32,
    now_ms: u64,
) -> Option<u32> {
    let player = EntityId(snapshot.state.session.character_guid?);
    snapshot
        .state
        .auras
        .by_entity
        .get(&target)?
        .values()
        .filter(|aura| {
            aura.spell == spell
                && aura.caster == Some(player)
                && aura.positive == Some(false)
                && aura
                    .observed_at_ms
                    .is_some_and(|observed| observed <= now_ms)
        })
        .filter_map(|aura| aura.remaining_at(now_ms))
        .max()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeathKnightDisease {
    FrostFever,
    BloodPlague,
}

impl DeathKnightDisease {
    pub(super) const BOTH: [Self; 2] = [Self::FrostFever, Self::BloodPlague];

    pub fn from_application_spell(spell: u32) -> Option<Self> {
        let family = crate::combat::spells::metadata(spell)?.family_id;
        Self::BOTH
            .into_iter()
            .find(|disease| disease.application_family() == family)
    }

    fn application_family(self) -> u32 {
        match self {
            Self::FrostFever => 45477,  // Icy Touch
            Self::BloodPlague => 45462, // Plague Strike
        }
    }

    pub(super) fn aura(self) -> u32 {
        match self {
            Self::FrostFever => 55095,
            Self::BloodPlague => 55078,
        }
    }

    fn ready_application(self, snapshot: &Snapshot, target: EntityId, now_ms: u64) -> Option<u32> {
        let opponent = snapshot.state.entities.0.get(&target)?;
        let spell = highest_known_rank(snapshot, self.application_family())?;
        if !in_known_hostile_range(snapshot, opponent, spell) {
            return None;
        }
        crate::combat::readiness::check_spell_readiness(snapshot, spell, Some(target), now_ms)
            .ok()?;
        Some(spell)
    }
}

fn select_disease_refresh(snapshot: &Snapshot, target: EntityId, now_ms: u64) -> Option<u32> {
    if !death_knight_disease_target(snapshot, target) {
        return None;
    }
    // Stock Icy Touch and Plague Strike trigger different aura IDs, so they
    // aren't recognized by the same-family DoT selector.
    DeathKnightDisease::BOTH.into_iter().find_map(|disease| {
        let remaining = owned_disease_remaining(snapshot, target, disease.aura(), now_ms)?;
        if !(1..=1_800).contains(&remaining) {
            return None;
        }
        disease.ready_application(snapshot, target, now_ms)
    })
}

fn select_disease_opener(
    snapshot: &Snapshot,
    target: EntityId,
    now_ms: u64,
    mut can_open_with: impl FnMut(DeathKnightDisease) -> bool,
) -> Option<u32> {
    if !death_knight_disease_target(snapshot, target)
        || !crate::safety::player_can_do_stationary_work(snapshot)
    {
        return None;
    }
    let state = &snapshot.state;
    let owner = EntityId(state.session.character_guid?);
    let player = state.entities.0.get(&owner)?;
    let (hp, max) = player.health?;
    let (enemy_hp, enemy_max) = state.entities.0.get(&target)?.health?;
    if player.mounted() != Some(false)
        || u64::from(hp) * 100 <= u64::from(max) * 55
        || u64::from(enemy_hp) * 2 < u64::from(enemy_max)
    {
        return None;
    }
    DeathKnightDisease::BOTH.into_iter().find_map(|disease| {
        if !can_open_with(disease) {
            return None;
        }
        // The missing aura packet is not proof of absence. The opener is
        // still one ordinary PvE damage cast, bounded by the engine history.
        // Keep an observed own or unattributed disease with unknown duration.
        let already_active = state.auras.by_entity.get(&target).is_some_and(|auras| {
            auras.values().any(|aura| {
                aura.spell == disease.aura()
                    && aura.caster.is_none_or(|caster| caster == owner)
                    && aura
                        .observed_at_ms
                        .filter(|at| *at <= now_ms)
                        .and_then(|_| aura.remaining_at(now_ms))
                        .is_none_or(|remaining| remaining > 0)
            })
        });
        if already_active {
            return None;
        }
        disease.ready_application(snapshot, target, now_ms)
    })
}

/// Apply or refresh the highest known DoT in the current combat priorities.
/// DoTs applied by this player stay active until their refresh window starts.
fn select_damage_over_time(snapshot: &Snapshot, target: EntityId) -> Option<u32> {
    let target_state = snapshot.state.entities.0.get(&target)?;
    if !target_state.hostile || target_state.is_dead() {
        return None;
    }
    let player = snapshot.state.session.character_guid.map(EntityId)?;
    let (class_id, tree, priorities) = rotation_profile(snapshot).ok()?;
    if hunter_prefers_melee_weapon_attack(snapshot, class_id, target) {
        return None;
    }
    let now_ms = Millis::wall_clock_now().0;

    for family in priorities {
        let Some(family_spells) = crate::combat::spells::family_spells(family) else {
            continue;
        };
        let spell = family_spells.iter().find_map(|spell| {
            let metadata = crate::combat::spells::metadata(*spell)?;
            (snapshot.state.capabilities.spells.contains(spell)
                && metadata.classes.contains(&class_id)
                && metadata.attack_spell
                && metadata.damage_over_time
                && metadata.duration_ms.is_some_and(|duration| duration > 0)
                && !owned_dot_is_active(snapshot, target, metadata.family_id, Some(player))
                && crate::combat::readiness::check_spell_readiness(
                    snapshot,
                    *spell,
                    Some(target),
                    now_ms,
                )
                .is_ok()
                && rotation_reserve_preserved(snapshot, class_id, tree, *spell))
            .then_some(*spell)
        });
        if spell.is_some() {
            return spell;
        }
    }
    None
}

// A hybrid spell remains a normal direct-damage choice while its periodic
// aura is present. Only a pure periodic spell needs to wait for a refresh.
fn pure_dot_refresh_blocked(
    snapshot: &Snapshot,
    target: EntityId,
    spell: &crate::combat::spells::SpellMetadata,
) -> bool {
    spell.damage_over_time
        && !spell.direct_damage
        && owned_dot_is_active(
            snapshot,
            target,
            spell.family_id,
            snapshot.state.session.character_guid.map(EntityId),
        )
}

fn owned_dot_is_active(
    snapshot: &Snapshot,
    target: EntityId,
    family: u32,
    player: Option<EntityId>,
) -> bool {
    let Some(player) = player else {
        return false;
    };
    snapshot
        .state
        .auras
        .by_entity
        .get(&target)
        .is_some_and(|auras| {
            auras.values().any(|aura| {
                let same_dot_family = crate::combat::spells::metadata(aura.spell)
                    .is_some_and(|metadata| metadata.family_id == family);
                let refresh_window = aura_refresh_window_ms(aura.max_duration_ms);
                aura.caster == Some(player)
                    && same_dot_family
                    && aura
                        .remaining_at(Millis::wall_clock_now().0)
                        .is_none_or(|remaining| remaining > refresh_window)
            })
        })
}

pub(super) fn aura_refresh_window_ms(max_duration_ms: Option<u32>) -> u32 {
    max_duration_ms
        .map(|duration| (duration / 5).clamp(1_000, 3_000))
        .unwrap_or(1_500)
}

/// Select one bounded dispel or refresh an owned crowd-control effect before
/// normal damage. Aura ownership and group membership come from observations;
/// readiness remains the final authority for every cast.
fn select_combat_utility(snapshot: &Snapshot, target: EntityId) -> Option<(u32, EntityId)> {
    let player = snapshot.state.session.character_guid.map(EntityId)?;
    let class_id = snapshot.state.capabilities.class_id?;
    let now_ms = Millis::wall_clock_now().0;

    let offensive_allowed =
        !super::engagement::pve_target_explicitly_disqualified(&snapshot.state, target);
    // Refresh only effects which this player applied to a valid hostile target.
    let cc = match class_id {
        2 => &[20066][..],                // Repentance
        5 => &[9484, 9485],               // Shackle Undead
        7 => &[51514],                    // Hex
        8 => &[118, 12824, 12825, 12826], // Polymorph
        9 => &[710, 18647, 18658],        // Banish
        11 => &[2637, 339, 770, 1062],    // Hibernate / Roots
        _ => &[],
    };
    for (entity, state) in &snapshot.state.entities.0 {
        if !offensive_allowed || *entity != target || !state.hostile || state.is_dead() {
            continue;
        }
        let Some(auras) = snapshot.state.auras.by_entity.get(entity) else {
            continue;
        };
        for aura in auras.values() {
            if aura.caster != Some(player) || !cc.contains(&aura.spell) {
                continue;
            }
            let Some(remaining) = aura.remaining_at(now_ms) else {
                continue;
            };
            let window = aura_refresh_window_ms(aura.max_duration_ms);
            if remaining <= 300 || remaining > window {
                continue;
            }
            if snapshot.state.capabilities.spells.contains(&aura.spell)
                && crate::combat::readiness::check_spell_readiness(
                    snapshot,
                    aura.spell,
                    Some(*entity),
                    now_ms,
                )
                .is_ok()
            {
                return Some((aura.spell, *entity));
            }
        }
    }

    // Purge only a buff which the observed hostile cast on itself. This keeps
    // the selector from treating our magic debuffs as enemy buffs.
    if let Some(enemy) = snapshot
        .state
        .entities
        .0
        .get(&target)
        .filter(|entity| offensive_allowed && entity.hostile && !entity.is_dead())
    {
        let offensive = match class_id {
            3 => &[19801][..], // Tranquilizing Shot
            5 => &[988, 527],  // Dispel Magic
            7 => &[370, 8012], // Purge
            8 => &[30449],     // Spellsteal
            _ => &[],
        };
        let owns_buff = snapshot
            .state
            .auras
            .by_entity
            .get(&target)
            .is_some_and(|auras| {
                auras.values().any(|aura| {
                    aura.positive == Some(true)
                        && aura.caster == Some(target)
                        && aura
                            .remaining_at(now_ms)
                            .is_none_or(|remaining| remaining > 500)
                })
            });
        if owns_buff
            && let Some(spell) = offensive.iter().copied().find(|spell| {
                snapshot.state.capabilities.spells.contains(spell)
                    && crate::combat::readiness::check_spell_readiness(
                        snapshot,
                        *spell,
                        Some(enemy.id),
                        now_ms,
                    )
                    .is_ok()
            })
        {
            return Some((spell, enemy.id));
        }
    }

    // Use only explicitly harmful, current auras from the reviewed shortlist.
    // Their WotLK Spell.dbc Dispel fields distinguish magic, curse, and poison;
    // a mechanic such as a stun does not by itself imply that it can be removed.
    let player_map = snapshot.state.position.player.map(|position| position.map);
    let targets = std::iter::once(player).chain(crate::group::state::online_members_except(
        snapshot,
        Some(player),
    ));
    for member in targets {
        if member != player
            && player_map
                .zip(
                    snapshot
                        .state
                        .entities
                        .0
                        .get(&member)
                        .and_then(|entity| entity.position)
                        .map(|position| position.map),
                )
                .is_some_and(|(player_map, member_map)| player_map != member_map)
        {
            continue;
        }
        let Some(auras) = snapshot.state.auras.by_entity.get(&member) else {
            continue;
        };
        let harmful_types = auras
            .values()
            .filter(|aura| aura.positive == Some(false) && aura.remaining_at(now_ms) != Some(0))
            .fold(0, |kinds, aura| {
                kinds | reviewed_harmful_dispel_type(aura.spell)
            });
        if let Some(&(spell, _)) = friendly_dispels(class_id)
            .iter()
            .find(|&&(spell, removable)| {
                harmful_types & removable != 0
                    && snapshot.state.capabilities.spells.contains(&spell)
                    && crate::combat::readiness::check_spell_readiness(
                        snapshot,
                        spell,
                        Some(member),
                        now_ms,
                    )
                    .is_ok()
            })
        {
            return Some((spell, member));
        }
    }
    None
}

const DISPEL_MAGIC: u8 = 1;
const DISPEL_CURSE: u8 = 2;
const DISPEL_DISEASE: u8 = 4;
const DISPEL_POISON: u8 = 8;

fn reviewed_harmful_dispel_type(spell: u32) -> u8 {
    // Reviewed against the client-build-12340 Dispel column. Unsupported,
    // uncertain, and physically applied crowd control deliberately return zero.
    match spell {
        118 | 605 | 710 | 12824 | 12825 | 12826 | 14308 | 18469 | 20066 | 27223 | 34490 | 44572
        | 49203 | 49233 | 53308 | 64803 | 65809 => DISPEL_MAGIC,
        11719 | 27224 | 51514 | 66054 => DISPEL_CURSE,
        27068 => DISPEL_POISON,
        _ => 0,
    }
}

fn friendly_dispels(class: u8) -> &'static [(u32, u8)] {
    match class {
        2 => &[(4987, DISPEL_MAGIC | DISPEL_DISEASE | DISPEL_POISON)],
        5 => &[
            (988, DISPEL_MAGIC),
            (527, DISPEL_MAGIC),
            (528, DISPEL_DISEASE),
        ],
        7 => &[
            (51886, DISPEL_CURSE | DISPEL_DISEASE | DISPEL_POISON),
            (526, DISPEL_DISEASE | DISPEL_POISON),
        ],
        8 => &[(475, DISPEL_CURSE)],
        11 => &[(2782, DISPEL_CURSE), (2893, DISPEL_POISON)],
        _ => &[],
    }
}

fn cast_action(spell: u32, target: EntityId, cycle: std::time::Duration) -> CombatAction {
    CombatAction {
        command: GameplayCommand::Cast {
            spell,
            target: Some(target),
        },
        cycle,
    }
}

fn fallback_cycle(cycle: std::time::Duration) -> std::time::Duration {
    if cycle < DEFAULT_COMBAT_CYCLE {
        cycle
    } else {
        SLOW_FALLBACK_CYCLE
    }
}

pub fn select_interrupt(snapshot: &Snapshot, target: EntityId, now_ms: u64) -> Option<u32> {
    let target_state = snapshot.state.entities.0.get(&target)?;
    if super::engagement::pve_target_explicitly_disqualified(&snapshot.state, target)
        || !target_state.hostile
        || target_state.is_dead()
    {
        return None;
    }
    let cast = snapshot.state.active_casts.get(&target)?;
    if cast.started_at_ms > now_ms || cast.ends_at_ms <= now_ms {
        return None;
    }
    let class_id = snapshot.state.capabilities.class_id?;
    let interrupt_ids: &[u32] = match class_id {
        1 => &[6552, 6554, 6555, 12555, 13491, 15615, 19639, 26090, 47081],
        2 => &[31935, 48827, 48826],
        3 => &[34490],
        4 => &[1766, 1767, 1768, 1769, 1770],
        5 => &[],
        6 => &[47528, 53550],
        7 => &[57994],
        8 => &[2139],
        9 => &[],
        11 => &[],
        _ => &[],
    };
    interrupt_ids.iter().copied().find(|spell| {
        snapshot.state.capabilities.spells.contains(spell)
            && crate::combat::readiness::check_spell_readiness(
                snapshot,
                *spell,
                Some(target),
                now_ms,
            )
            .is_ok()
    })
}

fn combat_cycle(snapshot: &Snapshot) -> std::time::Duration {
    let now_ms = Millis::wall_clock_now().0;
    if snapshot
        .state
        .active_casts
        .values()
        .any(|cast| cast.ends_at_ms > now_ms)
    {
        CAST_POLL_INTERVAL
    } else {
        DEFAULT_COMBAT_CYCLE
    }
}

pub(super) const HEALER_DIRECT_HEAL_THRESHOLD: f64 = 0.65;

/// Select a known direct heal for the most injured living party member or player.
/// Dedicated healing trees keep a wider reserve; other trees heal only in an
/// emergency. Unknown health and offline group members cannot trigger a cast.
fn select_heal(snapshot: &Snapshot) -> Option<(u32, EntityId)> {
    select_heal_where(snapshot, |_, _| true)
}

/// Reuse the known-heal policy while allowing callers to require a ready
/// local cast, without scheduling movement toward an out-of-range ally.
pub fn select_heal_where(
    snapshot: &Snapshot,
    mut accepts: impl FnMut(u32, EntityId) -> bool,
) -> Option<(u32, EntityId)> {
    const HEAL_FAMILIES: &[(u8, &[u32])] = &[
        (2, &[20473, 635, 19750]),  // Holy Paladin
        (5, &[47540, 2061, 2060]),  // Priest
        (7, &[331, 8004, 1064]),    // Shaman
        (11, &[50464, 5185, 8936]), // Druid
    ];

    let class_id = snapshot.state.capabilities.class_id?;
    let tree = snapshot.state.capabilities.specialization_tree;
    let is_healer = matches!(
        (class_id, tree),
        (2, Some(0)) | (5, Some(0 | 1)) | (7, Some(2)) | (11, Some(2))
    );
    let emergency_threshold = if is_healer {
        HEALER_DIRECT_HEAL_THRESHOLD
    } else {
        0.30
    };
    let player = snapshot.state.session.character_guid.map(EntityId)?;

    let mut candidates = vec![player];
    candidates.extend(crate::group::state::online_members_except(
        snapshot,
        Some(player),
    ));

    let player_map = snapshot.state.position.player.map(|position| position.map);
    let mut candidates = candidates
        .into_iter()
        .filter_map(|entity| {
            let state = snapshot.state.entities.0.get(&entity)?;
            if entity != player
                && player_map
                    .zip(state.position.map(|position| position.map))
                    .is_some_and(|(player_map, member_map)| player_map != member_map)
            {
                return None;
            }
            let (current, maximum) = state.health?;
            if maximum == 0 || current == 0 {
                return None;
            }
            let fraction = current as f64 / maximum as f64;
            (fraction <= emergency_threshold).then_some((entity, fraction))
        })
        .collect::<Vec<_>>();
    candidates.sort_unstable_by(|(left_id, left), (right_id, right)| {
        left.total_cmp(right).then_with(|| left_id.cmp(right_id))
    });

    let families = HEAL_FAMILIES
        .iter()
        .find(|(candidate, _)| *candidate == class_id)?
        .1;
    let now_ms = Millis::wall_clock_now().0;
    candidates.into_iter().find_map(|(target, _)| {
        families.iter().find_map(|family| {
            // The catalog already orders each family highest-rank first.
            crate::combat::spells::family_spells(*family)?
                .iter()
                .copied()
                .find(|spell| {
                    snapshot.state.capabilities.spells.contains(spell)
                        && crate::combat::readiness::check_spell_readiness(
                            snapshot,
                            *spell,
                            Some(target),
                            now_ms,
                        )
                        .is_ok()
                        && accepts(*spell, target)
                })
                .map(|spell| (spell, target))
        })
    })
}

/// Return whether combat policy can cast a legal direct heal on the player now.
pub fn has_legal_self_heal(snapshot: &Snapshot) -> bool {
    let Some(player) = snapshot.state.session.character_guid.map(EntityId) else {
        return false;
    };
    select_heal_where(snapshot, |_, target| target == player).is_some()
}

pub fn supported_class_trees() -> impl Iterator<Item = (u8, u8, Vec<(u8, u32)>)> {
    combat_catalog()
        .classes
        .iter()
        .flat_map(|(&class, policy)| {
            policy.trees.iter().filter_map(move |(&tree, tree_policy)| {
                let power_profiles: Vec<_> = tree_policy
                    .power_policies
                    .iter()
                    .filter_map(|(&power_type, priorities)| {
                        priorities
                            .first()
                            .and_then(|family_id| crate::combat::spells::family_spells(*family_id))
                            .and_then(|spells| spells.first())
                            .map(|spell| (power_type, *spell))
                    })
                    .collect();
                (!power_profiles.is_empty()).then_some((class, tree, power_profiles))
            })
        })
}

fn player_power(snapshot: &Snapshot) -> Option<(u8, u32)> {
    let player = snapshot.state.session.character_guid.map(EntityId)?;
    let entity = snapshot.state.entities.0.get(&player)?;
    Some((entity.power_type?, entity.power?.0))
}

fn is_wand_caster(class_id: u8) -> bool {
    matches!(class_id, 5 | 8 | 9)
}

fn deferred(reason: &'static str) -> CombatDecision {
    CombatDecision::Deferred { reason }
}

pub fn is_oom(snapshot: &Snapshot) -> bool {
    player_power(snapshot).is_some_and(|(power_type, current)| power_type == 0 && current == 0)
}

pub fn has_equipped_wand(snapshot: &Snapshot) -> bool {
    snapshot
        .state
        .inventory
        .equipped_ranged_item
        .is_some_and(|item| wand_catalog().wand_items.binary_search(&item).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{
        ActiveCastState, AuthoritativeState,
        entities::{EntityKind, EntityState},
        group::GroupMember,
    };

    fn state(
        class_id: u8,
        tree: u8,
        power_type: u8,
        power: u32,
        target: EntityId,
    ) -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.capabilities.class_id = Some(class_id);
        state.capabilities.specialization_tree = Some(tree);
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                power_type: Some(power_type),
                power: Some((power, 100)),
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
        state.entities.0.insert(
            target,
            EntityState {
                id: target,
                ..Default::default()
            },
        );
        state
    }

    fn player_under_pressure(
        class: u8,
        tree: u8,
        power_type: u8,
        spell: u32,
    ) -> (AuthoritativeState, EntityId, EntityId) {
        let player_id = EntityId(1);
        let enemy_id = EntityId(9);
        let mut state = state(class, tree, power_type, 100, enemy_id);
        state.capabilities.spells.insert(spell);
        state.position.player = Some(wow_domain::WorldPosition::default());
        if matches!(class, 1 | 2) {
            state.group.roster_identity = Some((EntityId(20), 1));
            state.group.members.push(GroupMember {
                entity: player_id,
                role: Some("main tank".into()),
                online: true,
                ..Default::default()
            });
        }
        let player = state.entities.0.get_mut(&player_id).unwrap();
        player.health = Some((35, 100));
        player.unit_flags = Some(0x0008_0000);
        player.mount_display_id = Some(0);
        let enemy = state.entities.0.get_mut(&enemy_id).unwrap();
        enemy.kind = EntityKind::Unit;
        enemy.hostile = true;
        enemy.target = Some(player_id);
        enemy.health = Some((80, 100));
        enemy.unit_flags = Some(0x0008_0000);
        enemy.position = Some(wow_domain::WorldPosition {
            point: wow_domain::Vec3::new(4., 0., 0.),
            ..Default::default()
        });
        wow_state::reduce(
            &mut state,
            wow_state::observation::ProtocolObservation::AuraSnapshot {
                entity: player_id,
                auras: vec![],
            },
        );
        (state, player_id, enemy_id)
    }

    #[test]
    fn assigned_paladin_tank_proposes_self_damage_reduction() {
        let (state, tank, enemy) = player_under_pressure(2, 1, 0, DIVINE_PROTECTION);
        assert_eq!(
            select_action_without_interrupt(&Snapshot::from_state(&state), enemy)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: DIVINE_PROTECTION,
                target: Some(tank),
            },
        );
    }

    #[test]
    fn pve_explicit_disqualifier_preserves_confirmed_self_defense() {
        let (mut state, tank, enemy) = player_under_pressure(2, 1, 0, DIVINE_PROTECTION);
        state.entities.0.get_mut(&enemy).unwrap().unit_flags = Some(0x0008_0002);
        let snapshot = Snapshot::from_state(&state);
        assert!(super::super::engagement::attackers(&snapshot).contains(&enemy));
        assert_eq!(
            select_action_without_interrupt(&snapshot, enemy)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: DIVINE_PROTECTION,
                target: Some(tank)
            }
        );
    }

    #[test]
    fn paladin_tank_defense_requires_role_pressure_and_full_aura_evidence() {
        let (state, tank, enemy) = player_under_pressure(2, 1, 0, DIVINE_PROTECTION);
        let selected = |state: &AuthoritativeState| {
            select_self_defense(&Snapshot::from_state(state), enemy, 1_000)
        };
        assert_eq!(selected(&state), Some((DIVINE_PROTECTION, tank)));

        let mut unknown_auras = state.clone();
        unknown_auras.auras.full_snapshot_revision.clear();
        assert_eq!(selected(&unknown_auras), None);

        let mut offline_tank = state.clone();
        offline_tank.group.members[0].online = false;
        assert_eq!(selected(&offline_tank), None);

        let mut not_assigned_tank = state.clone();
        not_assigned_tank.group.members[0].role = Some("damage".into());
        assert_eq!(selected(&not_assigned_tank), None);

        let mut no_danger = state.clone();
        no_danger.entities.0.get_mut(&tank).unwrap().health = Some((36, 100));
        assert_eq!(selected(&no_danger), None);

        let mut enemy_targets_other = state.clone();
        enemy_targets_other
            .entities
            .0
            .get_mut(&enemy)
            .unwrap()
            .target = Some(EntityId(90));
        assert_eq!(selected(&enemy_targets_other), None);

        let mut player_enemy = state.clone();
        player_enemy.entities.0.get_mut(&enemy).unwrap().kind = EntityKind::Player;
        assert_eq!(selected(&player_enemy), None);

        let mut distant_enemy = state;
        distant_enemy.entities.0.get_mut(&enemy).unwrap().position =
            Some(wow_domain::WorldPosition {
                point: wow_domain::Vec3::new(8.1, 0., 0.),
                ..Default::default()
            });
        assert_eq!(selected(&distant_enemy), None);
    }

    #[test]
    fn paladin_tank_defense_honors_forbearance_existing_protection_and_cooldown() {
        let (state, tank, enemy) = player_under_pressure(2, 1, 0, DIVINE_PROTECTION);
        let selected = |state: &AuthoritativeState| {
            select_self_defense(&Snapshot::from_state(state), enemy, 1_000)
        };
        for spell in [FORBEARANCE, DIVINE_PROTECTION, DIVINE_SHIELD, 61988] {
            let mut blocked = state.clone();
            observe_defense_aura(&mut blocked, tank, spell);
            assert_eq!(selected(&blocked), None, "aura {spell}");
        }

        let mut on_cooldown = state;
        on_cooldown
            .capabilities
            .spell_cooldowns
            .insert(DIVINE_PROTECTION, 1_001);
        assert_eq!(selected(&on_cooldown), None);
    }

    #[test]
    fn warrior_tank_defense_requires_confirmed_shield_stance_and_cooldown() {
        let (mut state, tank, enemy) = player_under_pressure(1, 2, 1, SHIELD_WALL);
        let selected = |state: &AuthoritativeState| {
            select_self_defense(&Snapshot::from_state(state), enemy, 1_000)
        };

        assert_eq!(
            selected(&state),
            None,
            "no observed shield or defensive stance"
        );
        state.entities.0.get_mut(&tank).unwrap().shapeshift_form = Some(18);
        state.inventory.equipped_items.insert(16, 2219);
        assert_eq!(
            selected(&state),
            None,
            "equipment snapshot is not authoritative"
        );
        state.inventory.equipment_slots_authoritative = true;
        assert_eq!(selected(&state), Some((SHIELD_WALL, tank)));
        assert_eq!(
            select_action_without_interrupt(&Snapshot::from_state(&state), enemy)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: SHIELD_WALL,
                target: Some(tank),
            },
        );

        state.entities.0.get_mut(&tank).unwrap().shapeshift_form = Some(17);
        assert_eq!(
            selected(&state),
            None,
            "Battle Stance is not Defensive Stance"
        );
        state.entities.0.get_mut(&tank).unwrap().shapeshift_form = Some(18);
        state.inventory.equipped_items.remove(&16);
        assert_eq!(selected(&state), None, "equipped shield required");
        state.inventory.equipped_items.insert(16, 2219);
        state
            .capabilities
            .spell_cooldowns
            .insert(SHIELD_WALL, 1_001);
        assert_eq!(selected(&state), None, "cooldown blocks Shield Wall");
        state.capabilities.spell_cooldowns.clear();

        observe_defense_aura(&mut state, tank, SHIELD_WALL);
        assert_eq!(selected(&state), None, "already protected");
    }

    fn observe_defense_aura(state: &mut AuthoritativeState, player: EntityId, spell: u32) {
        wow_state::reduce(
            state,
            wow_state::ProtocolObservation::AuraSlot {
                entity: player,
                slot: 0,
                aura: Some(wow_state::auras::AuraInstance {
                    slot: 0,
                    spell,
                    positive: None,
                    caster: None,
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: None,
                }),
            },
        );
    }

    #[test]
    fn moving_shield_uses_live_spell_readiness() {
        let (mut state, me, _) = player_under_pressure(8, 2, 0, ICE_BARRIER_FAMILY);
        state.position.moving = true;
        let select = |s: &AuthoritativeState| moving_protection(&Snapshot::from_state(s), 1000);
        assert_eq!(select(&state), Some(ICE_BARRIER_FAMILY));
        state
            .capabilities
            .spell_cooldowns
            .insert(ICE_BARRIER_FAMILY, 2000);
        assert_eq!(select(&state), None);
        state.capabilities.spell_cooldowns.clear();
        observe_defense_aura(&mut state, me, ICE_BARRIER_FAMILY);
        assert_eq!(select(&state), None);
    }

    #[test]
    fn frost_mage_ice_barrier_selects_the_highest_known_rank_under_direct_pressure() {
        const RANK_8: u32 = 43039;
        let (mut state, mage, enemy) = player_under_pressure(8, 2, 0, ICE_BARRIER_FAMILY);
        let player = state.entities.0.get_mut(&mage).unwrap();
        player.health = Some((50, 100));
        assert_eq!(
            select_self_defense(&Snapshot::from_state(&state), enemy, 1_000),
            Some((ICE_BARRIER_FAMILY, mage)),
        );
        state.capabilities.spells.insert(RANK_8);
        assert_eq!(
            select_action_without_interrupt(&Snapshot::from_state(&state), enemy)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: RANK_8,
                target: Some(mage),
            },
        );

        state.entities.0.get_mut(&mage).unwrap().health = Some((51, 100));
        assert!(select_self_defense(&Snapshot::from_state(&state), enemy, 1_000).is_none());
        state.entities.0.get_mut(&mage).unwrap().health = Some((50, 100));
        state.entities.0.get_mut(&enemy).unwrap().target = Some(EntityId(99));
        assert!(select_self_defense(&Snapshot::from_state(&state), enemy, 1_000).is_none());
    }

    #[test]
    fn frost_mage_ice_barrier_defers_for_aura_readiness_and_specialization() {
        const RANK_8: u32 = 43039;
        let (mut state, mage, enemy) = player_under_pressure(8, 2, 0, RANK_8);
        state.capabilities.spells.insert(ICE_BARRIER_FAMILY);
        let selected = |state: &AuthoritativeState| {
            select_self_defense(&Snapshot::from_state(state), enemy, 1_000)
        };
        assert_eq!(selected(&state), Some((RANK_8, mage)));
        for spell in [ICE_BARRIER_FAMILY, RANK_8, 43020, ICE_BLOCK] {
            let mut protected = state.clone();
            observe_defense_aura(&mut protected, mage, spell);
            assert_eq!(
                selected(&protected),
                None,
                "aura {spell} suppresses another absorb"
            );
        }

        let mut no_aura_snapshot = state.clone();
        no_aura_snapshot.auras.full_snapshot_revision.clear();
        assert_eq!(selected(&no_aura_snapshot), None);
        let mut not_frost = state.clone();
        not_frost.capabilities.specialization_tree = Some(1);
        assert_eq!(selected(&not_frost), None);
        let mut unlearned = state.clone();
        unlearned.capabilities.spells.clear();
        assert_eq!(selected(&unlearned), None);
        let mut on_cooldown = state.clone();
        on_cooldown
            .capabilities
            .spell_cooldowns
            .insert(RANK_8, 1_001);
        assert_eq!(
            selected(&on_cooldown),
            None,
            "do not bypass a cooldown with a lower rank"
        );
        state.entities.0.get_mut(&mage).unwrap().power = Some((20, 100));
        assert_eq!(selected(&state), None);
    }

    fn restoration_rejuvenation_fixture(now_ms: u64) -> (AuthoritativeState, EntityId, EntityId) {
        use crate::combat::druid::REJUVENATION_FAMILY;

        let (mut state, caster, attacker) = player_under_pressure(11, 2, 0, REJUVENATION_FAMILY);
        let tank = EntityId(2);
        state.entities.0.get_mut(&caster).unwrap().health = Some((100, 100));
        state.group.roster_identity = Some((EntityId(20), 1));
        state.group.members.push(GroupMember {
            entity: tank,
            role: Some("main tank".into()),
            online: true,
            ..Default::default()
        });
        state.entities.0.get_mut(&attacker).unwrap().target = Some(tank);
        state.entities.0.insert(
            tank,
            EntityState {
                id: tank,
                kind: EntityKind::Player,
                health: Some((80, 100)),
                unit_flags: Some(0x0008_0000),
                position: Some(wow_domain::WorldPosition {
                    point: wow_domain::Vec3::new(5., 0., 0.),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        wow_state::reduce(
            &mut state,
            wow_state::ProtocolObservation::AuraSnapshot {
                entity: tank,
                auras: vec![wow_state::auras::AuraInstance {
                    slot: 0,
                    spell: REJUVENATION_FAMILY,
                    positive: Some(true),
                    caster: Some(caster),
                    max_duration_ms: Some(15_000),
                    remaining_ms: Some(2_500),
                    observed_at_ms: Some(now_ms),
                }],
            },
        );
        (state, tank, attacker)
    }

    #[test]
    fn restoration_refreshes_own_near_expiry_rejuvenation_without_replacing_direct_heal() {
        const REJUVENATION_RANK_15: u32 = 48441;
        const HEALING_TOUCH: u32 = 5185;
        let now = Millis::wall_clock_now().0;
        let (mut state, tank, attacker) = restoration_rejuvenation_fixture(now);
        state
            .capabilities
            .spells
            .extend([REJUVENATION_RANK_15, HEALING_TOUCH]);
        let action = select_action(&Snapshot::from_state(&state), attacker).unwrap();
        assert_eq!(
            action.command,
            GameplayCommand::Cast {
                spell: REJUVENATION_RANK_15,
                target: Some(tank),
            },
        );
        assert_eq!(action.cycle, DEFAULT_COMBAT_CYCLE);

        // The tank's HoT is still refreshable; a newly urgent self-heal
        // must outrank it rather than becoming a second viable action.
        let caster = EntityId(1);
        state.entities.0.get_mut(&caster).unwrap().health = Some((60, 100));
        assert_eq!(
            select_action(&Snapshot::from_state(&state), attacker)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: HEALING_TOUCH,
                target: Some(caster),
            },
        );
    }

    #[test]
    fn restoration_refresh_fails_closed_without_owned_timed_and_in_range_evidence() {
        use crate::combat::druid::{REJUVENATION_FAMILY, select_rejuvenation_refresh};

        const NOW_MS: u64 = 10_000;
        let (state, tank, attacker) = restoration_rejuvenation_fixture(NOW_MS);
        let selected = |state: &AuthoritativeState, now| {
            select_rejuvenation_refresh(&Snapshot::from_state(state), attacker, now)
        };
        assert_eq!(selected(&state, NOW_MS), Some((REJUVENATION_FAMILY, tank)));
        assert_eq!(selected(&state, NOW_MS - 1), None, "future observation");
        assert_eq!(
            selected(&state, NOW_MS + 2_250),
            None,
            "too late to refresh"
        );
        assert_eq!(selected(&state, NOW_MS + 2_500), None, "expired");

        let mut holding = state.clone();
        let slots = holding.auras.by_entity.get_mut(&tank).unwrap();
        slots.get_mut(&0).unwrap().remaining_ms = Some(3_001);
        assert_eq!(selected(&holding, NOW_MS), None, "still healthy duration");
        holding
            .auras
            .by_entity
            .get_mut(&tank)
            .unwrap()
            .get_mut(&0)
            .unwrap()
            .remaining_ms = None;
        assert_eq!(selected(&holding, NOW_MS), None, "unknown duration");

        let mut external = state.clone();
        external
            .auras
            .by_entity
            .get_mut(&tank)
            .unwrap()
            .get_mut(&0)
            .unwrap()
            .caster = Some(EntityId(88));
        assert_eq!(
            selected(&external, NOW_MS),
            None,
            "another druid owns this aura"
        );
        let mut unobserved = state.clone();
        unobserved.auras.full_snapshot_revision.clear();
        assert_eq!(
            selected(&unobserved, NOW_MS),
            None,
            "incomplete aura evidence"
        );
        let mut absent = state.clone();
        absent.auras.by_entity.get_mut(&tank).unwrap().clear();
        assert_eq!(
            selected(&absent, NOW_MS),
            None,
            "no blind initial application"
        );

        let mut distant = state.clone();
        distant
            .entities
            .0
            .get_mut(&tank)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 40.1;
        assert_eq!(selected(&distant, NOW_MS), None, "friendly range");
        let mut not_the_attacked_tank = state.clone();
        not_the_attacked_tank
            .entities
            .0
            .get_mut(&attacker)
            .unwrap()
            .target = Some(EntityId(99));
        assert_eq!(
            selected(&not_the_attacked_tank, NOW_MS),
            None,
            "direct group pressure"
        );

        let mut wrong_form = state;
        let caster = EntityId(1);
        wrong_form
            .entities
            .0
            .get_mut(&caster)
            .unwrap()
            .shapeshift_form = Some(1);
        assert_eq!(
            selected(&wrong_form, NOW_MS),
            None,
            "Cat Form cannot cast Rejuvenation"
        );
        wrong_form
            .entities
            .0
            .get_mut(&caster)
            .unwrap()
            .shapeshift_form = None;
        assert_eq!(selected(&wrong_form, NOW_MS), None, "unknown form");
        wrong_form
            .entities
            .0
            .get_mut(&caster)
            .unwrap()
            .shapeshift_form = Some(2);
        assert_eq!(
            selected(&wrong_form, NOW_MS),
            Some((REJUVENATION_FAMILY, tank))
        );
    }

    fn disease_combat() -> (AuthoritativeState, EntityId) {
        let target = EntityId(9);
        let mut state = state(6, 1, 6, 40, target);
        state.capabilities.spells.extend([45477, 45462, 45463]);
        state.capabilities.runes = Some(
            [0, 0, 1, 1, 2, 2]
                .into_iter()
                .map(|rune_type| wow_state::capabilities::RuneState {
                    rune_type,
                    ready: true,
                })
                .collect(),
        );
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(15, 12282);
        state.position.player = Some(wow_domain::WorldPosition::default());
        let enemy = state.entities.0.get_mut(&target).unwrap();
        enemy.kind = EntityKind::Unit;
        enemy.hostile = true;
        enemy.health = Some((90, 100));
        enemy.target = Some(EntityId(1));
        enemy.unit_flags = Some(0x0008_0000);
        enemy.position = Some(wow_domain::WorldPosition {
            point: wow_domain::Vec3::new(3., 0., 0.),
            ..Default::default()
        });
        (state, target)
    }

    fn sample_disease(
        state: &mut AuthoritativeState,
        target: EntityId,
        spell: u32,
        caster: EntityId,
        now: u64,
        remaining: u32,
    ) {
        wow_state::reduce(
            state,
            wow_state::ProtocolObservation::AuraSnapshot {
                entity: target,
                auras: vec![wow_state::auras::AuraInstance {
                    slot: 0,
                    spell,
                    caster: Some(caster),
                    positive: Some(false),
                    max_duration_ms: Some(15_000),
                    remaining_ms: Some(remaining),
                    observed_at_ms: Some(now),
                }],
            },
        );
    }

    #[test]
    fn death_knight_openers_need_engagement_and_preserve_an_owned_aura_without_duration() {
        let (mut state, target) = disease_combat();
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.mount_display_id = Some(0);
        let pick = |state: &AuthoritativeState| {
            select_disease_opener(&Snapshot::from_state(state), target, 100, |_| true)
        };
        assert_eq!(pick(&state), Some(45477));
        sample_disease(&mut state, target, 55095, EntityId(1), 100, 1200);
        let aura = state
            .auras
            .by_entity
            .get_mut(&target)
            .unwrap()
            .get_mut(&0)
            .unwrap();
        aura.remaining_ms = None;
        aura.observed_at_ms = None;
        assert_eq!(pick(&state), Some(45462));
        let enemy = state.entities.0.get_mut(&target).unwrap();
        enemy.position.as_mut().unwrap().point.x = 10.;
        assert_eq!(pick(&state), None, "don't move to apply Plague Strike");
        state.entities.0.get_mut(&target).unwrap().target = None;
        state.auras.by_entity.clear();
        assert_eq!(pick(&state), None, "don't pull an unengaged target");
    }

    #[test]
    fn death_knight_refreshes_its_own_near_expiry_disease_with_the_right_rune() {
        let (mut state, target) = disease_combat();
        let pick = |state: &AuthoritativeState, now| {
            select_disease_refresh(&Snapshot::from_state(state), target, now)
        };
        assert_eq!(pick(&state, 100), None);
        sample_disease(&mut state, target, 55095, EntityId(2), 100, 1200);
        assert_eq!(pick(&state, 100), None);
        sample_disease(&mut state, target, 55095, EntityId(1), 100, 1200);
        assert_eq!(pick(&state, 99), None);
        assert_eq!(pick(&state, 100), Some(45477));
        assert_eq!(pick(&state, 1300), None);
        let runes = state.capabilities.runes.as_mut().unwrap();
        for rune in runes.iter_mut() {
            rune.ready = rune.rune_type == 1; // stock Unholy, not Frost
        }
        assert_eq!(pick(&state, 100), None);
        sample_disease(&mut state, target, 55078, EntityId(1), 100, 1200);
        assert_eq!(pick(&state, 100), Some(45462));
    }

    #[test]
    fn death_strike_self_sustain_requires_in_range_target_with_own_live_disease() {
        let (mut state, target) = disease_combat();
        let now = Millis::wall_clock_now().0;
        state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((55, 100));
        let pick = |state: &AuthoritativeState| {
            select_class_opportunity(&Snapshot::from_state(state), target)
        };
        sample_disease(&mut state, target, 55078, EntityId(2), now, 8_000);
        assert_eq!(pick(&state), None);
        sample_disease(&mut state, target, 55078, EntityId(1), now, 8_000);
        assert_eq!(pick(&state), Some(45463));
        state
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 8.;
        assert_eq!(pick(&state), None);
    }

    #[test]
    fn dot_selector_uses_highest_known_rank_and_refreshes_before_expiry() {
        let target = EntityId(9);
        let mut state = state(9, 0, 0, 100, target);
        state.entities.0.get_mut(&target).unwrap().hostile = true;
        state.entities.0.get_mut(&target).unwrap().position = Some(wow_domain::WorldPosition {
            map: 0,
            point: wow_domain::Vec3::new(10.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.position.player = Some(wow_domain::WorldPosition {
            map: 0,
            point: wow_domain::Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.capabilities.spells.extend([172, 6222, 686]);
        state.auras.by_entity.entry(target).or_default();

        assert_eq!(
            select_damage_over_time(&Snapshot::from_state(&state), target),
            Some(6222)
        );

        let mut dot_on_cooldown = state.clone();
        dot_on_cooldown
            .capabilities
            .spell_cooldowns
            .insert(6222, Millis::wall_clock_now().saturating_add(5_000).0);
        let selected_while_one_dot_is_on_cooldown =
            select_damage_over_time(&Snapshot::from_state(&dot_on_cooldown), target);
        assert_ne!(
            selected_while_one_dot_is_on_cooldown,
            Some(6222),
            "DoT maintenance must skip a spell that is on cooldown"
        );
        if let Some(spell) = selected_while_one_dot_is_on_cooldown {
            assert!(
                crate::combat::readiness::check_spell_readiness(
                    &Snapshot::from_state(&dot_on_cooldown),
                    spell,
                    Some(target),
                    Millis::wall_clock_now().0
                )
                .is_ok()
            );
        }

        let mut another_spell_is_running = state.clone();
        another_spell_is_running.active_casts.insert(
            EntityId(1),
            wow_state::ActiveCastState {
                spell: 172,
                started_at_ms: Millis::wall_clock_now().0,
                ends_at_ms: Millis::wall_clock_now().saturating_add(3_000).0,
            },
        );
        assert_eq!(
            select_damage_over_time(&Snapshot::from_state(&another_spell_is_running), target),
            None,
            "DoT maintenance must wait for the active spell to finish"
        );

        let mut no_known_dot = state.clone();
        let dot_family = crate::combat::spells::metadata(6222).unwrap().family_id;
        for spell in crate::combat::spells::family_spells(dot_family).unwrap() {
            no_known_dot.capabilities.spells.remove(spell);
        }
        assert_eq!(
            select_damage_over_time(&Snapshot::from_state(&no_known_dot), target),
            None,
            "an unknown DoT rank must not be selected"
        );
        let selected = select_action(&Snapshot::from_state(&no_known_dot), target).unwrap();
        assert!(!matches!(
            selected.command,
            GameplayCommand::Cast { spell, .. }
                if crate::combat::spells::metadata(spell)
                    .is_some_and(|metadata| metadata.damage_over_time)
        ));

        state.auras.by_entity.get_mut(&target).unwrap().insert(
            0,
            wow_state::auras::AuraInstance {
                slot: 0,
                spell: 6222,
                positive: Some(false),
                caster: Some(EntityId(1)),
                max_duration_ms: Some(15_000),
                remaining_ms: Some(12_000),
                observed_at_ms: None,
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(select_damage_over_time(&snapshot, target), None);
        assert_eq!(
            select(&snapshot, target),
            CombatDecision::Cast { spell: 686, target }
        );

        let aura = state
            .auras
            .by_entity
            .get_mut(&target)
            .unwrap()
            .get_mut(&0)
            .unwrap();
        aura.observed_at_ms = Some(Millis::wall_clock_now().0.saturating_sub(11_000));
        assert_eq!(
            select_damage_over_time(&Snapshot::from_state(&state), target),
            Some(6222),
            "server duration samples must age into the refresh window"
        );

        state
            .auras
            .by_entity
            .get_mut(&target)
            .unwrap()
            .get_mut(&0)
            .unwrap()
            .remaining_ms = Some(2_000);
        state
            .auras
            .by_entity
            .get_mut(&target)
            .unwrap()
            .get_mut(&0)
            .unwrap()
            .observed_at_ms = None;
        assert_eq!(
            select_damage_over_time(&Snapshot::from_state(&state), target),
            Some(6222)
        );
    }

    #[test]
    fn dispel_selection_requires_a_known_harmful_aura_and_authorized_target() {
        let target = EntityId(9);
        let mut state = state(5, 0, 0, 100, target);
        state.capabilities.spells.insert(527); // Dispel Magic
        state
            .auras
            .by_entity
            .entry(EntityId(1))
            .or_default()
            .insert(
                0,
                wow_state::auras::AuraInstance {
                    slot: 0,
                    spell: 118,
                    positive: Some(false),
                    caster: None,
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: None,
                },
            );
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            select_combat_utility(&snapshot, target),
            Some((527, EntityId(1)))
        );

        state
            .auras
            .by_entity
            .get_mut(&EntityId(1))
            .unwrap()
            .get_mut(&0)
            .unwrap()
            .positive = Some(true);
        assert_eq!(
            select_combat_utility(&Snapshot::from_state(&state), target),
            None
        );
    }

    #[test]
    fn crowd_control_refresh_preserves_effects_owned_by_another_caster() {
        let target = EntityId(9);
        let mut state = state(11, 0, 0, 100, target);
        state.entities.0.get_mut(&target).unwrap().hostile = true;
        state.entities.0.get_mut(&target).unwrap().position = Some(wow_domain::WorldPosition {
            map: 0,
            point: wow_domain::Vec3::new(10.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.position.player = Some(wow_domain::WorldPosition {
            map: 0,
            point: wow_domain::Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.capabilities.spells.insert(339);
        let aura = wow_state::auras::AuraInstance {
            slot: 0,
            spell: 339,
            positive: Some(false),
            caster: Some(EntityId(1)),
            max_duration_ms: Some(50_000),
            remaining_ms: Some(1_200),
            observed_at_ms: None,
        };
        state
            .auras
            .by_entity
            .entry(target)
            .or_default()
            .insert(0, aura.clone());
        assert!(
            crate::combat::readiness::check_spell_readiness(
                &Snapshot::from_state(&state),
                339,
                Some(target),
                Millis::wall_clock_now().0
            )
            .is_ok(),
            "{:?}",
            crate::combat::readiness::check_spell_readiness(
                &Snapshot::from_state(&state),
                339,
                Some(target),
                Millis::wall_clock_now().0
            )
        );
        assert_eq!(
            select_combat_utility(&Snapshot::from_state(&state), target),
            Some((339, target))
        );

        state
            .auras
            .by_entity
            .get_mut(&target)
            .unwrap()
            .get_mut(&0)
            .unwrap()
            .caster = Some(EntityId(3));
        assert_eq!(
            select_combat_utility(&Snapshot::from_state(&state), target),
            None
        );
    }

    #[test]
    fn friendly_dispels_must_match_the_aura_type_and_remaining_duration() {
        let target = EntityId(9);
        let mut state = state(8, 0, 0, 100, target);
        state.capabilities.spells.insert(475); // Remove Curse
        let player = EntityId(1);
        let aura = wow_state::auras::AuraInstance {
            slot: 0,
            spell: 118,
            positive: Some(false),
            caster: None,
            max_duration_ms: None,
            remaining_ms: None,
            observed_at_ms: None,
        };
        state
            .auras
            .by_entity
            .entry(player)
            .or_default()
            .insert(0, aura);
        assert_eq!(
            select_combat_utility(&Snapshot::from_state(&state), target),
            None
        );
        state
            .auras
            .by_entity
            .get_mut(&player)
            .unwrap()
            .get_mut(&0)
            .unwrap()
            .spell = 7922; // physical stun
        assert_eq!(
            select_combat_utility(&Snapshot::from_state(&state), target),
            None
        );
        state
            .auras
            .by_entity
            .get_mut(&player)
            .unwrap()
            .get_mut(&0)
            .unwrap()
            .spell = 51514; // Hex is a curse
        assert_eq!(
            select_combat_utility(&Snapshot::from_state(&state), target),
            Some((475, player))
        );
        state
            .auras
            .by_entity
            .get_mut(&player)
            .unwrap()
            .get_mut(&0)
            .unwrap()
            .remaining_ms = Some(0);
        assert_eq!(
            select_combat_utility(&Snapshot::from_state(&state), target),
            None
        );
    }

    #[test]
    fn offensive_dispel_requires_an_observed_hostile_owned_buff() {
        let target = EntityId(9);
        let mut state = state(7, 0, 0, 100, target);
        state.entities.0.get_mut(&target).unwrap().hostile = true;
        state.capabilities.spells.insert(370); // Purge
        state.auras.by_entity.entry(target).or_default().insert(
            0,
            wow_state::auras::AuraInstance {
                slot: 0,
                spell: 1459,
                positive: Some(true),
                caster: Some(target),
                max_duration_ms: Some(30_000),
                remaining_ms: Some(10_000),
                observed_at_ms: None,
            },
        );
        assert_eq!(
            select_combat_utility(&Snapshot::from_state(&state), target),
            Some((370, target))
        );

        state
            .auras
            .by_entity
            .get_mut(&target)
            .unwrap()
            .get_mut(&0)
            .unwrap()
            .caster = Some(EntityId(1));
        assert_eq!(
            select_combat_utility(&Snapshot::from_state(&state), target),
            None
        );
    }

    #[test]
    fn utility_cast_precedes_regular_damage_but_interrupts_remain_first() {
        let target = EntityId(9);
        let mut state = state(5, 0, 0, 100, target);
        state.entities.0.get_mut(&target).unwrap().hostile = true;
        state.capabilities.spells.extend([527, 585]); // Dispel Magic, Smite
        state
            .auras
            .by_entity
            .entry(EntityId(1))
            .or_default()
            .insert(
                0,
                wow_state::auras::AuraInstance {
                    slot: 0,
                    spell: 118,
                    positive: Some(false),
                    caster: None,
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: None,
                },
            );
        assert_eq!(
            select_action(&Snapshot::from_state(&state), target)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: 527,
                target: Some(EntityId(1))
            }
        );

        state.capabilities.class_id = Some(8);
        state.capabilities.spells.remove(&527);
        state.capabilities.spells.insert(2139); // Counterspell
        let now = Millis::wall_clock_now().0;
        state.active_casts.insert(
            target,
            ActiveCastState {
                spell: 1,
                started_at_ms: now,
                ends_at_ms: now + 5_000,
            },
        );
        assert_eq!(
            select_action(&Snapshot::from_state(&state), target)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: 2139,
                target: Some(target)
            }
        );
    }

    #[test]
    fn every_wotlk_class_and_tree_has_a_grounded_priority() {
        // Explicit learned ranks from the stock catalog, rather than whatever
        // rank currently happens to be first in a family (which may be an NPC
        // or reactive variant). Feral covers both of its power profiles.
        let cases = [
            (1, 0, 1, 47486),  // Arms: Mortal Strike
            (1, 1, 1, 23881),  // Fury: Bloodthirst
            (1, 2, 1, 47488),  // Protection: Shield Slam
            (2, 0, 0, 48825),  // Holy: Holy Shock
            (2, 1, 0, 53595),  // Protection: Hammer of the Righteous
            (2, 2, 0, 35395),  // Retribution: Crusader Strike
            (3, 0, 0, 49052),  // Beast Mastery: Steady Shot
            (3, 1, 0, 53209),  // Marksmanship: Chimera Shot
            (3, 2, 0, 60053),  // Survival: Explosive Shot
            (4, 0, 3, 48663),  // Assassination: Mutilate
            (4, 1, 3, 48638),  // Combat: Sinister Strike
            (4, 2, 3, 48660),  // Subtlety: Hemorrhage
            (5, 0, 0, 48135),  // Discipline: Holy Fire
            (5, 1, 0, 48123),  // Holy: Smite
            (5, 2, 0, 48127),  // Shadow: Mind Blast
            (6, 0, 6, 49924),  // Blood: Death Strike
            (6, 1, 6, 51425),  // Frost: Obliterate
            (6, 2, 6, 55271),  // Unholy: Scourge Strike
            (7, 0, 0, 60043),  // Elemental: Lava Burst
            (7, 1, 0, 17364),  // Enhancement: Stormstrike
            (7, 2, 0, 49238),  // Restoration: Lightning Bolt
            (8, 0, 0, 42897),  // Arcane: Arcane Blast
            (8, 1, 0, 42833),  // Fire: Fireball
            (8, 2, 0, 42842),  // Frost: Frostbolt
            (9, 0, 0, 48181),  // Affliction: Haunt
            (9, 1, 0, 47838),  // Demonology: Incinerate
            (9, 2, 0, 59172),  // Destruction: Chaos Bolt
            (11, 0, 0, 48465), // Balance: Starfire
            (11, 1, 3, 48566), // Feral: Mangle (Cat)
            (11, 1, 1, 48564), // Feral: Mangle (Bear)
            (11, 2, 0, 48461), // Restoration: Wrath
        ];
        let fixtures: BTreeSet<_> = cases
            .iter()
            .map(|&(class, tree, power, _)| (class, tree, power))
            .collect();
        let policies: Vec<_> = supported_class_trees().collect();
        assert_eq!(policies.len(), 30);
        assert_eq!(fixtures.len(), cases.len(), "duplicate fixture");
        assert_eq!(
            fixtures,
            policies
                .into_iter()
                .flat_map(|(class, tree, powers)| {
                    powers
                        .into_iter()
                        .map(move |(power, _)| (class, tree, power))
                })
                .collect(),
            "every catalogued tree and power profile must have a fixture",
        );

        const TWO_HAND_AXE: &[(u8, u32)] = &[(15, 12282)];
        const DUAL_WIELD: &[(u8, u32)] = &[(15, 37), (16, 2490)];
        const WEAPON_AND_SHIELD: &[(u8, u32)] = &[(15, 36), (16, 2219)];
        const DAGGERS: &[(u8, u32)] = &[(15, 18805), (16, 23044)];
        const BOW: &[(u8, u32)] = &[(17, 2504)];

        for (class, tree, power, spell) in cases {
            let case = format!("class={class}, tree={tree}, power={power}, spell={spell}");
            let player_id = EntityId(1);
            let target = EntityId(9);
            let resource = match power {
                0 => (5_000, 5_000),   // mana
                1 | 6 => (400, 1_000), // rage and runic power use tenths
                3 => (100, 100),       // energy
                _ => panic!("unhandled power in {case}"),
            };
            let mut state = state(class, tree, power, resource.0, target);
            state.position.player = Some(wow_domain::WorldPosition::default());
            let player = state.entities.0.get_mut(&player_id).unwrap();
            player.kind = EntityKind::Player;
            player.level = Some(80);
            player.health = Some((10_000, 10_000));
            player.base_mana = (power == 0).then_some(2_500);
            player.power = Some(resource);
            player.unit_flags = Some(0x0008_0000);
            player.mount_display_id = Some(0);
            player.shapeshift_form = Some(match (class, tree, power) {
                (1, 0, _) => 17,  // Battle Stance
                (1, 1, _) => 19,  // Berserker Stance
                (1, 2, _) => 18,  // Defensive Stance
                (5, 2, _) => 28,  // Shadowform
                (11, 0, _) => 31, // Moonkin Form
                (11, 1, 3) => 1,  // Cat Form
                (11, 1, 1) => 8,  // Bear Form
                _ => 0,
            });
            let position = if matches!(class, 1 | 4 | 6)
                || matches!((class, tree), (2, 1 | 2) | (7, 1) | (11, 1))
            {
                3.
            } else {
                15.
            };
            let enemy = state.entities.0.get_mut(&target).unwrap();
            enemy.kind = EntityKind::Unit;
            enemy.hostile = true;
            enemy.health = Some((9_000, 10_000));
            enemy.target = Some(player_id);
            enemy.unit_flags = Some(0x0008_0000);
            enemy.position = Some(wow_domain::WorldPosition {
                point: wow_domain::Vec3::new(position, 0., 0.),
                ..Default::default()
            });
            let equipment = match (class, tree) {
                (1, 0) | (2, 2) | (6, _) => TWO_HAND_AXE,
                (1, 1) | (7, 1) => DUAL_WIELD,
                (1 | 2, _) => WEAPON_AND_SHIELD,
                (3, _) => BOW,
                (4, _) => DAGGERS,
                _ => &[],
            };
            state.inventory.equipment_slots_authoritative = true;
            state
                .inventory
                .equipped_items
                .extend(equipment.iter().copied());
            if class == 6 {
                state.capabilities.runes = Some(
                    [0, 0, 1, 1, 2, 2]
                        .into_iter()
                        .map(|rune_type| wow_state::capabilities::RuneState {
                            rune_type,
                            ready: true,
                        })
                        .collect(),
                );
            }

            let snapshot = Snapshot::from_state(&state);
            assert!(
                !matches!(
                    select_action_without_interrupt(&snapshot, target).map(|action| action.command),
                    Ok(GameplayCommand::Cast { .. })
                ),
                "{case}: cast without learning a spell"
            );

            state.capabilities.spells.insert(spell);
            let snapshot = Snapshot::from_state(&state);
            let (_, _, priorities) = rotation_profile(&snapshot).unwrap();
            let metadata = crate::combat::spells::metadata(spell).unwrap();
            assert!(
                priorities.contains(&metadata.family_id),
                "{case}: not a rotation priority"
            );
            assert!(
                in_known_hostile_range(&snapshot, &snapshot.state.entities.0[&target], spell),
                "{case}: fixture target is out of range"
            );
            assert_eq!(
                crate::combat::readiness::check_spell_readiness(
                    &snapshot,
                    spell,
                    Some(target),
                    Millis::wall_clock_now().0,
                ),
                Ok(crate::combat::readiness::SpellUsePermit),
                "{case}: fixture does not satisfy readiness",
            );
            assert_eq!(
                select_action_without_interrupt(&snapshot, target).map(|action| action.command),
                Ok(GameplayCommand::Cast {
                    spell,
                    target: Some(target),
                }),
                "{case}",
            );
        }
    }

    #[test]
    fn warrior_without_rage_sample_uses_only_dry_melee() {
        let target = EntityId(9);
        let mut warrior = state(1, 0, 1, 0, target);
        warrior.capabilities.specialization_tree = None;
        warrior.capabilities.spells.extend([78, 100]);
        let player = warrior.entities.0.get_mut(&EntityId(1)).unwrap();
        player.power = None;
        player.level = Some(1);
        for power_type in [Some(1), None] {
            warrior.entities.0.get_mut(&EntityId(1)).unwrap().power_type = power_type;
            let snapshot = Snapshot::from_state(&warrior);
            assert_eq!(
                select_action_without_interrupt(&snapshot, target)
                    .unwrap()
                    .command,
                GameplayCommand::Attack(target)
            );
        }
        warrior.entities.0.get_mut(&EntityId(1)).unwrap().power_type = Some(0);
        assert_eq!(
            select(&Snapshot::from_state(&warrior), target),
            deferred("combat_resource_state_unknown")
        );
        let player = warrior.entities.0.get_mut(&EntityId(1)).unwrap();
        player.power_type = Some(1);
        player.health = None;
        assert_eq!(
            select(&Snapshot::from_state(&warrior), target),
            deferred("combat_resource_state_unknown")
        );
    }

    #[test]
    fn warrior_next_swing_guard_filters_only_reviewed_queue_families() {
        for family in [78, 845] {
            let ranks = crate::combat::spells::family_spells(family).unwrap();
            assert!(ranks.len() > 1);
            assert!(ranks.iter().copied().all(is_warrior_next_swing));
        }
        assert!(!is_warrior_next_swing(772)); // Rend
        assert!(!is_warrior_next_swing(6807)); // Druid Maul is not handled here.
        let target = EntityId(9);
        let mut warrior = state(1, 2, 1, 400, target);
        warrior.capabilities.spells.insert(78);
        warrior.inventory.equipment_slots_authoritative = true;
        warrior.inventory.equipped_items.insert(15, 12282);
        warrior
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .shapeshift_form = Some(17);
        let snapshot = Snapshot::from_state(&warrior);
        let open = select_action_with_next_swing_guard(&snapshot, target, false).unwrap();
        assert_eq!(
            open.command,
            GameplayCommand::Cast {
                spell: 78,
                target: Some(target)
            }
        );
        let blocked = select_action_with_next_swing_guard(&snapshot, target, true);
        assert_eq!(
            blocked.as_ref().unwrap().command,
            GameplayCommand::Attack(target)
        );
        let diagnostic = rotation_evidence_with_next_swing_guard(&snapshot, target, &blocked, true);
        assert!(diagnostic.candidates.iter().any(|row| {
            row.spell == Some(78)
                && row.status == "rejected"
                && row.reason.as_deref() == Some("waiting_for_next_swing_evidence")
        }));
    }

    #[test]
    fn warrior_heroic_strike_respects_stances_shapeshifts_and_rage() {
        let target = EntityId(9);
        let mut warrior = state(1, 0, 1, 400, target);
        warrior.capabilities.specialization_tree = None;
        warrior.capabilities.spells.insert(78);
        warrior.inventory.equipment_slots_authoritative = true;
        warrior.inventory.equipped_items.insert(15, 12282);
        let player_id = EntityId(1);
        warrior.entities.0.get_mut(&player_id).unwrap().level = Some(2);
        for form in [0, 17, 18, 19] {
            warrior
                .entities
                .0
                .get_mut(&player_id)
                .unwrap()
                .shapeshift_form = Some(form);
            assert_eq!(
                select(&Snapshot::from_state(&warrior), target),
                CombatDecision::Cast { spell: 78, target },
                "form {form}"
            );
        }
        for form in [None, Some(1)] {
            warrior
                .entities
                .0
                .get_mut(&player_id)
                .unwrap()
                .shapeshift_form = form;
            assert_eq!(
                select(&Snapshot::from_state(&warrior), target),
                CombatDecision::Melee { target }
            );
        }
        let player = warrior.entities.0.get_mut(&player_id).unwrap();
        player.shapeshift_form = Some(17);
        player.power = Some((149, 1000));
        assert_eq!(
            select(&Snapshot::from_state(&warrior), target),
            CombatDecision::Melee { target }
        );
    }

    #[test]
    fn rotation_evidence_reports_selected_and_rejected_candidates_without_claiming_dispatch() {
        let target = EntityId(9);
        let mut warrior = state(1, 0, 1, 0, target);
        warrior.capabilities.spells.insert(78);
        warrior.inventory.equipment_slots_authoritative = true;
        warrior.inventory.equipped_items.insert(15, 12282);
        let snapshot = Snapshot::from_state(&warrior);
        let decision = select_action_without_interrupt(&snapshot, target);
        let evidence =
            serde_json::to_value(rotation_evidence(&snapshot, target, &decision)).unwrap();
        assert_eq!(evidence["stage"], "melee");
        assert_eq!(evidence["selected"]["kind"], "melee");
        assert_eq!(evidence["fallback_reason"], "basic_attack");
        assert!(
            evidence["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .any(|candidate| {
                    candidate["spell"] == 78
                        && candidate["status"] == "rejected"
                        && candidate["reason"] == "InsufficientPower"
                })
        );
        let deferred =
            serde_json::to_value(rotation_evidence(&snapshot, target, &Err("ineligible"))).unwrap();
        assert_eq!(deferred["decision_reason"], "ineligible");
        assert!(deferred["selected"].is_null());
    }

    #[test]
    fn overpower_uses_fresh_target_scoped_dodge_or_unspent_self_proc() {
        use crate::combat::readiness::{SpellUnavailableReason, check_spell_readiness};
        use wow_state::{ProtocolObservation, capabilities::TASTE_FOR_BLOOD_PROC};
        let target = EntityId(9);
        let me = EntityId(1);
        let mut warrior = state(1, 0, 1, 50, target);
        warrior.capabilities.spells.insert(OVERPOWER_SPELL);
        warrior.inventory.equipment_slots_authoritative = true;
        warrior.inventory.equipped_items.insert(15, 12282);
        warrior.entities.0.get_mut(&me).unwrap().shapeshift_form = Some(17);
        warrior.position.player = Some(wow_domain::WorldPosition::default());
        let opponent = warrior.entities.0.get_mut(&target).unwrap();
        opponent.hostile = true;
        opponent.health = Some((90, 100));
        opponent.position = Some(wow_domain::WorldPosition {
            point: wow_domain::Vec3::new(3.0, 0.0, 0.0),
            ..Default::default()
        });

        let now = Millis::wall_clock_now().0;
        let permit = |s: &AuthoritativeState, at| {
            check_spell_readiness(&Snapshot::from_state(s), OVERPOWER_SPELL, Some(target), at)
        };
        let missing = Err(SpellUnavailableReason::MissingComboPoints);
        let record_dodge = |state: &mut AuthoritativeState, victim| {
            wow_state::reduce(
                state,
                ProtocolObservation::ComboPoints {
                    target: Some(victim),
                    points: Some(1),
                    observed_at_ms: Some(now),
                },
            );
        };
        warrior.capabilities.combo_points.insert(target, 1);
        assert_eq!(
            permit(&warrior, now),
            missing,
            "old points alone are not a proc"
        );
        record_dodge(&mut warrior, EntityId(10));
        assert_eq!(permit(&warrior, now), missing);
        record_dodge(&mut warrior, target);
        assert_eq!(
            permit(&warrior, now - 1),
            missing,
            "future samples are not valid"
        );
        assert!(permit(&warrior, now + 4_999).is_ok());
        assert_eq!(permit(&warrior, now + 5_000), missing);
        assert_eq!(
            select_action_without_interrupt(&Snapshot::from_state(&warrior), target)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: OVERPOWER_SPELL,
                target: Some(target),
            }
        );
        let active = select_action_without_interrupt(&Snapshot::from_state(&warrior), target);
        let mut afar = warrior.clone();
        afar.entities
            .0
            .get_mut(&target)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point = wow_domain::Vec3::new(8.0, 0.0, 0.0);
        assert_ne!(
            select_action_without_interrupt(&Snapshot::from_state(&afar), target),
            active,
            "the reactive path must not propose Overpower from outside melee range"
        );
        warrior.entities.0.get_mut(&me).unwrap().shapeshift_form = Some(18);
        assert!(permit(&warrior, now).is_err());
        warrior.entities.0.get_mut(&me).unwrap().shapeshift_form = Some(17);
        warrior.entities.0.get_mut(&me).unwrap().power = Some((49, 100));
        assert_eq!(
            permit(&warrior, now),
            Err(SpellUnavailableReason::InsufficientPower)
        );
        warrior.entities.0.get_mut(&me).unwrap().power = Some((50, 100));
        let finished = |caster| ProtocolObservation::CastFinished {
            caster,
            spell: OVERPOWER_SPELL,
        };
        wow_state::reduce(&mut warrior, finished(EntityId(2)));
        assert!(
            permit(&warrior, now).is_ok(),
            "someone else's cast is unrelated"
        );
        wow_state::reduce(&mut warrior, finished(me));
        assert_eq!(permit(&warrior, now), missing);

        let mut proc = wow_state::auras::AuraInstance {
            slot: 3,
            spell: TASTE_FOR_BLOOD_PROC,
            positive: Some(true),
            caster: Some(EntityId(2)),
            max_duration_ms: Some(9_000),
            remaining_ms: Some(7_000),
            observed_at_ms: Some(now),
        };
        let update = |aura| ProtocolObservation::AuraSlot {
            entity: me,
            slot: 3,
            aura,
        };
        wow_state::reduce(&mut warrior, update(Some(proc.clone())));
        assert_eq!(permit(&warrior, now), missing, "not the player's proc");
        proc.caster = None; // stock self-cast packet flag
        proc.observed_at_ms = None;
        wow_state::reduce(&mut warrior, update(Some(proc.clone())));
        assert_eq!(permit(&warrior, now), missing, "unknown proc age");
        proc.observed_at_ms = Some(now);
        wow_state::reduce(&mut warrior, update(Some(proc.clone())));
        assert!(permit(&warrior, now + 6_999).is_ok());
        assert_eq!(permit(&warrior, now + 7_000), missing);
        wow_state::reduce(&mut warrior, finished(me));
        assert_eq!(permit(&warrior, now), missing, "wait for proc removal");
        wow_state::reduce(&mut warrior, update(None));
        wow_state::reduce(&mut warrior, update(Some(proc)));
        assert!(permit(&warrior, now).is_ok());
    }

    #[test]
    fn warrior_execute_uses_observed_aura_stance_and_rage_in_arms() {
        let target = EntityId(9);
        let me = EntityId(1);
        let mut warrior = state(1, 0, 1, 400, target);
        warrior.capabilities.spells.extend([78, 5308]);
        warrior.inventory.equipment_slots_authoritative = true;
        warrior.inventory.equipped_items.insert(15, 12282);
        warrior.entities.0.get_mut(&me).unwrap().shapeshift_form = Some(17);
        let opponent = warrior.entities.0.get_mut(&target).unwrap();
        opponent.hostile = true;
        opponent.health = Some((10, 100));
        opponent.aura_state = Some(2);
        let selected = |s: &AuthoritativeState| {
            select_action_without_interrupt(&Snapshot::from_state(s), target)
                .unwrap()
                .command
        };
        assert_eq!(
            selected(&warrior),
            GameplayCommand::Cast {
                spell: 5308,
                target: Some(target)
            }
        );
        warrior.entities.0.get_mut(&target).unwrap().aura_state = Some(0);
        assert_eq!(
            selected(&warrior),
            GameplayCommand::Cast {
                spell: 78,
                target: Some(target)
            }
        );
        warrior.entities.0.get_mut(&target).unwrap().aura_state = Some(2);
        warrior.entities.0.get_mut(&me).unwrap().shapeshift_form = Some(18);
        assert_eq!(
            selected(&warrior),
            GameplayCommand::Cast {
                spell: 78,
                target: Some(target)
            }
        );
        let player = warrior.entities.0.get_mut(&me).unwrap();
        player.shapeshift_form = Some(17);
        player.power = Some((0, 1000));
        assert_eq!(selected(&warrior), GameplayCommand::Attack(target));
    }

    #[test]
    fn paladin_hammer_of_wrath_requires_observed_execute_window_and_reserve() {
        use wow_domain::{Vec3, WorldPosition};
        let target = EntityId(9);
        let mut paladin = state(2, 0, 0, 100, target);
        paladin.capabilities.spells.extend([20185, 24275]);
        paladin.position.player = Some(WorldPosition::default());
        let opponent = paladin.entities.0.get_mut(&target).unwrap();
        opponent.hostile = true;
        opponent.health = Some((10, 100));
        opponent.position = Some(WorldPosition {
            point: Vec3::new(20., 0., 0.),
            ..Default::default()
        });
        let opportunity = |state: &AuthoritativeState| {
            select_class_opportunity(&Snapshot::from_state(state), target)
        };
        assert_eq!(
            opportunity(&paladin),
            None,
            "low health alone is not an execute window"
        );
        paladin.entities.0.get_mut(&target).unwrap().aura_state = Some(2);
        assert_eq!(
            select_action_without_interrupt(&Snapshot::from_state(&paladin), target)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: 24275,
                target: Some(target)
            }
        );
        paladin.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((10, 100));
        assert_eq!(opportunity(&paladin), None);
        paladin.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((100, 100));
        paladin
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 31.;
        assert_eq!(opportunity(&paladin), None);
    }

    #[test]
    fn warlock_death_coil_requires_low_health_and_a_live_in_range_hostile() {
        use wow_domain::{Vec3, WorldPosition};

        let target = EntityId(9);
        let me = EntityId(1);
        let mut warlock = state(9, 0, 0, 100, target);
        warlock.capabilities.spells.extend([686, 6789]);
        let player = warlock.entities.0.get_mut(&me).unwrap();
        player.health = Some((35, 100));
        warlock.position.player = Some(WorldPosition::default());
        let opponent = warlock.entities.0.get_mut(&target).unwrap();
        opponent.hostile = true;
        opponent.health = Some((100, 100));
        opponent.position = Some(WorldPosition {
            point: Vec3::new(15., 0., 0.),
            ..Default::default()
        });

        let opportunity =
            |s: &AuthoritativeState| select_class_opportunity(&Snapshot::from_state(s), target);
        assert_eq!(
            select_action_without_interrupt(&Snapshot::from_state(&warlock), target)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: 6789,
                target: Some(target)
            }
        );
        warlock.entities.0.get_mut(&me).unwrap().health = Some((36, 100));
        assert_eq!(opportunity(&warlock), None);
        warlock.entities.0.get_mut(&me).unwrap().health = Some((20, 100));
        warlock.capabilities.spell_cooldowns.insert(6789, u64::MAX);
        assert_eq!(opportunity(&warlock), None);
        warlock.capabilities.spell_cooldowns.clear();
        warlock
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 31.;
        assert_eq!(opportunity(&warlock), None);
        warlock
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 15.;
        warlock.entities.0.get_mut(&target).unwrap().hostile = false;
        assert_eq!(opportunity(&warlock), None);
    }

    #[test]
    fn specialization_resource_and_spell_readiness_fail_closed() {
        let target = EntityId(9);
        let mut no_tree = state(8, 0, 0, 100, target);
        no_tree.capabilities.specialization_tree = None;
        assert_eq!(
            select(&Snapshot::from_state(&no_tree), target),
            deferred("specialization_not_authoritative")
        );

        let mut unknown_power = state(8, 0, 0, 100, target);
        unknown_power
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .power = None;
        assert_eq!(
            select(&Snapshot::from_state(&unknown_power), target),
            deferred("combat_resource_state_unknown")
        );

        let mut no_spell = state(8, 0, 0, 100, target);
        assert_eq!(
            select(&Snapshot::from_state(&no_spell), target),
            deferred("no_safe_offensive_fallback")
        );

        let spell = supported_class_trees()
            .find(|(class, tree, _)| (*class, *tree) == (8, 0))
            .unwrap()
            .2[0]
            .1;
        no_spell.capabilities.spells.insert(spell);
        no_spell
            .capabilities
            .spell_cooldowns
            .insert(spell, u64::MAX);
        assert_eq!(
            select(&Snapshot::from_state(&no_spell), target),
            deferred("no_safe_offensive_fallback")
        );

        no_spell.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((0, 100));
        no_spell.inventory.equipment_authoritative = true;
        assert_eq!(
            select(&Snapshot::from_state(&no_spell), target),
            deferred("no_safe_offensive_fallback")
        );

        no_spell.capabilities.spells.insert(5019);
        assert_eq!(
            select(&Snapshot::from_state(&no_spell), target),
            deferred("no_safe_offensive_fallback")
        );
        no_spell.inventory.equipped_ranged_item = wand_catalog().wand_items.first().copied();
        assert_eq!(
            select(&Snapshot::from_state(&no_spell), target),
            CombatDecision::Wand { target }
        );
        assert_eq!(
            select_action(&Snapshot::from_state(&no_spell), target)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: 5019,
                target: Some(target),
            }
        );

        no_spell.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((100, 100));
        assert_eq!(
            select(&Snapshot::from_state(&no_spell), target),
            CombatDecision::Wand { target }
        );
    }

    #[test]
    fn hybrid_fireball_remains_a_direct_damage_choice_with_its_periodic_aura() {
        let target = EntityId(9);
        let mut state = state(8, 1, 0, 100, target);
        state.capabilities.spells.insert(133);
        state.entities.0.get_mut(&target).unwrap().hostile = true;
        state.auras.by_entity.entry(target).or_default().insert(
            0,
            wow_state::auras::AuraInstance {
                slot: 0,
                spell: 133,
                positive: Some(false),
                caster: Some(EntityId(1)),
                max_duration_ms: Some(4000),
                remaining_ms: Some(3500),
                observed_at_ms: None,
            },
        );
        let snapshot = Snapshot::from_state(&state);
        let metadata = crate::combat::spells::metadata(133).unwrap();
        assert!(metadata.direct_damage && metadata.damage_over_time);
        assert_eq!(select_damage_over_time(&snapshot, target), None);
        assert_eq!(
            select(&snapshot, target),
            CombatDecision::Cast { spell: 133, target }
        );
        assert_eq!(
            select_action(&snapshot, target).unwrap().command,
            GameplayCommand::Cast {
                spell: 133,
                target: Some(target)
            }
        );
    }

    #[test]
    fn caster_uses_known_ready_ranged_attack_when_priority_spell_is_unknown() {
        let target = EntityId(9);
        let mut state = state(8, 0, 0, 100, target);
        state.capabilities.spells.insert(116); // Mage Frostbolt, outside Arcane priorities.

        assert_eq!(
            select(&Snapshot::from_state(&state), target),
            CombatDecision::Cast { spell: 116, target }
        );
        assert_eq!(
            select_action(&Snapshot::from_state(&state), target)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: 116,
                target: Some(target),
            }
        );
    }

    #[test]
    fn interrupt_precedes_ranged_attack_fallback() {
        let target = EntityId(9);
        let mut state = state(8, 0, 0, 100, target);
        state.capabilities.spells.extend([116, 2139]);
        state.entities.0.get_mut(&target).unwrap().kind = EntityKind::Unit;
        state.entities.0.get_mut(&target).unwrap().hostile = true;
        state.active_casts.insert(
            target,
            ActiveCastState {
                spell: 133,
                started_at_ms: 1,
                ends_at_ms: u64::MAX,
            },
        );

        assert_eq!(
            select_action(&Snapshot::from_state(&state), target)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: 2139,
                target: Some(target),
            }
        );
    }

    #[test]
    fn ordinary_mage_rotation_preserves_interrupt_mana_at_threshold() {
        let target = EntityId(9);
        let mut state = state(8, 0, 0, 10, target);
        state.entities.0.get_mut(&EntityId(1)).unwrap().base_mana = Some(100);
        let offensive = 116; // Frostbolt
        let metadata = crate::combat::spells::metadata(offensive).unwrap();
        let cost = metadata.cost.base + 100 * metadata.cost.percent / 100;
        state.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((9 + cost, 100));
        assert!(!rotation_reserve_preserved(
            &Snapshot::from_state(&state),
            8,
            Some(0),
            offensive
        ));
        state.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((10 + cost, 100));
        assert!(rotation_reserve_preserved(
            &Snapshot::from_state(&state),
            8,
            Some(0),
            offensive
        ));
    }

    #[test]
    fn healer_rotation_keeps_larger_emergency_heal_reserve() {
        let target = EntityId(9);
        let mut state = state(5, 0, 0, 20, target);
        state.entities.0.get_mut(&EntityId(1)).unwrap().base_mana = Some(100);
        let metadata = crate::combat::spells::metadata(585).unwrap();
        let cost = metadata.cost.base + 100 * metadata.cost.percent / 100;
        state.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((19 + cost, 100));
        assert!(!rotation_reserve_preserved(
            &Snapshot::from_state(&state),
            5,
            Some(0),
            585
        ));
        state.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((20 + cost, 100));
        assert!(rotation_reserve_preserved(
            &Snapshot::from_state(&state),
            5,
            Some(0),
            585
        ));
    }

    #[test]
    fn emergency_heal_precedes_ranged_attack_fallback() {
        let target = EntityId(9);
        let mut state = state(5, 0, 0, 100, target);
        state.capabilities.spells.extend([585, 2061]);
        state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((20, 100));

        assert_eq!(
            select_action(&Snapshot::from_state(&state), target)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: 2061,
                target: Some(EntityId(1)),
            }
        );
    }

    #[test]
    fn healing_skips_a_more_injured_cross_map_ally_and_uses_highest_ready_rank() {
        let target = EntityId(9);
        let mut state = state(5, 0, 0, 100, target);
        state.position.player = Some(wow_domain::WorldPosition::default());
        state.capabilities.spells.extend([2061, 9472]);
        state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((20, 100));
        state.group.members.push(GroupMember {
            entity: target,
            online: true,
            ..Default::default()
        });
        let ally = state.entities.0.get_mut(&target).unwrap();
        ally.health = Some((5, 100));
        ally.position = Some(wow_domain::WorldPosition {
            map: 1,
            ..Default::default()
        });

        assert_eq!(
            select_heal(&Snapshot::from_state(&state)),
            Some((9472, EntityId(1)))
        );
        state.capabilities.spell_cooldowns.insert(9472, u64::MAX);
        assert_eq!(
            select_heal(&Snapshot::from_state(&state)),
            Some((2061, EntityId(1)))
        );
    }

    #[test]
    fn ranged_caster_does_not_use_melee_without_melee_profile() {
        let target = EntityId(9);
        let mut state = state(8, 0, 0, 0, target);
        state.inventory.equipment_authoritative = true;

        assert_eq!(
            select(&Snapshot::from_state(&state), target),
            deferred("no_safe_offensive_fallback")
        );
    }

    #[test]
    fn starter_paladin_can_use_basic_melee_only_with_solo_and_level_evidence() {
        let target = EntityId(9);
        let mut paladin = state(2, 0, 0, 100, target);
        paladin.capabilities.specialization_tree = None;
        let me = EntityId(1);
        paladin.entities.0.get_mut(&me).unwrap().level = Some(1);
        assert_eq!(
            select(&Snapshot::from_state(&paladin), target),
            CombatDecision::Melee { target }
        );

        paladin.group.lifecycle = wow_state::group::GroupLifecycle::Unknown;
        assert_eq!(
            select(&Snapshot::from_state(&paladin), target),
            deferred("no_safe_offensive_fallback")
        );
        paladin.group.lifecycle = wow_state::group::GroupLifecycle::Active;
        assert_eq!(
            select(&Snapshot::from_state(&paladin), target),
            deferred("no_safe_offensive_fallback")
        );

        paladin.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        paladin.entities.0.get_mut(&me).unwrap().level = Some(10);
        assert_eq!(
            select(&Snapshot::from_state(&paladin), target),
            deferred("no_safe_offensive_fallback")
        );
        paladin.entities.0.get_mut(&me).unwrap().level = None;
        assert_eq!(
            select(&Snapshot::from_state(&paladin), target),
            deferred("specialization_not_authoritative")
        );
    }

    #[test]
    fn assigned_tank_can_use_basic_melee_fallback() {
        let target = EntityId(9);
        let mut state = state(8, 0, 0, 0, target);
        state.group.members.push(GroupMember {
            entity: EntityId(1),
            role: Some("main tank".into()),
            ..Default::default()
        });

        assert_eq!(
            select(&Snapshot::from_state(&state), target),
            CombatDecision::Melee { target }
        );
    }

    #[test]
    fn hunter_close_fallback_precedes_even_a_ready_ranged_priority() {
        use wow_domain::{Vec3, WorldPosition};
        let target = EntityId(9);
        let mut hunter = state(3, 0, 0, 100, target);
        hunter.capabilities.spells.insert(34120);
        hunter.inventory.equipment_slots_authoritative = true;
        hunter.inventory.equipped_items.insert(17, 2504);
        hunter.position.player = Some(WorldPosition::default());
        let enemy = hunter.entities.0.get_mut(&target).unwrap();
        enemy.hostile = true;
        enemy.position = Some(WorldPosition {
            point: Vec3::new(5.0, 0.0, 0.0),
            ..Default::default()
        });
        hunter.pet.control_known = true;
        assert_eq!(
            select(&Snapshot::from_state(&hunter), target),
            CombatDecision::Melee { target }
        );
        hunter
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 10.;
        assert_eq!(
            select(&Snapshot::from_state(&hunter), target),
            CombatDecision::Cast {
                spell: 34120,
                target
            }
        );
    }

    #[test]
    fn rogue_finisher_requires_points_on_the_current_target_and_enough_energy() {
        let target = EntityId(9);
        let mut rogue = state(4, 1, 3, 100, target);
        rogue.capabilities.spells.extend([1752, 2098]);
        rogue.inventory.equipment_slots_authoritative = true;
        rogue.inventory.equipped_items.insert(15, 12282);
        let enemy = rogue.entities.0.get_mut(&target).unwrap();
        enemy.hostile = true;
        enemy.health = Some((90, 100));
        let pick = |state: &AuthoritativeState| {
            select_class_opportunity(&Snapshot::from_state(state), target)
        };
        rogue.capabilities.combo_points.insert(EntityId(10), 5);
        assert_eq!(pick(&rogue), None);
        rogue.capabilities.combo_points.insert(target, 3);
        assert_eq!(pick(&rogue), None);
        rogue.capabilities.combo_points.insert(target, 4);
        assert_eq!(
            select_action_without_interrupt(&Snapshot::from_state(&rogue), target)
                .unwrap()
                .command,
            GameplayCommand::Cast {
                spell: 2098,
                target: Some(target)
            }
        );
        rogue.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((34, 100));
        assert_eq!(pick(&rogue), None);
    }

    #[test]
    fn petless_hunter_uses_melee_only_when_pet_absence_is_known_and_target_is_close() {
        let target = EntityId(9);
        let mut hunter = state(3, 0, 0, 100, target);
        hunter.position.player = Some(wow_domain::WorldPosition {
            map: 0,
            point: wow_domain::Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        hunter.entities.0.get_mut(&target).unwrap().position = Some(wow_domain::WorldPosition {
            map: 0,
            point: wow_domain::Vec3::new(5.0, 0.0, 0.0),
            orientation: 0.0,
        });

        assert_eq!(
            select(&Snapshot::from_state(&hunter), target),
            deferred("no_safe_offensive_fallback")
        );
        hunter.pet.control_known = true;
        hunter.pet.guid = Some(EntityId(10));
        hunter.entities.0.insert(
            EntityId(10),
            wow_state::entities::EntityState {
                id: EntityId(10),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        assert_eq!(
            select(&Snapshot::from_state(&hunter), target),
            deferred("no_safe_offensive_fallback")
        );
        hunter.pet.guid = None;
        assert_eq!(
            select(&Snapshot::from_state(&hunter), target),
            CombatDecision::Melee { target }
        );

        hunter
            .entities
            .0
            .get_mut(&target)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 8.0;
        assert_eq!(
            select(&Snapshot::from_state(&hunter), target),
            deferred("no_safe_offensive_fallback")
        );
    }

    #[test]
    fn melee_class_uses_basic_attack_when_no_priority_or_ranged_attack_is_ready() {
        let target = EntityId(9);
        let (power_type, _) = supported_class_trees()
            .find(|(class, tree, _)| (*class, *tree) == (1, 0))
            .unwrap()
            .2[0];
        let state = state(1, 0, power_type, 100, target);

        assert_eq!(
            select(&Snapshot::from_state(&state), target),
            CombatDecision::Melee { target }
        );
    }

    #[test]
    fn spell_catalog_marks_damage_and_dot_spells_but_not_buffs_or_pet_summons() {
        assert!(crate::combat::spells::metadata(116).unwrap().attack_spell);
        assert!(
            crate::combat::spells::metadata(172)
                .unwrap()
                .damage_over_time
        );
        assert!(!crate::combat::spells::metadata(17).unwrap().attack_spell);
        assert!(!crate::combat::spells::metadata(688).unwrap().attack_spell);
    }
}
