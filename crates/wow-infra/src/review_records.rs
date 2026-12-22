//! Local, inert operator-review metadata. These records are not tasks,
//! instructions, authorizations, or inputs to execution. Loading them does not
//! resume, schedule, or start anything. Only explicit local review methods
//! change them. No free text, operational payloads, account identifiers, or
//! externally supplied targets are accepted by the schemas.
//!
//! Use a dedicated local data root and a single operator writer. Persistence
//! checks reject stale sequential handles, but are not a multiprocess lock or
//! protection against concurrent filesystem changes. Atomic replacement uses
//! the shared snapshot publisher; it is not an fsync/power-loss guarantee.
//! The existing private-filesystem policy remains fail-closed on unsupported
//! platforms. Nothing is sent to a remote service. Deletion replaces the
//! current record file; it does not promise forensic erasure of old storage,
//! filesystem snapshots, or backups.

use crate::{
    logging::structured::publish_snapshot,
    security::paths::{inspect_private_regular_file, secure_private_dir},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fmt, fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use wow_domain::{Mission, MissionId, MissionIntent, MissionRevision};

const DIRECTORY: &str = "operator-review";
const ASSIGNMENT_FILE: &str = "assignment-reviews.json";
const DIAGNOSTIC_FILE: &str = "diagnostic-memory.json";
const MISSION_REVIEW_FILE: &str = "mission-review.json";
const REVIEWED_MEMORY_FILE: &str = "reviewed-memory.json";
const FORMAT_VERSION: u32 = 1;
const MAX_FILE_BYTES: u64 = 256 * 1024;
pub const MAX_ASSIGNMENT_RECORDS: usize = 128;
pub const MAX_REVIEWED_MEMORY_RECORDS: usize = 128;
pub const MAX_DIAGNOSTIC_RECORDS: usize = 512;
pub const MAX_DIAGNOSTIC_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// Closed, non-payload-bearing errors. Malformed file contents and paths are
/// deliberately not included in these errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordError {
    Io(io::ErrorKind),
    UnsafePath,
    InvalidData,
    UnsupportedVersion,
    Conflict,
    Capacity,
    NotFound,
    Terminal,
    Pending,
    Clock,
    InvalidRetention,
}

impl From<io::Error> for RecordError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(kind) => write!(f, "local review record I/O failed ({kind:?})"),
            Self::UnsafePath => f.write_str("review record path is not a private regular file"),
            Self::InvalidData => f.write_str("invalid or oversized local review record data"),
            Self::UnsupportedVersion => f.write_str("unsupported local review record format"),
            Self::Conflict => f.write_str("local review records changed; reopen before updating"),
            Self::Capacity => f.write_str("local review record capacity exhausted"),
            Self::NotFound => f.write_str("local review record not found"),
            Self::Terminal => f.write_str("a terminal review cannot be reopened or changed"),
            Self::Pending => f.write_str("cancel or review the pending record before deletion"),
            Self::Clock => f.write_str("review record timestamp is not monotonic"),
            Self::InvalidRetention => {
                f.write_str("diagnostic retention is outside supported limits")
            }
        }
    }
}

impl std::error::Error for RecordError {}

type Result<T> = std::result::Result<T, RecordError>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    format_version: u32,
    data: T,
}

trait RecordState: Clone + Default + Eq + Serialize + DeserializeOwned {
    fn validate(&self) -> Result<()>;
}

/// Shared bounded, versioned, private-file persistence for both record types.
struct LocalFile<T> {
    path: PathBuf,
    state: T,
    persisted: bool,
}

impl<T: RecordState> LocalFile<T> {
    fn open(root: &Path, file_name: &str) -> Result<Self> {
        // Do not change permissions on the caller's root; only our own child.
        let directory = root.join(DIRECTORY);
        secure_private_dir(&directory)?;
        let path = fs::canonicalize(directory)?.join(file_name);
        let persisted = Self::read(&path)?;
        Ok(Self {
            path,
            persisted: persisted.is_some(),
            state: persisted.unwrap_or_default(),
        })
    }

    fn read(path: &Path) -> Result<Option<T>> {
        let metadata = match inspect_private_regular_file(path) {
            Ok(Some(metadata)) => metadata,
            Ok(None) => return Ok(None),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied
                ) =>
            {
                return Err(RecordError::UnsafePath);
            }
            Err(error) => return Err(error.into()),
        };
        if metadata.len() > MAX_FILE_BYTES {
            return Err(RecordError::InvalidData);
        }
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(RecordError::InvalidData);
        }
        let envelope: Envelope<T> =
            serde_json::from_slice(&bytes).map_err(|_| RecordError::InvalidData)?;
        if envelope.format_version != FORMAT_VERSION {
            return Err(RecordError::UnsupportedVersion);
        }
        envelope.data.validate()?;
        Ok(Some(envelope.data))
    }

    fn commit(&mut self, candidate: T) -> Result<()> {
        candidate.validate()?;
        // Avoid overwriting a newer cancellation, deletion, or corrupted file.
        // This is a sequential stale-handle check, not a cross-process lock.
        let parent = self.path.parent().ok_or(RecordError::UnsafePath)?;
        secure_private_dir(parent)?;
        let existing = Self::read(&self.path)?;
        let expected = self.persisted.then_some(&self.state);
        if existing.as_ref() != expected {
            return Err(RecordError::Conflict);
        }
        if candidate == self.state {
            return Ok(());
        }
        let value = serde_json::to_value(Envelope {
            format_version: FORMAT_VERSION,
            data: &candidate,
        })
        .map_err(|_| RecordError::InvalidData)?;
        // The closed schemas and row limits bound writes; also check serialized
        // size so a future schema cannot accidentally exceed the reader's limit.
        if serde_json::to_vec(&value)
            .map_err(|_| RecordError::InvalidData)?
            .len() as u64
            > MAX_FILE_BYTES
        {
            return Err(RecordError::InvalidData);
        }
        publish_snapshot(&self.path, &value)?;
        // A failed write must not change the in-memory record state.
        self.state = candidate;
        self.persisted = true;
        Ok(())
    }
}

fn allocate_id(next: &mut u64) -> Result<u64> {
    let id = *next;
    *next = next.checked_add(1).ok_or(RecordError::Capacity)?;
    Ok(id)
}

fn validate_ids(next: u64, ids: impl IntoIterator<Item = u64>) -> Result<()> {
    if next == 0 {
        return Err(RecordError::InvalidData);
    }
    let mut previous = 0;
    for id in ids {
        if id <= previous || id >= next {
            return Err(RecordError::InvalidData);
        }
        previous = id;
    }
    Ok(())
}

/// Deliberately non-executable classification of an observed mission. Target,
/// goal text, role, recipe, parameters and permissions are not included.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionReviewKind {
    Idle,
    Quest,
    Gather,
    Grind,
    Battleground,
    Party,
    Raid,
    Goal,
    Craft,
    ProfessionLevel,
}
impl From<&MissionIntent> for MissionReviewKind {
    fn from(intent: &MissionIntent) -> Self {
        match intent {
            MissionIntent::Idle => Self::Idle,
            MissionIntent::Quest => Self::Quest,
            MissionIntent::Gather { .. } => Self::Gather,
            MissionIntent::Grind { .. } => Self::Grind,
            MissionIntent::Battleground { .. } => Self::Battleground,
            MissionIntent::Party { .. } => Self::Party,
            MissionIntent::Raid { .. } => Self::Raid,
            MissionIntent::Goal { .. } => Self::Goal,
            MissionIntent::Craft { .. } => Self::Craft,
            MissionIntent::ProfessionLevel { .. } => Self::ProfessionLevel,
        }
    }
}

/// A record for operator review, never a resumable or runnable mission.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MissionReviewSummary {
    pub mission_id: MissionId,
    pub observed_revision: MissionRevision,
    pub kind: MissionReviewKind,
    pub observed_at_ms: u64,
}
impl MissionReviewSummary {
    pub fn from_observation(mission: &Mission, revision: MissionRevision, now_ms: u64) -> Self {
        Self {
            mission_id: mission.id,
            observed_revision: revision,
            kind: (&mission.intent).into(),
            observed_at_ms: now_ms,
        }
    }
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct MissionReviewState {
    change: u64,
    last: Option<MissionReviewSummary>,
}
impl RecordState for MissionReviewState {
    fn validate(&self) -> Result<()> {
        if self.change == 0 && self.last.is_some() {
            return Err(RecordError::InvalidData);
        }
        Ok(())
    }
}

/// One private last-observed mission summary in an explicit review directory.
/// No runtime hooks, permissions, target data, or reactivation API exist.
pub struct MissionReviewStore {
    file: LocalFile<MissionReviewState>,
}
impl MissionReviewStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            file: LocalFile::open(root.as_ref(), MISSION_REVIEW_FILE)?,
        })
    }
    pub fn last(&self) -> Option<MissionReviewSummary> {
        self.file.state.last
    }
    pub fn save(&mut self, summary: MissionReviewSummary) -> Result<()> {
        if self
            .last()
            .is_some_and(|last| summary.observed_at_ms < last.observed_at_ms)
        {
            return Err(RecordError::Clock);
        }
        self.change(Some(summary))
    }
    pub fn clear(&mut self) -> Result<()> {
        self.change(None)
    }
    fn change(&mut self, last: Option<MissionReviewSummary>) -> Result<()> {
        let mut candidate = self.file.state.clone();
        if candidate.last != last {
            candidate.change = candidate
                .change
                .checked_add(1)
                .ok_or(RecordError::Capacity)?;
            candidate.last = last;
        }
        self.file.commit(candidate)
    }
}

/// Only review categories, never an executable assignment type.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewKind {
    Configuration,
    Diagnostics,
    Artifact,
}

/// `Reviewed` acknowledges inspection; it does not authorize any activity.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStatus {
    PendingReview,
    Reviewed,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentReviewRecord {
    pub id: u64,
    pub kind: ReviewKind,
    pub status: ReviewStatus,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct RecordData<R> {
    next_id: u64,
    records: Vec<R>,
}

impl<R> Default for RecordData<R> {
    fn default() -> Self {
        Self {
            next_id: 1,
            records: Vec::new(),
        }
    }
}

type AssignmentState = RecordData<AssignmentReviewRecord>;

impl RecordState for AssignmentState {
    fn validate(&self) -> Result<()> {
        if self.records.len() > MAX_ASSIGNMENT_RECORDS
            || self.records.iter().any(|record| {
                record.updated_at_ms < record.created_at_ms
                    || (record.status == ReviewStatus::PendingReview
                        && record.updated_at_ms != record.created_at_ms)
            })
        {
            return Err(RecordError::InvalidData);
        }
        validate_ids(self.next_id, self.records.iter().map(|record| record.id))
    }
}

/// Inert local records for explicit operator review. No execution APIs exist.
pub struct AssignmentReviews {
    file: LocalFile<AssignmentState>,
}

impl AssignmentReviews {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            file: LocalFile::open(root.as_ref(), ASSIGNMENT_FILE)?,
        })
    }

    /// Snapshot for display/review; another writer is never automatically followed.
    pub fn records(&self) -> &[AssignmentReviewRecord] {
        &self.file.state.records
    }

    /// Create a pending review, not an executable task or resumable activity.
    pub fn create(&mut self, kind: ReviewKind, now_ms: u64) -> Result<u64> {
        let mut candidate = self.file.state.clone();
        if candidate.records.len() >= MAX_ASSIGNMENT_RECORDS {
            return Err(RecordError::Capacity);
        }
        let id = allocate_id(&mut candidate.next_id)?;
        candidate.records.push(AssignmentReviewRecord {
            id,
            kind,
            status: ReviewStatus::PendingReview,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
        self.file.commit(candidate)?;
        Ok(id)
    }

    pub fn mark_reviewed(&mut self, id: u64, now_ms: u64) -> Result<()> {
        self.transition(id, now_ms, ReviewStatus::Reviewed)
    }

    pub fn cancel(&mut self, id: u64, now_ms: u64) -> Result<()> {
        self.transition(id, now_ms, ReviewStatus::Cancelled)
    }

    fn transition(&mut self, id: u64, now_ms: u64, status: ReviewStatus) -> Result<()> {
        let mut candidate = self.file.state.clone();
        let record = candidate
            .records
            .iter_mut()
            .find(|record| record.id == id)
            .ok_or(RecordError::NotFound)?;
        if record.status != status {
            if record.status != ReviewStatus::PendingReview {
                return Err(RecordError::Terminal);
            }
            if now_ms < record.updated_at_ms {
                return Err(RecordError::Clock);
            }
            record.status = status;
            record.updated_at_ms = now_ms;
        }
        self.file.commit(candidate)
    }

    /// Explicit deletion of completed/cancelled review metadata. IDs are not
    /// reused, and pending reviews cannot silently disappear at capacity.
    pub fn delete_terminal(&mut self, id: u64) -> Result<()> {
        let mut candidate = self.file.state.clone();
        let index = candidate
            .records
            .iter()
            .position(|record| record.id == id)
            .ok_or(RecordError::NotFound)?;
        if candidate.records[index].status == ReviewStatus::PendingReview {
            return Err(RecordError::Pending);
        }
        candidate.records.remove(index);
        self.file.commit(candidate)
    }
}

/// Diagnostic memory carries only a closed category, local ID, and timestamp.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticKind {
    ConfigurationRejected,
    PersistenceFailed,
    SchemaRejected,
    CapacityReached,
    ReviewCancelled,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticRecord {
    pub id: u64,
    pub kind: DiagnosticKind,
    pub recorded_at_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiagnosticRetention {
    max_records: usize,
    max_age_ms: u64,
}

impl DiagnosticRetention {
    pub fn new(max_records: usize, max_age_ms: u64) -> Result<Self> {
        if !(1..=MAX_DIAGNOSTIC_RECORDS).contains(&max_records)
            || !(1..=MAX_DIAGNOSTIC_AGE_MS).contains(&max_age_ms)
        {
            return Err(RecordError::InvalidRetention);
        }
        Ok(Self {
            max_records,
            max_age_ms,
        })
    }
}

impl Default for DiagnosticRetention {
    fn default() -> Self {
        Self {
            max_records: 128,
            max_age_ms: 7 * 24 * 60 * 60 * 1000,
        }
    }
}

type DiagnosticState = RecordData<DiagnosticRecord>;

impl RecordState for DiagnosticState {
    fn validate(&self) -> Result<()> {
        if self.records.len() > MAX_DIAGNOSTIC_RECORDS
            || self
                .records
                .windows(2)
                .any(|pair| pair[1].recorded_at_ms < pair[0].recorded_at_ms)
        {
            return Err(RecordError::InvalidData);
        }
        validate_ids(self.next_id, self.records.iter().map(|record| record.id))
    }
}

impl DiagnosticState {
    fn prune(&mut self, retention: DiagnosticRetention, now_ms: u64) -> Result<()> {
        if self
            .records
            .last()
            .is_some_and(|record| record.recorded_at_ms > now_ms)
        {
            return Err(RecordError::Clock);
        }
        self.records
            .retain(|record| now_ms - record.recorded_at_ms < retention.max_age_ms);
        let excess = self.records.len().saturating_sub(retention.max_records);
        self.records.drain(..excess);
        Ok(())
    }
}

/// Bounded local diagnostic metadata; no learning, planning, or execution.
/// Retention is applied on explicit open/access/append/delete, not a timer.
pub struct DiagnosticMemory {
    file: LocalFile<DiagnosticState>,
    retention: DiagnosticRetention,
}

impl DiagnosticMemory {
    pub fn open(
        root: impl AsRef<Path>,
        retention: DiagnosticRetention,
        now_ms: u64,
    ) -> Result<Self> {
        let mut memory = Self {
            file: LocalFile::open(root.as_ref(), DIAGNOSTIC_FILE)?,
            retention,
        };
        memory.prune(now_ms)?;
        Ok(memory)
    }

    fn prune(&mut self, now_ms: u64) -> Result<()> {
        let mut candidate = self.file.state.clone();
        candidate.prune(self.retention, now_ms)?;
        self.file.commit(candidate)
    }

    /// Prune expired records before returning any result to the caller.
    pub fn records(&mut self, now_ms: u64) -> Result<&[DiagnosticRecord]> {
        self.prune(now_ms)?;
        Ok(&self.file.state.records)
    }

    pub fn append(&mut self, kind: DiagnosticKind, now_ms: u64) -> Result<u64> {
        let mut candidate = self.file.state.clone();
        candidate.prune(self.retention, now_ms)?;
        let id = allocate_id(&mut candidate.next_id)?;
        // Make space before insertion, so candidate state never exceeds its bound.
        if candidate.records.len() == self.retention.max_records {
            candidate.records.remove(0);
        }
        candidate.records.push(DiagnosticRecord {
            id,
            kind,
            recorded_at_ms: now_ms,
        });
        self.file.commit(candidate)?;
        Ok(id)
    }

    /// Delete one retained record, if present. Expiration may already have
    /// removed it. This never resets the ID counter.
    pub fn delete(&mut self, id: u64, now_ms: u64) -> Result<bool> {
        let mut candidate = self.file.state.clone();
        candidate.prune(self.retention, now_ms)?;
        let count = candidate.records.len();
        candidate.records.retain(|record| record.id != id);
        let removed = candidate.records.len() != count;
        self.file.commit(candidate)?;
        Ok(removed)
    }

    /// Explicit deletion remains available even after a clock change.
    pub fn clear(&mut self) -> Result<()> {
        Self::clear_file(&mut self.file)
    }

    /// Explicit operator deletion from the protected local store without
    /// applying time-dependent retention first. Still rejects unsafe paths,
    /// malformed data and stale writes; not a general recovery/erase mechanism.
    pub fn clear_stored(root: impl AsRef<Path>) -> Result<()> {
        let mut file = LocalFile::<DiagnosticState>::open(root.as_ref(), DIAGNOSTIC_FILE)?;
        Self::clear_file(&mut file)
    }

    fn clear_file(file: &mut LocalFile<DiagnosticState>) -> Result<()> {
        let mut candidate = file.state.clone();
        candidate.records.clear();
        file.commit(candidate)
    }
}

/// Closed provenance for an explicitly reviewed, non-operational observation.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewedEvidenceSource {
    OfflineFixture,
    HistoricalReport,
    OperatorObservation,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewedObservationKind {
    TaskOutcome,
    MissionReview,
    StateOwnership,
    HumanHandoff,
    DataIntegrity,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewedOutcome {
    Confirmed,
    Rejected,
    Incomplete,
}

/// Complete lowercase source object ID; no paths, arbitrary text, or payloads.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ReviewedSourceRevision(String);
impl ReviewedSourceRevision {
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let revision = Self(value.into());
        revision.validate()?;
        Ok(revision)
    }
    fn validate(&self) -> Result<()> {
        if !matches!(self.0.len(), 40 | 64)
            || !self
                .0
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(RecordError::InvalidData);
        }
        Ok(())
    }
}

/// Human-reviewed evidence labels, not autonomous learned instructions.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedMemoryRecord {
    pub id: u64,
    pub kind: ReviewedObservationKind,
    pub outcome: ReviewedOutcome,
    pub source: ReviewedEvidenceSource,
    pub source_revision: ReviewedSourceRevision,
    pub reviewed_at_ms: u64,
}

type ReviewedMemoryState = RecordData<ReviewedMemoryRecord>;
impl RecordState for ReviewedMemoryState {
    fn validate(&self) -> Result<()> {
        if self.records.len() > MAX_REVIEWED_MEMORY_RECORDS
            || self
                .records
                .windows(2)
                .any(|pair| pair[1].reviewed_at_ms < pair[0].reviewed_at_ms)
        {
            return Err(RecordError::InvalidData);
        }
        for record in &self.records {
            record.source_revision.validate()?;
        }
        validate_ids(self.next_id, self.records.iter().map(|record| record.id))
    }
}

/// Bounded, inert local memory of reviewed outcomes with provenance. Source
/// labels and revisions are reviewer assertions, not evidence verification.
/// No live-runtime hooks, retrieval into decision contexts, or actuation exist.
pub struct ReviewedOutcomeMemory {
    file: LocalFile<ReviewedMemoryState>,
}
impl ReviewedOutcomeMemory {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            file: LocalFile::open(root.as_ref(), REVIEWED_MEMORY_FILE)?,
        })
    }
    pub fn records(&self) -> &[ReviewedMemoryRecord] {
        &self.file.state.records
    }
    pub fn append(
        &mut self,
        kind: ReviewedObservationKind,
        outcome: ReviewedOutcome,
        source: ReviewedEvidenceSource,
        source_revision: ReviewedSourceRevision,
        now_ms: u64,
    ) -> Result<u64> {
        source_revision.validate()?;
        let mut candidate = self.file.state.clone();
        if candidate.records.len() >= MAX_REVIEWED_MEMORY_RECORDS {
            return Err(RecordError::Capacity);
        }
        if candidate
            .records
            .last()
            .is_some_and(|last| now_ms < last.reviewed_at_ms)
        {
            return Err(RecordError::Clock);
        }
        let id = allocate_id(&mut candidate.next_id)?;
        candidate.records.push(ReviewedMemoryRecord {
            id,
            kind,
            outcome,
            source,
            source_revision,
            reviewed_at_ms: now_ms,
        });
        self.file.commit(candidate)?;
        Ok(id)
    }
    pub fn delete(&mut self, id: u64) -> Result<bool> {
        let mut candidate = self.file.state.clone();
        let previous = candidate.records.len();
        candidate.records.retain(|record| record.id != id);
        let removed = candidate.records.len() != previous;
        self.file.commit(candidate)?;
        Ok(removed)
    }
    pub fn clear(&mut self) -> Result<()> {
        let mut candidate = self.file.state.clone();
        candidate.records.clear();
        self.file.commit(candidate)
    }
}

// Pure synthetic local fixtures. Unsupported private-filesystem platforms do
// not get a fallback that weakens permissions.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        sync::atomic::{AtomicU64, Ordering},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "wow-infra-review-records-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(DIRECTORY).join(name)
        }

        fn write_private(&self, name: &str, bytes: &[u8]) {
            let path = self.file(name);
            secure_private_dir(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reviewed_memory_preserves_outcome_and_provenance_across_reopen() {
        let root = Fixture::new();
        let revision = ReviewedSourceRevision::new("a".repeat(40)).unwrap();
        let mut memory = ReviewedOutcomeMemory::open(&root.0).unwrap();
        let id = memory
            .append(
                ReviewedObservationKind::TaskOutcome,
                ReviewedOutcome::Incomplete,
                ReviewedEvidenceSource::OfflineFixture,
                revision.clone(),
                10,
            )
            .unwrap();
        drop(memory);
        let mut reopened = ReviewedOutcomeMemory::open(&root.0).unwrap();
        let entry = &reopened.records()[0];
        assert_eq!(entry.id, id);
        assert_eq!(entry.outcome, ReviewedOutcome::Incomplete);
        assert_eq!(entry.source_revision, revision);
        assert!(reopened.delete(id).unwrap());
        assert!(
            ReviewedOutcomeMemory::open(&root.0)
                .unwrap()
                .records()
                .is_empty()
        );
    }

    #[test]
    fn reviewed_memory_rejects_invalid_provenance_clock_rollback_and_stale_updates() {
        let root = Fixture::new();
        assert!(ReviewedSourceRevision::new("synthetic/private/path").is_err());
        assert!(ReviewedSourceRevision::new("G".repeat(40)).is_err());
        let revision = ReviewedSourceRevision::new("b".repeat(64)).unwrap();
        let mut first = ReviewedOutcomeMemory::open(&root.0).unwrap();
        let mut stale = ReviewedOutcomeMemory::open(&root.0).unwrap();
        let id = first
            .append(
                ReviewedObservationKind::StateOwnership,
                ReviewedOutcome::Confirmed,
                ReviewedEvidenceSource::HistoricalReport,
                revision.clone(),
                50,
            )
            .unwrap();
        assert_eq!(
            first.append(
                ReviewedObservationKind::TaskOutcome,
                ReviewedOutcome::Incomplete,
                ReviewedEvidenceSource::OfflineFixture,
                revision.clone(),
                49
            ),
            Err(RecordError::Clock)
        );
        assert_eq!(stale.clear(), Err(RecordError::Conflict));
        first.clear().unwrap();
        assert!(
            first
                .append(
                    ReviewedObservationKind::DataIntegrity,
                    ReviewedOutcome::Rejected,
                    ReviewedEvidenceSource::OperatorObservation,
                    revision,
                    51
                )
                .unwrap()
                > id
        );
    }

    #[test]
    fn reviewed_memory_capacity_rejects_without_silent_eviction() {
        let root = Fixture::new();
        let revision = ReviewedSourceRevision::new("c".repeat(40)).unwrap();
        let mut memory = ReviewedOutcomeMemory::open(&root.0).unwrap();
        let mut first = 0;
        for now in 0..MAX_REVIEWED_MEMORY_RECORDS as u64 {
            let id = memory
                .append(
                    ReviewedObservationKind::MissionReview,
                    ReviewedOutcome::Incomplete,
                    ReviewedEvidenceSource::OperatorObservation,
                    revision.clone(),
                    now,
                )
                .unwrap();
            if now == 0 {
                first = id;
            }
        }
        assert_eq!(
            memory.append(
                ReviewedObservationKind::TaskOutcome,
                ReviewedOutcome::Confirmed,
                ReviewedEvidenceSource::OfflineFixture,
                revision,
                1000
            ),
            Err(RecordError::Capacity)
        );
        assert_eq!(memory.records().len(), MAX_REVIEWED_MEMORY_RECORDS);
        assert_eq!(memory.records()[0].id, first);
    }

    #[test]
    fn reviewed_memory_does_not_accept_invalid_source_revision_from_disk() {
        let root = Fixture::new();
        let bad = br#"{"format_version":1,"data":{"next_id":2,"records":[{"id":1,"kind":"task_outcome","outcome":"confirmed","source":"offline_fixture","source_revision":"not-a-revision","reviewed_at_ms":1}]}}"#;
        root.write_private(REVIEWED_MEMORY_FILE, bad);
        assert_eq!(
            ReviewedOutcomeMemory::open(&root.0).err(),
            Some(RecordError::InvalidData)
        );
        assert_eq!(fs::read(root.file(REVIEWED_MEMORY_FILE)).unwrap(), bad);
    }

    #[test]
    fn saved_mission_observation_survives_restart_without_payload_or_permissions() {
        let root = Fixture::new();
        let mission = Mission {
            id: MissionId(9),
            intent: MissionIntent::Goal {
                text: "synthetic-private-payload".into(),
            },
            permissions: wow_domain::PermissionSet::empty(),
        };
        let summary = MissionReviewSummary::from_observation(&mission, MissionRevision(3), 10);
        let mut store = MissionReviewStore::open(&root.0).unwrap();
        store.save(summary).unwrap();
        drop(store);
        let mut reopened = MissionReviewStore::open(&root.0).unwrap();
        assert_eq!(reopened.last(), Some(summary));
        let stored = fs::read_to_string(root.file(MISSION_REVIEW_FILE)).unwrap();
        assert!(!stored.contains("synthetic-private-payload") && !stored.contains("permissions"));
        reopened.clear().unwrap();
        assert_eq!(MissionReviewStore::open(&root.0).unwrap().last(), None);
    }

    #[test]
    fn mission_review_rejects_stale_observation_and_stale_store_handle() {
        let root = Fixture::new();
        let mut first = MissionReviewStore::open(&root.0).unwrap();
        let first_summary = MissionReviewSummary {
            mission_id: MissionId(2),
            observed_revision: MissionRevision(1),
            kind: MissionReviewKind::Idle,
            observed_at_ms: 10,
        };
        first.save(first_summary).unwrap();
        let mut stale = MissionReviewStore::open(&root.0).unwrap();
        let older = MissionReviewSummary {
            observed_at_ms: 9,
            ..first_summary
        };
        assert_eq!(first.save(older), Err(RecordError::Clock));
        first.clear().unwrap();
        first.save(first_summary).unwrap();
        assert_eq!(stale.clear(), Err(RecordError::Conflict));
        assert_eq!(
            MissionReviewStore::open(&root.0).unwrap().last(),
            Some(first_summary)
        );
    }

    #[test]
    fn review_record_restart_is_inert_and_cancelled_record_is_terminal() {
        let root = Fixture::new();
        fs::set_permissions(&root.0, fs::Permissions::from_mode(0o755)).unwrap();
        let mut reviews = AssignmentReviews::open(&root.0).unwrap();
        assert_eq!(
            fs::metadata(&root.0).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(root.0.join(DIRECTORY))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(reviews.records().is_empty());
        assert!(!root.file(ASSIGNMENT_FILE).exists());
        let first = reviews.create(ReviewKind::Configuration, 10).unwrap();
        let second = reviews.create(ReviewKind::Artifact, 20).unwrap();
        assert_eq!(reviews.delete_terminal(first), Err(RecordError::Pending));
        drop(reviews);

        let mut restored = AssignmentReviews::open(&root.0).unwrap();
        assert_eq!(restored.records().len(), 2);
        assert!(
            restored
                .records()
                .iter()
                .all(|record| record.status == ReviewStatus::PendingReview)
        );
        assert_eq!(restored.cancel(first, 9), Err(RecordError::Clock));
        restored.cancel(first, 25).unwrap();
        restored.cancel(first, 30).unwrap(); // idempotent, not a new update
        restored.mark_reviewed(second, 30).unwrap();
        drop(restored);

        let mut restored = AssignmentReviews::open(&root.0).unwrap();
        assert_eq!(restored.records()[0].status, ReviewStatus::Cancelled);
        assert_eq!(restored.records()[0].updated_at_ms, 25);
        assert_eq!(restored.records()[1].status, ReviewStatus::Reviewed);
        assert_eq!(
            restored.mark_reviewed(first, 40),
            Err(RecordError::Terminal)
        );
        assert_eq!(restored.cancel(second, 40), Err(RecordError::Terminal));
        restored.delete_terminal(first).unwrap();
        restored.delete_terminal(second).unwrap();
        drop(restored);
        let mut restored = AssignmentReviews::open(&root.0).unwrap();
        assert!(restored.records().is_empty());
        assert!(restored.create(ReviewKind::Diagnostics, 50).unwrap() > second);
    }

    #[test]
    fn review_record_capacity_rejects_without_evicting_pending_records() {
        let root = Fixture::new();
        let mut reviews = AssignmentReviews::open(&root.0).unwrap();
        for now_ms in 0..MAX_ASSIGNMENT_RECORDS as u64 {
            reviews.create(ReviewKind::Diagnostics, now_ms).unwrap();
        }
        let before = fs::read(root.file(ASSIGNMENT_FILE)).unwrap();
        assert_eq!(
            reviews.create(ReviewKind::Artifact, 999),
            Err(RecordError::Capacity)
        );
        assert_eq!(reviews.records().len(), MAX_ASSIGNMENT_RECORDS);
        assert_eq!(fs::read(root.file(ASSIGNMENT_FILE)).unwrap(), before);
    }

    #[test]
    fn review_record_stale_handles_cannot_overwrite_cancellation_or_deletion() {
        let root = Fixture::new();
        let mut first = AssignmentReviews::open(&root.0).unwrap();
        let mut stale = AssignmentReviews::open(&root.0).unwrap();
        let id = first.create(ReviewKind::Configuration, 1).unwrap();
        assert_eq!(
            stale.create(ReviewKind::Artifact, 2),
            Err(RecordError::Conflict)
        );
        assert!(stale.records().is_empty());
        let mut second = AssignmentReviews::open(&root.0).unwrap();
        second.cancel(id, 2).unwrap();
        assert_eq!(first.mark_reviewed(id, 3), Err(RecordError::Conflict));
        assert_eq!(first.records()[0].status, ReviewStatus::PendingReview);
        let mut stale_cancelled = AssignmentReviews::open(&root.0).unwrap();
        second.delete_terminal(id).unwrap();
        assert_eq!(stale_cancelled.cancel(id, 4), Err(RecordError::Conflict));
        assert!(
            AssignmentReviews::open(&root.0)
                .unwrap()
                .records()
                .is_empty()
        );
    }

    #[test]
    fn review_record_failed_cancellation_leaves_memory_and_prior_file_intact() {
        let root = Fixture::new();
        let mut reviews = AssignmentReviews::open(&root.0).unwrap();
        let id = reviews.create(ReviewKind::Artifact, 10).unwrap();
        let path = root.file(ASSIGNMENT_FILE);
        let original = fs::read(&path).unwrap();
        let backup = root.0.join("synthetic-previous-state");
        fs::rename(&path, &backup).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(reviews.cancel(id, 20), Err(RecordError::UnsafePath));
        assert_eq!(reviews.records()[0].status, ReviewStatus::PendingReview);
        assert_eq!(fs::read(&backup).unwrap(), original);
        fs::remove_dir(&path).unwrap();
        fs::rename(backup, path).unwrap();
        reviews.cancel(id, 20).unwrap();
        drop(reviews);
        assert_eq!(
            AssignmentReviews::open(&root.0).unwrap().records()[0].status,
            ReviewStatus::Cancelled
        );
    }

    #[test]
    fn record_store_rejects_corruption_unknown_payloads_and_versions_without_rewriting() {
        let root = Fixture::new();
        for (bytes, expected) in [
            (&b"{truncated"[..], RecordError::InvalidData),
            (br#"{"format_version":2,"data":{"next_id":1,"records":[]}}"#, RecordError::UnsupportedVersion),
            (br#"{"format_version":1,"data":{"next_id":1,"records":[],"payload":"synthetic"}}"#, RecordError::InvalidData),
            (br#"{"format_version":1,"data":{"next_id":2,"records":[{"id":1,"kind":"configuration","status":"pending_review","created_at_ms":4,"updated_at_ms":4,"payload":"synthetic"}]}}"#, RecordError::InvalidData),
            (br#"{"format_version":1,"data":{"next_id":2,"records":[{"id":1,"kind":"configuration","status":"pending_review","created_at_ms":4,"updated_at_ms":5}]}}"#, RecordError::InvalidData),
            (br#"{"format_version":1,"data":{"next_id":2,"records":[{"id":1,"kind":"configuration","status":"pending_review","created_at_ms":4,"updated_at_ms":4},{"id":1,"kind":"artifact","status":"cancelled","created_at_ms":4,"updated_at_ms":5}]}}"#, RecordError::InvalidData),
        ] {
            root.write_private(ASSIGNMENT_FILE, bytes);
            assert_eq!(AssignmentReviews::open(&root.0).err(), Some(expected));
            assert_eq!(fs::read(root.file(ASSIGNMENT_FILE)).unwrap(), bytes);
        }
        let oversized = vec![b'x'; (MAX_FILE_BYTES + 1) as usize];
        root.write_private(ASSIGNMENT_FILE, &oversized);
        assert_eq!(
            AssignmentReviews::open(&root.0).err(),
            Some(RecordError::InvalidData)
        );
        assert_eq!(fs::read(root.file(ASSIGNMENT_FILE)).unwrap(), oversized);
    }

    #[test]
    fn record_store_rejects_link_and_nonprivate_inputs() {
        let root = Fixture::new();
        let path = root.file(ASSIGNMENT_FILE);
        let outside = root.0.join("synthetic-fixture");
        fs::write(&outside, b"synthetic only").unwrap();
        let reviews = AssignmentReviews::open(&root.0).unwrap();
        drop(reviews);
        symlink(&outside, &path).unwrap();
        assert!(AssignmentReviews::open(&root.0).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"synthetic only");
        fs::remove_file(&path).unwrap();
        fs::hard_link(&outside, &path).unwrap();
        assert_eq!(
            AssignmentReviews::open(&root.0).err(),
            Some(RecordError::UnsafePath)
        );
        fs::remove_file(&path).unwrap();
        root.write_private(
            ASSIGNMENT_FILE,
            br#"{"format_version":1,"data":{"next_id":1,"records":[]}}"#,
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            AssignmentReviews::open(&root.0).err(),
            Some(RecordError::UnsafePath)
        );
    }

    #[test]
    fn diagnostic_memory_retention_and_deletion_survive_restart() {
        let root = Fixture::new();
        let policy = DiagnosticRetention::new(2, 100).unwrap();
        assert_eq!(
            DiagnosticRetention::new(0, 100),
            Err(RecordError::InvalidRetention)
        );
        assert_eq!(
            DiagnosticRetention::new(MAX_DIAGNOSTIC_RECORDS + 1, 100),
            Err(RecordError::InvalidRetention)
        );
        assert_eq!(
            DiagnosticRetention::new(2, MAX_DIAGNOSTIC_AGE_MS + 1),
            Err(RecordError::InvalidRetention)
        );
        let mut memory = DiagnosticMemory::open(&root.0, policy, 10).unwrap();
        let first = memory.append(DiagnosticKind::SchemaRejected, 10).unwrap();
        let second = memory
            .append(DiagnosticKind::PersistenceFailed, 20)
            .unwrap();
        let third = memory.append(DiagnosticKind::CapacityReached, 30).unwrap();
        assert_eq!(
            memory
                .records(30)
                .unwrap()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            vec![second, third]
        );
        assert!(!memory.delete(first, 30).unwrap());
        assert_eq!(
            fs::metadata(root.file(DIAGNOSTIC_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        drop(memory);

        let mut memory = DiagnosticMemory::open(&root.0, policy, 120).unwrap();
        assert_eq!(memory.records(120).unwrap()[0].id, third);
        assert_eq!(memory.records(120).unwrap().len(), 1);
        assert!(memory.delete(third, 120).unwrap());
        drop(memory);
        let mut memory = DiagnosticMemory::open(&root.0, policy, 120).unwrap();
        assert!(memory.records(120).unwrap().is_empty());
        let next = memory.append(DiagnosticKind::ReviewCancelled, 120).unwrap();
        assert!(next > third);
        memory.clear().unwrap();
        drop(memory);
        let mut memory = DiagnosticMemory::open(&root.0, policy, 120).unwrap();
        assert!(memory.records(120).unwrap().is_empty());
        assert!(
            memory
                .append(DiagnosticKind::ConfigurationRejected, 130)
                .unwrap()
                > next
        );
    }

    #[test]
    fn diagnostic_memory_rejects_clock_rollback_and_stale_writes_after_clear() {
        let root = Fixture::new();
        let policy = DiagnosticRetention::new(4, 100).unwrap();
        let mut memory = DiagnosticMemory::open(&root.0, policy, 50).unwrap();
        memory.append(DiagnosticKind::CapacityReached, 50).unwrap();
        assert_eq!(
            memory.append(DiagnosticKind::SchemaRejected, 49),
            Err(RecordError::Clock)
        );
        assert_eq!(
            DiagnosticMemory::open(&root.0, policy, 49).err(),
            Some(RecordError::Clock)
        );
        let mut stale = DiagnosticMemory::open(&root.0, policy, 50).unwrap();
        memory.clear().unwrap();
        assert_eq!(
            stale.append(DiagnosticKind::CapacityReached, 51),
            Err(RecordError::Conflict)
        );
        let mut reopened = DiagnosticMemory::open(&root.0, policy, 51).unwrap();
        assert!(reopened.records(51).unwrap().is_empty());
    }

    #[test]
    fn explicit_clear_after_clock_rollback_preserves_id_and_rejects_stale_handle() {
        let root = Fixture::new();
        let policy = DiagnosticRetention::default();
        let mut stale = DiagnosticMemory::open(&root.0, policy, 50).unwrap();
        let id = stale.append(DiagnosticKind::CapacityReached, 50).unwrap();
        assert_eq!(
            DiagnosticMemory::open(&root.0, policy, 49).err(),
            Some(RecordError::Clock)
        );
        DiagnosticMemory::clear_stored(&root.0).unwrap();
        assert_eq!(
            stale.append(DiagnosticKind::SchemaRejected, 51),
            Err(RecordError::Conflict)
        );
        let mut reopened = DiagnosticMemory::open(&root.0, policy, 49).unwrap();
        assert!(reopened.records(49).unwrap().is_empty());
        assert!(reopened.append(DiagnosticKind::SchemaRejected, 49).unwrap() > id);
    }

    #[test]
    fn diagnostic_memory_corruption_never_becomes_an_empty_successful_store() {
        let root = Fixture::new();
        let policy = DiagnosticRetention::default();
        let bad = br#"{"format_version":1,"data":{"next_id":2,"records":[{"id":1,"kind":"schema_rejected","recorded_at_ms":1,"message":"synthetic arbitrary payload"}]}}"#;
        root.write_private(DIAGNOSTIC_FILE, bad);
        assert_eq!(
            DiagnosticMemory::open(&root.0, policy, 2).err(),
            Some(RecordError::InvalidData)
        );
        assert_eq!(
            DiagnosticMemory::clear_stored(&root.0),
            Err(RecordError::InvalidData)
        );
        assert_eq!(fs::read(root.file(DIAGNOSTIC_FILE)).unwrap(), bad);
    }
}

#[cfg(all(test, not(unix)))]
mod unsupported_platform_tests {
    use super::*;

    #[test]
    fn private_review_records_fail_closed_without_supported_filesystem() {
        let root =
            std::env::temp_dir().join(format!("wow-unsupported-review-{}", std::process::id()));
        assert!(AssignmentReviews::open(&root).is_err());
        assert!(DiagnosticMemory::open(&root, DiagnosticRetention::default(), 0).is_err());
        assert!(!root.join(DIRECTORY).exists());
    }
}
