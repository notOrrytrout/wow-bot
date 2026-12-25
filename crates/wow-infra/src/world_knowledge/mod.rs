pub mod azerothcore;
mod creature_rank;
pub mod generate;
pub mod loader;
pub mod taxi;
pub mod validation;

pub use creature_rank::{CreatureRank, creature_rank};

pub use azerothcore::{
    AzerothCoreCatalog, CatalogProvenance, FishingItem, GatherNode, GatheringKind, GeneratorSource,
    HashedSourceFile, KnowledgeEntityKind, QuestActionHintCandidate, QuestCatalogSource,
    QuestItemUseRule, QuestKnowledge, QuestRelationSource, QuestSpellRule, QuestStartLocation,
    TrainerService, VendorGearHint, VendorKind, VendorService, WorldDataSource,
    embedded_azerothcore_catalog, load_azerothcore_catalog,
};

/// Embedded, versioned AzerothCore static knowledge catalog.
/// Consumers query these facts through their own policy API; the catalog does
/// not grant authority to act on static spawn data.
pub(crate) fn azerothcore_catalog_json() -> &'static str {
    include_str!("../../data/world-knowledge/azerothcore-catalog.json")
}

/// Standard corpse Skinning, excluding stock herb, ore, and engineering
/// corpse locks that happen to share the skinnable unit flag.
pub fn is_normal_skinning_entry(entry: u32) -> bool {
    const ENTRIES: &[u32] = include!("../../data/world-knowledge/skinning-creatures.rs");
    ENTRIES.binary_search(&entry).is_ok()
}
