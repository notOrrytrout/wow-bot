use super::*;
use serde_json::{Value, json};
use std::fmt::Write as _;

pub(super) fn skinning(input: &Path, output: &Path) -> Result<()> {
    let mut entries = BTreeSet::new();
    schema_rows(input, ["entry", "skinloot", "type_flags"], |r| {
        let [entry, loot, flags] = r.map(integer);
        let (entry, loot, flags) = (entry?, loot?, flags?);
        if entry > 0 && loot > 0 && flags & (0x100 | 0x200 | 0x8000) == 0 {
            entries.insert(entry);
        }
        Ok(())
    })?;
    let entries: Vec<_> = entries.into_iter().collect();
    let source = sha256(input)?;
    let mut data = format!("// Generated from creature_template.sql (SHA256 {source}).\n&[\n");
    for chunk in entries.chunks(12) {
        writeln!(
            data,
            "    {},",
            chunk
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )?;
    }
    fs::write(output, data + "]\n")?;
    println!("{} normal Skinning template IDs", entries.len());
    Ok(())
}

pub(super) fn professions(root: &Path, output: &Path) -> Result<()> {
    let names = ["DISENCHANT", "MILLING", "PROSPECTING"];
    let sources =
        names.map(|name| root.join(format!("{}_loot_template.sql", name.to_ascii_lowercase())));
    let mut loot: [BTreeSet<i64>; 3] = std::array::from_fn(|_| BTreeSet::new());
    for (path, set) in sources.iter().zip(&mut loot) {
        schema_rows(path, ["Entry"], |[item]| {
            set.insert(integer(item)?);
            Ok(())
        })?;
    }
    let input = root.join("item_template.sql");
    let mut eligible: [BTreeMap<i64, u16>; 3] = std::array::from_fn(|_| BTreeMap::new());
    schema_rows(
        &input,
        [
            "entry",
            "class",
            "Quality",
            "Flags",
            "RequiredSkillRank",
            "RequiredDisenchantSkill",
            "DisenchantID",
        ],
        |r| {
            let item = integer(r[0])?;
            if item <= 0 {
                return Ok(());
            }
            let flags = integer(r[3])?;
            if let Ok(rank) = u16::try_from(integer(r[4])?) {
                for (kind, flag) in [(1, 0x20000000), (2, 0x00040000)] {
                    if flags & flag != 0 && loot[kind].contains(&item) {
                        eligible[kind].insert(item, rank);
                    }
                }
            }
            if let Ok(rank) = u16::try_from(integer(r[5])?)
                && matches!(integer(r[1])?, 2 | 4)
                && (2..=4).contains(&integer(r[2])?)
            {
                let id = integer(r[6])?;
                if id > 0 && loot[0].contains(&id) {
                    eligible[0].insert(item, rank);
                }
            }
            Ok(())
        },
    )?;
    // Keep legacy provenance headers stable for byte-for-byte generated data comparison.
    let mut data =
        String::from("// Generated from stock SQL with tools/generate_profession_processing.py.\n");
    for path in std::iter::once(&input).chain(&sources) {
        let name = path
            .file_name()
            .context("source name missing")?
            .to_string_lossy();
        writeln!(data, "// {name} SHA256 {}", sha256(path)?)?;
    }
    for (name, entries) in names.into_iter().zip(eligible) {
        writeln!(data, "const {name}_ITEMS: &[(u32, u16)] = &[")?;
        let entries: Vec<_> = entries.into_iter().collect();
        for chunk in entries.chunks(8) {
            let line = chunk
                .iter()
                .map(|(item, rank)| format!("({item}, {rank})"))
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(data, "    {line},")?;
        }
        writeln!(data, "];")?;
        println!("{name}: {} verified item definitions", entries.len());
    }
    fs::write(output, data)?;
    Ok(())
}

pub(super) fn transport(args: &[OsString]) -> Result<()> {
    let repo = crate::checkout_root()
        .parent()
        .map_or_else(crate::checkout_root, Path::to_path_buf);
    let sql = repo.join("refs/azerothcore-wotlk-master-ref/data/sql/base/db_world");
    let mut transports = sql.join("transports.sql");
    let mut templates = sql.join("gameobject_template.sql");
    let mut taxi_sql = None;
    let mut taxi_dbc = None;
    let mut output = PathBuf::from("transports.generated.json");
    let mut args = args.iter();
    while let Some(option) = args.next() {
        let value: PathBuf = args
            .next()
            .with_context(|| format!("missing value for {option:?}"))?
            .into();
        match option.to_str() {
            Some("--transports-sql") => transports = value,
            Some("--gameobject-template-sql") => templates = value,
            Some("--taxipathnode-sql") => taxi_sql = Some(value),
            Some("--taxipathnode-dbc") => taxi_dbc = Some(value),
            Some("--output") => output = value,
            _ => bail!("unknown transport option {option:?}"),
        }
    }
    ensure!(
        taxi_sql.is_none() || taxi_dbc.is_none(),
        "provide only one TaxiPathNode input"
    );
    let mut nodes = BTreeMap::<i64, Vec<(i64, i64, i64)>>::new();
    if let Some(path) = &taxi_sql {
        crate::sql_dump::for_each_row(
            path,
            Some("taxipathnode_dbc"),
            Some(&[
                None,
                Some("PathID"),
                Some("NodeIndex"),
                Some("ContinentID"),
                None,
                None,
                None,
                Some("Flags"),
                None,
                None,
                None,
            ]),
            |row| {
                ensure!(
                    row.len() >= 11,
                    "taxipathnode row has {} fields; expected 11",
                    row.len()
                );
                nodes.entry(required(row.get(1))?).or_default().push((
                    required(row.get(2))?,
                    required(row.get(3))?,
                    required(row.get(7))?,
                ));
                Ok(())
            },
        )?;
    }
    if let Some(path) = &taxi_dbc {
        let dbc = crate::dbc::read_wdbc(
            path,
            crate::dbc::ReadOptions {
                minimum_record_bytes: Some(44),
                validate_field_extent: false,
                string_block_policy: crate::dbc::StringBlockPolicy::Within,
                ..Default::default()
            },
        )?;
        for record in dbc.records() {
            let field = |index| i64::from(crate::dbc::u32_at(record, index));
            nodes
                .entry(field(1))
                .or_default()
                .push((field(2), field(3), field(7)));
        }
    }
    for route in nodes.values_mut() {
        route.sort_unstable();
    }
    let mut objects = BTreeMap::new();
    crate::sql_dump::for_each_row(
        &templates,
        Some("gameobject_template"),
        Some(&[
            Some("entry"),
            Some("type"),
            None,
            None,
            None,
            None,
            None,
            None,
            Some("Data0"),
        ]),
        |row| {
            if row.len() >= 9 && row[1].as_deref() == Some("15") {
                objects.insert(required(row.first())?, required(row.get(8))?);
            }
            Ok(())
        },
    )?;
    let mut result = Vec::<Value>::new();
    let mut missing = Vec::new();
    crate::sql_dump::for_each_row(
        &transports,
        Some("transports"),
        Some(&[None, Some("entry"), Some("name")]),
        |row| {
            ensure!(
                row.len() >= 3,
                "transports row must contain guid, entry, and name"
            );
            let entry = required(row.get(1))?;
            let path = objects.get(&entry);
            let route = path.and_then(|id| nodes.get(id));
            let mut data = json!({"entry": entry, "name": row[2], "path_id": path,
                "nodes_available": route.is_some(), "legs": []});
            if let Some(route) = route {
                let stops: Vec<_> = route.iter().filter(|n| n.2 == 2).collect();
                let stop_json: Vec<_> = stops
                    .iter()
                    .enumerate()
                    .map(|(i, node)| {
                        json!({
                            "node": node.0, "map": node.1, "action_flag": node.2, "stop": i + 1
                        })
                    })
                    .collect();
                let transitions: Vec<_> = route
                    .windows(2)
                    .filter(|w| w[0].1 != w[1].1)
                    .map(|w| {
                        json!({
                            "node": w[1].0, "from_map": w[0].1, "to_map": w[1].1
                        })
                    })
                    .collect();
                let leg = |i: usize, j: usize| {
                    json!({"from_stop": i+1, "to_stop": j+1,
                    "from_map": stops[i].1, "to_map": stops[j].1, "from_node": stops[i].0,
                    "to_node": stops[j].0, "requires_ground_points": true})
                };
                let mut legs: Vec<_> = (1..stops.len()).map(|j| leg(j - 1, j)).collect();
                if stops.len() > 1 {
                    let mut closing = leg(stops.len() - 1, 0);
                    closing["wraps_path"] = json!(true);
                    legs.push(closing);
                }
                data["stops"] = json!(stop_json);
                data["map_transitions"] = json!(transitions);
                data["legs"] = json!(legs);
                data["loops"] = json!(stops.len() > 1);
            } else {
                missing.push(entry.to_string());
            }
            result.push(data);
            Ok(())
        },
    )?;
    let node_source = taxi_sql.or(taxi_dbc).map(|path| -> Result<Value> {
        Ok(json!({"file": path.file_name().context("node source name missing")?.to_string_lossy(), "sha256": sha256(&path)?}))
    }).transpose()?;
    let manifest = json!({"schema_version": 1,
        "source": "AzerothCore transports.sql and gameobject_template; TaxiPathNode data when available",
        "note": "Topology only. Boarding and exit positions must be authored and validated separately.",
        "transports": result, "taxipathnode_source": node_source});
    fs::write(&output, serde_json::to_string_pretty(&manifest)? + "\n")?;
    println!("wrote {} transports to {}", result.len(), output.display());
    if !missing.is_empty() {
        println!(
            "route nodes unavailable for {} entries: {}",
            missing.len(),
            missing.join(", ")
        );
        println!(
            "The reference SQL has no taxi path node rows; provide a populated SQL dump or TaxiPathNode.dbc."
        );
    }
    Ok(())
}
