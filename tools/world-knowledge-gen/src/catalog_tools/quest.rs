use super::*;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

static WORDS: LazyLock<Regex> = LazyLock::new(|| Regex::new("[a-z0-9]+").unwrap());
static ACTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(use|cast|apply|administer|heal|cure|bless|inoculat\w*|resurrect|charge|cleanse|dispel|revive|poison|extinguish|deactivate|activate)(?:\s+[\w'-]+){0,2}\s*$"
).unwrap()
});
static SPELL_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(?:[\w'-]+\s+){0,4}(on|at|against|upon)\b").unwrap());
static ITEM_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(on|at|against|upon)\b").unwrap());
static ITEM_VERB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(use|apply|administer)\b").unwrap());
const SENTENCE: [char; 5] = ['.', '!', '?', ';', ','];
const COLUMNS: [&str; 20] = [
    "ID",
    "LogTitle",
    "LogDescription",
    "QuestDescription",
    "QuestCompletionLog",
    "ObjectiveText1",
    "ObjectiveText2",
    "ObjectiveText3",
    "ObjectiveText4",
    "StartItem",
    "RequiredItemId1",
    "RequiredItemId2",
    "RequiredItemId3",
    "RequiredItemId4",
    "RequiredItemId5",
    "RequiredItemId6",
    "RequiredNpcOrGo1",
    "RequiredNpcOrGo2",
    "RequiredNpcOrGo3",
    "RequiredNpcOrGo4",
];

fn fold(text: &str) -> String {
    text.to_lowercase().replace('ß', "ss").replace('ς', "σ")
}

fn literal<'a>(text: &'a str, term: &'a str) -> impl Iterator<Item = (usize, usize)> + 'a {
    text.match_indices(term).filter_map(move |(start, _)| {
        let end = start + term.len();
        let word = |c: char| c.is_alphanumeric() || c == '_';
        if text[..start].chars().next_back().is_some_and(word)
            || text[end..].chars().next().is_some_and(word)
        {
            return None;
        }
        Some((start, end))
    })
}

fn beginning(text: &str, end: usize, count: usize) -> usize {
    text[..end]
        .char_indices()
        .rev()
        .nth(count.saturating_sub(1))
        .map_or(0, |(i, _)| i)
}

fn ending(text: &str, start: usize, count: usize) -> usize {
    text[start..]
        .char_indices()
        .nth(count)
        .map_or(text.len(), |(i, _)| i + start)
}

fn near_action(text: &str, start: usize, end: usize) -> bool {
    let sentence_start = text[..start].rfind(SENTENCE).map_or(0, |i| i + 1);
    let sentence_end = text[end..].find(SENTENCE).map_or(text.len(), |i| i + end);
    ACTION.is_match(&text[sentence_start.max(beginning(text, start, 80))..start])
        && SPELL_SUFFIX.is_match(&text[end..sentence_end.min(ending(text, end, 50))])
}

fn named(name: &str, text: &str) -> bool {
    let name = fold(name.trim());
    if name.is_empty() {
        return false;
    }
    let plural = if let Some(base) = name.strip_suffix('y') {
        format!("{base}ies")
    } else {
        format!("{name}s")
    };
    literal(text, &name).next().is_some() || literal(text, &plural).next().is_some()
}

fn specific(name: &str) -> BTreeSet<String> {
    WORDS
        .find_iter(&fold(name))
        .map(|m| m.as_str())
        .filter(|w| {
            w.len() >= 4 && !matches!(*w, "creature" | "enemy" | "monster" | "target" | "unit")
        })
        .map(ToOwned::to_owned)
        .collect()
}

// Signed targets mirror the quest SQL encoding: creature > 0, game object < 0.
fn grounded(
    targets: &[i64],
    names: &BTreeMap<i64, String>,
    spawns: &BTreeSet<i64>,
    clause: &str,
) -> Vec<(i64, i64)> {
    let name = |id: &i64| names.get(id).map_or("", String::as_str);
    if let [entry] = targets {
        if *entry <= 0 {
            return Vec::new();
        }
        if spawns.contains(entry) || named(name(entry), clause) {
            return vec![(*entry, *entry)];
        }
        let credit = specific(name(entry));
        let candidates: Vec<_> = names
            .iter()
            .filter_map(|(&id, name)| {
                let terms = specific(name);
                (!terms.is_disjoint(&credit)).then_some((id, name, terms))
            })
            .collect();
        let mut matches: Vec<_> = candidates
            .iter()
            .filter(|(_, n, _)| named(n, clause))
            .map(|(id, _, _)| *id)
            .collect();
        if matches.is_empty() {
            matches = candidates
                .iter()
                .filter(|(_, _, terms)| {
                    terms
                        .iter()
                        .any(|term| literal(clause, term).next().is_some())
                })
                .map(|(id, _, _)| *id)
                .collect();
        } else {
            if matches.iter().any(|e| spawns.contains(e)) {
                matches.retain(|e| spawns.contains(e));
            }
            let specificity = |id: &i64| WORDS.find_iter(&fold(name(id))).count();
            let max = matches.iter().map(specificity).max().unwrap();
            matches.retain(|id| specificity(id) == max);
        }
        if let [candidate] = matches.as_slice() {
            vec![(*entry, *candidate)]
        } else {
            Vec::new()
        }
    } else {
        targets
            .iter()
            .filter(|entry| **entry > 0 && named(name(entry), clause))
            .map(|entry| (*entry, *entry))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

fn spell_names(
    path: &Path,
    schema_path: &Path,
) -> Result<BTreeMap<String, (String, BTreeSet<u32>)>> {
    let dbc = crate::dbc::read_wdbc(
        path,
        crate::dbc::ReadOptions {
            require_exact_record_size: true,
            string_block_policy: crate::dbc::StringBlockPolicy::Within,
            ..Default::default()
        },
    )?;
    let name_index = schema(schema_path)?
        .iter()
        .position(|n| n.eq_ignore_ascii_case("Name_Lang_enUS"))
        .filter(|i| *i < dbc.field_count)
        .context("spell DBC schema has no compatible Name_Lang_enUS field")?;
    let mut names = BTreeMap::<_, (_, BTreeSet<_>)>::new();
    for record in dbc.records() {
        let id = crate::dbc::u32_at(record, 0);
        let start = crate::dbc::u32_at(record, name_index) as usize;
        if id == 0 {
            continue;
        }
        let Some(bytes) = dbc.strings().get(start..) else {
            continue;
        };
        let Some(end) = bytes.iter().position(|b| *b == 0) else {
            continue;
        };
        let name = String::from_utf8_lossy(&bytes[..end]);
        let name = name.trim();
        if !name.is_empty() {
            names
                .entry(fold(name))
                .or_insert_with(|| (name.to_owned(), BTreeSet::new()))
                .1
                .insert(id);
        }
    }
    Ok(names)
}

pub(super) fn build(root: &Path, dbc_dir: &Path, input: &Path) -> Result<Value> {
    let sql_dir = root.join("data/sql/base/db_world");
    let [
        quest_path,
        item_path,
        creature_path,
        spawn_path,
        spell_schema,
    ] = [
        "quest_template.sql",
        "item_template.sql",
        "creature_template.sql",
        "creature.sql",
        "spell_dbc.sql",
    ]
    .map(|name| sql_dir.join(name));
    let spell_path = dbc_dir.join("Spell.dbc");
    let sources = [
        &quest_path,
        &item_path,
        &creature_path,
        &spawn_path,
        &spell_schema,
        &spell_path,
    ];
    for path in sources {
        ensure!(
            path.is_file(),
            "missing quest spell source: {}",
            path.display()
        );
    }
    let spells = spell_names(&spell_path, &spell_schema)?;
    let mut first_words = BTreeMap::<&str, Vec<(&str, BTreeSet<&str>)>>::new();
    for term in spells.keys() {
        let words: Vec<_> = WORDS.find_iter(term).map(|m| m.as_str()).collect();
        if words.len() >= 2 {
            first_words
                .entry(words[0])
                .or_default()
                .push((term, words.into_iter().collect()));
        }
    }
    let mut items = BTreeMap::new();
    schema_rows(
        &item_path,
        ["entry", "name", "spellid_1", "spelltrigger_1"],
        |r| {
            let (id, spell) = (integer(r[0])?, integer(r[2])?);
            if id != 0 && spell != 0 && integer(r[3])? == 0 {
                items.insert(id, (r[1].unwrap_or_default().to_owned(), spell));
            }
            Ok(())
        },
    )?;
    let mut creatures = BTreeMap::new();
    schema_rows(&creature_path, ["entry", "name"], |r| {
        let id = integer(r[0])?;
        if id != 0 {
            creatures.insert(id, r[1].unwrap_or_default().to_owned());
        }
        Ok(())
    })?;
    let mut spawns = BTreeSet::new();
    schema_rows(&spawn_path, ["id1", "id2", "id3"], |r| {
        for field in r {
            let id = integer(field)?;
            if id != 0 {
                spawns.insert(id);
            }
        }
        Ok(())
    })?;
    let mut rules = Map::new();
    let mut item_rules = Map::new();
    let mut unresolved = Vec::new();
    schema_rows(&quest_path, COLUMNS, |r| {
        let quest = integer(r[0])?;
        if quest == 0 {
            return Ok(());
        }
        let text = r[1..9]
            .iter()
            .map(|s| s.unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" ");
        if text.trim().is_empty() {
            return Ok(());
        }
        let text = fold(&text);
        let title = r[1].unwrap_or_default();
        let targets = r[16..]
            .iter()
            .map(|v| integer(*v))
            .collect::<Result<Vec<_>>>()?;
        let targets: Vec<_> = targets.into_iter().filter(|v| *v != 0).collect();
        let eligible = r[9..16]
            .iter()
            .map(|v| integer(*v))
            .collect::<Result<BTreeSet<_>>>()?;
        let mut item_matches = Vec::new();
        for id in eligible {
            let Some((name, spell)) = items.get(&id) else {
                continue;
            };
            if name.trim().is_empty() {
                continue;
            }
            if let Some((_, end)) = literal(&text, &fold(name.trim())).find(|&(start, end)| {
                ITEM_VERB.is_match(&text[beginning(&text, start, 40)..start])
                    && ITEM_SUFFIX.is_match(&text[end..ending(&text, end, 60)])
            }) {
                item_matches.push((id, name.trim(), *spell, end));
            }
        }
        if let Some(&(_, _, _, end)) = item_matches.first() {
            let clause = text[end..].split(SENTENCE).next().unwrap_or_default();
            let grounded = grounded(&targets, &creatures, &spawns, clause);
            if let ([(id, name, spell, _)], [(objective, entry)]) =
                (item_matches.as_slice(), grounded.as_slice())
            {
                item_rules.insert(
                    quest.to_string(),
                    json!({"kind":"creature","entry":entry,
                    "objective_entry":objective,"item":id,"spell":spell,"count":1,"name":name,
                    "source":"quest_text_quest_item_and_item_template"}),
                );
            } else {
                let ids: Vec<_> = item_matches.iter().map(|m| m.0).collect();
                unresolved.push(json!({"quest":quest,"title":title,"reason":"ambiguous quest item use","items":ids}));
            }
            return Ok(());
        }
        if targets.is_empty() {
            return Ok(());
        }
        let words: BTreeSet<_> = WORDS.find_iter(&text).map(|m| m.as_str()).collect();
        let mut matches = Vec::new();
        for word in &words {
            for (term, term_words) in first_words.get(word).into_iter().flatten() {
                if term_words.is_subset(&words)
                    && let Some((a, b)) = literal(&text, term).next()
                    && near_action(&text, a, b)
                {
                    matches.push((a, b, *term));
                }
            }
        }
        let found: BTreeSet<_> = matches
            .iter()
            .filter(|(a, b, _)| {
                !matches
                    .iter()
                    .any(|(c, d, _)| c <= a && b <= d && (a, b) != (c, d))
            })
            .map(|(_, _, term)| *term)
            .collect();
        if found.is_empty() {
            return Ok(());
        }
        let [target] = targets.as_slice() else {
            unresolved.push(json!({"quest":quest,"title":title,"reason":"multiple quest targets","spell_names":found}));
            return Ok(());
        };
        let kind = if *target < 0 {
            "gameobject"
        } else {
            "creature"
        };
        let entries: Vec<_> = found
            .into_iter()
            .map(|term| {
                let (name, ids) = &spells[term];
                json!({"kind":kind,"entry":target.unsigned_abs(),"name":name,"spells":ids,
                "source":"quest_text_and_spell_dbc"})
            })
            .collect();
        rules.insert(quest.to_string(), json!(entries));
        Ok(())
    })?;
    let mut document: Value = serde_json::from_reader(BufReader::new(File::open(input)?))?;
    let mut provenance = Map::new();
    for path in sources {
        let name = path
            .file_name()
            .context("quest source name")?
            .to_string_lossy()
            .into_owned();
        provenance.insert(name, json!(sha256(path)?));
    }
    let version = document["format_version"].as_u64().unwrap_or(0).max(5);
    document["format_version"] = json!(version);
    document["quest_spell_rules"] = json!(rules);
    document["quest_item_use_rules"] = json!(item_rules);
    document["unresolved_quest_action_hints"] = json!(unresolved);
    document["source"]["quest_spell_rule_generator"] = json!("tools/generate_quest_spell_hints.py");
    document["source"]["quest_spell_inputs"] = json!(provenance);
    Ok(document)
}

pub(super) fn run(args: &[OsString]) -> Result<()> {
    let mut root = None;
    let mut dbc = None;
    let mut input = None;
    let mut output = None;
    let mut verbose = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--dbc-dir") => dbc = Some(args.next().context("missing --dbc-dir")?),
            Some("--quest-hints") => {
                input = Some(PathBuf::from(args.next().context("missing --quest-hints")?))
            }
            Some("--output") => {
                output = Some(PathBuf::from(args.next().context("missing --output")?))
            }
            Some("--verbose-unresolved") => verbose = true,
            Some(a) if a.starts_with('-') => bail!("unknown option {a}"),
            _ if root.is_none() => root = Some(arg),
            _ => bail!("unexpected positional argument {arg:?}"),
        }
    }
    let root = root.context("missing AzerothCore source root")?;
    let dbc = dbc.context("provide --dbc-dir")?;
    let input = input.unwrap_or_else(default_catalog);
    let output = output.unwrap_or_else(|| input.clone());
    let document = build(Path::new(root), Path::new(dbc), &input)?;
    atomic_json(&output, &document)?;
    println!(
        "wrote {} quest spell rules to {}",
        document["quest_spell_rules"]
            .as_object()
            .map_or(0, Map::len),
        output.display()
    );
    println!(
        "generated {} quest-bound item-use rules",
        document["quest_item_use_rules"]
            .as_object()
            .map_or(0, Map::len)
    );
    if let Some(unresolved) = document["unresolved_quest_action_hints"].as_array() {
        println!("could not ground {} matched quest rules", unresolved.len());
        if verbose {
            for candidate in unresolved {
                let details = candidate
                    .get("spell_names")
                    .or_else(|| candidate.get("items"))
                    .and_then(Value::as_array);
                let details = details
                    .into_iter()
                    .flatten()
                    .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
                    .collect::<Vec<_>>()
                    .join(", ");
                println!(
                    "unresolved quest {}: {} [{}] ({details})",
                    candidate["quest"],
                    candidate["title"].as_str().unwrap_or_default(),
                    candidate["reason"].as_str().unwrap_or_default()
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_ground_unique_targets_in_context() {
        let names = [
            (21731, "Encased Electromental".into()),
            (21729, "Electromental".into()),
            (7, "Bladespire Ogre".into()),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            grounded(
                &[21731],
                &names,
                &BTreeSet::new(),
                "on the resultant electromental to encase it"
            ),
            [(21731, 21729)]
        );
        assert!(grounded(&[21731], &names, &BTreeSet::new(), "on the nearby ogre").is_empty());
        assert_eq!(
            grounded(
                &[21729, 7],
                &names,
                &BTreeSet::new(),
                "on the electromentals"
            ),
            [(21729, 21729)]
        );
        assert!(literal("veryname_name name", "name").eq([(14, 18)]));
    }
}
