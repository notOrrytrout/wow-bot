use crate::{MissionId, PermissionSet};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum GroupRole {
    Auto,
    Tank,
    Healer,
    Melee,
    Ranged,
    Support,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MissionIntent {
    Idle,
    Quest,
    Gather {
        resource: String,
    },
    Grind {
        creature: String,
    },
    Battleground {
        battleground: Option<String>,
    },
    Party {
        role: GroupRole,
    },
    Raid {
        role: GroupRole,
    },
    Goal {
        text: String,
    },
    Craft {
        recipe: u32,
        #[serde(default)]
        max_material_copper: u64,
    },
    ProfessionLevel {
        recipe: u32,
        target_rank: u16,
        max_crafts: u16,
        #[serde(default)]
        max_material_copper: u64,
    },
}

pub const MAX_PROFESSION_LEVEL_RANK: u16 = 450;
pub const MAX_PROFESSION_LEVEL_CRAFTS: u16 = 100;

pub fn valid_profession_level_bounds(target_rank: u16, max_crafts: u16) -> bool {
    (1..=MAX_PROFESSION_LEVEL_RANK).contains(&target_rank)
        && (1..=MAX_PROFESSION_LEVEL_CRAFTS).contains(&max_crafts)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Mission {
    pub id: MissionId,
    pub intent: MissionIntent,
    pub permissions: PermissionSet,
}

impl Mission {
    pub fn idle() -> Self {
        Self {
            id: MissionId(0),
            intent: MissionIntent::Idle,
            permissions: PermissionSet::MAINTENANCE,
        }
    }
    /// The default for unattended login and explicit player requests for auto mode.
    pub fn autonomous(id: MissionId) -> Self {
        let mut mission = Self::quest(id);
        mission.permissions.insert(PermissionSet::CHAT);
        mission
    }

    pub fn quest(id: MissionId) -> Self {
        Self {
            id,
            intent: MissionIntent::Quest,
            permissions: PermissionSet::MOVE
                | PermissionSet::QUEST
                | PermissionSet::COMBAT
                | PermissionSet::LOOT
                | PermissionSet::MAINTENANCE,
        }
    }
    pub fn gather(id: MissionId, resource: impl Into<String>) -> Self {
        Self {
            id,
            intent: MissionIntent::Gather {
                resource: resource.into(),
            },
            permissions: PermissionSet::MOVE
                | PermissionSet::GATHER
                | PermissionSet::COMBAT
                | PermissionSet::LOOT
                | PermissionSet::MAINTENANCE,
        }
    }
    pub fn grind(id: MissionId, creature: impl Into<String>) -> Self {
        Self {
            id,
            intent: MissionIntent::Grind {
                creature: creature.into(),
            },
            permissions: PermissionSet::MOVE
                | PermissionSet::COMBAT
                | PermissionSet::LOOT
                | PermissionSet::MAINTENANCE,
        }
    }
    pub fn battleground(id: MissionId) -> Self {
        Self {
            id,
            intent: MissionIntent::Battleground { battleground: None },
            permissions: PermissionSet::MOVE
                | PermissionSet::COMBAT
                | PermissionSet::GROUP
                | PermissionSet::LOOT
                | PermissionSet::MAINTENANCE,
        }
    }
    /// Request exactly one execution of a reviewed and currently known recipe.
    pub fn craft(id: MissionId, recipe: u32) -> Self {
        Self {
            id,
            intent: MissionIntent::Craft {
                recipe,
                max_material_copper: 0,
            },
            permissions: PermissionSet::MAINTENANCE,
        }
    }

    /// Level one explicitly selected recipe, without authorizing purchases.
    pub fn profession_level(id: MissionId, recipe: u32, target_rank: u16, max_crafts: u16) -> Self {
        Self {
            id,
            intent: MissionIntent::ProfessionLevel {
                recipe,
                target_rank,
                max_crafts,
                max_material_copper: 0,
            },
            permissions: PermissionSet::MAINTENANCE,
        }
    }

    pub fn with_material_budget(mut self, max_copper: u64) -> Self {
        if let MissionIntent::Craft {
            max_material_copper,
            ..
        }
        | MissionIntent::ProfessionLevel {
            max_material_copper,
            ..
        } = &mut self.intent
        {
            *max_material_copper = max_copper;
        }
        self
    }

    pub fn goal(id: MissionId, text: impl Into<String>) -> Self {
        Self {
            id,
            intent: MissionIntent::Goal { text: text.into() },
            permissions: PermissionSet::MOVE
                | PermissionSet::COMBAT
                | PermissionSet::LOOT
                | PermissionSet::QUEST
                | PermissionSet::GATHER
                | PermissionSet::MAINTENANCE,
        }
    }
}
