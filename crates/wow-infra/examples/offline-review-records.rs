//! Explicit operator-only local review metadata. Never launches or resumes work.
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use wow_infra::{
    review_records::{
        AssignmentReviews, DiagnosticKind, DiagnosticMemory, DiagnosticRetention, ReviewKind,
    },
    security::paths::reject_symlink_path,
};

const USAGE: &str = "offline-review-records --root EXISTING_DIRECTORY <review-list | review-create KIND | review-ack ID | review-cancel ID | review-delete ID | diagnostic-list | diagnostic-add KIND | diagnostic-delete ID | diagnostic-clear --confirm>\nReview kinds: configuration, diagnostics, artifact.\nDiagnostic kinds: configuration_rejected, persistence_failed, schema_rejected, capacity_reached, review_cancelled.\nAll commands manage inert local metadata only.";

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
