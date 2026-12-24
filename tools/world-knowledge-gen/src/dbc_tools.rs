mod recipes;
mod spell_catalog;

use crate::dbc::{ReadOptions, StringBlockPolicy, WdbcFile, f32_at, read_wdbc, u32_at};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

const BUILD: u32 = 12340;
const CLASS_IDS: [u32; 10] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 11];
const SPELL_FIELDS: usize = 234;
const ONLY_STEALTHED: u32 = 0x0002_0000;
const STEALTH_AURA: u32 = 16;

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn dbc_string(strings: &[u8], offset: u32) -> String {
    strings
        .get(offset as usize..)
        .and_then(|tail| {
            let end = tail.iter().position(|&byte| byte == 0)?;
            Some(String::from_utf8_lossy(&tail[..end]).into_owned())
        })
        .unwrap_or_default()
}

fn default_path(relative: &str) -> PathBuf {
    crate::checkout_root().join(relative)
}
struct Args {
    flags: BTreeMap<String, PathBuf>,
    positionals: Vec<PathBuf>,
}

impl Args {
    fn parse(args: &[OsString], allowed: &[&str], positional_count: usize) -> Result<Self> {
        let mut args = args.iter();
        let mut flags = BTreeMap::new();
        let mut positionals = Vec::new();
        let mut positional_only = false;
        while let Some(arg) = args.next() {
            if !positional_only && arg == "--" {
                positional_only = true;
            } else if !positional_only && arg.to_string_lossy().starts_with('-') {
                let arg = arg.to_str().context("option names must be UTF-8")?;
                let (name, attached) = arg
                    .split_once('=')
                    .map_or((arg, None), |(a, b)| (a, Some(b)));
                ensure!(allowed.contains(&name), "unknown option {name}");
                let value = if let Some(value) = attached {
                    OsStr::new(value)
                } else {
                    args.next()
                        .filter(|value| !value.to_string_lossy().starts_with("--"))
                        .with_context(|| format!("{name} requires a path"))?
                };
                flags.insert(name.to_owned(), value.into());
            } else {
                positionals.push(arg.into());
            }
        }
        ensure!(
            positionals.len() == positional_count,
            "expected {positional_count} positional paths, got {}",
            positionals.len()
        );
        Ok(Self { flags, positionals })
    }

    fn required(&self, name: &str) -> Result<&Path> {
        self.flags
            .get(name)
            .map(PathBuf::as_path)
            .with_context(|| format!("{name} is required"))
    }

    fn with_default(&self, name: &str, relative: &str) -> PathBuf {
        self.flags
            .get(name)
            .cloned()
            .unwrap_or_else(|| default_path(relative))
    }
}

pub fn run(command: &str, args: &[OsString]) -> Result<()> {
    let usage = match command {
        "spell-catalog" => {
            "--dbc-dir PATH [--base-catalog PATH --mount-requirements PATH] [--output PATH]"
        }
        "spell-ranges" => "--dbc-dir PATH [--output PATH]",
        "combat-priorities" => {
            "--dbc-dir PATH [--spell-catalog PATH] [--seed PATH] [--output PATH]"
        }
        "faction-templates" => "DBC_DIR OUTPUT",
        "talent-tree-metadata" => "DBC_DIR [--output PATH]",
        "craft-recipes" => "DBC_DIR DB_WORLD_DIR OUTPUT",
        _ => bail!("unknown DBC generator: {command}"),
    };
    if args
        .first()
        .is_some_and(|arg| arg == "--help" || arg == "-h")
    {
        println!("usage: world-knowledge-gen {command} {usage}");
        return Ok(());
    }
    match command {
        "spell-catalog" | "spell-ranges" => {
            let allowed = if command == "spell-catalog" {
                &[
                    "--dbc-dir",
                    "--output",
                    "--base-catalog",
                    "--mount-requirements",
                ][..]
            } else {
                &["--dbc-dir", "--output"][..]
            };
            let args = Args::parse(args, allowed, 0)?;
            let dbc = args.required("--dbc-dir")?;
            let (result, relative, entries, label) = if command == "spell-catalog" {
                let mut catalog = if let Some(path) = args.flags.get("--base-catalog") {
                    ensure!(
                        args.flags.contains_key("--mount-requirements"),
                        "--base-catalog requires --mount-requirements"
                    );
                    serde_json::from_slice(&fs::read(path)?)?
                } else {
                    spell_catalog::generate(dbc)?
                };
                if let Some(path) = args.flags.get("--mount-requirements") {
                    catalog["travel_metadata"] =
                        spell_catalog::travel_metadata(dbc, &catalog, path)?;
                }
                (
                    catalog,
                    "crates/wow-policy/data/spell-catalog.json",
                    "spells",
                    "player class spells",
                )
            } else {
                (
                    spell_ranges(dbc)?,
                    "crates/wow-policy/data/spell-ranges.json",
                    "spell_range_indices",
                    "spell range entries",
                )
            };
            let out = args.with_default("--output", relative);
            write_json(&out, &result, false, true)?;
            let preamble = if command == "spell-catalog" {
                "metadata for "
            } else {
                ""
            };
            println!(
                "wrote {preamble}{} {label} to {}",
                result[entries].as_array().expect("generator array").len(),
                out.display()
            );
        }
        "combat-priorities" => {
            let args = Args::parse(
                args,
                &["--dbc-dir", "--output", "--seed", "--spell-catalog"],
                0,
            )?;
            let (result, count, classes) = combat_priorities(
                args.required("--dbc-dir")?,
                &args.with_default(
                    "--seed",
                    "crates/wow-policy/data/combat-priorities-seed.json",
                ),
                &args.with_default(
                    "--spell-catalog",
                    "crates/wow-policy/data/spell-catalog.json",
                ),
            )?;
            write_json(
                &args.with_default("--output", "crates/wow-policy/data/combat-priorities.json"),
                &result,
                false,
                false,
            )?;
            println!("wrote {count} combat priority families for {classes} classes");
        }
        "faction-templates" => {
            let args = Args::parse(args, &[], 2)?;
            fs::write(
                &args.positionals[1],
                faction_templates(&args.positionals[0])?,
            )
            .with_context(|| format!("write {}", args.positionals[1].display()))?;
        }
        "talent-tree-metadata" => {
            let args = Args::parse(args, &["--output"], 1)?;
            let (result, count) = talent_tree_metadata(&args.positionals[0])?;
            let output =
                args.with_default("--output", "crates/wow-state/data/wotlk-talent-trees.json");
            write_json(&output, &result, true, true)?;
            println!("wrote {count} talent mappings to {}", output.display());
        }
        "craft-recipes" => {
            let args = Args::parse(args, &[], 3)?;
            fs::write(
                &args.positionals[2],
                recipes::generate(&args.positionals[0], &args.positionals[1])?,
            )
            .with_context(|| format!("write {}", args.positionals[2].display()))?;
        }
        _ => unreachable!("command checked above"),
    }
    Ok(())
}

fn write_json(path: &Path, value: &Value, pretty: bool, create_parent: bool) -> Result<()> {
    if create_parent && let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut bytes = if pretty {
        serde_json::to_vec_pretty(value)?
    } else {
        serde_json::to_vec(value)?
    };
    bytes.push(b'\n');
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))
}

fn json_from(path: &Path) -> Result<Value> {
    serde_json::from_slice(&fs::read(path).with_context(|| format!("read {}", path.display()))?)
        .with_context(|| format!("parse {}", path.display()))
}

fn open_named(dir: &Path, name: &str, kind: &str) -> Result<WdbcFile> {
    let path = dir.join(name);
    ensure!(path.is_file(), "missing {kind} source: {}", path.display());
    read_wdbc(&path, ReadOptions::default())
}

fn finite_float(value: f32) -> Result<f64> {
    ensure!(value.is_finite(), "DBC range contains a non-finite float");
    Ok(f64::from(value))
}

fn spell_ranges(dbc: &Path) -> Result<Value> {
    let spell = open_named(dbc, "Spell.dbc", "spell range")?;
    let ranges_file = open_named(dbc, "SpellRange.dbc", "spell range")?;
    ensure!(
        spell.field_count >= 98 && ranges_file.field_count >= 6,
        "DBC files do not match the expected 3.3.5a layouts"
    );
    let mut ranges = BTreeMap::new();
    for row in ranges_file.records() {
        ranges.insert(
            u32_at(row, 0),
            json!({
                "hostile_min": finite_float(f32_at(row, 1))?,
                "friendly_min": finite_float(f32_at(row, 2))?,
                "hostile_max": finite_float(f32_at(row, 3))?,
                "friendly_max": finite_float(f32_at(row, 4))?,
            }),
        );
    }
    let mut indices = Vec::new();
    let mut stealth_required = Vec::new();
    let mut stealth_aura = Vec::new();
    for row in spell.records() {
        let id = u32_at(row, 0);
        if id == 0 {
            continue;
        }
        let range = u32_at(row, 46);
        if ranges.contains_key(&range) {
            indices.push((id, range));
        }
        if u32_at(row, 4) & ONLY_STEALTHED != 0 {
            stealth_required.push(id);
        }
        if (95..98).any(|i| u32_at(row, i) == STEALTH_AURA) {
            stealth_aura.push(id);
        }
    }
    indices.sort_unstable();
    stealth_required.sort_unstable();
    stealth_aura.sort_unstable();
    Ok(json!({
        "format_version": 1,
        "source": {"client_build": BUILD, "spell_sha256": hash(spell.source()), "spell_range_sha256": hash(ranges_file.source())},
        "spell_range_indices": indices,
        "ranges": ranges,
        "stealth_required_spells": stealth_required,
        "stealth_aura_spells": stealth_aura,
    }))
}

fn combat_priorities(dbc: &Path, seed: &Path, catalog: &Path) -> Result<(Value, usize, usize)> {
    let spell = read_wdbc(&dbc.join("Spell.dbc"), ReadOptions::default())?;
    let known: BTreeSet<_> = spell
        .integer_rows(Some(1))?
        .map(|row| row[0])
        .filter(|&id| id != 0)
        .collect();
    let catalog = json_from(catalog)?;
    let mut families = BTreeMap::new();
    for row in catalog["spells"]
        .as_array()
        .context("spell catalogue spells must be an array")?
    {
        let id = row["id"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .context("spell id must be a u32")?;
        let family = row["family_id"]
            .as_u64()
            .context("spell family_id must be an integer")?;
        families.insert(id, family);
    }
    let seed = json_from(seed)?;
    let mut classes = BTreeMap::new();
    let mut count = 0;
    for (class, seed) in seed["classes"]
        .as_object()
        .context("seed classes must be an object")?
    {
        let mut trees = BTreeMap::new();
        for (tree, seed) in seed["trees"]
            .as_object()
            .context("class trees must be an object")?
        {
            let mut profiles = BTreeMap::new();
            let power = |key: &str| -> Result<String> {
                let value = seed
                    .get(key)
                    .with_context(|| format!("tree must specify {key}"))?;
                if let Some(power) = value.as_str() {
                    return Ok(power.to_owned());
                }
                ensure!(
                    value.is_i64() || value.is_u64(),
                    "{key} must be an integer or string"
                );
                Ok(value.to_string())
            };
            profiles.insert(power("power_type")?, &seed["priorities"]);
            if seed.get("alternate_power_type").is_some() {
                profiles.insert(
                    power("alternate_power_type")?,
                    &seed["alternate_priorities"],
                );
            }
            let mut policies = BTreeMap::new();
            for (power, anchors) in profiles {
                let mut priorities = Vec::new();
                for ids in anchors.as_array().context("priorities must be an array")? {
                    let ids = ids
                        .as_array()
                        .context("priority seed entries must be arrays")?;
                    ensure!(
                        ids.len() == 1,
                        "priority seed entries must each contain one reviewed spell ID"
                    );
                    let id = ids[0]
                        .as_u64()
                        .and_then(|id| u32::try_from(id).ok())
                        .context("priority anchor must be a u32")?;
                    ensure!(
                        known.contains(&id),
                        "priority spell {id} is absent from Spell.dbc"
                    );
                    priorities.push(*families.get(&id).with_context(|| {
                        format!("priority spell {id} is absent from the player class catalogue")
                    })?);
                }
                count += priorities.len();
                policies.insert(power, priorities);
            }
            trees.insert(tree, json!({"power_policies": policies}));
        }
        classes.insert(class, json!({"trees": trees}));
    }
    let class_count = classes.len();
    Ok((
        json!({"format_version": 2, "source": {"client_build": BUILD, "spell_sha256": hash(spell.source())}, "classes": classes}),
        count,
        class_count,
    ))
}

fn exact_dbc(path: &Path, fields: usize) -> Result<WdbcFile> {
    let dbc = read_wdbc(
        path,
        ReadOptions {
            require_exact_record_size: true,
            ..ReadOptions::default()
        },
    )?;
    ensure!(
        dbc.field_count == fields,
        "{} must have {fields} fields",
        path.display()
    );
    Ok(dbc)
}

fn faction_templates(dbc: &Path) -> Result<String> {
    let templates = exact_dbc(&dbc.join("FactionTemplate.dbc"), 14)?;
    let factions = exact_dbc(&dbc.join("Faction.dbc"), 57)?;
    let indices: BTreeMap<_, _> = factions
        .integer_rows(Some(2))?
        .map(|r| (r[0], r[1]))
        .collect();
    let mut rows: Vec<_> = templates.integer_rows(None)?.collect();
    rows.sort_unstable();
    ensure!(
        rows.windows(2).all(|rows| rows[0][0] != rows[1][0]),
        "duplicate faction template"
    );
    let mut output = format!(
        "// Generated by tools/generate_faction_templates.py from WotLK 3.3.5a DBCs.\n// FactionTemplate.dbc SHA256: {}\n// Faction.dbc SHA256: {}\n// id, faction, flags, group, friend mask, enemy mask, enemies, friends, dynamic/missing reputation\n&[\n",
        hash(templates.source()),
        hash(factions.source())
    );
    for row in rows {
        let (id, faction, flags, own, friend, enemy) =
            (row[0], row[1], row[2], row[3], row[4], row[5]);
        let dynamic = faction != 0
            && indices
                .get(&faction)
                .is_none_or(|&index| index < 1u32 << 31);
        writeln!(
            output,
            "    ({id}, {faction}, {flags}, {own}, {friend}, {enemy}, {:?}, {:?}, {dynamic}),",
            &row[6..10],
            &row[10..14]
        )?;
    }
    output.push_str("]\n");
    Ok(output)
}

const TAB_GROUPS: [[u32; 3]; 10] = [
    [161, 164, 163],
    [382, 383, 381],
    [361, 363, 362],
    [182, 181, 183],
    [201, 202, 203],
    [398, 399, 400],
    [261, 263, 262],
    [81, 41, 61],
    [302, 303, 301],
    [283, 281, 282],
];

// AzerothCore Player::LearnTalent checks a prerequisite only if its row
// resolves in sTalentStore. Preserve the original edge in metadata and mark
// only these two reviewed, missing edges for the exact stock 12340 files.
fn stock_dangling_talent_link(
    talent_sha256: &str,
    talent_tab_sha256: &str,
    id: u32,
    prerequisite: (u32, u32),
) -> bool {
    talent_sha256 == "23aefff3add151bf504c4d0bab247e2e622f9cf29a473d091cb9f11127d99d68"
        && talent_tab_sha256 == "b9249642e06b2baa17793e50e6719f33b1f89729f6c31ea623d4a39e84660e31"
        && matches!((id, prerequisite), (1756, (1409, 1)) | (1993, (1994, 1)))
}

fn talent_tree_metadata(dbc: &Path) -> Result<(Value, usize)> {
    let options = || ReadOptions {
        minimum_fields: 23,
        string_block_policy: StringBlockPolicy::Ignore,
        ..ReadOptions::default()
    };
    let tabs = read_wdbc(&dbc.join("TalentTab.dbc"), options())?;
    let talent = read_wdbc(&dbc.join("Talent.dbc"), options())?;
    let pages: BTreeMap<_, _> = tabs
        .integer_rows(Some(23))?
        .map(|r| (r[0], r[22]))
        .collect();
    let mut tree_by_tab = BTreeMap::new();
    for (class, group) in CLASS_IDS.into_iter().zip(TAB_GROUPS) {
        for (page, tab) in (0u32..).zip(group) {
            ensure!(
                pages.get(&tab) == Some(&page),
                "TalentTab.dbc tree pages do not match the reviewed 3.3.5a map"
            );
            tree_by_tab.insert(tab, (class, page));
        }
    }
    let talent_sha256 = hash(talent.source());
    let talent_tab_sha256 = hash(tabs.source());
    let all_ids: BTreeSet<_> = talent.integer_rows(Some(1))?.map(|row| row[0]).collect();
    let mut mapping = BTreeMap::new();
    let mut layouts = BTreeMap::new();
    let mut positions = BTreeSet::new();
    let mut seen_tabs = BTreeSet::new();
    for row in talent.integer_rows(Some(23))? {
        let (id, tab, tier, column) = (row[0], row[1], row[2], row[3]);
        if let Some(&(class, tree)) = tree_by_tab.get(&tab) {
            let ranks = &row[4..9];
            let max_points = ranks.iter().take_while(|&&spell| spell != 0).count();
            ensure!(
                id != 0
                    && tier <= 10
                    && column < 4
                    && max_points > 0
                    && ranks[max_points..].iter().all(|&spell| spell == 0)
                    && row[9..13].iter().all(|&field| field == 0)
                    && row[14..16]
                        .iter()
                        .chain(&row[17..19])
                        .all(|&field| field == 0),
                "unsupported player talent layout for ID {id}"
            );
            ensure!(
                positions.insert((tab, tier, column)),
                "duplicate talent position ({tab}, {tier}, {column})"
            );
            let prerequisite = if row[13] == 0 {
                None
            } else {
                ensure!(row[16] < 5, "invalid prerequisite rank for talent {id}");
                Some((row[13], row[16] + 1))
            };
            ensure!(
                mapping
                    .insert(
                        id,
                        json!({
                            "class_id": class, "tree": tree, "tier": tier, "column": column,
                            "max_points": max_points, "prerequisite": prerequisite,
                        })
                    )
                    .is_none(),
                "duplicate talent ID {id}"
            );
            layouts.insert(id, (tab, tier, max_points, prerequisite));
            seen_tabs.insert(tab);
        }
    }
    for (&id, &(tab, tier, _, prerequisite)) in &layouts {
        if let Some((dependency, points)) = prerequisite {
            if !all_ids.contains(&dependency)
                && stock_dangling_talent_link(
                    &talent_sha256,
                    &talent_tab_sha256,
                    id,
                    (dependency, points),
                )
            {
                mapping.get_mut(&id).expect("layout also has mapping")["stock_dangling_prerequisite"] =
                    json!(true);
            }

            ensure!(
                dependency != id
                    && layouts
                        .get(&dependency)
                        .is_none_or(|&(other_tab, other_tier, max, _)| {
                            tab == other_tab && other_tier <= tier && (points as usize) <= max
                        }),
                "invalid linked talent prerequisite for ID {id}"
            );
        }
    }
    ensure!(
        seen_tabs.len() == tree_by_tab.len(),
        "Talent.dbc does not contain every player class tree"
    );
    let count = mapping.len();
    Ok((
        json!({"format_version": 2, "source": {"client_build": BUILD, "talent_sha256": talent_sha256, "talent_tab_sha256": talent_tab_sha256}, "talents": mapping}),
        count,
    ))
}

#[cfg(test)]
mod tests;
