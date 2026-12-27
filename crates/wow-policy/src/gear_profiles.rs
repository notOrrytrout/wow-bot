//! WotLK three-tree gear ranking references, not live equivalence-point simulation.
//!
//! Numeric reference: mod-playerbots (GPL-2.0 data), commit
//! 43b4ac6485330712854280fb476ba8fbf5188350:
//! https://github.com/mod-playerbots/mod-playerbots/blob/43b4ac6485330712854280fb476ba8fbf5188350/data/sql/playerbots/base/playerbots_weightscales.sql
//! https://github.com/mod-playerbots/mod-playerbots/blob/43b4ac6485330712854280fb476ba8fbf5188350/data/sql/playerbots/base/playerbots_weightscale_data.sql
//! Source scale numbers divided by 50 to fit the existing local score magnitude.
//! Fury uses the WoWSims Fury endgame P3 defaults normalized to Strength=2;
//! Blood tank uses WoWSims Blood tank defaults normalized to Stamina=2:
//! https://github.com/wowsims/wotlk/blob/563e4a08cb15729f1fdcbcf68e6d68224553bfef/ui/warrior/sim.ts
//! https://github.com/wowsims/wotlk/blob/563e4a08cb15729f1fdcbcf68e6d68224553bfef/ui/tank_deathknight/sim.ts
//! Feral uses the existing tank-oriented role. No fixed rating cap or simulation
//! of the character's build, current buffs, target, rotation or encounters.
//! Source ratios are not comparable between specs and do not infer identity.
//! Resource/health floors below 80 and non-source hybrid school relevance are
//! explicitly local policy, not published sim weights. Existing armor/weapon
//! safeguards (including the off-hand damage discount) remain separate.

use serde::Deserialize;
use std::{collections::BTreeMap, sync::OnceLock};

#[derive(Clone, Copy)]
pub(super) struct Profile {
    pub class: u8,
    pub tree: u8,
    stats: &'static [(i32, f32)],
    pub armor: f32,
    pub melee_dps: f32,
    pub ranged_dps: f32,
    // Holy, Fire, Nature, Frost, Shadow, Arcane, i.e. masks 2..64.
    schools: [f32; 6],
}

const PROFILES: [Profile; 30] = [
    // Arms (playerbots scale 1)
    Profile {
        class: 1,
        tree: 0,
        stats: &[
            (37, 2.0),
            (4, 1.64),
            (32, 1.32),
            (3, 1.06),
            (44, 1.04),
            (31, 0.96),
            (36, 0.72),
            (38, 0.62),
        ],
        armor: 0.1,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Fury (WoWSims reference)
    Profile {
        class: 1,
        tree: 1,
        stats: &[
            (4, 2.0),
            (3, 1.3382),
            (37, 1.875),
            (31, 0.5809),
            (32, 1.5588),
            (36, 1.2647),
            (44, 1.5956),
            (38, 0.7353),
        ],
        armor: 0.0221,
        melee_dps: 4.625,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Protection (playerbots scale 3)
    Profile {
        class: 1,
        tree: 2,
        stats: &[
            (7, 2.0),
            (13, 1.8),
            (12, 1.72),
            (48, 1.62),
            (3, 1.34),
            (14, 1.34),
            (15, 0.96),
            (4, 0.96),
            (37, 0.38),
            (31, 0.2),
            (44, 0.2),
            (32, 0.14),
            (36, 0.02),
            (38, 0.02),
        ],
        armor: 0.12,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Holy (playerbots scale 4)
    Profile {
        class: 2,
        tree: 0,
        stats: &[(5, 2.0), (43, 1.76), (45, 1.16), (32, 0.92), (36, 0.7)],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Protection (playerbots scale 5)
    Profile {
        class: 2,
        tree: 1,
        stats: &[
            (7, 2.0),
            (13, 1.88),
            (48, 1.72),
            (12, 1.72),
            (37, 1.58),
            (3, 1.52),
            (14, 1.52),
            (31, 1.16),
            (15, 1.04),
            (4, 1.0),
            (38, 0.12),
            (45, 0.08),
            (32, 0.06),
        ],
        armor: 0.12,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Retribution (playerbots scale 6)
    Profile {
        class: 2,
        tree: 2,
        stats: &[
            (31, 2.0),
            (4, 1.6),
            (37, 1.32),
            (32, 0.8),
            (38, 0.68),
            (3, 0.64),
            (36, 0.6),
            (44, 0.44),
            (45, 0.18),
        ],
        armor: 0.0,
        melee_dps: 9.4,
        ranged_dps: 0.0,
        schools: [0.18, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Beast Mastery (playerbots scale 7)
    Profile {
        class: 3,
        tree: 0,
        stats: &[
            (31, 2.0),
            (3, 1.16),
            (32, 0.8),
            (5, 0.74),
            (38, 0.6),
            (44, 0.56),
            (36, 0.42),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 4.26,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Marksmanship (playerbots scale 8)
    Profile {
        class: 3,
        tree: 1,
        stats: &[
            (31, 2.0),
            (3, 1.48),
            (32, 1.14),
            (44, 0.8),
            (5, 0.78),
            (38, 0.64),
            (36, 0.48),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 7.58,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Survival (playerbots scale 9)
    Profile {
        class: 3,
        tree: 2,
        stats: &[
            (31, 2.0),
            (3, 1.52),
            (32, 0.84),
            (5, 0.7),
            (36, 0.62),
            (38, 0.58),
            (44, 0.52),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 3.62,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Assassination (playerbots scale 10)
    Profile {
        class: 4,
        tree: 0,
        stats: &[
            (3, 2.0),
            (37, 1.74),
            (31, 1.66),
            (32, 1.62),
            (38, 1.3),
            (44, 1.3),
            (36, 1.28),
            (4, 1.1),
        ],
        armor: 0.0,
        melee_dps: 3.4,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Combat (playerbots scale 11)
    Profile {
        class: 4,
        tree: 1,
        stats: &[
            (44, 2.0),
            (3, 2.0),
            (37, 1.64),
            (31, 1.6),
            (32, 1.5),
            (36, 1.46),
            (4, 1.1),
            (38, 1.0),
        ],
        armor: 0.0,
        melee_dps: 4.4,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Subtlety (playerbots scale 12)
    Profile {
        class: 4,
        tree: 2,
        stats: &[
            (37, 2.0),
            (3, 2.0),
            (31, 1.6),
            (44, 1.5),
            (32, 1.5),
            (36, 1.5),
            (4, 1.1),
            (38, 1.0),
        ],
        armor: 0.0,
        melee_dps: 4.56,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Discipline (playerbots scale 13)
    Profile {
        class: 5,
        tree: 0,
        stats: &[
            (45, 2.0),
            (43, 1.34),
            (5, 1.3),
            (36, 1.18),
            (32, 0.96),
            (6, 0.44),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Holy (playerbots scale 14)
    Profile {
        class: 5,
        tree: 1,
        stats: &[
            (43, 2.0),
            (5, 1.38),
            (45, 1.2),
            (6, 1.04),
            (32, 0.76),
            (36, 0.62),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Shadow (playerbots scale 15)
    Profile {
        class: 5,
        tree: 2,
        stats: &[
            (31, 2.0),
            (45, 1.52),
            (32, 1.08),
            (36, 1.0),
            (6, 0.32),
            (5, 0.32),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 1.52, 0.0],
    },
    // Blood tank (WoWSims reference)
    Profile {
        class: 6,
        tree: 0,
        stats: &[
            (7, 2.0),
            (4, 0.66),
            (3, 1.2),
            (38, 0.12),
            (37, 1.34),
            (31, 1.34),
            (32, 0.56),
            (36, 0.42),
            (44, 0.38),
            (13, 1.4),
            (14, 1.16),
            (12, 1.6),
        ],
        armor: 0.1,
        melee_dps: 6.2,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Frost (playerbots scale 17)
    Profile {
        class: 6,
        tree: 1,
        stats: &[
            (31, 2.0),
            (4, 1.94),
            (37, 1.62),
            (44, 1.22),
            (32, 0.9),
            (38, 0.7),
            (36, 0.56),
        ],
        armor: 0.02,
        melee_dps: 6.74,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Unholy (playerbots scale 19)
    Profile {
        class: 6,
        tree: 2,
        stats: &[
            (4, 2.0),
            (31, 1.32),
            (37, 1.02),
            (36, 0.96),
            (32, 0.9),
            (38, 0.68),
            (44, 0.64),
        ],
        armor: 0.02,
        melee_dps: 4.18,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Elemental (playerbots scale 20)
    Profile {
        class: 7,
        tree: 0,
        stats: &[(31, 2.0), (45, 1.2), (36, 1.12), (32, 0.8), (5, 0.22)],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.6, 1.2, 0.6, 0.0, 0.0],
    },
    // Enhancement (playerbots scale 21)
    Profile {
        class: 7,
        tree: 1,
        stats: &[
            (31, 2.0),
            (37, 1.68),
            (3, 1.1),
            (5, 1.1),
            (32, 1.1),
            (36, 0.84),
            (4, 0.7),
            (38, 0.64),
            (45, 0.58),
            (44, 0.52),
        ],
        armor: 0.0,
        melee_dps: 2.7,
        ranged_dps: 0.0,
        schools: [0.0, 0.29, 0.29, 0.29, 0.0, 0.0],
    },
    // Restoration (playerbots scale 22)
    Profile {
        class: 7,
        tree: 2,
        stats: &[(43, 2.0), (5, 1.7), (45, 1.54), (32, 1.24), (36, 0.7)],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Arcane (playerbots scale 23)
    Profile {
        class: 8,
        tree: 0,
        stats: &[
            (31, 2.0),
            (36, 1.08),
            (45, 0.98),
            (32, 0.74),
            (5, 0.68),
            (6, 0.28),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.48, 0.0, 0.48, 0.0, 0.98],
    },
    // Fire (playerbots scale 24)
    Profile {
        class: 8,
        tree: 1,
        stats: &[(31, 2.0), (36, 1.06), (45, 0.92), (32, 0.86), (5, 0.26)],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.92, 0.0, 0.46, 0.0, 0.46],
    },
    // Frost (playerbots scale 25)
    Profile {
        class: 8,
        tree: 2,
        stats: &[(31, 2.0), (36, 0.84), (45, 0.78), (32, 0.38), (5, 0.12)],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.38, 0.0, 0.78, 0.0, 0.38],
    },
    // Affliction (playerbots scale 26)
    Profile {
        class: 9,
        tree: 0,
        stats: &[
            (31, 2.0),
            (45, 1.44),
            (36, 1.22),
            (32, 0.76),
            (6, 0.68),
            (5, 0.3),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.72, 0.0, 0.0, 1.44, 0.0],
    },
    // Demonology (playerbots scale 27)
    Profile {
        class: 9,
        tree: 1,
        stats: &[
            (31, 2.0),
            (36, 1.0),
            (45, 0.9),
            (32, 0.62),
            (6, 0.58),
            (5, 0.26),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.9, 0.0, 0.0, 0.9, 0.0],
    },
    // Destruction (playerbots scale 28)
    Profile {
        class: 9,
        tree: 2,
        stats: &[
            (31, 2.0),
            (45, 0.94),
            (36, 0.92),
            (6, 0.52),
            (32, 0.32),
            (5, 0.26),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.94, 0.0, 0.0, 0.46, 0.0],
    },
    // Balance (playerbots scale 29)
    Profile {
        class: 11,
        tree: 0,
        stats: &[
            (31, 2.0),
            (45, 1.32),
            (36, 1.08),
            (32, 0.86),
            (6, 0.44),
            (5, 0.44),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 1.32, 0.0, 0.0, 1.32],
    },
    // Feral tank (playerbots scale 30)
    Profile {
        class: 11,
        tree: 1,
        stats: &[
            (3, 2.0),
            (7, 1.5),
            (13, 1.3),
            (12, 1.2),
            (37, 0.32),
            (4, 0.2),
            (31, 0.16),
            (36, 0.1),
            (38, 0.08),
            (32, 0.06),
        ],
        armor: 0.2,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    // Restoration (playerbots scale 31)
    Profile {
        class: 11,
        tree: 2,
        stats: &[
            (45, 2.0),
            (43, 1.46),
            (36, 1.14),
            (5, 1.02),
            (6, 0.64),
            (32, 0.22),
        ],
        armor: 0.0,
        melee_dps: 0.0,
        ranged_dps: 0.0,
        schools: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
];

pub(super) fn profile(class: u8, tree: Option<u8>) -> Option<&'static Profile> {
    let tree = tree?;
    PROFILES.iter().find(|p| p.class == class && p.tree == tree)
}

impl Profile {
    /// Map split ratings only to the role's corresponding attack channel.
    /// A common stat is already a complete rating and is never tripled.
    fn rating(&self, stat: i32) -> Option<i32> {
        let melee = matches!(self.class, 1 | 4 | 6)
            || matches!((self.class, self.tree), (2, 1 | 2) | (7, 1) | (11, 1));
        let ranged = self.class == 3;
        let spell = matches!(self.class, 5 | 8 | 9)
            || matches!((self.class, self.tree), (2, _) | (7, _) | (11, 0 | 2));
        match stat {
            16 | 19 | 28 if melee => Some(match stat {
                16 => 31,
                19 => 32,
                _ => 36,
            }),
            17 | 20 | 29 if ranged => Some(match stat {
                17 => 31,
                20 => 32,
                _ => 36,
            }),
            18 | 21 | 30 if spell => Some(match stat {
                18 => 31,
                21 => 32,
                _ => 36,
            }),
            16..=21 | 28..=30 => None,
            39 if ranged => Some(38),
            _ => Some(stat),
        }
    }

    pub(super) fn weight(&self, stat: i32, level: u32) -> f32 {
        let Some(stat) = self.rating(stat) else {
            return 0.0;
        };
        let reference = self
            .stats
            .iter()
            .find(|(id, _)| *id == stat)
            .map_or(0.0, |(_, w)| *w);
        if level >= 80 {
            return reference;
        }
        // Leveling survivability and mana pool have tangible value even when
        // absent or de-emphasized by a raid profile. Keep conservative floors,
        // and don't pretend to know a leveling character's raid rating caps.
        let leveling_floor = match stat {
            7 => 0.8,
            5 if matches!(self.class, 5 | 8 | 9)
                || matches!((self.class, self.tree), (2, 0) | (7, 0 | 2) | (11, 0 | 2)) =>
            {
                1.1
            }
            6 if matches!(self.class, 5 | 8 | 9)
                || matches!((self.class, self.tree), (2, 0) | (7, 0 | 2) | (11, 0 | 2)) =>
            {
                0.45
            }
            4 if matches!(self.class, 1 | 6) || matches!((self.class, self.tree), (2, 2)) => 1.3,
            3 if matches!(self.class, 3 | 4)
                || matches!((self.class, self.tree), (7, 1) | (11, 1)) =>
            {
                1.2
            }
            _ => 0.0,
        };
        reference.max(leveling_floor)
    }

    fn school_weight(&self, mask: u32) -> f32 {
        // A single aura covering several schools is one bonus. School weights
        // are relative alternatives, so never add a bonus once per set bit.
        self.schools
            .into_iter()
            .enumerate()
            .filter_map(|(i, w)| (mask & (2 << i) != 0).then_some(w))
            .fold(0.0_f32, f32::max)
    }

    pub(super) fn equip_score(&self, ids: &[u32]) -> f32 {
        let aura = aura_catalog();
        // DBC values do not establish stack-group compatibility. Conservatively
        // take the strongest relevant school bonus on the item rather than
        // stacking different IDs or school masks without server evidence.
        // The separate raw ItemModType spell-power stat is still additive.
        ids.iter()
            .filter_map(|id| aura.school_damage_auras.get(id))
            .flatten()
            .map(|&(mask, amount)| self.school_weight(mask) * amount as f32)
            .fold(0.0_f32, f32::max)
    }
}

// The compact all-Spell.dbc index is produced by tools/generate_gear_equip_auras.py.
// Only authoritative trigger-1 item spell IDs reach this lookup. Unknown spell
// IDs, on-use/procs, dynamic effects and enchant/suffix data add no score.
#[derive(Deserialize)]
struct AuraCatalog {
    format_version: u8,
    client_build: u32,
    school_damage_auras: BTreeMap<u32, Vec<(u32, i32)>>,
}
fn aura_catalog() -> &'static AuraCatalog {
    static CATALOG: OnceLock<AuraCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let catalog: AuraCatalog =
            serde_json::from_str(include_str!("../data/gear-equip-auras.json"))
                .expect("reviewed gear aura catalog");
        assert_eq!((catalog.format_version, catalog.client_build), (1, 12340));
        catalog
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_thirty_profiles_and_rating_channels() {
        for class in [1, 2, 3, 4, 5, 6, 7, 8, 9, 11] {
            for tree in 0..3 {
                let p = profile(class, Some(tree)).unwrap();
                assert!(p.stats.iter().all(|(_, w)| w.is_finite() && *w > 0.0));
                assert!(
                    (0..p.stats.len())
                        .all(|i| !p.stats[..i].iter().any(|(id, _)| *id == p.stats[i].0))
                );
                assert!(p.stats.len() >= 5);
                assert!(p.weight(7, 9) >= 0.8);
            }
        }
        assert!(profile(8, None).is_none());
        assert!(profile(8, Some(3)).is_none());
        let mage = profile(8, Some(0)).unwrap();
        assert_eq!(mage.weight(18, 80), mage.weight(31, 80));
        assert_eq!(mage.weight(16, 80), 0.0);
        let hunter = profile(3, Some(0)).unwrap();
        assert_eq!(hunter.weight(17, 80), hunter.weight(31, 80));
        assert_eq!(hunter.weight(18, 80), 0.0);
        assert_eq!(hunter.weight(39, 80), hunter.weight(38, 80));
        let blood = profile(6, Some(0)).unwrap();
        assert!(blood.weight(7, 80) > blood.weight(4, 80));
        assert_eq!(blood.weight(15, 80), 0.0);
        assert_eq!(blood.weight(48, 80), 0.0);
    }
    #[test]
    fn real_school_auras_prefer_matching_tree_without_counting_duplicates() {
        let arc = profile(8, Some(0)).unwrap();
        let fire = profile(8, Some(1)).unwrap();
        let frost = profile(8, Some(2)).unwrap();
        assert_eq!(aura_catalog().school_damage_auras[&7689], vec![(4, 10)]);
        assert_eq!(aura_catalog().school_damage_auras[&4870], vec![(16, 10)]);
        assert!(fire.equip_score(&[7689]) > fire.equip_score(&[4870]));
        assert!(frost.equip_score(&[4870]) > frost.equip_score(&[7689]));
        assert_eq!(
            arc.equip_score(&[7689, 7689, 999_999]),
            arc.equip_score(&[7689])
        );
        assert_eq!(arc.school_weight(0x7e), arc.school_weight(0x40));
        // Multiple overlapping school auras are not proven to stack. Nor can
        // two separate schools outweigh the same strongest school bonus.
        assert_eq!(fire.equip_score(&[7689, 4870]), fire.equip_score(&[7689]));
        assert_eq!(fire.equip_score(&[7689, 7684]), fire.equip_score(&[7689]));
        assert_eq!(fire.equip_score(&[9396]), 6.0 * fire.school_weight(0x7e));
        assert_eq!(arc.school_weight(0x1), 0.0);
        assert_eq!(arc.equip_score(&[10, 133, 999_999]), 0.0);
    }
}
