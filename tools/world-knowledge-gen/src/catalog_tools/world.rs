use super::*;
use serde_json::{Map, Value, json};
use std::process::{Command, Stdio};

const SQL_LAYOUT: &str = "data/sql/base/db_world";
const REQUIRED: &[&str] = &[
    "creature_queststarter",
    "creature_questender",
    "gameobject_queststarter",
    "gameobject_questender",
    "creature_template",
    "creature",
    "creature_loot_template",
    "quest_template",
    "quest_template_addon",
    "gameobject",
    "gameobject_template",
    "gameobject_loot_template",
    "fishing_loot_template",
    "reference_loot_template",
    "item_template",
    "creature_default_trainer",
    "trainer",
    "trainer_spell",
];
const SKILLS: &[i64] = &[
    129, 164, 165, 171, 182, 185, 186, 197, 202, 333, 356, 393, 755, 773,
];
const SPAWN: [&str; 7] = [
    "map",
    "zoneId",
    "areaId",
    "position_x",
    "position_y",
    "position_z",
    "orientation",
];
type Set = BTreeSet<i64>;
type Relation = BTreeMap<i64, Set>;
type LootRows = BTreeMap<i64, (Set, Set)>;
type Spawns = BTreeMap<i64, Vec<Spawn>>;
type SpawnKey = (i64, i64, [u64; 4]);

struct WorldSql(PathBuf);
impl WorldSql {
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(format!("{name}.sql"))
    }
    fn rows<const N: usize>(
        &self,
        name: &str,
        columns: [&str; N],
        f: impl FnMut([Option<&str>; N]) -> Result<()>,
    ) -> Result<()> {
        schema_rows(&self.path(name), columns, f)
    }
    fn pairs(
        &self,
        name: &str,
        columns: [&str; 2],
        mut f: impl FnMut(i64, i64) -> Result<()>,
    ) -> Result<()> {
        self.rows(name, columns, |[a, b]| f(integer(a)?, integer(b)?))
    }
}

#[derive(Clone)]
struct Spawn {
    map: i64,
    zone: i64,
    area: i64,
    xyzf: [f64; 4],
}
impl Spawn {
    fn parse(fields: &[Option<&str>]) -> Result<Self> {
        let parse = |field: Option<&str>| -> Result<f64> {
            let value: f64 = field
                .filter(|s| !s.is_empty())
                .unwrap_or("0")
                .trim()
                .parse()?;
            ensure!(value.is_finite(), "non-finite spawn coordinate");
            Ok(value)
        };
        Ok(Self {
            map: integer(fields[0])?,
            zone: integer(fields[1])?,
            area: integer(fields[2])?,
            xyzf: [
                parse(fields[3])?,
                parse(fields[4])?,
                parse(fields[5])?,
                parse(fields[6])?,
            ],
        })
    }
    fn value(&self) -> Value {
        json!({"map_id":self.map,"zone_id":self.zone,"area_id":self.area,
            "x":self.xyzf[0],"y":self.xyzf[1],"z":self.xyzf[2],"orientation":self.xyzf[3]})
    }
    fn insert(self, entry: i64, seen: &mut BTreeSet<SpawnKey>, out: &mut Spawns) {
        let bits = self.xyzf.map(|f| if f == 0.0 { 0 } else { f.to_bits() });
        if seen.insert((entry, self.map, bits)) {
            out.entry(entry).or_default().push(self);
        }
    }
    fn sorted(spawns: &mut Spawns) {
        for values in spawns.values_mut() {
            values.sort_by(|a, b| {
                a.map.cmp(&b.map).then_with(|| {
                    for i in 0..3 {
                        let order = a.xyzf[i].partial_cmp(&b.xyzf[i]).unwrap();
                        if !order.is_eq() {
                            return order;
                        }
                    }
                    std::cmp::Ordering::Equal
                })
            });
        }
    }
}
fn spawn_values(spawns: &Spawns, entry: i64) -> Vec<Value> {
    spawns
        .get(&entry)
        .into_iter()
        .flatten()
        .map(Spawn::value)
        .collect()
}
fn sql_relations(sql: &WorldSql, table: &str) -> Result<(Relation, Set)> {
    let mut rel = Relation::new();
    let mut entries = Set::new();
    sql.pairs(table, ["id", "quest"], |entry, quest| {
        if entry != 0 && quest != 0 {
            rel.entry(quest).or_default().insert(entry);
            entries.insert(entry);
        }
        Ok(())
    })?;
    Ok((rel, entries))
}
fn loot_rows(sql: &WorldSql, table: &str) -> Result<LootRows> {
    let mut rel = LootRows::new();
    sql.rows(
        table,
        ["Entry", "Item", "Reference"],
        |[id, item, reference]| {
            let (id, item, reference) = (integer(id)?, integer(item)?, integer(reference)?);
            if id != 0 {
                let (direct, refs) = rel.entry(id).or_default();
                if reference != 0 {
                    refs.insert(reference);
                } else if item != 0 {
                    direct.insert(item);
                }
            }
            Ok(())
        },
    )?;
    Ok(rel)
}
fn resolve(mut direct: Set, refs: &Set, ref_rows: &LootRows) -> Set {
    let mut seen = Set::new();
    let mut pending: Vec<_> = refs.iter().copied().collect();
    while let Some(id) = pending.pop() {
        if id != 0
            && seen.insert(id)
            && let Some((items, more)) = ref_rows.get(&id)
        {
            direct.extend(items);
            pending.extend(more);
        }
    }
    direct
}
fn item_sources(rows: LootRows, ref_rows: &LootRows, objects: &Relation) -> Relation {
    let mut sources = Relation::new();
    for (loot_id, (direct, refs)) in rows {
        let Some(entries) = objects.get(&loot_id) else {
            continue;
        };
        for item in resolve(direct, &refs, ref_rows) {
            sources.entry(item).or_default().extend(entries);
        }
    }
    sources
}

fn dbc_path(root: &Path, alternate: Option<&Path>, name: &str) -> Result<PathBuf> {
    alternate
        .into_iter()
        .map(|dir| dir.join(name))
        .chain([
            root.join("dbc").join(name),
            root.join("data/dbc").join(name),
        ])
        .find(|p| p.is_file())
        .with_context(|| format!("missing {name}; pass --dbc-dir /path/to/dbc"))
}
fn table_dbc(path: &Path) -> Result<crate::dbc::WdbcFile> {
    crate::dbc::read_wdbc(
        path,
        crate::dbc::ReadOptions {
            minimum_fields: 1,
            require_exact_record_size: true,
            string_block_policy: crate::dbc::StringBlockPolicy::Within,
            ..Default::default()
        },
    )
}
fn skill_catalog(skill: &Path, spell: &Path) -> Result<BTreeMap<i64, i64>> {
    let mut map = BTreeMap::new();
    for row in table_dbc(skill)?.integer_rows(None)? {
        if let [_, skill, spell, ..] = row.as_slice()
            && *spell != 0
            && SKILLS.contains(&i64::from(*skill))
        {
            map.insert(i64::from(*spell), i64::from(*skill));
        }
    }
    for row in table_dbc(spell)?.integer_rows(None)? {
        if row.len() >= 113 && row[0] != 0 {
            for effect in 0..3 {
                let skill = i64::from(row[110 + effect]);
                if row[71 + effect] == 44 && SKILLS.contains(&skill) {
                    map.insert(i64::from(row[0]), skill);
                }
            }
        }
    }
    Ok(map)
}

type LockKinds = BTreeMap<i64, (&'static str, i64)>;

fn lock_kinds(root: &Path, dbc: Option<&Path>, sql: Option<&Path>) -> Result<(LockKinds, PathBuf)> {
    let mut kinds = BTreeMap::new();
    let mut row_count = 0;
    let mut collect = |fields: [i64; 25]| {
        row_count += 1;
        if fields[0] == 0 {
            return;
        }
        for i in 0..8 {
            if fields[1 + i] == 2 {
                let kind = match fields[9 + i] {
                    2 => "herbalism",
                    3 => "mining",
                    19 => "fishing",
                    _ => continue,
                };
                kinds.insert(fields[0], (kind, fields[17 + i]));
                break;
            }
        }
    };
    if let Some(path) = sql {
        let schema = schema(path)?;
        let names = std::array::from_fn::<_, 25, _>(|i| match i {
            0 => "id".to_owned(),
            1..=8 => format!("type{i}"),
            9..=16 => format!("index{}", i - 8),
            _ => format!("skill{}", i - 16),
        });
        let mut resolved = [""; 25];
        for (i, name) in names.iter().enumerate() {
            resolved[i] = schema
                .iter()
                .rev()
                .find(|column| column.to_ascii_lowercase().replace('_', "") == *name)
                .with_context(|| {
                    format!("{} missing expected lock column {name}", path.display())
                })?;
        }
        schema_rows(path, resolved, |row| {
            let mut fields = [0; 25];
            for (dst, src) in fields.iter_mut().zip(row) {
                *dst = integer(src)?;
            }
            collect(fields);
            Ok(())
        })?;
        // Release the capture only when using the SQL data; the DBC branch builds from scratch.
        if row_count != 0 {
            return Ok((kinds, path.to_owned()));
        }
    }
    let path = dbc_path(root, dbc, "Lock.dbc")?;
    let dbc = crate::dbc::read_wdbc(
        &path,
        crate::dbc::ReadOptions {
            minimum_fields: 33,
            minimum_record_bytes: Some(132),
            validate_field_extent: false,
            string_block_policy: crate::dbc::StringBlockPolicy::Within,
            ..Default::default()
        },
    )?;
    let mut kinds = BTreeMap::new();
    for row in dbc.integer_rows(Some(33))? {
        if row[0] == 0 {
            continue;
        }
        for i in 0..8 {
            if row[1 + i] != 2 {
                continue;
            }
            let kind = match row[9 + i] {
                2 => "herbalism",
                3 => "mining",
                19 => "fishing",
                _ => continue,
            };
            kinds.insert(i64::from(row[0]), (kind, i64::from(row[17 + i])));
            break;
        }
    }
    Ok((kinds, path))
}

fn revision(root: &Path) -> Option<String> {
    if !root.join(".git").exists() {
        return None;
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "HEAD"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

// Low-level advisory vendor equipment, never an authoritative quote. An
// unresolved item/reference makes the vendor's stock unknown, not empty.
fn gear_stock_hints(sql: &WorldSql) -> Result<BTreeMap<i64, Vec<Value>>> {
    if !sql.path("npc_vendor").is_file() {
        return Ok(BTreeMap::new());
    }
    let mut known = Set::new();
    let mut templates = BTreeMap::new();
    sql.rows("item_template", ["entry", "class", "subclass", "InventoryType", "AllowableClass", "RequiredLevel", "BuyPrice", "BuyCount"], |r| {
        let item = integer(r[0])?;
        if item <= 0 { return Ok(()); }
        known.insert(item);
        let (class, subclass, inventory, mask, level, price, count) = (integer(r[1])?, integer(r[2])?, integer(r[3])?, integer(r[4])?, integer(r[5])?, integer(r[6])?, integer(r[7])?);
        if matches!(class, 2 | 4) && inventory > 0 && (0..10).contains(&level) && (0..=i64::from(u32::MAX)).contains(&price) && count > 0 {
            templates.insert(item, json!({"item_id":item,"item_class":class,"subclass":subclass,"inventory_type":inventory,"allowable_class":mask as u32,"required_level":level,"price_copper":price,"buy_count":count}));
        }
        Ok(())
    })?;
    let mut offers: BTreeMap<i64, BTreeMap<(i64, i64), Value>> = BTreeMap::new();
    let mut unknown = Set::new();
    sql.rows("npc_vendor", ["entry", "item", "ExtendedCost"], |r| {
        let (vendor, item, cost) = (integer(r[0])?, integer(r[1])?, integer(r[2])?);
        if vendor <= 0 {
            return Ok(());
        }
        if item <= 0 || !known.contains(&item) {
            unknown.insert(vendor);
            return Ok(());
        }
        let rows = offers.entry(vendor).or_default();
        if let Some(template) = templates.get(&item) {
            let mut hint = template.clone();
            hint["extended_cost"] = json!(cost);
            rows.insert((item, cost), hint);
        }
        Ok(())
    })?;
    Ok(offers
        .into_iter()
        .filter(|(vendor, _)| !unknown.contains(vendor))
        .map(|(vendor, rows)| (vendor, rows.into_values().collect()))
        .collect())
}

pub(super) fn build(root: &Path, dbc: Option<&Path>) -> Result<Value> {
    build_with_explicit_targets(root, dbc, None)
}

fn build_with_explicit_targets(
    root: &Path,
    dbc: Option<&Path>,
    explicit: Option<&ExplicitSpawnTargets>,
) -> Result<Value> {
    let sql = WorldSql(root.join(SQL_LAYOUT));
    for table in REQUIRED {
        ensure!(
            sql.path(table).is_file(),
            "missing AzerothCore world SQL file: {}",
            sql.path(table).display()
        );
    }
    let mut quest_classes = BTreeMap::new();
    sql.pairs(
        "quest_template_addon",
        ["ID", "AllowableClasses"],
        |id, classes| {
            if id != 0 {
                quest_classes.insert(id, classes);
            }
            Ok(())
        },
    )?;
    let (starts, start_npcs) = sql_relations(&sql, "creature_queststarter")?;
    let (ends, end_npcs) = sql_relations(&sql, "creature_questender")?;
    let (go_starts, start_objects) = sql_relations(&sql, "gameobject_queststarter")?;
    let (go_ends, end_objects) = sql_relations(&sql, "gameobject_questender")?;
    let mut trainer_types = BTreeMap::new();
    sql.pairs("trainer", ["Id", "Type"], |id, kind| {
        if id != 0 {
            trainer_types.insert(id, kind);
        }
        Ok(())
    })?;
    let skills = dbc_path(root, dbc, "SkillLineAbility.dbc")?;
    let spells = dbc_path(root, dbc, "Spell.dbc")?;
    let spell_skills = skill_catalog(&skills, &spells)?;
    let mut trainer_skills = Relation::new();
    let mut trainer_spells = BTreeMap::<i64, BTreeSet<(i64, i64)>>::new();
    sql.pairs(
        "trainer_spell",
        ["TrainerId", "SpellId"],
        |trainer, spell| {
            if trainer_types.get(&trainer) == Some(&2)
                && let Some(&skill) = spell_skills.get(&spell)
            {
                trainer_skills.entry(trainer).or_default().insert(skill);
                trainer_spells
                    .entry(trainer)
                    .or_default()
                    .insert((spell, skill));
            }
            Ok(())
        },
    )?;
    let mut trainer_by_creature = BTreeMap::new();
    sql.pairs(
        "creature_default_trainer",
        ["CreatureId", "TrainerId"],
        |entry, id| {
            if entry != 0 && trainer_skills.contains_key(&id) {
                trainer_by_creature.insert(entry, id);
            }
            Ok(())
        },
    )?;
    let mut creature_names = BTreeMap::new();
    let mut creature_loot = Relation::new();
    let mut vendors = BTreeMap::new();
    sql.rows(
        "creature_template",
        ["entry", "name", "lootid", "npcflag"],
        |r| {
            let entry = integer(r[0])?;
            if entry == 0 {
                return Ok(());
            }
            let loot = integer(r[2])?;
            if loot != 0 {
                creature_loot.entry(loot).or_default().insert(entry);
            }
            let flags = integer(r[3])?;
            let permission = [
                flags & 0xF80 != 0,
                flags & 0x1000 != 0,
                flags & 0x0020_0000 != 0,
            ];
            if permission.contains(&true) {
                vendors.insert(entry, permission);
            }
            if start_npcs.contains(&entry)
                || end_npcs.contains(&entry)
                || trainer_by_creature.contains_key(&entry)
            {
                if let Some(name) = r[1].filter(|s| !s.is_empty()) {
                    creature_names.insert(entry, name.to_owned());
                } else {
                    creature_names.remove(&entry);
                }
            }
            Ok(())
        },
    )?;
    let mut objective_creatures = Set::new();
    let mut objective_objects = Set::new();
    let mut objective_items = Set::new();
    sql.rows(
        "quest_template",
        [
            "ID",
            "RequiredNpcOrGo1",
            "RequiredNpcOrGo2",
            "RequiredNpcOrGo3",
            "RequiredNpcOrGo4",
            "RequiredItemId1",
            "RequiredItemId2",
            "RequiredItemId3",
            "RequiredItemId4",
            "RequiredItemId5",
            "RequiredItemId6",
        ],
        |r| {
            for field in &r[1..5] {
                let target = integer(*field)?;
                if target > 0 {
                    objective_creatures.insert(target);
                }
                if target < 0 {
                    objective_objects.insert(
                        target
                            .checked_abs()
                            .context("quest objective entry out of range")?,
                    );
                }
            }
            for field in &r[5..] {
                let item = integer(*field)?;
                if item != 0 {
                    objective_items.insert(item);
                }
            }
            Ok(())
        },
    )?;
    let refs = loot_rows(&sql, "reference_loot_template")?;
    let creature_sources = item_sources(
        loot_rows(&sql, "creature_loot_template")?,
        &refs,
        &creature_loot,
    );
    for item in &objective_items {
        objective_creatures.extend(creature_sources.get(item).into_iter().flatten());
    }
    if let Some(targets) = explicit {
        objective_creatures.extend(&targets.creatures);
        objective_objects.extend(&targets.objects);
    }
    let relevant: Set = objective_creatures
        .iter()
        .chain(&start_npcs)
        .chain(&end_npcs)
        .chain(vendors.keys())
        .chain(trainer_by_creature.keys())
        .copied()
        .collect();
    let mut npc_spawns = Spawns::new();
    let mut seen = BTreeSet::new();
    sql.rows(
        "creature",
        [
            "id1", "id2", "id3", SPAWN[0], SPAWN[1], SPAWN[2], SPAWN[3], SPAWN[4], SPAWN[5],
            SPAWN[6],
        ],
        |r| {
            let entries: Set = [integer(r[0])?, integer(r[1])?, integer(r[2])?]
                .into_iter()
                .filter(|id| *id != 0 && relevant.contains(id))
                .collect();
            if !entries.is_empty() {
                let spawn = Spawn::parse(&r[3..])?;
                for entry in entries {
                    spawn.clone().insert(entry, &mut seen, &mut npc_spawns);
                }
            }
            Ok(())
        },
    )?;
    Spawn::sorted(&mut npc_spawns);
    let mut go_spawns = Spawns::new();
    let mut seen = BTreeSet::new();
    sql.rows(
        "gameobject",
        [
            "id", SPAWN[0], SPAWN[1], SPAWN[2], SPAWN[3], SPAWN[4], SPAWN[5], SPAWN[6],
        ],
        |r| {
            Spawn::parse(&r[1..])?.insert(integer(r[0])?, &mut seen, &mut go_spawns);
            Ok(())
        },
    )?;
    Spawn::sorted(&mut go_spawns);

    let lock_path = ["lock_dbc", "lock"]
        .iter()
        .map(|name| sql.path(name))
        .find(|p| p.is_file());
    let (locks, lock_source) = lock_kinds(root, dbc, lock_path.as_deref())?;
    let mut fishing_direct = Set::new();
    let mut fishing_refs = Set::new();
    sql.rows(
        "fishing_loot_template",
        ["Entry", "Item", "Reference"],
        |r| {
            let (item, reference) = (integer(r[1])?, integer(r[2])?);
            if reference != 0 {
                fishing_refs.insert(reference);
            } else if item != 0 {
                fishing_direct.insert(item);
            }
            Ok(())
        },
    )?;
    let fish_ids = resolve(fishing_direct, &fishing_refs, &refs);
    let mut fish_names = BTreeMap::new();
    sql.rows("item_template", ["entry", "name"], |r| {
        let id = integer(r[0])?;
        if fish_ids.contains(&id)
            && let Some(name) = r[1].map(str::trim).filter(|s| !s.is_empty())
        {
            fish_names.insert(id, name.to_owned());
        }
        Ok(())
    })?;

    let mut go_loot = Relation::new();
    let mut object_names = BTreeMap::new();
    let mut gather = Vec::new();
    sql.rows(
        "gameobject_template",
        ["entry", "type", "name", "Data0", "Data1"],
        |r| {
            let (entry, kind, lock) = (integer(r[0])?, integer(r[1])?, integer(r[3])?);
            let name = r[2].unwrap_or_default();
            if start_objects.contains(&entry) || end_objects.contains(&entry) {
                if name.is_empty() {
                    object_names.remove(&entry);
                } else {
                    object_names.insert(entry, name.to_owned());
                }
            }
            if kind == 3 {
                let loot_id = integer(r[4])?;
                if loot_id != 0 {
                    go_loot.entry(loot_id).or_default().insert(entry);
                }
            }
            let profession = match kind {
                3 => locks.get(&lock).copied(),
                25 => Some(("fishing", 0)),
                _ => None,
            };
            if entry != 0
                && !name.trim().is_empty()
                && go_spawns.contains_key(&entry)
                && let Some((kind, rank)) = profession
            {
                gather.push((kind, name.to_owned(), entry, rank));
            }
            Ok(())
        },
    )?;
    gather.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    let gather_nodes: Vec<_> = gather.into_iter().map(|(kind,name,entry,rank)|
        json!({"entry_id":entry,"name":name,"kind":kind,"required_skill":rank,"spawns":spawn_values(&go_spawns,entry)})).collect();
    let object_sources = item_sources(
        loot_rows(&sql, "gameobject_loot_template")?,
        &refs,
        &go_loot,
    );
    for item in &objective_items {
        objective_objects.extend(object_sources.get(item).into_iter().flatten());
    }

    let quest_classes = &quest_classes;
    let make_givers = |kind,
                       pairs: &Relation,
                       givers: &BTreeMap<i64, String>,
                       spawns: &Spawns,
                       start: bool| {
        pairs.iter().flat_map(|(&quest,entries)| entries.iter().filter_map(move |&entry| {
            if !spawns.contains_key(&entry) { return None; }
            let mut value = json!({"quest_id":quest,"giver_entry_id":entry,"giver_kind":kind,
                "giver_name":givers.get(&entry),"spawns":spawn_values(spawns,entry)});
            if start { value["allowable_classes"] = json!(quest_classes.get(&quest).copied().unwrap_or(0)); }
            Some((quest,kind,entry,value))
        })).collect::<Vec<_>>()
    };
    let combine = |mut a: Vec<(i64, &str, i64, Value)>, b: Vec<_>| {
        a.extend(b);
        a.sort_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
        a.into_iter().map(|(_, _, _, v)| v).collect::<Vec<_>>()
    };
    let starts = combine(
        make_givers("creature", &starts, &creature_names, &npc_spawns, true),
        make_givers("game_object", &go_starts, &object_names, &go_spawns, true),
    );
    let ends = combine(
        make_givers("creature", &ends, &creature_names, &npc_spawns, false),
        make_givers("game_object", &go_ends, &object_names, &go_spawns, false),
    );
    let output_spawns = |entries: Set, spawns: &Spawns| {
        entries
            .into_iter()
            .filter(|e| spawns.contains_key(e))
            .map(|entry| json!({"entry_id":entry,"spawns":spawn_values(spawns,entry)}))
            .collect::<Vec<_>>()
    };
    let gear_stock = gear_stock_hints(&sql)?;
    let vendors: Vec<_> = vendors.into_iter().filter(|(entry,_)|npc_spawns.contains_key(entry))
        .map(|(entry,[sell,repair,auction])| {
            let mut vendor = json!({"entry_id":entry,"can_sell":sell,"can_repair":repair,"can_auction":auction,"spawns":spawn_values(&npc_spawns,entry)});
            if sell && let Some(stock) = gear_stock.get(&entry) { vendor["gear_stock"] = json!(stock); }
            vendor
        }).collect();
    let trainers: Vec<_> = trainer_by_creature.into_iter().filter(|(entry,_)|npc_spawns.contains_key(entry))
        .map(|(entry,trainer)| {
            let spell_skills: Vec<_> = trainer_spells[&trainer].iter().map(|&(spell,skill)|json!({"spell":spell,"skill":skill})).collect();
            json!({"entry_id":entry,"trainer_id":trainer,"name":creature_names.get(&entry),
                "skills":trainer_skills[&trainer],"spell_skills":spell_skills,"spawns":spawn_values(&npc_spawns,entry)})
        }).collect();
    ensure!(
        !trainers.is_empty(),
        "generated zero profession trainer services; refusing to write a trainer-capable world-knowledge pack"
    );
    ensure!(
        !gather_nodes.is_empty(),
        "generated zero gather nodes; refusing to write a Gather-capable world-knowledge pack"
    );
    let mut files = Map::new();
    for path in REQUIRED.iter().map(|name| sql.path(name)).chain(lock_path) {
        files.insert(
            path.file_name()
                .context("world SQL source name")?
                .to_string_lossy()
                .into_owned(),
            json!(sha256(&path)?),
        );
    }
    if sql.path("npc_vendor").is_file() {
        files.insert(
            "npc_vendor.sql".into(),
            json!(sha256(&sql.path("npc_vendor"))?),
        );
    }
    let sources = |sources: Relation, key: &str| {
        sources
            .into_iter()
            .map(|(item, entries)| json!({"item_id":item,(key):entries}))
            .collect::<Vec<_>>()
    };
    let fishing: Vec<_> = fish_names
        .into_iter()
        .map(|(id, name)| json!({"item_id":id,"name":name}))
        .collect();
    let mut world = json!({
        "format_version":if explicit.is_some() { 4 } else { 3 },
        "source":{"project":"AzerothCore/azerothcore-wotlk","source_layout":SQL_LAYOUT,"azerothcore_commit":revision(root),
            "generator":{"name":"wow-bot-build-world-knowledge","schema_version":1},"files":files,
            "gather_lock_source":{"name":lock_source.file_name().context("lock source file name")?.to_string_lossy(),
                "sha256":sha256(&lock_source)?},
            "trainer_skill_sources":{"SkillLineAbility.dbc":sha256(&skills)?,"Spell.dbc":sha256(&spells)?}},
        "quest_starts":starts,"quest_turn_ins":ends,"quest_item_creature_sources":sources(creature_sources,"creature_entries"),
        "quest_item_gameobject_sources":sources(object_sources,"gameobject_entries"),
        "creature_spawns":output_spawns(objective_creatures,&npc_spawns),
        "gameobject_spawns":output_spawns(objective_objects,&go_spawns),
        "vendor_services":vendors,"trainer_services":trainers,"gather_nodes":gather_nodes,"fishing_items":fishing
    });
    if explicit.is_some() {
        world["quest_required_items"] = json!(objective_items);
    }
    Ok(world)
}

#[derive(Default)]
struct ExplicitSpawnTargets {
    creatures: Set,
    objects: Set,
}

fn explicit_spawn_targets(catalog: &Value) -> Result<ExplicitSpawnTargets> {
    let mut targets = ExplicitSpawnTargets::default();
    let entry = |record: &Value| {
        record["entry"]
            .as_i64()
            .filter(|id| (1..=i64::from(u32::MAX)).contains(id))
            .context("invalid explicit quest target entry")
    };
    if let Some(tools) = catalog.get("quest_tools") {
        for records in tools
            .as_object()
            .context("quest_tools must be an object")?
            .values()
        {
            for record in records
                .as_array()
                .context("quest tool list must be an array")?
            {
                targets.objects.insert(entry(record)?);
            }
        }
    }
    if let Some(rules) = catalog.get("quest_item_use_rules") {
        for rule in rules
            .as_object()
            .context("quest_item_use_rules must be an object")?
            .values()
        {
            let target_kind = match rule["kind"].as_str() {
                Some("creature") => &mut targets.creatures,
                Some("gameobject" | "game_object") => &mut targets.objects,
                _ => bail!("invalid explicit quest target kind"),
            };
            target_kind.insert(entry(rule)?);
        }
    }
    Ok(targets)
}

pub(super) fn run(args: &[OsString], consolidated: bool) -> Result<()> {
    let mut positional = Vec::new();
    let (mut dbc, mut input, mut output) = (None, None, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--dbc-dir") => {
                dbc = Some(PathBuf::from(
                    args.next().context("missing --dbc-dir path")?,
                ))
            }
            Some("--quest-catalog") if consolidated => {
                input = Some(PathBuf::from(
                    args.next().context("missing --quest-catalog path")?,
                ))
            }
            Some("--output") if consolidated => {
                output = Some(PathBuf::from(args.next().context("missing --output path")?))
            }
            Some(a) if a.starts_with('-') => bail!("unknown option {a}"),
            _ => positional.push(PathBuf::from(arg)),
        }
    }
    if consolidated {
        let [root] = positional.as_slice() else {
            bail!(
                "expected AZEROTHCORE_ROOT --dbc-dir PATH [--quest-catalog PATH] [--output PATH]"
            );
        };
        let dbc = dbc.context("provide --dbc-dir")?;
        let input = input.unwrap_or_else(default_catalog);
        let output = output.unwrap_or_else(|| {
            crate::checkout_root()
                .join("crates/wow-infra/data/world-knowledge/azerothcore-catalog.json")
        });
        let inherited_hash = sha256(&input)?;
        let mut catalog = quest::build(root, &dbc, &input)?;
        ensure!(
            sha256(&input)? == inherited_hash,
            "inherited quest catalog changed during generation"
        );
        let explicit = explicit_spawn_targets(&catalog)?;
        let world = build_with_explicit_targets(root, Some(&dbc), Some(&explicit))?;
        catalog["catalog_format_version"] = json!(1);
        catalog["provenance"] = json!({"project":"AzerothCore/azerothcore-wotlk",
            "azerothcore_commit":world["source"]["azerothcore_commit"],
            "quest_catalog":catalog["source"],"world_data":world["source"],
            "inherited_quest_catalog_sha256":inherited_hash,
            "note":"Generated world format 4 supplies current item sources, objective and explicit scripted-target/tool spawns, turn-ins and quest-required item IDs. Quest definitions and authored setup tools are inherited from the supplied quest catalog; generated spell and item-use rules are refreshed separately. AzerothCore revision is null outside a Git checkout."});
        catalog["world"] = world;
        atomic_json(&output, &catalog)?;
        println!(
            "wrote consolidated AzerothCore World Knowledge catalog: {}",
            output.display()
        );
    } else {
        let [root, output] = positional.as_slice() else {
            bail!("expected AZEROTHCORE_ROOT OUTPUT [--dbc-dir PATH]");
        };
        let world = build(root, dbc.as_deref())?;
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        fs::write(output, serde_json::to_string(&world)? + "\n")?;
        println!("wrote {}", output.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cyclic_loot_resolves_nested_items_without_duplicates() {
        let rows = [
            (9, ([44].into_iter().collect(), [8].into_iter().collect())),
            (
                8,
                ([45].into_iter().collect(), [8, 9].into_iter().collect()),
            ),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            resolve(
                [45].into_iter().collect(),
                &[9].into_iter().collect(),
                &rows
            ),
            [44, 45].into_iter().collect()
        );
    }
}

#[cfg(test)]
mod parity_tests;
