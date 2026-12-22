//! Explicit operator-only local review metadata. Never launches or resumes work.
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use wow_domain::{MissionId, MissionRevision};
use wow_infra::{
    review_records::{
        AssignmentReviews, DiagnosticKind, DiagnosticMemory, DiagnosticRetention,
        MissionReviewKind, MissionReviewStore, MissionReviewSummary, ReviewKind,
        ReviewedEvidenceSource, ReviewedObservationKind, ReviewedOutcome, ReviewedOutcomeMemory,
        ReviewedSourceRevision,
    },
    security::paths::reject_symlink_path,
};

const USAGE: &str = "offline-review-records --root EXISTING_DIRECTORY <review-list | review-create KIND | review-ack ID | review-cancel ID | review-delete ID | diagnostic-list | diagnostic-add KIND | diagnostic-delete ID | diagnostic-clear --confirm | mission-summary | mission-save-kind KIND ID REVISION | mission-clear --confirm | memory-list | memory-add KIND OUTCOME SOURCE REVISION | memory-delete ID | memory-clear --confirm>\nReview kinds: configuration, diagnostics, artifact.\nDiagnostic kinds: configuration_rejected, persistence_failed, schema_rejected, capacity_reached, review_cancelled.\nMission kinds are closed, redacted categories (idle, quest, gather, grind, battleground, party, raid, goal, craft, profession_level).\nMemory kinds: task_outcome, mission_review, state_ownership, human_handoff, data_integrity. Outcomes: confirmed, rejected, incomplete. Sources: offline_fixture, historical_report, operator_observation. Revision must be a full lowercase object ID.\nAll commands manage inert local metadata only.";

#[derive(Debug, PartialEq)]
enum Command {
    ReviewList,
    ReviewCreate(ReviewKind),
    ReviewAck(u64),
    ReviewCancel(u64),
    ReviewDelete(u64),
    DiagnosticList,
    DiagnosticAdd(DiagnosticKind),
    DiagnosticDelete(u64),
    DiagnosticClear,
    MissionSummary,
    MissionSaveKind(MissionReviewKind, MissionId, MissionRevision),
    MissionClear,
    MemoryList,
    MemoryAdd(
        ReviewedObservationKind,
        ReviewedOutcome,
        ReviewedEvidenceSource,
        ReviewedSourceRevision,
    ),
    MemoryDelete(u64),
    MemoryClear,
}

fn kind<T: DeserializeOwned>(arg: &str) -> Result<T, String> {
    serde_json::from_value(Value::String(arg.to_owned())).map_err(|_| "unsupported category".into())
}
fn id(arg: &str) -> Result<u64, String> {
    arg.parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| "expected a positive record ID".into())
}
fn number(arg: &str) -> Result<u64, String> {
    arg.parse::<u64>()
        .map_err(|_| "expected a nonnegative numeric observation identifier".into())
}
fn parse(args: impl IntoIterator<Item = OsString>) -> Result<(PathBuf, Command), String> {
    let mut args = args.into_iter();
    if args.next().as_deref() != Some("--root".as_ref()) {
        return Err(USAGE.into());
    }
    let root = PathBuf::from(args.next().ok_or(USAGE)?);
    if root.as_os_str().is_empty() {
        return Err("an explicit existing root is required".into());
    }
    let remainder = args
        .map(|arg| {
            arg.into_string()
                .map_err(|_| "invalid command text".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let words = remainder.iter().map(String::as_str).collect::<Vec<_>>();
    let command = match words.as_slice() {
        ["review-list"] => Command::ReviewList,
        ["review-create", value] => Command::ReviewCreate(kind(value)?),
        ["review-ack", value] => Command::ReviewAck(id(value)?),
        ["review-cancel", value] => Command::ReviewCancel(id(value)?),
        ["review-delete", value] => Command::ReviewDelete(id(value)?),
        ["diagnostic-list"] => Command::DiagnosticList,
        ["diagnostic-add", value] => Command::DiagnosticAdd(kind(value)?),
        ["diagnostic-delete", value] => Command::DiagnosticDelete(id(value)?),
        ["diagnostic-clear", "--confirm"] => Command::DiagnosticClear,
        ["mission-summary"] => Command::MissionSummary,
        ["mission-save-kind", value, mission_id, revision] => Command::MissionSaveKind(
            kind(value)?,
            MissionId(number(mission_id)?),
            MissionRevision(number(revision)?),
        ),
        ["mission-clear", "--confirm"] => Command::MissionClear,
        ["memory-list"] => Command::MemoryList,
        ["memory-add", observation, outcome, source, revision] => Command::MemoryAdd(
            kind(observation)?,
            kind(outcome)?,
            kind(source)?,
            ReviewedSourceRevision::new(*revision).map_err(|_| "invalid source revision")?,
        ),
        ["memory-delete", value] => Command::MemoryDelete(id(value)?),
        ["memory-clear", "--confirm"] => Command::MemoryClear,
        _ => return Err(USAGE.into()),
    };
    Ok((root, command))
}

fn run(root: &Path, command: Command, now: u64) -> Result<Value, Box<dyn std::error::Error>> {
    reject_symlink_path(root)?;
    if !std::fs::symlink_metadata(root)?.is_dir() {
        return Err("root must be an existing regular directory".into());
    }
    let result = match command {
        Command::MemoryList
        | Command::MemoryAdd(_, _, _, _)
        | Command::MemoryDelete(_)
        | Command::MemoryClear => {
            let mut memory = ReviewedOutcomeMemory::open(root)?;
            match command {
                Command::MemoryList => serde_json::to_value(memory.records())?,
                Command::MemoryAdd(kind, outcome, source, revision) => {
                    json!({"id":memory.append(kind, outcome, source, revision, now)?})
                }
                Command::MemoryDelete(id) => json!({"deleted":memory.delete(id)?}),
                Command::MemoryClear => {
                    memory.clear()?;
                    json!({"cleared":true})
                }
                _ => unreachable!("matched reviewed-memory command"),
            }
        }

        Command::MissionSummary | Command::MissionSaveKind(_, _, _) | Command::MissionClear => {
            let mut store = MissionReviewStore::open(root)?;
            match command {
                Command::MissionSummary => serde_json::to_value(store.last())?,
                Command::MissionSaveKind(kind, mission_id, observed_revision) => {
                    store.save(MissionReviewSummary {
                        mission_id,
                        observed_revision,
                        kind,
                        observed_at_ms: now,
                    })?;
                    json!({"saved_for_review": true})
                }
                Command::MissionClear => {
                    store.clear()?;
                    json!({"cleared": true})
                }
                _ => unreachable!("matched mission review command"),
            }
        }

        Command::ReviewList
        | Command::ReviewCreate(_)
        | Command::ReviewAck(_)
        | Command::ReviewCancel(_)
        | Command::ReviewDelete(_) => {
            let mut reviews = AssignmentReviews::open(root)?;
            match command {
                Command::ReviewList => serde_json::to_value(reviews.records())?,
                Command::ReviewCreate(kind) => json!({"id": reviews.create(kind, now)?}),
                Command::ReviewAck(id) => {
                    reviews.mark_reviewed(id, now)?;
                    json!({"reviewed": id})
                }
                Command::ReviewCancel(id) => {
                    reviews.cancel(id, now)?;
                    json!({"cancelled": id})
                }
                Command::ReviewDelete(id) => {
                    reviews.delete_terminal(id)?;
                    json!({"deleted": id})
                }
                _ => unreachable!("matched review command"),
            }
        }
        Command::DiagnosticClear => {
            DiagnosticMemory::clear_stored(root)?;
            json!({"cleared": true})
        }
        Command::DiagnosticList | Command::DiagnosticAdd(_) | Command::DiagnosticDelete(_) => {
            let mut memory = DiagnosticMemory::open(root, DiagnosticRetention::default(), now)?;
            match command {
                Command::DiagnosticList => serde_json::to_value(memory.records(now)?)?,
                Command::DiagnosticAdd(kind) => json!({"id": memory.append(kind, now)?}),
                Command::DiagnosticDelete(id) => json!({"deleted": memory.delete(id, now)?}),
                _ => unreachable!("matched diagnostic command"),
            }
        }
    };
    Ok(result)
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.as_slice() == [OsString::from("--help")] {
        println!("{USAGE}");
        return Ok(());
    }
    let (root, command) = parse(args)?;
    let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    println!(
        "{}",
        serde_json::to_string_pretty(&run(&root, command, now)?)?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }
    #[test]
    fn parser_requires_explicit_root_closed_categories_and_clear_confirmation() {
        assert_eq!(
            parse(args(&["--root", "test", "review-create", "artifact"]))
                .unwrap()
                .1,
            Command::ReviewCreate(ReviewKind::Artifact)
        );
        for words in [
            vec!["review-list"],
            vec!["--root", "", "review-list"],
            vec!["--root", "test", "review-create", "arbitrary"],
            vec!["--root", "test", "review-ack", "0"],
            vec!["--root", "test", "review-list", "extra"],
            vec!["--root", "test", "diagnostic-clear"],
            vec!["--root", "test", "mission-clear"],
            vec!["--root", "test", "memory-clear"],
            vec![
                "--root",
                "test",
                "memory-add",
                "task_outcome",
                "confirmed",
                "offline_fixture",
                "not-a-revision",
            ],
            vec!["--root", "test", "mission-save-kind", "arbitrary", "1", "2"],
        ] {
            assert!(parse(args(&words)).is_err());
        }
        assert_eq!(
            parse(args(&["--root", "test", "diagnostic-clear", "--confirm"]))
                .unwrap()
                .1,
            Command::DiagnosticClear
        );
    }
    #[cfg(unix)]
    #[test]
    fn explicit_commands_round_trip_only_inert_metadata() {
        let root = env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("offline-review-example-{}", std::process::id()));
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        std::fs::create_dir(&root).unwrap();
        let _fixture = Fixture(root.clone());
        let new = run(&root, Command::ReviewCreate(ReviewKind::Artifact), 10).unwrap();
        let id = new["id"].as_u64().unwrap();
        assert_eq!(
            run(&root, Command::ReviewList, 11).unwrap()[0]["status"],
            "pending_review"
        );
        assert!(run(&root, Command::ReviewDelete(id), 11).is_err());
        run(&root, Command::ReviewCancel(id), 12).unwrap();
        assert_eq!(
            run(&root, Command::ReviewList, 13).unwrap()[0]["status"],
            "cancelled"
        );
        run(&root, Command::ReviewDelete(id), 13).unwrap();
        assert_eq!(run(&root, Command::ReviewList, 14).unwrap(), json!([]));
        run(
            &root,
            Command::DiagnosticAdd(DiagnosticKind::ReviewCancelled),
            15,
        )
        .unwrap();
        assert_eq!(
            run(&root, Command::DiagnosticList, 16)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(run(&root, Command::DiagnosticList, 14).is_err());
        run(&root, Command::DiagnosticClear, 14).unwrap();
        assert_eq!(run(&root, Command::DiagnosticList, 18).unwrap(), json!([]));
        run(
            &root,
            Command::MissionSaveKind(MissionReviewKind::Quest, MissionId(7), MissionRevision(2)),
            19,
        )
        .unwrap();
        let saved = run(&root, Command::MissionSummary, 20).unwrap();
        assert_eq!(saved["kind"], "quest");
        assert_eq!(saved["mission_id"], 7);
        run(&root, Command::MissionClear, 21).unwrap();
        assert_eq!(
            run(&root, Command::MissionSummary, 22).unwrap(),
            Value::Null
        );
        let revision = ReviewedSourceRevision::new("a".repeat(40)).unwrap();
        let result = run(
            &root,
            Command::MemoryAdd(
                ReviewedObservationKind::TaskOutcome,
                ReviewedOutcome::Incomplete,
                ReviewedEvidenceSource::OfflineFixture,
                revision,
            ),
            23,
        )
        .unwrap();
        let entry = run(&root, Command::MemoryList, 24).unwrap();
        assert_eq!(entry[0]["outcome"], "incomplete");
        assert_eq!(entry[0]["source_revision"], "a".repeat(40));
        run(
            &root,
            Command::MemoryDelete(result["id"].as_u64().unwrap()),
            25,
        )
        .unwrap();
        assert_eq!(run(&root, Command::MemoryList, 26).unwrap(), json!([]));
    }
    #[cfg(not(unix))]
    #[test]
    fn unsupported_platform_does_not_create_private_store() {
        let root = env::temp_dir().join(format!("offline-review-example-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        assert!(run(&root, Command::ReviewList, 0).is_err());
        assert!(!root.join("operator-review").exists());
        std::fs::remove_dir(root).unwrap();
    }
}
