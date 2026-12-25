//! Standalone generator fixtures: no running server, Python, or installed DBC.
use super::*;
use crate::dbc::fixtures::bytes as dbc_bytes;
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "wow-world-native-{}-{nonce}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        let fixture = Self(path);
        fs::create_dir_all(fixture.0.join(SQL_LAYOUT)).unwrap();
        fs::create_dir_all(fixture.0.join("data/dbc")).unwrap();
        fixture
    }

    fn sql(&self, table: &str, columns: &str, rows: &str) {
        let columns = columns
            .split_whitespace()
            .map(|name| format!("  `{name}` int NOT NULL"))
            .collect::<Vec<_>>()
            .join(",\n");
        let mut content = format!("CREATE TABLE `{table}` (\n{columns}\n) ENGINE=InnoDB;\n");
        if !rows.is_empty() {
            content.push_str(&format!("INSERT INTO `{table}` VALUES\n{rows};\n"));
        }
        fs::write(
            self.0.join(SQL_LAYOUT).join(format!("{table}.sql")),
            content,
        )
        .unwrap();
    }

    fn dbc(&self, name: &str, fields: u32, rows: &[Vec<u32>]) {
        fs::write(
            self.0.join("data/dbc").join(format!("{name}.dbc")),
            dbc_bytes(fields, rows, b"\0"),
        )
        .unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn stock_fixture() -> (Fixture, String) {
    let f = Fixture::new();
    for (kind, first, last) in [("creature", 11, 12), ("gameobject", 21, 22)] {
        f.sql(
            &format!("{kind}_queststarter"),
            "id quest",
            &format!("({first},123),\n({first},123)"),
        );
        f.sql(
            &format!("{kind}_questender"),
            "id quest",
            &format!("({last},123)"),
        );
    }
    f.sql("quest_template_addon", "ID AllowableClasses", "(123,64)");
    f.sql("quest_template","ID RequiredNpcOrGo1 RequiredNpcOrGo2 RequiredNpcOrGo3 RequiredNpcOrGo4 RequiredItemId1 RequiredItemId2 RequiredItemId3 RequiredItemId4 RequiredItemId5 RequiredItemId6",
        "(123,12,-22,0,0,501,502,0,0,0,0)");
    f.sql("creature_template","entry name lootid npcflag",
        "(11,'Leader',0,128),(12,'Ender',0,4096),(13,'Trainer',0,2097152),(14,'Loot Mob',200,0),(15,'Unused',0,0)");
    f.sql("creature","id1 id2 id3 map zoneId areaId position_x position_y position_z orientation",
        "(11,0,0,1,2,3,12.0,10.0,0.0,0.0),\n(11,0,0,1,99,3,12.0,10.0,0.0,-0.0),\n(11,12,0,0,2,3,11.0,10.0,0.0,0.0),\n(13,0,0,0,2,3,-13.0,10.0,0.0,0.0),\n(0,0,14,0,2,3,14.0,10.0,0.0,0.0)");
    f.sql("gameobject","id map zoneId areaId position_x position_y position_z orientation",
        "(21,1,2,3,21.0,10.0,0.0,0.0),(22,0,2,3,22.0,10.0,0.0,0.0),(24,0,2,3,24.0,10.0,0.0,0.0),\n(25,0,2,3,25.0,10.0,0.0,0.0),(26,0,2,3,26.0,10.0,0.0,0.0)");
    f.sql("gameobject_template","entry type name Data0 Data1",
        "(21,0,'Start Sign',0,0),(22,0,'End Sign',0,0),(24,3,'Rich Deposit',301,300),(25,25,'Fishing School',0,0),(26,3,'Herbs',302,0)");
    f.sql(
        "creature_loot_template",
        "Entry Item Reference",
        "(200,999,777),(200,505,0)",
    );
    f.sql(
        "gameobject_loot_template",
        "Entry Item Reference",
        "(300,999,778),(300,509,0)",
    );
    f.sql(
        "reference_loot_template",
        "Entry Item Reference",
        "(777,0,778),(778,0,777),(777,501,0),(778,502,0)",
    );
    f.sql(
        "fishing_loot_template",
        "Entry Item Reference",
        "(0,503,0),(1,0,777)",
    );
    f.sql(
        "item_template",
        "entry name",
        "(501,'Fish 1'),(502,'Fish 2'),(503,' Fish 3 '),(505,'No fish')",
    );
    f.sql(
        "creature_default_trainer",
        "CreatureId TrainerId",
        "(13,10)",
    );
    f.sql("trainer", "Id Type", "(10,2)");
    f.sql(
        "trainer_spell",
        "TrainerId SpellId",
        "(10,1000),(10,1001),(10,1002)",
    );
    f.dbc(
        "SkillLineAbility",
        3,
        &[vec![1, 164, 1000], vec![2, 202, 1001], vec![3, 6, 1002]],
    );
    let mut spell = vec![0; 113];
    (spell[0], spell[71], spell[110]) = (1001, 44, 182);
    f.dbc("Spell", 113, &[spell]);
    let mut locks = vec![vec![0; 33]; 2];
    let columns = format!(
        "ID {}",
        ["Type", "Index", "Skill"]
            .into_iter()
            .flat_map(|group| (1..=8).map(move |number| format!("{group}_{number}")))
            .collect::<Vec<_>>()
            .join(" ")
    );
    for (row, (id, action, skill)) in locks.iter_mut().zip([(301, 3, 125), (302, 2, 70)]) {
        (row[0], row[1], row[9], row[17]) = (id, 2, action, skill);
    }
    let sql_rows = locks
        .iter()
        .map(|row| {
            format!(
                "({})",
                row[..25]
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    f.sql("lock_dbc", &columns, &sql_rows);
    f.dbc("Lock", 33, &locks);
    (f, columns)
}

#[test]
fn low_level_vendor_stock_hints_are_deterministic_and_unknown_is_not_empty() {
    let f = Fixture::new();
    f.sql("item_template", "entry class subclass InventoryType AllowableClass RequiredLevel BuyPrice BuyCount",
        "(100,4,1,5,-1,1,40,1),(101,4,3,5,3,1,70,1),(102,2,10,17,-1,9,90,1),(103,4,2,5,-1,10,100,1),(104,0,0,0,-1,1,5,5)");
    f.sql(
        "npc_vendor",
        "entry item ExtendedCost",
        "(10,102,8),(10,101,0),(10,100,0),(10,103,0),(11,104,0),(12,100,0),(12,-55,0),(13,9999,0)",
    );
    let hints = gear_stock_hints(&WorldSql(f.0.join(SQL_LAYOUT))).unwrap();
    assert_eq!(
        hints[&10],
        vec![
            json!({"item_id":100,"item_class":4,"subclass":1,"inventory_type":5,"allowable_class":u32::MAX,"required_level":1,"price_copper":40,"buy_count":1,"extended_cost":0}),
            json!({"item_id":101,"item_class":4,"subclass":3,"inventory_type":5,"allowable_class":3,"required_level":1,"price_copper":70,"buy_count":1,"extended_cost":0}),
            json!({"item_id":102,"item_class":2,"subclass":10,"inventory_type":17,"allowable_class":u32::MAX,"required_level":9,"price_copper":90,"buy_count":1,"extended_cost":8}),
        ]
    );
    assert!(hints[&11].is_empty());
    assert!(!hints.contains_key(&12));
    assert!(!hints.contains_key(&13));
}

#[test]
fn world_catalog_annotates_only_known_sell_stock_and_source_hash() {
    let (f, _) = stock_fixture();
    f.sql("item_template", "entry name class subclass InventoryType AllowableClass RequiredLevel BuyPrice BuyCount",
        "(501,'Fish 1',0,0,0,-1,0,1,1),(502,'Fish 2',0,0,0,-1,0,1,1),(503,'Fish 3',0,0,0,-1,0,1,1),(505,'No fish',0,0,0,-1,0,1,1),(100,'Cloth',4,1,5,-1,1,40,1)");
    f.sql(
        "npc_vendor",
        "entry item ExtendedCost",
        "(11,100,0),(12,100,0)",
    );
    let world = build(&f.0, None).unwrap();
    assert_eq!(world["vendor_services"][0]["gear_stock"][0]["item_id"], 100);
    assert!(
        world["vendor_services"][1].get("gear_stock").is_none(),
        "repair only is not a seller"
    );
    assert_eq!(
        world["source"]["files"]["npc_vendor.sql"],
        json!(sha256(&f.0.join(SQL_LAYOUT).join("npc_vendor.sql")).unwrap())
    );
}

#[test]
fn composite_stock_fixture_preserves_native_world_contract_and_lock_fallback() {
    let (fixture, lock_columns) = stock_fixture();
    let output = build(&fixture.0, None).unwrap();
    assert_eq!(output["format_version"], 3);
    assert_eq!(
        output["source"]["gather_lock_source"]["name"],
        "lock_dbc.sql"
    );
    assert!(output["source"]["azerothcore_commit"].is_null());
    assert_eq!(output["source"]["files"].as_object().unwrap().len(), 19);
    assert_eq!(output["quest_starts"][0]["allowable_classes"], 64);
    assert_eq!(
        output["quest_starts"][0]["spawns"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(output["quest_starts"][0]["spawns"][1]["zone_id"], 2);
    assert_eq!(output["quest_starts"][1]["giver_kind"], "game_object");
    assert!(
        output["quest_turn_ins"][0]
            .get("allowable_classes")
            .is_none()
    );
    assert_eq!(
        output["quest_item_creature_sources"],
        json!([
            {"item_id":501,"creature_entries":[14]},
            {"item_id":502,"creature_entries":[14]},
            {"item_id":505,"creature_entries":[14]},
        ])
    );
    assert_eq!(
        output["quest_item_gameobject_sources"],
        json!([
            {"item_id":501,"gameobject_entries":[24]},
            {"item_id":502,"gameobject_entries":[24]},
            {"item_id":509,"gameobject_entries":[24]},
        ])
    );
    assert_eq!(output["creature_spawns"][1]["entry_id"], 14);
    assert_eq!(output["gameobject_spawns"][1]["entry_id"], 24);
    assert_eq!(output["vendor_services"][0]["can_sell"], true);
    assert_eq!(output["vendor_services"][1]["can_repair"], true);
    assert_eq!(output["vendor_services"][2]["can_auction"], true);
    assert_eq!(
        output["trainer_services"][0]["spell_skills"],
        json!([
            {"spell":1000,"skill":164},{"spell":1001,"skill":182},
        ])
    );
    assert_eq!(output["gather_nodes"][0]["kind"], "fishing");
    assert_eq!(output["gather_nodes"][1]["required_skill"], 70);
    assert_eq!(output["gather_nodes"][2]["required_skill"], 125);
    assert_eq!(
        output["fishing_items"],
        json!([
            {"item_id":501,"name":"Fish 1"},{"item_id":502,"name":"Fish 2"},{"item_id":503,"name":"Fish 3"},
        ])
    );

    fixture.sql("lock_dbc", &lock_columns, "");
    let fallback = build(&fixture.0, Some(&fixture.0.join("data/dbc"))).unwrap();
    assert_eq!(fallback["source"]["gather_lock_source"]["name"], "Lock.dbc");
    assert_eq!(fallback["gather_nodes"], output["gather_nodes"]);
    assert!(fallback["source"]["files"].get("lock_dbc.sql").is_some());
}

#[test]
fn consolidated_world_includes_authored_tool_coverage_and_current_required_items() {
    let (fixture, _) = stock_fixture();
    let tools = explicit_spawn_targets(&json!({"quest_tools":{"123":[{"entry":25},{"entry":999}]},"quest_item_use_rules":{"123":{"kind":"creature","entry":11}}}))
        .unwrap();
    let output = build_with_explicit_targets(&fixture.0, None, Some(&tools)).unwrap();
    assert_eq!(output["format_version"], 4);
    assert_eq!(output["quest_required_items"], json!([501, 502]));
    assert!(output["creature_spawns"].as_array().unwrap().iter().any(|entry| entry["entry_id"] == 11 && !entry["spawns"].as_array().unwrap().is_empty()));
    let spawns = output["gameobject_spawns"].as_array().unwrap();
    assert!(spawns.iter().any(|entry| entry["entry_id"] == 25 && !entry["spawns"].as_array().unwrap().is_empty()));
    assert!(!spawns.iter().any(|entry| entry["entry_id"] == 999));
    assert!(explicit_spawn_targets(&json!({"quest_tools":{"123":[{"entry":0}]}})).is_err());
}

#[test]
fn failed_world_builder_leaves_existing_output_untouched() {
    let (fixture, _) = stock_fixture();
    let out = fixture.0.join("copy.json");
    fs::write(&out, b"original").unwrap();
    fixture.sql("trainer_spell", "TrainerId SpellId", "");
    let error = run(
        &[
            fixture.0.clone().into_os_string(),
            out.clone().into_os_string(),
        ],
        false,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("zero profession trainer services")
    );
    assert_eq!(fs::read(&out).unwrap(), b"original");
}
