//! Conservative stock PvE faction reaction from two observed template IDs.
//!
//! A missing template, reputation-controlled faction, or contested guard
//! cannot prove a static reaction. This is not a PvP or attack permission.
use wow_state::entities::FactionReaction;

type Template = (u32, u32, u32, u32, u32, u32, [u32; 4], [u32; 4], bool);
const TEMPLATES: &[Template] = include!("../data/faction-templates.rs");
const CONTESTED_GUARD: u32 = 0x1000;
const HATES_ALL_EXCEPT_FRIENDS: u32 = 0x2000;

fn template(id: u32) -> Option<&'static Template> {
    let index = TEMPLATES.binary_search_by_key(&id, |row| row.0).ok()?;
    TEMPLATES.get(index)
}

fn explicitly_contains(factions: &[u32; 4], other_faction: u32) -> bool {
    other_faction != 0 && factions.contains(&other_faction)
}

fn friendly(from: &Template, to: &Template) -> bool {
    from.1 == to.1
        || (!explicitly_contains(&from.6, to.1)
            && (explicitly_contains(&from.7, to.1) || from.4 & to.3 != 0 || from.3 & to.4 != 0))
}

pub(super) fn creature_reaction(creature: Option<u32>, player: Option<u32>) -> FactionReaction {
    use FactionReaction::*;
    let Some((unit, player)) = creature.and_then(template).zip(player.and_then(template)) else {
        return Unknown;
    };
    if unit.8 || player.8 || unit.2 & CONTESTED_GUARD != 0 {
        return Unknown;
    }
    // Stock Unit::GetFactionReactionTo: explicit enemies override friendly
    // masks; explicit friends override the hostile group mask.
    if explicitly_contains(&unit.6, player.1)
        || !explicitly_contains(&unit.7, player.1) && unit.5 & player.3 != 0
    {
        return Hostile;
    }
    if friendly(unit, player) || friendly(player, unit) {
        return Friendly;
    }
    if unit.2 & HATES_ALL_EXCEPT_FRIENDS != 0 {
        return Hostile;
    }
    Neutral
}
