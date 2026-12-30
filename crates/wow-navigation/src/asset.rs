//! Asset evidence shared by the geometry caches, retained proofs and entrance catalog.
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufReader, Read},
    path::Path,
    time::SystemTime,
};

pub(crate) type AssetIdentity = (u64, AssetRevision);
/// MMAP surface passports do not refer to VMAP files. Keep them compact.
pub(crate) type MetadataIdentity = (u64, SystemTime);
pub(crate) fn metadata_identity(path: &Path) -> Option<MetadataIdentity> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}
impl From<SystemTime> for AssetRevision {
    fn from(stamp: SystemTime) -> Self {
        Self::Metadata(stamp)
    }
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(untagged)]
pub(crate) enum AssetRevision {
    StaticGeometry {
        modified: SystemTime,
        sha256: [u8; 32],
    },
    Metadata(SystemTime),
}

impl AssetRevision {
    #[cfg(test)]
    pub(crate) fn modified(self) -> SystemTime {
        match self {
            Self::StaticGeometry { modified, .. } | Self::Metadata(modified) => modified,
        }
    }
    pub(crate) fn matches_bytes(self, bytes: &[u8]) -> bool {
        matches!(self, Self::StaticGeometry { sha256, .. } if sha256 == <[u8;32]>::from(Sha256::digest(bytes)))
    }
}

pub(crate) fn asset_identity(path: &Path) -> Option<AssetIdentity> {
    let meta = fs::metadata(path).ok()?;
    let len = meta.len();
    let modified = meta.modified().ok()?;
    // The tree reader consumes only its 13-byte format/tiled-map header.
    // Placements and collision faces depend on the complete tile and model.
    let read_len = match path.extension().and_then(|s| s.to_str()) {
        Some("vmtree") if len >= 13 => 13,
        Some("vmtile") if len <= crate::vmap::MAX_TILE_BYTES => len,
        Some("vmo") if len <= crate::vmap::MAX_MODEL_BYTES => len,
        Some("vmtree" | "vmtile" | "vmo") => return None,
        _ => return Some((len, AssetRevision::Metadata(modified))),
    };
    let digest = || {
        let file = fs::File::open(path).ok()?;
        let mut input = BufReader::new(file).take(read_len);
        let mut hash = Sha256::new();
        (std::io::copy(&mut input, &mut hash).ok()? == read_len)
            .then(|| <[u8; 32]>::from(hash.finalize()))
    };
    #[cfg(unix)]
    let sha256 = stable_unix_digest(path, &meta, digest)?;
    // When no reliable change time and file identity are exposed, read the
    // consumed bytes. Never reuse a digest by write time and size alone.
    #[cfg(not(unix))]
    let sha256 = digest()?;
    Some((len, AssetRevision::StaticGeometry { modified, sha256 }))
}

#[cfg(unix)]
fn stable_unix_digest(
    path: &Path,
    meta: &fs::Metadata,
    read: impl FnOnce() -> Option<[u8; 32]>,
) -> Option<[u8; 32]> {
    use std::{
        cell::RefCell,
        collections::BTreeMap,
        os::unix::fs::MetadataExt,
        path::PathBuf,
        time::{Duration, UNIX_EPOCH},
    };
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Change {
        dev: u64,
        ino: u64,
        length: u64,
        mtime: i64,
        mtime_ns: i64,
        ctime: i64,
        ctime_ns: i64,
    }
    let stamp = |m: &fs::Metadata| Change {
        dev: m.dev(),
        ino: m.ino(),
        length: m.len(),
        mtime: m.mtime(),
        mtime_ns: m.mtime_nsec(),
        ctime: m.ctime(),
        ctime_ns: m.ctime_nsec(),
    };
    let key = stamp(meta);
    // POSIX writes, truncation and timestamp restoration update ctime, even
    // when the user restores mtime. HFS reports whole seconds. Do not admit
    // a digest to the memo in the changing timestamp bucket, even if the
    // first read observed an earlier version with the same coarse ctime.
    let settled = u64::try_from(key.ctime)
        .ok()
        .zip(u32::try_from(key.ctime_ns).ok())
        .filter(|&(sec, ns)| sec > 0 && ns < 1_000_000_000)
        .and_then(|(sec, ns)| {
            let stamped = UNIX_EPOCH.checked_add(Duration::new(sec, ns))?;
            Some(SystemTime::now().duration_since(stamped).ok()? > change_bucket(ns))
        })
        .unwrap_or(false);
    type Memo = BTreeMap<PathBuf, (Change, [u8; 32])>;
    thread_local! { static MEMO: RefCell<Memo> = const { RefCell::new(BTreeMap::new()) }; }
    if settled
        && let Some(sha) = MEMO.with(|memo| {
            memo.borrow()
                .get(path)
                .filter(|(known, _)| *known == key)
                .map(|(_, sha)| *sha)
        })
    {
        return Some(sha);
    }
    let sha = read()?;
    if stamp(&fs::metadata(path).ok()?) != key {
        return None;
    }
    if settled {
        MEMO.with(|memo| {
            let mut memo = memo.borrow_mut();
            if memo.len() >= 512 && !memo.contains_key(path) {
                memo.pop_first();
            }
            memo.insert(path.to_owned(), (key, sha));
        });
    }
    Some(sha)
}

// Metadata timestamps on supported POSIX local filesystems use integral
// subdivisions of a second (e.g. APFS nanoseconds, HFS+ whole seconds).
// A subsecond tick must divide both 1 second and the reported subsecond value.
// Use the largest compatible tick, never a guess such as "nonzero means nanos".
// Whole-second stamps retain the conservative 2-second coarse-filesystem guard.
#[cfg(unix)]
fn change_bucket(nanos: u32) -> std::time::Duration {
    use std::time::Duration;
    if nanos == 0 {
        return Duration::from_secs(2);
    }
    let (mut a, mut b) = (1_000_000_000_u32, nanos);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Duration::from_nanos(u64::from(a))
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn never_memo_in_a_possible_change_time_bucket() {
        assert_eq!(change_bucket(0), Duration::from_secs(2));
        assert_eq!(change_bucket(500_000_000), Duration::from_millis(500));
        assert_eq!(change_bucket(7_000_000), Duration::from_millis(1));
        assert_eq!(change_bucket(518_157_666), Duration::from_nanos(2));
    }
}
