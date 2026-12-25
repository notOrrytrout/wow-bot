use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::OnceLock,
};
use wow_domain::{Vec3, distance::Yards};
use wow_state::quests::QuestTargetKind;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeEntityKind {
    Creature,
    #[serde(rename = "gameobject", alias = "game_object")]
    GameObject,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestCatalogSource {
    pub project: String,
    pub snapshot: Option<String>,
    pub quest_spell_rule_generator: String,
    pub quest_spell_inputs: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct GeneratorSource {
    pub name: String,
    pub schema_version: u32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct HashedSourceFile {
    pub name: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct WorldDataSource {
    pub project: String,
    pub source_layout: String,
    pub azerothcore_commit: Option<String>,
    pub generator: GeneratorSource,
    pub files: BTreeMap<String, String>,
    pub gather_lock_source: HashedSourceFile,
    pub trainer_skill_sources: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CatalogProvenance {
    pub project: String,
    pub azerothcore_commit: Option<String>,
    pub quest_catalog: QuestCatalogSource,
    pub world_data: WorldDataSource,
    pub note: String,
    /// Identity of the supplied quest catalog from which definitions and
    /// explicitly authored rules were inherited, not fresh world SQL.
    #[serde(default)]
    pub inherited_quest_catalog_sha256: Option<String>,
}

impl From<KnowledgeEntityKind> for QuestTargetKind {
    fn from(value: KnowledgeEntityKind) -> Self {
        match value {
            KnowledgeEntityKind::Creature => Self::Creature,
            KnowledgeEntityKind::GameObject => Self::GameObject,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct AzerothCoreCatalog {
    pub(crate) catalog_format_version: u32,
    pub(crate) format_version: u32,
    pub source: QuestCatalogSource,
    pub provenance: CatalogProvenance,
    pub(crate) quests: BTreeMap<u32, QuestKnowledge>,
    #[serde(default)]
    creature_names: BTreeMap<u32, Option<String>>,
    #[serde(default)]
    gameobject_names: BTreeMap<u32, Option<String>>,
    pub(crate) quest_ends: BTreeMap<u32, Vec<(KnowledgeEntityKind, u32)>>,
    pub(crate) creature_spawns: BTreeMap<u32, Vec<[f32; 5]>>,
    pub(crate) gameobject_spawns: BTreeMap<u32, Vec<[f32; 5]>>,
    pub(crate) item_sources: BTreeMap<u32, Vec<(KnowledgeEntityKind, u32)>>,
    #[serde(default)]
    pub(crate) spell_targets: BTreeMap<u32, Vec<u32>>,
    #[serde(default)]
    pub(crate) quest_tools: BTreeMap<u32, Vec<QuestTool>>,
    #[serde(default)]
    pub(crate) quest_spell_rules: BTreeMap<u32, Vec<QuestSpellRule>>,
    #[serde(default)]
    pub(crate) quest_item_use_rules: BTreeMap<u32, QuestItemUseRule>,
    #[serde(default)]
    unresolved_quest_action_hints: Vec<QuestActionHintCandidate>,
    #[serde(default)]
    pub(crate) world: WorldKnowledgeData,
    #[serde(skip)]
    relations: OnceLock<QuestRelations>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestKnowledge {
    pub title: String,
    pub targets: Vec<QuestTarget>,
    pub items: Vec<QuestItemRequirement>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestTarget {
    pub kind: KnowledgeEntityKind,
    pub entry: u32,
    pub required: u32,
    pub text: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestItemRequirement {
    pub item: u32,
    pub required: u32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestTool {
    pub entry: u32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestSpellRule {
    pub kind: KnowledgeEntityKind,
    pub entry: u32,
    pub name: String,
    pub spells: Vec<u32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestItemUseRule {
    pub kind: KnowledgeEntityKind,
    pub entry: u32,
    pub objective_entry: u32,
    pub item: u32,
    pub spell: u32,
    pub count: u8,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestActionHintCandidate {
    pub quest: u32,
    pub title: String,
    pub reason: String,
    #[serde(default)]
    pub items: Vec<u32>,
    #[serde(default)]
    pub spell_names: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WorldKnowledgeData {
    #[serde(default)]
    pub format_version: u32,
    pub source: WorldDataSource,
    /// Generated from current quest_template starting with world format 4.
    #[serde(default)]
    pub quest_required_items: Option<BTreeSet<u32>>,
    #[serde(default)]
    pub quest_starts: Vec<QuestStart>,
    #[serde(default)]
    pub quest_turn_ins: Vec<QuestTurnIn>,
    #[serde(default)]
    pub quest_item_creature_sources: Vec<QuestItemCreatureSource>,
    #[serde(default)]
    pub quest_item_gameobject_sources: Vec<QuestItemGameObjectSource>,
    #[serde(default)]
    pub creature_spawns: Vec<EntrySpawns>,
    #[serde(default)]
    pub gameobject_spawns: Vec<EntrySpawns>,
    #[serde(default)]
    pub vendor_services: Vec<VendorService>,
    #[serde(default)]
    pub trainer_services: Vec<TrainerService>,
    #[serde(default)]
    pub gather_nodes: Vec<GatherNode>,
    #[serde(default)]
    pub fishing_items: Vec<FishingItem>,
}

impl Default for WorldKnowledgeData {
    fn default() -> Self {
        Self {
            format_version: 0,
            source: WorldDataSource {
                project: String::new(),
                source_layout: String::new(),
                azerothcore_commit: None,
                generator: GeneratorSource {
                    name: String::new(),
                    schema_version: 0,
                },
                files: BTreeMap::new(),
                gather_lock_source: HashedSourceFile {
                    name: String::new(),
                    sha256: String::new(),
                },
                trainer_skill_sources: BTreeMap::new(),
            },
            quest_required_items: None,
            quest_starts: Vec::new(),
            quest_turn_ins: Vec::new(),
            quest_item_creature_sources: Vec::new(),
            quest_item_gameobject_sources: Vec::new(),
            creature_spawns: Vec::new(),
            gameobject_spawns: Vec::new(),
            vendor_services: Vec::new(),
            trainer_services: Vec::new(),
            gather_nodes: Vec::new(),
            fishing_items: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestStart {
    pub quest_id: u32,
    pub giver_entry_id: u32,
    pub giver_kind: KnowledgeEntityKind,
    pub giver_name: Option<String>,
    pub allowable_classes: u32,
    pub spawns: Vec<KnowledgeSpawn>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuestStartLocation {
    pub quest_id: u32,
    pub giver_entry_id: u32,
    pub giver_kind: KnowledgeEntityKind,
    pub giver_name: Option<String>,
    pub location: Vec3,
    pub distance: f32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestTurnIn {
    pub quest_id: u32,
    pub giver_entry_id: u32,
    pub giver_kind: KnowledgeEntityKind,
    pub giver_name: Option<String>,
    pub spawns: Vec<KnowledgeSpawn>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestItemCreatureSource {
    pub item_id: u32,
    pub creature_entries: Vec<u32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuestItemGameObjectSource {
    pub item_id: u32,
    pub gameobject_entries: Vec<u32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct EntrySpawns {
    pub entry_id: u32,
    pub spawns: Vec<KnowledgeSpawn>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct KnowledgeSpawn {
    pub map_id: u32,
    pub zone_id: u32,
    pub area_id: u32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub orientation: f32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct VendorService {
    pub entry_id: u32,
    pub can_sell: bool,
    pub can_repair: bool,
    pub can_auction: bool,
    pub spawns: Vec<KnowledgeSpawn>,
    /// Advisory base-SQL equipment offers for players below level 10. None
    /// means unknown/unresolved stock, not a confirmed empty merchant.
    #[serde(default)]
    pub gear_stock: Option<Vec<VendorGearHint>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct VendorGearHint {
    pub item_id: u32,
    pub item_class: u32,
    pub subclass: u32,
    pub inventory_type: u32,
    pub allowable_class: u32,
    pub required_level: u32,
    pub price_copper: u32,
    pub buy_count: u32,
    pub extended_cost: u32,
}

impl VendorService {
    fn supports(&self, service: VendorKind) -> bool {
        match service {
            VendorKind::Sell => self.can_sell,
            VendorKind::Repair => self.can_repair,
            VendorKind::Auction => self.can_auction,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct TrainerService {
    pub entry_id: u32,
    pub trainer_id: u32,
    pub name: Option<String>,
    pub skills: Vec<u32>,
    /// Profession spells this trainer teaches and the skill line they advance.
    /// Static mappings only identify eligible offers; live trainer lists remain authoritative.
    #[serde(default)]
    pub spell_skills: Vec<TrainerSpellSkill>,
    pub spawns: Vec<KnowledgeSpawn>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct TrainerSpellSkill {
    pub spell: u32,
    pub skill: u32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GatherNode {
    pub entry_id: u32,
    pub name: String,
    pub kind: GatheringKind,
    pub required_skill: u32,
    pub spawns: Vec<KnowledgeSpawn>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GatheringKind {
    Mining,
    Herbalism,
    Fishing,
}

#[derive(Clone, Debug, Deserialize)]
pub struct FishingItem {
    pub item_id: u32,
    pub name: String,
}

/// Static hint provenance, never a statement of live world authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestRelationSource {
    LegacyQuestCatalog,
    GeneratedWorld,
}

type ItemSources = BTreeMap<u32, Vec<(KnowledgeEntityKind, u32)>>;
type SpawnPoints = BTreeMap<(KnowledgeEntityKind, u32, u32), Vec<Vec3>>;

#[derive(Clone, Debug, Default)]
struct QuestRelations {
    sources: ItemSources,
    spawns: SpawnPoints,
    turn_ins: BTreeMap<(u32, u32), Vec<Vec3>>,
}

impl QuestRelations {
    fn source_points(&self, item: u32, map: u32) -> impl Iterator<Item = Vec3> + '_ {
        self.sources
            .get(&item)
            .into_iter()
            .flatten()
            .flat_map(move |&(kind, entry)| self.spawn_points(kind, entry, map))
    }

    fn spawn_points(
        &self,
        kind: KnowledgeEntityKind,
        entry: u32,
        map: u32,
    ) -> impl Iterator<Item = Vec3> + '_ {
        self.spawns
            .get(&(kind, entry, map))
            .into_iter()
            .flatten()
            .copied()
    }

    fn add_world_spawns(&mut self, kind: KnowledgeEntityKind, entries: &[EntrySpawns]) {
        for entry in entries {
            for spawn in &entry.spawns {
                if let Some(point) = nearest_location(spawn, spawn.map_id) {
                    self.spawns
                        .entry((kind, entry.entry_id, spawn.map_id))
                        .or_default()
                        .push(point);
                }
            }
        }
    }

    fn add_legacy_spawns(
        &mut self,
        kind: KnowledgeEntityKind,
        entries: &BTreeMap<u32, Vec<[f32; 5]>>,
    ) {
        for (&entry, spawns) in entries {
            for spawn in spawns {
                if let Some(map) = legacy_map_id(spawn[0])
                    && let Some(point) = legacy_location(spawn, map)
                {
                    self.spawns
                        .entry((kind, entry, map))
                        .or_default()
                        .push(point);
                }
            }
        }
    }

    fn from_catalog(catalog: &AzerothCoreCatalog) -> Self {
        let mut relations = Self::default();
        match catalog.quest_relation_source() {
            QuestRelationSource::GeneratedWorld => {
                let world = &catalog.world;
                for source in &world.quest_item_creature_sources {
                    relations.sources.entry(source.item_id).or_default().extend(
                        source
                            .creature_entries
                            .iter()
                            .map(|&entry| (KnowledgeEntityKind::Creature, entry)),
                    );
                }
                for source in &world.quest_item_gameobject_sources {
                    relations.sources.entry(source.item_id).or_default().extend(
                        source
                            .gameobject_entries
                            .iter()
                            .map(|&entry| (KnowledgeEntityKind::GameObject, entry)),
                    );
                }
                relations.add_world_spawns(KnowledgeEntityKind::Creature, &world.creature_spawns);
                relations
                    .add_world_spawns(KnowledgeEntityKind::GameObject, &world.gameobject_spawns);
                for giver in &world.quest_turn_ins {
                    for spawn in &giver.spawns {
                        if let Some(point) = nearest_location(spawn, spawn.map_id) {
                            relations
                                .turn_ins
                                .entry((giver.quest_id, spawn.map_id))
                                .or_default()
                                .push(point);
                        }
                    }
                }
            }
            QuestRelationSource::LegacyQuestCatalog => {
                relations.sources = catalog.item_sources.clone();
                relations
                    .add_legacy_spawns(KnowledgeEntityKind::Creature, &catalog.creature_spawns);
                relations
                    .add_legacy_spawns(KnowledgeEntityKind::GameObject, &catalog.gameobject_spawns);
                for (&quest, entries) in &catalog.quest_ends {
                    for &(kind, entry) in entries {
                        for (&(_, _, map), points) in relations
                            .spawns
                            .range((kind, entry, 0)..=(kind, entry, u32::MAX))
                        {
                            relations
                                .turn_ins
                                .entry((quest, map))
                                .or_default()
                                .extend(points);
                        }
                    }
                }
            }
        }
        for sources in relations.sources.values_mut() {
            let mut seen = BTreeSet::new();
            sources.retain(|source| seen.insert(*source));
        }
        relations
    }
}

impl AzerothCoreCatalog {
    pub fn catalog_format_version(&self) -> u32 {
        self.catalog_format_version
    }
    pub fn format_version(&self) -> u32 {
        self.format_version
    }
    pub fn world(&self) -> &WorldKnowledgeData {
        &self.world
    }
    /// Return quest giver locations on `map` within `max_distance`, nearest first.
    /// `class_id` uses 1-based WoW class IDs; unknown classes can use only
    /// quests with no class restriction.
    pub fn nearby_quest_starts(
        &self,
        map: u32,
        from: Vec3,
        class_id: Option<u8>,
        max_distance: f32,
    ) -> Vec<QuestStartLocation> {
        nearby_quest_start_locations(&self.world.quest_starts, map, from, class_id, max_distance)
    }
    pub fn provenance(&self) -> &CatalogProvenance {
        &self.provenance
    }
    pub fn unresolved_quest_action_hints(&self) -> &[QuestActionHintCandidate] {
        &self.unresolved_quest_action_hints
    }
    pub fn quest(&self, quest_id: u32) -> Option<&QuestKnowledge> {
        self.quests.get(&quest_id)
    }
    pub fn creature_name(&self, entry: u32) -> Option<&str> {
        self.creature_names.get(&entry)?.as_deref()
    }
    pub fn gameobject_name(&self, entry: u32) -> Option<&str> {
        self.gameobject_names.get(&entry)?.as_deref()
    }
    pub fn quest_relation_source(&self) -> QuestRelationSource {
        if self.world.format_version >= 3 {
            QuestRelationSource::GeneratedWorld
        } else {
            QuestRelationSource::LegacyQuestCatalog
        }
    }

    fn quest_relations(&self) -> &QuestRelations {
        self.relations
            .get_or_init(|| QuestRelations::from_catalog(self))
    }

    /// Sources whose recorded item drops are exclusively quest requirements.
    /// Fresh generated data determines positive source eligibility. A stale
    /// quest-only classification is retained only as a deny-only guard for
    /// entries absent from the fresh item-source relation.
    pub fn quest_only_gameobject_entries(&self) -> BTreeSet<u32> {
        let mut required: BTreeSet<_> = self
            .quests
            .values()
            .flat_map(|quest| quest.items.iter().map(|item| item.item))
            .collect();
        required.extend(self.world.quest_required_items.iter().flatten());
        let sources = &self.quest_relations().sources;
        let (mut quest_sources, mut ordinary_sources) =
            classify_gameobject_sources(sources, &required);
        if self.quest_relation_source() == QuestRelationSource::GeneratedWorld {
            let (legacy_quest, legacy_ordinary) =
                classify_gameobject_sources(&self.item_sources, &required);
            // Absence from current data does not prove that a formerly
            // quest-only object is an ordinary chest. Never use old entries
            // as positive item-source candidates.
            quest_sources.extend(legacy_quest.into_iter().filter(|entry| {
                !legacy_ordinary.contains(entry) && !ordinary_sources.contains(entry)
            }));
        }
        ordinary_sources.extend(self.world.gather_nodes.iter().map(|node| node.entry_id));
        quest_sources.retain(|entry| !ordinary_sources.contains(entry));
        quest_sources
    }

    pub fn item_source_entries(&self, item: u32) -> Vec<(QuestTargetKind, u32)> {
        self.quest_relations()
            .sources
            .get(&item)
            .into_iter()
            .flatten()
            .map(|&(kind, entry)| (kind.into(), entry))
            .collect()
    }
    pub fn quest_tool_entries(&self, quest: u32) -> Vec<u32> {
        self.quest_tools
            .get(&quest)
            .into_iter()
            .flatten()
            .map(|tool| tool.entry)
            .collect()
    }
    pub fn observed_control_spells_for_target(&self, entry: u32) -> &[u32] {
        self.spell_targets
            .get(&entry)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
    pub fn quest_spell_rule(
        &self,
        quest: u32,
        kind: QuestTargetKind,
        entry: u32,
    ) -> Option<&QuestSpellRule> {
        self.quest_spell_rules
            .get(&quest)?
            .iter()
            .find(|rule| QuestTargetKind::from(rule.kind) == kind && rule.entry == entry)
    }
    pub fn quest_item_use_rule(&self, quest: u32) -> Option<&QuestItemUseRule> {
        self.quest_item_use_rules.get(&quest)
    }
    pub fn nearest_spawn(
        &self,
        kind: QuestTargetKind,
        entry: u32,
        map: u32,
        from: Vec3,
    ) -> Option<Vec3> {
        nearest_point(
            self.quest_relations()
                .spawn_points(knowledge_kind(kind), entry, map),
            from,
        )
    }
    pub fn target_spawns(
        &self,
        kind: QuestTargetKind,
        entry: u32,
        map: u32,
        from: Vec3,
    ) -> Vec<Vec3> {
        ordered_points(
            self.quest_relations()
                .spawn_points(knowledge_kind(kind), entry, map),
            from,
        )
    }
    pub fn nearest_item_source(&self, item: u32, map: u32, from: Vec3) -> Option<Vec3> {
        nearest_point(self.quest_relations().source_points(item, map), from)
    }
    pub fn item_source_spawns(&self, item: u32, map: u32, from: Vec3) -> Vec<Vec3> {
        ordered_points(self.quest_relations().source_points(item, map), from)
    }
    pub fn nearest_turn_in(&self, quest: u32, map: u32, from: Vec3) -> Option<Vec3> {
        nearest_point(
            self.quest_relations()
                .turn_ins
                .get(&(quest, map))?
                .iter()
                .copied(),
            from,
        )
    }
    /// V3 did not request locations for explicit setup tools or scripted
    /// item-use targets outside ordinary quest objectives. Retain a legacy
    /// advisory hint only at these explicit call sites and only when the
    /// generated relation has no coverage for that entry on any map.
    fn explicit_spawn_points(
        &self,
        kind: KnowledgeEntityKind,
        entry: u32,
        map: u32,
    ) -> (impl Iterator<Item = Vec3> + '_, QuestRelationSource) {
        let relations = self.quest_relations();
        let legacy = self.world.format_version == 3
            && relations
                .spawns
                .range((kind, entry, 0)..=(kind, entry, u32::MAX))
                .next()
                .is_none();
        let source = if legacy {
            QuestRelationSource::LegacyQuestCatalog
        } else {
            self.quest_relation_source()
        };
        let current = relations.spawn_points(kind, entry, map);
        let fallback = legacy
            .then(|| match kind {
                KnowledgeEntityKind::Creature => self.creature_spawns.get(&entry),
                KnowledgeEntityKind::GameObject => self.gameobject_spawns.get(&entry),
            })
            .flatten()
            .into_iter()
            .flatten()
            .filter_map(move |spawn| legacy_location(spawn, map));
        (current.chain(fallback), source)
    }

    pub fn nearest_quest_tool_hint(
        &self,
        quest: u32,
        map: u32,
        from: Vec3,
    ) -> Option<(Vec3, QuestRelationSource)> {
        closest_by_distance(self.quest_tools.get(&quest)?.iter().flat_map(|tool| {
            let (points, source) =
                self.explicit_spawn_points(KnowledgeEntityKind::GameObject, tool.entry, map);
            points.filter_map(move |point| {
                Yards::between(from, point).map(|distance| (distance.0, (point, source)))
            })
        }))
    }

    pub fn nearest_quest_tool(&self, quest: u32, map: u32, from: Vec3) -> Option<Vec3> {
        self.nearest_quest_tool_hint(quest, map, from)
            .map(|(point, _)| point)
    }

    /// Only an explicit scoped item-use rule can request this advisory
    /// compatibility location. Generic target and item source queries never
    /// consult stale generated-world relations.
    pub fn scripted_item_target_spawns(
        &self,
        quest: u32,
        map: u32,
        from: Vec3,
    ) -> Option<(Vec<Vec3>, QuestRelationSource)> {
        let rule = self.quest_item_use_rule(quest)?;
        let (points, source) = self.explicit_spawn_points(rule.kind, rule.entry, map);
        Some((ordered_points(points, from), source))
    }

    pub fn nearest_vendor(&self, service: VendorKind, map: u32, from: Vec3) -> Option<(u32, Vec3)> {
        self.nearest_vendor_with_services(&[service], map, from)
    }

    pub fn nearest_vendor_with_services(
        &self,
        services: &[VendorKind],
        map: u32,
        from: Vec3,
    ) -> Option<(u32, Vec3)> {
        self.nearest_vendor_with_services_if(services, map, from, |_, _| true)
    }

    pub fn nearest_vendor_with_services_if(
        &self,
        services: &[VendorKind],
        map: u32,
        from: Vec3,
        eligible: impl Fn(u32, Vec3) -> bool,
    ) -> Option<(u32, Vec3)> {
        closest_by_distance(
            self.world
                .vendor_services
                .iter()
                .filter(|vendor| services.iter().all(|&service| vendor.supports(service)))
                .flat_map(|vendor| {
                    vendor
                        .spawns
                        .iter()
                        .map(move |spawn| (vendor.entry_id, spawn))
                })
                .filter_map(|(entry, spawn)| {
                    let point = nearest_location(spawn, map)?;
                    eligible(entry, point).then_some((from.distance(point), (entry, point)))
                }),
        )
    }
    pub fn vendor_gear_stock(&self, entry_id: u32) -> Option<&[VendorGearHint]> {
        self.world
            .vendor_services
            .iter()
            .find(|vendor| vendor.entry_id == entry_id && vendor.can_sell)?
            .gear_stock
            .as_deref()
    }

    pub fn vendor_offers_service(&self, entry_id: u32, service: VendorKind) -> bool {
        self.vendor_offers_services(entry_id, &[service])
    }

    pub fn vendor_offers_services(&self, entry_id: u32, services: &[VendorKind]) -> bool {
        self.world.vendor_services.iter().any(|vendor| {
            vendor.entry_id == entry_id && services.iter().all(|&service| vendor.supports(service))
        })
    }
    pub fn nearest_profession_trainer(
        &self,
        skill: u32,
        map: u32,
        from: Vec3,
    ) -> Option<(u32, Vec3)> {
        nearest_spawn_candidate(
            self.world
                .trainer_services
                .iter()
                .filter(|trainer| trainer.skills.contains(&skill))
                .flat_map(|trainer| {
                    trainer
                        .spawns
                        .iter()
                        .map(move |spawn| (trainer.entry_id, spawn))
                }),
            map,
            from,
        )
    }
    pub fn profession_skill_for_trainer_spell(&self, entry: u32, spell: u32) -> Option<u32> {
        self.world
            .trainer_services
            .iter()
            .find(|trainer| trainer.entry_id == entry)?
            .spell_skills
            .iter()
            .find(|mapping| mapping.spell == spell)
            .map(|mapping| mapping.skill)
    }
    pub fn nearest_gather_node(
        &self,
        kind: GatheringKind,
        map: u32,
        from: Vec3,
    ) -> Option<(&GatherNode, Vec3)> {
        nearest_spawn_candidate(
            self.world
                .gather_nodes
                .iter()
                .filter(|node| node.kind == kind)
                .flat_map(|node| node.spawns.iter().map(move |spawn| (node, spawn))),
            map,
            from,
        )
    }
}

fn nearby_quest_start_locations(
    starts: &[QuestStart],
    map: u32,
    from: Vec3,
    class_id: Option<u8>,
    max_distance: f32,
) -> Vec<QuestStartLocation> {
    if !from.is_finite() || !max_distance.is_finite() || max_distance < 0.0 {
        return Vec::new();
    }
    let class_allowed = |mask: u32| {
        mask == 0
            || class_id
                .filter(|id| (1..=32).contains(id))
                .is_some_and(|id| mask & (1u32 << (id - 1)) != 0)
    };
    let mut locations = starts
        .iter()
        .filter(|start| class_allowed(start.allowable_classes))
        .flat_map(|start| {
            start.spawns.iter().filter_map(move |spawn| {
                if spawn.map_id != map {
                    return None;
                }
                let location = Vec3::new(spawn.x, spawn.y, spawn.z);
                let Yards(distance) = Yards::between(from, location)?;
                (distance <= max_distance).then(|| QuestStartLocation {
                    quest_id: start.quest_id,
                    giver_entry_id: start.giver_entry_id,
                    giver_kind: start.giver_kind,
                    giver_name: start.giver_name.clone(),
                    location,
                    distance,
                })
            })
        })
        .collect::<Vec<_>>();
    locations.sort_by(|a, b| {
        a.distance
            .total_cmp(&b.distance)
            .then_with(|| a.quest_id.cmp(&b.quest_id))
            .then_with(|| a.giver_entry_id.cmp(&b.giver_entry_id))
    });
    locations
}

fn closest_by_distance<T>(candidates: impl IntoIterator<Item = (f32, T)>) -> Option<T> {
    candidates
        .into_iter()
        .filter(|(distance, _)| distance.is_finite())
        .min_by(|left, right| left.0.total_cmp(&right.0))
        .map(|(_, candidate)| candidate)
}

fn nearest_spawn_candidate<'a, T>(
    spawns: impl IntoIterator<Item = (T, &'a KnowledgeSpawn)>,
    map: u32,
    from: Vec3,
) -> Option<(T, Vec3)> {
    closest_by_distance(spawns.into_iter().filter_map(|(candidate, spawn)| {
        nearest_location(spawn, map).map(|point| (from.distance(point), (candidate, point)))
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VendorKind {
    Sell,
    Repair,
    Auction,
}

pub(super) fn legacy_map_id(value: f32) -> Option<u32> {
    (value.is_finite()
        && value >= 0.0
        && f64::from(value) <= f64::from(u32::MAX)
        && value.fract() == 0.0)
        .then_some(value as u32)
}

fn knowledge_kind(kind: QuestTargetKind) -> KnowledgeEntityKind {
    match kind {
        QuestTargetKind::Creature => KnowledgeEntityKind::Creature,
        QuestTargetKind::GameObject => KnowledgeEntityKind::GameObject,
    }
}

fn classify_gameobject_sources(
    sources: &ItemSources,
    required: &BTreeSet<u32>,
) -> (BTreeSet<u32>, BTreeSet<u32>) {
    let mut quest = BTreeSet::new();
    let mut ordinary = BTreeSet::new();
    for (&item, entries) in sources {
        let target = if required.contains(&item) {
            &mut quest
        } else {
            &mut ordinary
        };
        target.extend(entries.iter().filter_map(|&(kind, entry)| {
            (kind == KnowledgeEntityKind::GameObject).then_some(entry)
        }));
    }
    (quest, ordinary)
}

fn legacy_location(spawn: &[f32; 5], map: u32) -> Option<Vec3> {
    if legacy_map_id(spawn[0]) != Some(map) {
        return None;
    }
    let point = Vec3::new(spawn[1], spawn[2], spawn[3]);
    point.is_finite().then_some(point)
}

#[cfg(test)]
fn ordered_spawns<'a>(
    spawns: impl IntoIterator<Item = &'a [f32; 5]>,
    map: u32,
    from: Vec3,
) -> Vec<Vec3> {
    ordered_points(
        spawns
            .into_iter()
            .filter_map(|spawn| legacy_location(spawn, map)),
        from,
    )
}

fn nearest_point(points: impl IntoIterator<Item = Vec3>, from: Vec3) -> Option<Vec3> {
    closest_by_distance(
        points
            .into_iter()
            .filter_map(|point| Yards::between(from, point).map(|distance| (distance.0, point))),
    )
}

fn ordered_points(points: impl IntoIterator<Item = Vec3>, from: Vec3) -> Vec<Vec3> {
    let mut seen = BTreeSet::new();
    let mut points: Vec<_> = points
        .into_iter()
        .filter_map(|point| {
            let distance = Yards::between(from, point)?.0;
            let key = [point.x, point.y, point.z]
                .map(|axis| if axis == 0.0 { 0 } else { axis.to_bits() });
            seen.insert(key).then_some((distance, point))
        })
        .collect();
    // Stable sort preserves the original source order for equal distances.
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    points.into_iter().map(|(_, point)| point).collect()
}

fn nearest_location(spawn: &KnowledgeSpawn, map: u32) -> Option<Vec3> {
    if spawn.map_id != map {
        return None;
    }
    let point = Vec3::new(spawn.x, spawn.y, spawn.z);
    point.is_finite().then_some(point)
}

pub fn load_azerothcore_catalog(path: impl AsRef<Path>) -> anyhow::Result<AzerothCoreCatalog> {
    let catalog: AzerothCoreCatalog = serde_json::from_slice(&fs::read(path)?)?;
    super::validation::validate_azerothcore_catalog(&catalog).map_err(anyhow::Error::msg)?;
    Ok(catalog)
}

static EMBEDDED: OnceLock<AzerothCoreCatalog> = OnceLock::new();
pub fn embedded_azerothcore_catalog() -> &'static AzerothCoreCatalog {
    EMBEDDED.get_or_init(|| {
        let catalog: AzerothCoreCatalog = serde_json::from_str(super::azerothcore_catalog_json())
            .expect("embedded AzerothCore catalog JSON must parse against the typed schema");
        super::validation::validate_azerothcore_catalog(&catalog)
            .expect("embedded AzerothCore catalog must pass validation");
        catalog
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quest_start(quest_id: u32, allowable_classes: u32, map_id: u32, x: f32) -> QuestStart {
        QuestStart {
            quest_id,
            giver_entry_id: quest_id + 100,
            giver_kind: KnowledgeEntityKind::Creature,
            giver_name: Some(format!("giver-{quest_id}")),
            allowable_classes,
            spawns: vec![KnowledgeSpawn {
                map_id,
                zone_id: 0,
                area_id: 0,
                x,
                y: 0.0,
                z: 0.0,
                orientation: 0.0,
            }],
        }
    }

    fn spawn(map_id: u32, x: f32) -> KnowledgeSpawn {
        KnowledgeSpawn {
            map_id,
            zone_id: 0,
            area_id: 0,
            x,
            y: 0.0,
            z: 0.0,
            orientation: 0.0,
        }
    }

    fn relation_fixture(version: u32) -> AzerothCoreCatalog {
        let valid_hash = "a".repeat(64);
        let source = serde_json::json!({
            "project":"fixture", "quest_spell_rule_generator":"fixture", "quest_spell_inputs":{}
        });
        let world_source = serde_json::json!({
            "project":"fixture", "source_layout":"fixture", "generator":{"name":"fixture","schema_version":1},
            "files":{}, "gather_lock_source":{"name":"fixture","sha256":valid_hash}, "trainer_skill_sources":{}
        });
        let position = |map, x, y| {
            serde_json::json!({
                "map_id":map,"zone_id":0,"area_id":0,"x":x,"y":y,"z":0,"orientation":0
            })
        };
        serde_json::from_value(serde_json::json!({
            "catalog_format_version":1,"format_version":5,"source":source,
            "provenance":{"project":"fixture","quest_catalog":source,"world_data":world_source,
                "inherited_quest_catalog_sha256":valid_hash,"note":"synthetic"},
            "quests":{
                "1":{"title":"fixture","targets":[{"kind":"creature","entry":15,"required":1,"text":"fixture"}],"items":[{"item":10,"required":1},{"item":11,"required":1}]},
                "2":{"title":"removed","targets":[],"items":[]}
            },
            "quest_ends":{"1":[["creature",1]],"2":[["creature",1]]},
            "item_sources":{"10":[["gameobject",1]],"11":[["gameobject",3]]},
            "creature_spawns":{"1":[[0,1,0,0,0]],"70":[[0,70,0,0,0]]},
            "gameobject_spawns":{"1":[[0,1,0,0,0]],"2":[[0,2,0,0,0]],"3":[[0,3,0,0,0]],
                "7":[[0,7,0,0,0]],"8":[[0,8,0,0,0]]},
            "quest_tools":{"1":[{"entry":7}],"2":[{"entry":8}]},
            "quest_item_use_rules":{"1":{"kind":"creature","entry":70,"objective_entry":15,"item":10,"spell":1,"count":1,"name":"fixture"}},
            "world":{
                "format_version":version,"source":world_source,
                "quest_required_items":(version == 4).then_some([10,12]),
                "quest_item_creature_sources":[{"item_id":10,"creature_entries":[2]}],
                "quest_item_gameobject_sources":[{"item_id":10,"gameobject_entries":[2]},
                    {"item_id":12,"gameobject_entries":[4,5]},{"item_id":99,"gameobject_entries":[5]}],
                "creature_spawns":[{"entry_id":2,"spawns":[position(0,20,0.0)]}],
                "gameobject_spawns":[{"entry_id":2,"spawns":[position(0,20,-0.0),position(0,5,0.0)]},
                    {"entry_id":8,"spawns":[position(1,80,0.0)]}],
                "quest_turn_ins":[{"quest_id":1,"giver_entry_id":9,"giver_kind":"creature","spawns":[position(0,90,0.0)]}]
            }
        })).unwrap()
    }

    #[test]
    fn generated_relations_replace_old_positive_sources_spawns_and_ends() {
        for version in [3, 4] {
            let catalog = relation_fixture(version);
            super::super::validation::validate_azerothcore_catalog(&catalog).unwrap();
            let origin = Vec3::default();
            assert_eq!(
                catalog.quest_relation_source(),
                QuestRelationSource::GeneratedWorld
            );
            assert_eq!(
                catalog.item_source_entries(10),
                vec![
                    (QuestTargetKind::Creature, 2),
                    (QuestTargetKind::GameObject, 2)
                ]
            );
            assert!(catalog.item_source_entries(11).is_empty());
            assert!(catalog.item_source_spawns(11, 0, origin).is_empty());
            assert_eq!(
                catalog.item_source_spawns(10, 0, origin),
                vec![Vec3::new(5., 0., 0.), Vec3::new(20., 0., 0.)]
            );
            assert_eq!(
                catalog.nearest_item_source(10, 0, origin),
                Some(Vec3::new(5., 0., 0.))
            );
            assert!(
                catalog
                    .target_spawns(QuestTargetKind::GameObject, 1, 0, origin)
                    .is_empty()
            );
            assert_eq!(
                catalog.nearest_spawn(QuestTargetKind::GameObject, 2, 0, origin),
                Some(Vec3::new(5., 0., 0.))
            );
            assert_eq!(
                catalog.nearest_turn_in(1, 0, origin),
                Some(Vec3::new(90., 0., 0.))
            );
            assert_eq!(catalog.nearest_turn_in(2, 0, origin), None);
            // Legacy absent entries are deny-only, current mixed ordinary
            // drops are not quest-only, and new required items are retained.
            assert_eq!(
                catalog.quest_only_gameobject_entries(),
                if version == 4 {
                    BTreeSet::from([1, 2, 3, 4])
                } else {
                    BTreeSet::from([1, 2, 3])
                }
            );
        }
    }

    #[test]
    fn authored_tool_fallback_is_bounded_to_v3_missing_coverage() {
        let origin = Vec3::default();
        let v3 = relation_fixture(3);
        assert_eq!(
            v3.nearest_quest_tool(1, 0, origin),
            Some(Vec3::new(7., 0., 0.))
        );
        assert_eq!(v3.nearest_quest_tool(2, 0, origin), None);
        assert_eq!(
            v3.nearest_quest_tool(2, 1, origin),
            Some(Vec3::new(80., 0., 0.))
        );
        assert!(
            v3.target_spawns(QuestTargetKind::GameObject, 7, 0, origin)
                .is_empty()
        );
        let v4 = relation_fixture(4);
        assert_eq!(v4.quest_tool_entries(1), vec![7]);
        assert_eq!(v4.nearest_quest_tool(1, 0, origin), None);
        assert_eq!(
            v4.nearest_quest_tool(2, 1, origin),
            Some(Vec3::new(80., 0., 0.))
        );
        let legacy = relation_fixture(2);
        assert_eq!(
            legacy.quest_relation_source(),
            QuestRelationSource::LegacyQuestCatalog
        );
        assert_eq!(
            legacy.item_source_entries(10),
            vec![(QuestTargetKind::GameObject, 1)]
        );
        assert_eq!(
            legacy.nearest_turn_in(2, 0, origin),
            Some(Vec3::new(1., 0., 0.))
        );
        assert_eq!(
            legacy.nearest_quest_tool(1, 0, origin),
            Some(Vec3::new(7., 0., 0.))
        );
    }

    #[test]
    fn scripted_item_targets_keep_explicit_v3_advisory_location_only() {
        let origin = Vec3::default();
        let v3 = relation_fixture(3);
        assert_eq!(
            v3.scripted_item_target_spawns(1, 0, origin),
            Some((
                vec![Vec3::new(70., 0., 0.)],
                QuestRelationSource::LegacyQuestCatalog
            ))
        );
        assert!(
            v3.target_spawns(QuestTargetKind::Creature, 70, 0, origin)
                .is_empty()
        );
        assert_eq!(
            v3.nearest_quest_tool_hint(1, 0, origin),
            Some((
                Vec3::new(7., 0., 0.),
                QuestRelationSource::LegacyQuestCatalog
            ))
        );
        let v4 = relation_fixture(4);
        assert!(v4.scripted_item_target_spawns(2, 0, origin).is_none());
        assert_eq!(
            v4.scripted_item_target_spawns(1, 0, origin),
            Some((Vec::new(), QuestRelationSource::GeneratedWorld))
        );
        let mut fresh = relation_fixture(4);
        fresh.world.creature_spawns.push(EntrySpawns {
            entry_id: 70,
            spawns: vec![spawn(0, 71.)],
        });
        assert_eq!(
            fresh.scripted_item_target_spawns(1, 0, origin),
            Some((
                vec![Vec3::new(71., 0., 0.)],
                QuestRelationSource::GeneratedWorld
            ))
        );
    }

    #[test]
    fn generated_v4_requires_matching_provenance_and_item_coverage() {
        let mut catalog = relation_fixture(4);
        catalog.world.quest_required_items = None;
        assert!(super::super::validation::validate_azerothcore_catalog(&catalog).is_err());
        let mut catalog = relation_fixture(4);
        catalog.world.source.project = "mismatched".into();
        assert!(super::super::validation::validate_azerothcore_catalog(&catalog).is_err());
        let mut catalog = relation_fixture(4);
        catalog.provenance.inherited_quest_catalog_sha256 = None;
        assert!(super::super::validation::validate_azerothcore_catalog(&catalog).is_err());
    }

    #[test]
    fn ordered_points_deduplicate_large_signed_zero_fixture_and_preserve_ties() {
        let points = (0..10_000).map(|n| {
            Vec3::new(
                (n % 100) as f32,
                if (n / 100) % 2 == 0 { -0.0 } else { 0.0 },
                0.0,
            )
        });
        let ordered = ordered_points(points, Vec3::default());
        assert_eq!(ordered.len(), 100);
        assert_eq!(ordered.last(), Some(&Vec3::new(99., 0., 0.)));
        assert_eq!(
            ordered_points(
                [
                    Vec3::new(1., 0., 0.),
                    Vec3::new(-1., 0., 0.),
                    Vec3::new(f32::NAN, 0., 0.)
                ],
                Vec3::default()
            ),
            [Vec3::new(1., 0., 0.), Vec3::new(-1., 0., 0.)]
        );
    }

    #[test]
    fn malformed_map_ids_and_nonfinite_distances_do_not_select_spawns() {
        let fractional = [0.5, 3.0, 0.0, 0.0, 0.0];
        let outside_u32 = [u32::MAX as f32, 9.0, 0.0, 0.0, 0.0];
        let map_zero = [0.0, 8.0, 0.0, 0.0, 0.0];
        let from = Vec3::default();
        assert_eq!(
            ordered_spawns([&fractional, &map_zero], 0, from),
            vec![Vec3::new(8.0, 0.0, 0.0)]
        );
        assert!(ordered_spawns([&outside_u32], u32::MAX, from).is_empty());
        let invalid_origin = Vec3::new(f32::NAN, 0.0, 0.0);
        assert!(ordered_spawns([&map_zero], 0, invalid_origin).is_empty());
        assert!(nearest_spawn_candidate([(1, &spawn(0, 8.0))], 0, invalid_origin).is_none());
    }

    #[test]
    fn spawn_candidates_are_nearest_first_and_unique() {
        let origin = Vec3::new(0.0, 0.0, 0.0);
        let spawns = [
            [1.0, 9.0, 0.0, 0.0, 0.0],
            [1.0, 2.0, 0.0, 0.0, 0.0],
            [1.0, 2.0, 0.0, 0.0, 0.0],
            [2.0, 1.0, 0.0, 0.0, 0.0],
        ];
        let candidates = ordered_spawns(spawns.iter(), 1, origin);
        assert_eq!(
            candidates,
            vec![Vec3::new(2.0, 0.0, 0.0), Vec3::new(9.0, 0.0, 0.0)]
        );
    }

    #[test]
    fn quest_starts_filter_by_class_map_and_horizon_then_sort_nearest_first() {
        let starts = [
            quest_start(1, 1 << 2, 1, 8.0), // class 3
            quest_start(2, 1 << 1, 1, 2.0), // class 2
            quest_start(3, 0, 2, 1.0),      // other map
            quest_start(4, 0, 1, 5.0),      // unrestricted
            quest_start(5, 1 << 2, 1, 11.0),
        ];
        let found = nearby_quest_start_locations(&starts, 1, Vec3::default(), Some(3), 10.0);
        assert_eq!(
            found.iter().map(|start| start.quest_id).collect::<Vec<_>>(),
            vec![4, 1]
        );
        assert_eq!(found[0].giver_entry_id, 104);
        assert_eq!(found[0].location, Vec3::new(5.0, 0.0, 0.0));
    }

    #[test]
    fn unknown_class_only_matches_unrestricted_starters_and_bad_horizons_match_none() {
        let starts = [quest_start(1, 1, 1, 1.0), quest_start(2, 0, 1, 2.0)];
        let found = nearby_quest_start_locations(&starts, 1, Vec3::default(), None, 10.0);
        assert_eq!(
            found.iter().map(|start| start.quest_id).collect::<Vec<_>>(),
            vec![2]
        );
        assert!(
            nearby_quest_start_locations(&starts, 1, Vec3::default(), Some(1), f32::NAN).is_empty()
        );
    }

    #[test]
    fn nearest_spawn_candidate_uses_the_closest_spawn_on_the_requested_map() {
        let spawns = [spawn(2, 1.0), spawn(1, 8.0), spawn(1, 3.0)];
        let candidates = [(20, &spawns[0]), (10, &spawns[1]), (30, &spawns[2])];

        assert_eq!(
            nearest_spawn_candidate(candidates, 1, Vec3::default()),
            Some((30, Vec3::new(3.0, 0.0, 0.0)))
        );
    }

    #[test]
    fn embedded_catalog_retains_exact_profession_trainer_spell_mappings() {
        let catalog = embedded_azerothcore_catalog();
        let trainer = catalog
            .world()
            .trainer_services
            .iter()
            .find(|trainer| !trainer.spell_skills.is_empty())
            .expect("generated profession trainer spell mapping");
        let mapping = &trainer.spell_skills[0];
        assert_eq!(
            catalog.profession_skill_for_trainer_spell(trainer.entry_id, mapping.spell),
            Some(mapping.skill)
        );
        assert_eq!(
            catalog.profession_skill_for_trainer_spell(trainer.entry_id, u32::MAX),
            None
        );
    }

    #[test]
    fn catalog_vendor_service_lookup_matches_each_generated_capability() {
        let catalog = embedded_azerothcore_catalog();
        for vendor in &catalog.world().vendor_services {
            for (service, expected) in [
                (VendorKind::Sell, vendor.can_sell),
                (VendorKind::Repair, vendor.can_repair),
                (VendorKind::Auction, vendor.can_auction),
            ] {
                assert_eq!(
                    catalog.vendor_offers_service(vendor.entry_id, service),
                    expected
                );
            }
        }
        for service in [VendorKind::Sell, VendorKind::Repair, VendorKind::Auction] {
            assert!(!catalog.vendor_offers_service(u32::MAX, service));
        }
    }
}
