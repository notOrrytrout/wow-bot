//! Versioned source evidence; no retained state, account, or runtime I/O.
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const SOURCE: &str = "docs/development-coverage.json";
const CLASS_NAMES: &[(u8, &str)] = &[
    (1, "Warrior"),
    (2, "Paladin"),
    (3, "Hunter"),
    (4, "Rogue"),
    (5, "Priest"),
    (6, "Death Knight"),
    (7, "Shaman"),
    (8, "Mage"),
    (9, "Warlock"),
    (11, "Druid"),
];

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
enum Stage {
    HistoricalDiscovery,
    SourceAudited,
    Implemented,
    OfflineVerified,
    RuntimeVerified,
    LiveVerified,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Feature {
    id: String,
    area: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    classes: Vec<u8>,
    name: String,
    stage: Stage,
    scope: String,
    evidence: Vec<String>,
    next: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    regression: Option<Regression>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
enum Regression {
    OfflinePass,
    NeedsMatchedEvidence,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    format_version: u32,
    source_revision: String,
    features: Vec<Feature>,
}

fn inventory() -> Result<Inventory> {
    let inventory: Inventory =
        serde_json::from_str(include_str!("../../../docs/development-coverage.json"))?;
    anyhow::ensure!(
        inventory.format_version == 1,
        "unsupported inventory format"
    );
    Ok(inventory)
}

pub fn description(op: &str) -> &'static str {
    match op {
        "coverage" => "Show all tracked features, scope, and evidence stage",
        "missing" => "Separate implementation gaps from verification gaps",
        "classes" => "Group coverage by class and show reviewed talent profiles",
        "regressions" => "Show documented offline passes and matched-evidence gaps",
        _ => unreachable!("unknown development command"),
    }
}

pub fn view(op: &str) -> Result<Value> {
    let Inventory {
        format_version,
        source_revision,
        features,
    } = inventory()?;
    let mut report = json!({
        "format_version": format_version,
        "view": op,
        "inventory": SOURCE,
        "source_revision": source_revision,
        "basis": "checked-in evidence; not a test run or live observation",
    });
    match op {
        "coverage" => {
            let mut totals = BTreeMap::new();
            for row in &features {
                *totals.entry(row.stage).or_insert(0_usize) += 1;
            }
            report["counts_by_stage"] = json!(totals);
            report["features"] = json!(features);
        }
        "missing" => {
            report["implementation"] = json!(
                features
                    .iter()
                    .filter(|row| row.stage < Stage::Implemented)
                    .collect::<Vec<_>>()
            );
            report["verification"] =
                json!(features
                .iter()
                .filter(|row| (Stage::Implemented..Stage::LiveVerified).contains(&row.stage))
                .collect::<Vec<_>>());
        }
        "classes" => {
            report["classes"] = json!(
                CLASS_NAMES
                    .iter()
                    .map(|&(id, name)| {
                        let talent_profiles = wow_policy::talents::historical_builds()
                            .iter()
                            .filter(|build| build.class_id == id)
                            .map(|build| {
                                json!({
                                    "tree_index": build.specialization,
                                    "name": build.name,
                                    "reviewed_build": wow_policy::talents::reviewed_build(
                                        id,
                                        build.specialization
                                    ).is_some(),
                                })
                            })
                            .collect::<Vec<_>>();
                        json!({
                            "class_id": id,
                            "name": name,
                            "talent_profiles": talent_profiles,
                            "features": features.iter()
                                .filter(|row| row.classes.contains(&id))
                                .collect::<Vec<_>>(),
                        })
                    })
                    .collect::<Vec<_>>()
            );
            report["shared_features"] = json!(
                features
                    .iter()
                    .filter(|row| row.classes.is_empty())
                    .map(|row| &row.id)
                    .collect::<Vec<_>>()
            );
        }
        "regressions" => {
            report["offline_passes"] = json!(
                features
                    .iter()
                    .filter(|row| matches!(row.regression, Some(Regression::OfflinePass)))
                    .collect::<Vec<_>>()
            );
            report["needs_matched_evidence"] = json!(
                features
                    .iter()
                    .filter(|row| matches!(row.regression, Some(Regression::NeedsMatchedEvidence)))
                    .collect::<Vec<_>>()
            );
        }
        _ => anyhow::bail!("invalid_arguments"),
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeSet,
        path::{Component, Path},
    };

    fn referenced_path(evidence: &str) -> Option<&Path> {
        let (path, fragment) = evidence
            .split_once('#')
            .map_or((evidence, None), |(path, fragment)| (path, Some(fragment)));
        let candidate = Path::new(path);
        (!path.contains(['\\', ':'])
            && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
            && candidate
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
            && fragment.is_none_or(|fragment| !fragment.is_empty() && !fragment.contains('#')))
        .then_some(candidate)
    }

    #[test]
    fn evidence_references_resolve_to_source_files() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let inventory = inventory().unwrap();
        let mut validated = BTreeSet::new();

        for row in &inventory.features {
            for citation in &row.evidence {
                let relative = referenced_path(citation).unwrap_or_else(|| {
                    panic!(
                        "{}: invalid repository-relative citation: {citation}",
                        row.id
                    )
                });
                if !validated.insert(relative) {
                    continue;
                }
                let file = root.join(relative).canonicalize().unwrap_or_else(|error| {
                    panic!("{}: unresolved evidence {citation}: {error}", row.id)
                });
                assert!(
                    file.starts_with(&root) && file.is_file(),
                    "{}: evidence must name a file inside the repository: {citation}",
                    row.id
                );
            }
        }
    }

    #[test]
    fn evidence_path_does_not_accept_external_or_traversing_references() {
        assert_eq!(
            referenced_path("docs/coverage.md#combat"),
            Some(Path::new("docs/coverage.md"))
        );
        for invalid in [
            "",
            "/tmp/outside",
            "../outside",
            "docs/../outside",
            "./docs/coverage.md",
            r"C:\outside",
            "C:outside",
            "https://example.com/file",
            "docs/coverage.md#",
        ] {
            assert!(referenced_path(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn inventory_is_bounded_and_rule_consistent() {
        let inventory = inventory().unwrap();
        assert!(!inventory.features.is_empty());
        let mut ids = BTreeSet::new();
        for row in inventory.features {
            assert!(ids.insert(row.id.clone()), "duplicate id: {}", row.id);
            assert!(!row.id.is_empty() && !row.area.is_empty());
            assert!(!row.name.is_empty() && !row.scope.is_empty());
            assert!(!row.evidence.is_empty(), "no evidence: {}", row.id);
            assert!(row.stage == Stage::LiveVerified || row.next.is_some());
            if matches!(row.regression, Some(Regression::OfflinePass)) {
                assert!(row.stage >= Stage::OfflineVerified, "{}", row.id);
            }
            let unique = row.classes.iter().collect::<BTreeSet<_>>();
            assert_eq!(row.classes.len(), unique.len(), "{}", row.id);
            for class in row.classes {
                assert!(CLASS_NAMES.iter().any(|&(id, _)| id == class));
            }
        }
    }

    #[test]
    fn missing_views_do_not_confuse_unverified_with_unimplemented() {
        let missing = view("missing").unwrap();
        let coverage = view("coverage").unwrap();
        let views = ["implementation", "verification"];
        let all_ids = coverage["features"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["stage"] != "live_verified")
            .map(|row| row["id"].as_str().unwrap())
            .collect::<BTreeSet<_>>();
        let mut missing_ids = BTreeSet::new();
        for side in views {
            for row in missing[side].as_array().unwrap() {
                assert!(missing_ids.insert(row["id"].as_str().unwrap()));
            }
        }
        assert_eq!(all_ids, missing_ids);
        assert!(
            missing["verification"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == "talents-stock-builds")
        );
        assert!(
            !missing["implementation"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == "talents-stock-builds")
        );
    }

    #[test]
    fn classes_report_ten_classes_and_thirty_distinct_talent_trees() {
        let report = view("classes").unwrap();
        let classes = report["classes"].as_array().unwrap();
        assert_eq!(classes.len(), 10);
        for class in classes {
            assert!(!class["features"].as_array().unwrap().is_empty());
            let profiles = class["talent_profiles"].as_array().unwrap();
            let tree_indexes = profiles
                .iter()
                .map(|row| row["tree_index"].as_u64().unwrap())
                .collect::<BTreeSet<_>>();
            assert_eq!(tree_indexes, BTreeSet::from([0, 1, 2]));
        }
    }

    #[test]
    fn commands_accept_json_without_opening_a_runtime_even_with_a_missing_home() {
        for op in ["coverage", "missing", "classes", "regressions"] {
            let args = crate::cli()
                .try_get_matches_from([
                    "wowctl",
                    "development",
                    op,
                    "--json",
                    "--home",
                    "wowctl-test-missing-home",
                ])
                .unwrap();
            assert!(args.get_flag("json"));
            assert_eq!(view(op).unwrap()["view"], op);
            let args = crate::cli()
                .try_get_matches_from(["wowctl", "development", op, "--execute"])
                .unwrap();
            assert_eq!(
                crate::execute(&args).unwrap_err().to_string(),
                "invalid_arguments"
            );
        }
    }
}
