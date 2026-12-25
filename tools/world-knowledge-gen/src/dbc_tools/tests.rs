use super::*;
use crate::dbc::fixtures::bytes;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "wow-dbc-fixture-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("create fixture: {err}"),
            }
        }
    }
    fn dbc(&self, name: &str, fields: u32, rows: &[Vec<u32>], strings: &[u8]) {
        fs::write(
            self.0.join(format!("{name}.dbc")),
            bytes(fields, rows, strings),
        )
        .unwrap();
    }
    fn command(&self, command: &str, args: &[&str]) {
        let args: Vec<_> = args
            .iter()
            .map(|arg| {
                if arg.starts_with("--") {
                    return OsString::from(arg);
                }
                self.0.join(arg).into_os_string()
            })
            .collect();
        run(command, &args).unwrap();
    }
    fn dump(&self, table: &str, columns: &[&str], rows: &[Vec<i64>]) {
        let mut dump = format!("CREATE TABLE `{table}` (\n");
        for field in columns {
            writeln!(dump, "  `{field}` int NOT NULL,").unwrap();
        }
        dump.push_str(");\n");
        for row in rows {
            writeln!(
                dump,
                "INSERT INTO `{table}` VALUES ({});",
                row.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
            )
            .unwrap();
        }
        fs::write(self.0.join(format!("{table}.sql")), dump).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn catalog_ranges_and_priorities_share_rank_family_and_input_validation() {
    let fixture = Fixture::new();
    let mut first = vec![0; SPELL_FIELDS];
    first[0] = 7;
    first[136] = 1;
    first[46] = 5;
    first[4] = ONLY_STEALTHED;
    first[95] = STEALTH_AURA;
    first[41] = u32::MAX;
    first[71] = 1;
    let mut second = first.clone();
    second[0] = 8;
    second[153] = 15;
    second[71] = 6;
    second[96] = 3;
    second[72] = 6;
    fixture.dbc("Spell", 234, &[first, second], b"\0Fixture spell\0Rank 2\0");
    let range = vec![5, 0, 0, 20.0_f32.to_bits(), 0, 0];
    fixture.dbc("SpellRange", 6, std::slice::from_ref(&range), b"\0");
    fixture.dbc("SkillLineAbility", 5, &[vec![1, 0, 7, 0, 1]], b"\0");
    for (name, fields) in [
        ("SpellCastTimes", 2),
        ("SpellDuration", 2),
        ("SpellRuneCost", 5),
        ("Talent", 9),
        ("TalentTab", 21),
        ("Item", 7),
        ("SpellShapeshiftForm", 23),
    ] {
        fixture.dbc(name, fields, &[], b"\0");
    }
    fixture.command(
        "spell-catalog",
        &["--dbc-dir", "", "--output", "generated/catalog.json"],
    );
    fixture.command(
        "spell-ranges",
        &["--dbc-dir", "", "--output", "ranges.json"],
    );
    let catalog = json_from(&fixture.0.join("generated/catalog.json")).unwrap();
    assert_eq!(catalog["spell_families"]["7"], json!([8, 7]));
    assert_eq!(catalog["spells"][0]["power_type"], json!(-1));
    assert_eq!(catalog["spells"][0]["attack_spell"], true);
    assert_eq!(catalog["spells"][0]["damage_over_time"], false);
    assert_eq!(catalog["spells"][0]["direct_damage"], true);
    assert_eq!(catalog["spells"][1]["damage_over_time"], true);
    assert_eq!(catalog["spells"][1]["direct_damage"], false);
    assert_eq!(catalog["spells"][0]["classes"], json!([1]));
    assert_eq!(catalog["spells"][0]["range"]["hostile_max"], 20.0);
    assert_eq!(catalog["stealth_required_spells"], json!([7, 8]));
    let ranges = json_from(&fixture.0.join("ranges.json")).unwrap();
    assert_eq!(ranges["spell_range_indices"], json!([[7, 5], [8, 5]]));
    assert_eq!(ranges["stealth_aura_spells"], json!([7, 8]));
    assert_eq!(
        ranges["source"]["spell_sha256"],
        catalog["source"]["sha256"]["Spell.dbc"]
    );
    write_json(&fixture.0.join("seed.json"), &json!({"classes":{"1":{"trees":{"0":{
        "power_type": 0, "priorities": [[8]], "alternate_power_type": 1, "alternate_priorities": [[7]]
    }}}}}), false, false).unwrap();
    fixture.command(
        "combat-priorities",
        &[
            "--dbc-dir",
            "",
            "--seed",
            "seed.json",
            "--spell-catalog",
            "generated/catalog.json",
            "--output",
            "priorities.json",
        ],
    );
    let priorities = json_from(&fixture.0.join("priorities.json")).unwrap();
    assert_eq!(
        priorities["classes"]["1"]["trees"]["0"]["power_policies"],
        json!({"0":[7],"1":[7]})
    );
    fixture.dbc("SpellRange", 6, &[range.clone(), range], b"\0");
    assert!(
        spell_catalog::generate(&fixture.0)
            .unwrap_err()
            .to_string()
            .contains("duplicate record ID")
    );
}

#[test]
fn factions_and_talents_preserve_reviewed_mappings() {
    let fixture = Fixture::new();
    let mut faction = vec![0; 57];
    faction[0] = 2;
    faction[1] = u32::MAX;
    fixture.dbc("Faction", 57, &[faction], b"\0");
    let templates = [
        vec![2, 2, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0],
        vec![1, 99, 0, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0],
    ];
    fixture.dbc("FactionTemplate", 14, &templates, b"\0");
    fixture.command("faction-templates", &["", "faction.inc"]);
    let factions = fs::read_to_string(fixture.0.join("faction.inc")).unwrap();
    assert!(factions.contains("(1, 99, 0, 0, 0, 0, [0, 0, 0, 0], [5, 0, 0, 0], true),"));
    assert!(factions.contains("(2, 2, 0, 0, 0, 0, [4, 0, 0, 0], [0, 0, 0, 0], false),"));

    let (mut tabs, mut talents) = (Vec::new(), Vec::new());
    for (page, tab) in TAB_GROUPS.into_iter().flatten().enumerate() {
        let mut row = vec![0; 23];
        row[0] = tab;
        row[22] = (page % 3) as u32;
        tabs.push(row);
        let mut talent = vec![0; 23];
        talent[0] = 100 + page as u32;
        talent[1] = tab;
        talent[4] = 900 + page as u32;
        talents.push(talent);
    }
    fixture.dbc("TalentTab", 23, &tabs, b"\0");
    fixture.dbc("Talent", 23, &talents, b"\0");
    fixture.command("talent-tree-metadata", &["", "--output", "talents.json"]);
    let mapped = json_from(&fixture.0.join("talents.json")).unwrap();
    assert_eq!(mapped["talents"].as_object().unwrap().len(), 30);
    assert_eq!(
        mapped["talents"]["129"],
        json!({"class_id":11,"tree":2,"tier":0,"column":0,"max_points":1,"prerequisite":null})
    );
    tabs[0][22] = 1;
    fixture.dbc("TalentTab", 23, &tabs, b"\0");
    assert!(talent_tree_metadata(&fixture.0).is_err());
}

#[test]
fn craft_recipes_generates_complete_offline_stock_shape() {
    let fixture = Fixture::new();
    let skills = [129u32, 164, 165, 171, 185, 197, 202, 333, 755, 773];
    let mut lines = Vec::new();
    let mut spells = Vec::new();
    let mut abilities = Vec::new();
    for (offset, skill) in (100u32..).zip(skills) {
        let mut row = vec![0; 56];
        row[0] = skill;
        lines.push(row);
        let mut row = vec![0; SPELL_FIELDS];
        for (i, value) in [
            (0, offset),
            (68, u32::MAX),
            (71, 24),
            (86, 1),
            (52, 10),
            (60, 2),
            (107, 20),
            (50, 30),
            (222, 165),
            (18, 3),
            (136, 1),
        ] {
            row[i] = value;
        }
        spells.push(row);
        let mut row = vec![0; 14];
        row[1] = skill;
        row[2] = offset;
        row[7] = 10;
        abilities.push(row);
    }
    fixture.dbc("Spell", 234, &spells, b"\0Fixture\0");
    fixture.dbc("SkillLine", 56, &lines, b"\0");
    fixture.dbc("SkillLineAbility", 14, &abilities, b"\0");
    let items = [10, 20, 30].map(|id| {
        let mut row = vec![0; 8];
        row[0] = id;
        row
    });
    fixture.dbc("Item", 8, &items, b"\0");
    let cats = [165, 166].map(|id| {
        let mut row = vec![0; 20];
        row[0] = id;
        row[18] = 1;
        row[19] = 1;
        row
    });
    fixture.dbc("TotemCategory", 20, &cats, b"\0");
    let mut focus = vec![0; 18];
    focus[0] = 3;
    fixture.dbc("SpellFocusObject", 18, &[focus], b"\0");
    fixture.dump(
        "item_template",
        &[
            "entry",
            "TotemCategory",
            "RequiredSkill",
            "RequiredSkillRank",
        ],
        &[vec![10, 0, 0, 0], vec![20, 0, 0, 0], vec![30, 165, 0, 0]],
    );
    fixture.dump(
        "gameobject_template",
        &["entry", "type", "Data0", "Data1", "Data3", "Data4"],
        &[vec![50, 8, 3, 5, 0, 0]],
    );
    fixture.dump("spell_script_names", &["spell_id"], &[]);
    fixture.dump("spell_dbc", &["ID"], &[]);
    fixture.command("craft-recipes", &["", "", "recipes.inc"]);
    let recipes = fs::read_to_string(fixture.0.join("recipes.inc")).unwrap();
    assert_eq!(recipes.matches("    recipe(").count(), 10);
    assert!(
        recipes
            .contains("recipe(100, \"Fixture\", (129, 10), 20, &[(10, 2)], (&[30], &[165], 3)),")
    );
    assert!(recipes.contains("(30, 166, 0, 0),"));
    assert!(recipes.contains("(50, 3, 5),"));
}

#[test]
fn stock_dangling_talent_links_are_exact_and_provenance_bound() {
    let talent = "23aefff3add151bf504c4d0bab247e2e622f9cf29a473d091cb9f11127d99d68";
    let tabs = "b9249642e06b2baa17793e50e6719f33b1f89729f6c31ea623d4a39e84660e31";
    assert!(stock_dangling_talent_link(talent, tabs, 1756, (1409, 1)));
    assert!(stock_dangling_talent_link(talent, tabs, 1993, (1994, 1)));
    assert!(!stock_dangling_talent_link(
        "unreviewed",
        tabs,
        1756,
        (1409, 1)
    ));
    assert!(!stock_dangling_talent_link(
        talent,
        "unreviewed",
        1993,
        (1994, 1)
    ));
    assert!(!stock_dangling_talent_link(talent, tabs, 1756, (1409, 2)));
    assert!(!stock_dangling_talent_link(talent, tabs, 1402, (1411, 5)));
}
