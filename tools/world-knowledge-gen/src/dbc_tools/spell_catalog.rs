use super::*;

const REQUIRED: [&str; 10] = [
    "Spell.dbc",
    "SpellRange.dbc",
    "SpellCastTimes.dbc",
    "SpellDuration.dbc",
    "SpellRuneCost.dbc",
    "SkillLineAbility.dbc",
    "Talent.dbc",
    "TalentTab.dbc",
    "Item.dbc",
    "SpellShapeshiftForm.dbc",
];

fn index(name: &str, file: &WdbcFile, width: usize) -> Result<BTreeMap<u32, Vec<u32>>> {
    ensure!(
        file.field_count >= width,
        "{name} has an unsupported record layout"
    );
    let mut rows = BTreeMap::new();
    for row in file.integer_rows(Some(width))? {
        let id = row[0];
        if id != 0 {
            ensure!(
                rows.insert(id, row).is_none(),
                "{name} has duplicate record ID {id}"
            );
        }
    }
    Ok(rows)
}

fn attack_flags(row: &[u32]) -> (bool, bool, bool) {
    let (mut direct, mut periodic) = (false, false);
    for effect in 0..3 {
        let kind = row[71 + effect];
        if matches!(kind, 55 | 56 | 57 | 101 | 102 | 109) {
            return (false, false, false);
        }
        direct |= matches!(kind, 1 | 2 | 7 | 8 | 9 | 17 | 31 | 58 | 62);
        periodic |= kind == 6 && matches!(row[95 + effect], 3 | 53);
    }
    (direct || periodic, periodic, direct)
}

fn lookup<'a>(
    rows: &'a BTreeMap<u32, Vec<u32>>,
    id: u32,
    spell: u32,
    kind: &str,
) -> Result<Option<&'a [u32]>> {
    if let Some(row) = rows.get(&id) {
        return Ok(Some(row));
    }
    ensure!(id == 0, "spell {spell} refers to missing {kind} {id}");
    Ok(None)
}

pub(super) fn generate(dir: &Path) -> Result<Value> {
    let files: BTreeMap<_, _> = REQUIRED
        .into_iter()
        .map(|name| Ok((name, open_named(dir, name, "spell catalogue")?)))
        .collect::<Result<_>>()?;
    let spell = &files["Spell.dbc"];
    ensure!(
        spell.record_count != 0 && spell.field_count == SPELL_FIELDS,
        "Spell.dbc must have {SPELL_FIELDS} fields"
    );
    let strings = spell.strings();
    let ranges = index("SpellRange.dbc", &files["SpellRange.dbc"], 6)?;
    let cast_times = index("SpellCastTimes.dbc", &files["SpellCastTimes.dbc"], 2)?;
    let durations = index("SpellDuration.dbc", &files["SpellDuration.dbc"], 2)?;
    let rune_costs = index("SpellRuneCost.dbc", &files["SpellRuneCost.dbc"], 5)?;
    let items = index("Item.dbc", &files["Item.dbc"], 7)?;
    let forms = index(
        "SpellShapeshiftForm.dbc",
        &files["SpellShapeshiftForm.dbc"],
        23,
    )?;
    let tabs = index("TalentTab.dbc", &files["TalentTab.dbc"], 21)?;
    let mut by_id = BTreeMap::new();
    let mut mounts = Vec::new();
    let mut stealth_aura = Vec::new();
    for row in spell.integer_rows(None)? {
        let id = row[0];
        if id != 0 {
            if (0..3).any(|e| row[71 + e] == 6 && row[95 + e] == 78) {
                mounts.push(id);
            }
            if row[95..98].contains(&STEALTH_AURA) {
                stealth_aura.push(id);
            }
            by_id.insert(id, row);
        }
    }
    mounts.sort_unstable();
    stealth_aura.sort_unstable();
    let mut classes: BTreeMap<_, BTreeSet<u32>> = CLASS_IDS
        .into_iter()
        .map(|id| (id, BTreeSet::new()))
        .collect();
    for row in files["SkillLineAbility.dbc"].integer_rows(Some(5))? {
        for (&class, spells) in &mut classes {
            if row[4] & (1 << (class - 1)) != 0 && row[2] != 0 {
                spells.insert(row[2]);
            }
        }
    }
    for row in files["Talent.dbc"].integer_rows(Some(9))? {
        if let Some(tab) = tabs.get(&row[1]) {
            for (&class, spells) in &mut classes {
                if tab[20] & (1 << (class - 1)) != 0 {
                    spells.extend(
                        row[4..9]
                            .iter()
                            .copied()
                            .filter(|id| by_id.contains_key(id)),
                    );
                }
            }
        }
    }
    let names: BTreeMap<_, _> = by_id
        .iter()
        .map(|(&id, row)| (id, dbc_string(strings, row[136])))
        .collect();
    let ranks: BTreeMap<_, _> = by_id
        .iter()
        .map(|(&id, row)| (id, dbc_string(strings, row[153])))
        .collect();
    let mut by_name: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
    for (&id, name) in &names {
        if !name.is_empty() {
            by_name.entry(name).or_default().push(id);
        }
    }
    for spells in classes.values_mut() {
        let extra: Vec<_> = spells
            .iter()
            .filter_map(|id| names.get(id))
            .filter_map(|name| by_name.get(name.as_str()))
            .flatten()
            .copied()
            .collect();
        spells.extend(extra);
        spells.retain(|id| by_id.contains_key(id));
    }
    let selected: BTreeSet<_> = classes.values().flatten().chain(&mounts).copied().collect();
    let mut families: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut family_id_by_name = BTreeMap::new();
    let rank_pattern = regex::Regex::new(r"\ARank (\d+)\z")?;
    let rank_number = |id: u32| -> (usize, String) {
        // Compare arbitrary-length ranks without integer overflow. Python's
        // decimal digits can be localized, so map each recognized Nd digit.
        let Some(caps) = rank_pattern.captures(&ranks[&id]) else {
            return (0, String::new());
        };
        let digits: String = caps[1].chars().map(decimal_digit).collect();
        let digits = digits.trim_start_matches('0');
        (digits.len(), digits.to_owned())
    };
    for (name, ids) in by_name {
        let mut chosen: Vec<_> = ids.into_iter().filter(|id| selected.contains(id)).collect();
        if let Some(&id) = chosen.first() {
            family_id_by_name.insert(name, id);
            chosen.sort_by_cached_key(|&spell| std::cmp::Reverse((rank_number(spell), spell)));
            families.insert(id, chosen);
        }
    }
    let mut records = Vec::new();
    let mut stealth_required = Vec::new();
    let requirement_keys = [
        ("stance_mask", 12),
        ("stance_exclude", 14),
        ("targets", 16),
        ("target_creature_type", 17),
        ("spell_focus", 18),
        ("facing_flags", 19),
        ("caster_aura_state", 20),
        ("target_aura_state", 21),
        ("caster_aura_state_not", 22),
        ("target_aura_state_not", 23),
        ("caster_aura_spell", 24),
        ("target_aura_spell", 25),
        ("exclude_caster_aura_spell", 26),
        ("exclude_target_aura_spell", 27),
        ("attributes", 4),
        ("attributes_ex", 5),
        ("attributes_ex2", 6),
        ("attributes_ex3", 7),
        ("attributes_ex4", 8),
        ("attributes_ex5", 9),
        ("attributes_ex6", 10),
        ("attributes_ex7", 11),
    ];
    for id in selected {
        let row = &by_id[&id];
        let name = &names[&id];
        let rank = &ranks[&id];
        if row[4] & ONLY_STEALTHED != 0 {
            stealth_required.push(id);
        }
        let (offensive, periodic, direct) = attack_flags(row);
        let range = lookup(&ranges, row[46], id, "range")?;
        let cast = lookup(&cast_times, row[28], id, "cast time")?;
        let duration = lookup(&durations, row[40], id, "duration")?;
        let runes = lookup(&rune_costs, row[226], id, "rune cost")?;
        let range = if let Some(row) = range {
            json!({
                "hostile_min": finite_float(f32::from_bits(row[1]))?,
                "friendly_min": finite_float(f32::from_bits(row[2]))?,
                "hostile_max": finite_float(f32::from_bits(row[3]))?,
                "friendly_max": finite_float(f32::from_bits(row[4]))?,
                "flags": row[5],
            })
        } else {
            Value::Null
        };
        let reagents: Vec<_> = (0..8)
            .filter(|&i| row[52 + i] != 0)
            .map(|i| json!({"item": row[52+i] as i32, "count": row[60+i]}))
            .collect();
        let modifiers: Vec<_> = (0..3)
            .filter(|&i| matches!(row[95 + i], 107 | 108) && row[110 + i] == 14)
            .map(|i| {
                json!({"aura_type": row[95+i], "base_points": row[80+i] as i32,
                "family_flags": &row[122+i*3..125+i*3], "percent": row[95+i] == 108})
            })
            .collect();
        let requirements: BTreeMap<_, _> = requirement_keys
            .iter()
            .map(|&(key, i)| (key, row[i]))
            .collect();
        let member_classes: Vec<_> = CLASS_IDS
            .iter()
            .copied()
            .filter(|class| classes[class].contains(&id))
            .collect();
        records.push(json!({
            "id": id, "name": name, "rank": rank,
            "family_id": family_id_by_name.get(name.as_str()).copied().unwrap_or(id),
            "classes": member_classes, "power_type": row[41] as i32,
            "cost": {"base": row[42], "per_level": row[43], "percent": row[204], "per_second": row[44],
                "per_second_per_level": row[45], "use_all_power": row[5] & 2 != 0},
            "cooldown_ms": row[29], "category_cooldown_ms": row[30],
            "global_cooldown": {"category": row[205], "duration_ms": row[206]},
            "cast_time_ms": cast.map_or(0, |r| r[1]),
            "duration_ms": duration.map_or(0, |r| r[1] as i32),
            "range": range,
            "runes": runes.map(|r| json!({"blood": r[1], "frost": r[2], "unholy": r[3], "runic_power_gain": r[4]})),
            "reagents": reagents,
            "equipment": {"class": row[68] as i32, "subclass_mask": row[69] as i32, "inventory_mask": row[70] as i32},
            "requirements": requirements, "spell_family": row[208], "family_flags": &row[209..212],
            "requires_combo_points": row[5] & 0x00500000 != 0,
            "cost_spell_modifiers": modifiers, "school_mask": row[225], "attack_spell": offensive, "damage_over_time": periodic, "direct_damage": direct,
        }));
    }
    ensure!(
        !records.is_empty(),
        "no class spells found in the supplied DBC files"
    );
    let hashes: BTreeMap<_, _> = files
        .iter()
        .map(|(&name, table)| (name, hash(table.source())))
        .collect();
    let items: BTreeMap<_, _> = items
        .into_iter()
        .map(|(id, row)| {
            (
                id,
                json!({"class": row[1], "subclass": row[2], "inventory_type": row[6]}),
            )
        })
        .collect();
    let forms: BTreeMap<_, _> = forms
        .into_iter()
        .map(|(id, row)| (id, json!({"flags": row[19], "attack_speed_ms": row[22]})))
        .collect();
    Ok(json!({
        "format_version": 2, "source": {"client_build": BUILD, "sha256": hashes}, "classes": CLASS_IDS,
        "spells": records, "mount_spell_ids": mounts, "spell_families": families,
        "items": items, "shapeshift_forms": forms, "stealth_required_spells": stealth_required,
        "stealth_aura_spells": stealth_aura,
    }))
}

fn decimal_digit(ch: char) -> char {
    if ch.is_ascii_digit() {
        return ch;
    }
    // Every Unicode Nd run is a sequence of ten consecutive decimal digits;
    // adjacent sequences (e.g. mathematical forms) are still multiples of ten.
    use std::sync::OnceLock;
    static DECIMAL: OnceLock<regex::Regex> = OnceLock::new();
    let decimal = DECIMAL.get_or_init(|| regex::Regex::new(r"\A\d\z").expect("decimal pattern"));
    let mut n = ch as u32;
    while char::from_u32(n - 1).is_some_and(|prev| decimal.is_match(prev.encode_utf8(&mut [0; 4])))
    {
        n -= 1;
    }
    char::from_digit((ch as u32 - n) % 10, 10).expect("modulo ten")
}

struct AcquisitionExport {
    format_version: u32,
    source_kind: String,
    source_utc: String,
    spell_dbc_sha256: String,
    items: Vec<[u32; 7]>,
    trainers: Vec<[u32; 8]>,
    riding: Vec<[u32; 7]>,
}

fn granted_rank(row: &[u32]) -> u32 {
    // AzerothCore EffectLearnSkill uses the fixed skill step * 75.
    (0..3)
        .filter(|&j| {
            matches!(row[71 + j], 44 | 118)
                && row[110 + j] == 762
                && row[74 + j] == 1
                && row[77 + j] == 0
                && row[80 + j] <= 3
        })
        .map(|j| 75 * (row[80 + j] + 1))
        .max()
        .unwrap_or(0)
}

/// Fixed positive self-only speed bonus. Do not infer a scripted/scaling amount.
fn fixed_speed_bonus(row: &[u32], aura: u32) -> Option<u32> {
    let mut speeds = (0..3)
        .filter(|&j| {
            row[71 + j] == 6
                && row[95 + j] == aura
                && row[74 + j] == 1
                && row[77 + j] == 0
                && row[86 + j] == 1
                && row[89 + j] == 0
        })
        .map(|j| i64::from(row[80 + j] as i32) + 1);
    let speed = speeds.next()?;
    (speeds.next().is_none() && speed > 0)
        .then(|| u32::try_from(speed).ok())
        .flatten()
}

pub(super) fn travel_metadata(dir: &Path, base: &Value, acquisition_path: &Path) -> Result<Value> {
    let acquisition_bytes = fs::read(acquisition_path)?;
    let json: Value = serde_json::from_slice(&acquisition_bytes)?;
    let input = AcquisitionExport {
        format_version: serde_json::from_value(json["format_version"].clone())?,
        source_kind: serde_json::from_value(json["source_kind"].clone())?,
        source_utc: serde_json::from_value(json["source_utc"].clone())?,
        spell_dbc_sha256: serde_json::from_value(json["spell_dbc_sha256"].clone())?,
        items: serde_json::from_value(json["items"].clone())?,
        trainers: serde_json::from_value(json["trainers"].clone())?,
        riding: serde_json::from_value(json["riding"].clone())?,
    };
    ensure!(
        input.format_version == 1 && input.source_kind == "deployed_world_read_only",
        "unverified mount acquisition evidence"
    );
    let spell = open_named(dir, "Spell.dbc", "travel metadata")?;
    ensure!(
        hash(spell.source()) == input.spell_dbc_sha256,
        "acquisition export and runtime Spell.dbc differ"
    );
    let rows = index("Spell.dbc", &spell, SPELL_FIELDS)?;
    let deployed = generate(dir)?;
    let actual = deployed["spells"]
        .as_array()
        .context("missing deployed spells")?
        .iter()
        .filter_map(|row| Some((u32::try_from(row["id"].as_u64()?).ok()?, row)))
        .collect::<BTreeMap<_, _>>();
    let old = base["spells"]
        .as_array()
        .context("missing base spells")?
        .iter()
        .filter_map(|row| Some((u32::try_from(row["id"].as_u64()?).ok()?, row)))
        .collect::<BTreeMap<_, _>>();
    let compatible = |spell| {
        old.get(&spell)
            .zip(actual.get(&spell))
            .is_some_and(|(a, b)| a == b)
    };
    // SkillLineAbility 777 is the Mounts collection. A directly granted
    // known player mount need not appear in a vendor/trainer acquisition export.
    let skill_line = open_named(dir, "SkillLineAbility.dbc", "travel metadata")?;
    let player_mounts = skill_line
        .integer_rows(Some(5))?
        .filter(|row| row[1] == 777)
        .map(|row| row[2])
        .collect::<BTreeSet<_>>();
    let riding = input
        .riding
        .iter()
        .filter_map(|row| Some((row[0], granted_rank(rows.get(&row[0])?))))
        .collect::<BTreeMap<_, _>>();
    type Paths = BTreeMap<u32, BTreeSet<(u32, u32, Vec<u32>)>>;
    let mut paths = Paths::new();
    for [spell, level, skill, rank, a, b, c] in input.items {
        if skill == 762 && rank > 0 && level > 0 {
            let req = [a, b, c]
                .into_iter()
                .filter(|&x| x != 0)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            paths.entry(spell).or_default().insert((level, rank, req));
        }
    }
    for [spell, teacher, level, skill, rank, a, b, c] in input.trainers {
        let Some(row) = rows.get(&teacher) else {
            continue;
        };
        if level == 0
            || !matches!(skill, 0 | 762)
            || (teacher != spell && !(0..3).any(|j| row[71 + j] == 36 && row[116 + j] == spell))
        {
            continue;
        }
        let required = [a, b, c];
        let grant = required
            .iter()
            .filter_map(|x| riding.get(x))
            .copied()
            .max()
            .unwrap_or(0)
            .max(granted_rank(row))
            .max(if skill == 762 { rank } else { 0 });
        if grant > 0 {
            let req = required
                .into_iter()
                .filter(|&x| x != 0)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            paths.entry(spell).or_default().insert((level, grant, req));
        }
    }
    let base_ids = base["mount_spell_ids"]
        .as_array()
        .context("missing base mounts")?
        .iter()
        .filter_map(|x| u32::try_from(x.as_u64()?).ok())
        .collect::<BTreeSet<_>>();
    let mut mounts = BTreeMap::new();
    for spell in deployed["mount_spell_ids"]
        .as_array()
        .context("missing deployed mounts")?
        .iter()
        .filter_map(|x| u32::try_from(x.as_u64()?).ok())
    {
        let row = &rows[&spell];
        let requirements = paths.get(&spell);
        let speed = (0..3)
            .filter(|&j| {
                row[71 + j] == 6 && row[95 + j] == 32 && row[74 + j] == 1 && row[77 + j] == 0
            })
            .map(|j| i64::from(row[80 + j] as i32) + 1)
            .collect::<Vec<_>>();
        let conflicting = (0..3).any(|j| {
            !matches!(row[71 + j], 0 | 6 | 77)
                || (row[71 + j] == 6 && !matches!(row[95 + j], 78 | 32))
        });
        if !base_ids.contains(&spell)
            || !compatible(spell)
            || speed.len() != 1
            || speed[0] <= 0
            || conflicting
            || row[224] != 0
        {
            continue;
        }
        if let Some(requirements) = requirements {
            mounts.insert(spell,json!({"ground_speed_percent":speed[0],"requirements":requirements.iter().map(|(level,rank,required)|json!({"level":(*level).max(row[39]),"riding_rank":rank,"required_spells":required})).collect::<Vec<_>>()}));
        } else if player_mounts.contains(&spell)
            && actual.get(&spell).is_some_and(|record| record["duration_ms"].as_i64() == Some(-1))
            && (0..3).all(|j| row[71+j] == 0 || (row[86+j] == 1 && row[89+j] == 0))
            // Acherus Deathcharger is the reviewed quest 12687 reward, with
            // stock linked visual 50772. Keep other unreviewed scripts out.
            && (!row[71..74].contains(&77) || spell == 48778)
        {
            mounts.insert(
                spell,
                json!({"ground_speed_percent":speed[0],"requirements":[],
                "player_mount_skill_line":true}),
            );
        }
    }
    let forms = [783, 2645]
        .into_iter()
        .filter_map(|spell| {
            let row = rows.get(&spell)?;
            // AzerothCore HandleShapeshiftBoosts applies passive 5419 in
            // FORM_TRAVEL (3); Ghost Wolf carries aura 31 directly (form 16).
            let (form, speed_source) = if spell == 783 { (3, 5419) } else { (16, spell) };
            let bonus = fixed_speed_bonus(rows.get(&speed_source)?, 31)?;
            (compatible(spell)
                && row[39] > 0
                && row[224] == 0
                && (0..3).any(|j| row[71 + j] == 6 && row[95 + j] == 36 && row[110 + j] == form))
            .then(|| (spell, json!({"level":row[39],"ground_speed_percent":bonus})))
        })
        .collect::<BTreeMap<_, _>>();
    let area = open_named(dir, "AreaTable.dbc", "travel environment")?;
    let wmo = open_named(dir, "WMOAreaTable.dbc", "travel environment")?;
    ensure!(
        area.field_count == 36 && wmo.field_count == 28,
        "unsupported area DBC layout"
    );
    let mut areas = BTreeMap::new();
    for row in area.integer_rows(None)? {
        if row[0] != 0 {
            ensure!(
                areas.insert(row[0], row[4]).is_none(),
                "ambiguous area identifiers"
            );
        }
    }
    let mut overrides = BTreeMap::new();
    for row in wmo.integer_rows(None)? {
        if row[9] & 6 != 0 {
            ensure!(
                overrides
                    .insert((row[1] as i32, row[2] as i32, row[3] as i32), row[9] & 6)
                    .is_none(),
                "ambiguous WMO identifiers"
            );
        }
    }
    let mut hashes: BTreeMap<String, String> =
        serde_json::from_value(deployed["source"]["sha256"].clone())?;
    for name in ["AreaTable.dbc", "WMOAreaTable.dbc"] {
        hashes.insert(name.to_owned(), hash(&fs::read(dir.join(name))?));
    }
    Ok(
        json!({"format_version":1,"source":{"kind":input.source_kind,"utc":input.source_utc,"acquisition_sha256":hash(&acquisition_bytes),"sha256":hashes},"mounts":mounts,"forms":forms,"environment":{"areas":areas.into_iter().collect::<Vec<_>>(),"wmo_overrides":overrides.into_iter().map(|((a,b,c),flags)|json!([a,b,c,flags])).collect::<Vec<_>>()}}),
    )
}
