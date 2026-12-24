use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::UNIX_EPOCH,
};

use crate::config::runtime_data::ResolvedRuntimeDataPaths;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeAssetManifest {
    pub version: u32,
    pub generated_unix_s: u64,
    pub sources: RuntimeAssetSources,
    pub map_ids: Vec<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeAssetSources {
    pub dbc: AssetDirectory,
    pub maps: AssetDirectory,
    pub vmaps: AssetDirectory,
    pub mmaps: AssetDirectory,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AssetDirectory {
    pub path: PathBuf,
    pub files: u64,
    pub newest_modified_unix_s: Option<u64>,
    /// Opt-in identity of immediate regular files, not of the absolute path or timestamps.
    /// Older version-1 manifests have no identity and still deserialize.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
}

pub fn generate_runtime_asset_manifest(
    paths: &ResolvedRuntimeDataPaths,
    output: &Path,
) -> io::Result<RuntimeAssetManifest> {
    generate_manifest(paths, output, false)
}

/// Record content identity on demand for offline reproducibility checks.
/// This reads the files, unlike the inexpensive startup metadata manifest.
/// Use quiescent, trusted source directories; this is not an atomic filesystem
/// snapshot or a security boundary against concurrent changes.
pub fn generate_runtime_asset_manifest_with_identity(
    paths: &ResolvedRuntimeDataPaths,
    output: &Path,
) -> io::Result<RuntimeAssetManifest> {
    generate_manifest(paths, output, true)
}

fn generate_manifest(
    paths: &ResolvedRuntimeDataPaths,
    output: &Path,
    content_identity: bool,
) -> io::Result<RuntimeAssetManifest> {
    if content_identity {
        reject_output_in_source(paths, output)?;
    }
    let dbc = scan_dir(&paths.dbc, content_identity)?;
    let maps = scan_dir(&paths.maps, content_identity)?;
    let vmaps = scan_dir(&paths.vmaps, content_identity)?;
    let mmaps = scan_dir(&paths.mmaps, content_identity)?;
    let mut ids = BTreeSet::new();
    collect_map_ids(&paths.maps, &mut ids)?;
    collect_map_ids(&paths.vmaps, &mut ids)?;
    collect_map_ids(&paths.mmaps, &mut ids)?;
    let generated_unix_s = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let manifest = RuntimeAssetManifest {
        version: 1,
        generated_unix_s,
        sources: RuntimeAssetSources {
            dbc,
            maps,
            vmaps,
            mmaps,
        },
        map_ids: ids.into_iter().collect(),
    };
    let body = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
    replace_manifest(output, &body)?;
    Ok(manifest)
}

fn replace_manifest(output: &Path, body: &[u8]) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let (tmp, mut file) = loop {
        let candidate = parent.join(format!(
            ".wow-assets-{}-{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let written = file.write_all(body).and_then(|()| file.sync_all());
    drop(file);
    // Publish only a complete file without removing the previous output first.
    let result = written.and_then(|()| fs::rename(&tmp, output));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn reject_output_in_source(paths: &ResolvedRuntimeDataPaths, output: &Path) -> io::Result<()> {
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = match fs::canonicalize(parent) {
        Ok(parent) => parent,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for input in [&paths.dbc, &paths.maps, &paths.vmaps, &paths.mmaps] {
        if fs::canonicalize(input)? == parent {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "content identity output must not be an immediate file of an input directory",
            ));
        }
    }
    Ok(())
}

fn scan_dir(path: &Path, content_identity: bool) -> io::Result<AssetDirectory> {
    if content_identity && !fs::symlink_metadata(path)?.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "content identity requires a regular source directory",
        ));
    }
    let mut files = 0_u64;
    let mut newest = None;
    let mut identity_entries = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if content_identity && !metadata.is_file() && !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "content identity does not follow symlinks or read special files",
            ));
        }
        if metadata.is_file() {
            files += 1;
            if let Ok(modified) = metadata
                .modified()
                .and_then(|value| value.duration_since(UNIX_EPOCH).map_err(io::Error::other))
            {
                newest = Some(newest.map_or(modified.as_secs(), |current: u64| {
                    current.max(modified.as_secs())
                }));
            }
            if content_identity {
                let name = entry.file_name().into_string().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "content identity requires UTF-8 file names",
                    )
                })?;
                identity_entries.push((name, entry.path()));
            }
        }
    }
    let content_sha256 = if content_identity {
        Some(hash_directory_entries(identity_entries)?)
    } else {
        None
    };
    Ok(AssetDirectory {
        path: path.to_path_buf(),
        files,
        newest_modified_unix_s: newest,
        content_sha256,
    })
}

/// SHA-256 over an explicitly versioned, unambiguous byte stream: sorted UTF-8
/// immediate file names with big-endian u64 count/name-length/content-length
/// framing, and the exact file bytes. Directory names, mtime, creation order,
/// and absolute location are excluded, as are nested directories.
fn hash_directory_entries(mut entries: Vec<(String, PathBuf)>) -> io::Result<String> {
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut digest = Sha256::new();
    digest.update(b"wow-runtime-asset-directory-v1\0");
    digest.update((entries.len() as u64).to_be_bytes());
    let mut block = vec![0_u8; 64 * 1024];
    for (name, path) in entries {
        let before = fs::symlink_metadata(&path)?;
        if !before.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "content identity requires regular files",
            ));
        }
        let mut file = fs::File::open(&path)?;
        let opened = file.metadata()?;
        if !opened.is_file()
            || before.len() != opened.len()
            || before.modified().ok() != opened.modified().ok()
        {
            return Err(io::Error::other("asset changed before hashing"));
        }
        let size = opened.len();
        digest.update((name.len() as u64).to_be_bytes());
        digest.update(name.as_bytes());
        digest.update(size.to_be_bytes());
        let mut remaining = size;
        while remaining != 0 {
            let wanted = remaining.min(block.len() as u64) as usize;
            let n = file.read(&mut block[..wanted])?;
            if n == 0 {
                return Err(io::Error::other("asset shortened while hashing"));
            }
            digest.update(&block[..n]);
            remaining -= n as u64;
        }
        let after = file.metadata()?;
        let final_path = fs::symlink_metadata(path)?;
        if file.read(&mut block[..1])? != 0
            || !final_path.file_type().is_file()
            || after.len() != size
            || final_path.len() != size
            || after.modified().ok() != opened.modified().ok()
            || final_path.modified().ok() != opened.modified().ok()
        {
            return Err(io::Error::other("asset changed while hashing"));
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn collect_map_ids(path: &Path, ids: &mut BTreeSet<u32>) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(id) = asset_map_id(&name) {
            ids.insert(id);
        }
    }
    Ok(())
}

// MAP/MMAP tile filenames end in exactly two two-digit grid coordinates;
// VMAP tiles separate the coordinates with underscores. Map IDs use at least
// three digits, not exactly three. Non-map asset names are not evidence.
fn asset_map_id(name: &str) -> Option<u32> {
    let (stem, extension) = name.rsplit_once('.')?;
    let digit_map = |digits: &str| {
        if digits.len() < 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse::<u32>().ok()
    };
    let grid = |value: &str| {
        value.len() == 2
            && value.bytes().all(|b| b.is_ascii_digit())
            && value.parse::<u8>().is_ok_and(|n| n < 64)
    };
    match extension {
        "mmap" | "vmtree" => digit_map(stem),
        "map" | "mmtile" => {
            let split = stem.len().checked_sub(4)?;
            let (id, coords) = stem.split_at_checked(split)?;
            let (x, y) = coords.split_at_checked(2)?;
            (grid(x) && grid(y)).then(|| digit_map(id)).flatten()
        }
        "vmtile" => {
            let (prefix, x) = stem.rsplit_once('_')?;
            let (id, y) = prefix.rsplit_once('_')?;
            (grid(x) && grid(y)).then(|| digit_map(id)).flatten()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "wow-asset-identity-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn directory(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir(&path).unwrap();
            path
        }

        fn paths(&self) -> ResolvedRuntimeDataPaths {
            ResolvedRuntimeDataPaths {
                dbc: self.directory("dbc"),
                maps: self.directory("maps"),
                vmaps: self.directory("vmaps"),
                mmaps: self.directory("mmaps"),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn content_identity_is_order_location_and_timestamp_independent() {
        let fixture = Fixture::new();
        let first = fixture.directory("one");
        let second = fixture.directory("other");
        for (dir, names) in [(&first, ["a.dat", "z.dat"]), (&second, ["z.dat", "a.dat"])] {
            for name in names {
                let contents: &[u8] = if name == "a.dat" { b"alpha" } else { b"z" };
                fs::write(dir.join(name), contents).unwrap();
            }
        }
        fs::OpenOptions::new()
            .write(true)
            .open(second.join("a.dat"))
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(UNIX_EPOCH + std::time::Duration::from_secs(60)),
            )
            .unwrap();
        fs::create_dir(first.join("nested")).unwrap();
        fs::write(first.join("nested/ignored"), b"not an immediate file").unwrap();
        let original = scan_dir(&first, true).unwrap();
        let copied = scan_dir(&second, true).unwrap();
        assert_eq!(original.files, 2);
        assert_eq!(original.content_sha256, copied.content_sha256);
        assert_eq!(
            original.content_sha256.as_deref(),
            Some("9dd015308d90292c62df5cd7e0216520cbdf3c9f8b62c8cdc1e709c1b694faaf")
        );

        fs::write(second.join("a.dat"), b"ALPHA").unwrap();
        assert_ne!(
            original.content_sha256,
            scan_dir(&second, true).unwrap().content_sha256
        );
        fs::write(second.join("a.dat"), b"alpha").unwrap();
        fs::rename(second.join("a.dat"), second.join("b.dat")).unwrap();
        assert_ne!(
            original.content_sha256,
            scan_dir(&second, true).unwrap().content_sha256
        );
    }

    #[test]
    fn content_identity_is_opt_in_and_preserves_version_one_compatibility() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        fs::write(paths.maps.join("001.dat"), b"synthetic").unwrap();
        let output = fixture.0.join("manifest.json");
        let metadata = generate_runtime_asset_manifest(&paths, &output).unwrap();
        assert!(metadata.sources.maps.content_sha256.is_none());
        let old_bytes = fs::read(&output).unwrap();
        let old: RuntimeAssetManifest = serde_json::from_slice(&old_bytes).unwrap();
        assert_eq!(old.version, 1);
        assert!(old.sources.maps.content_sha256.is_none());
        assert!(
            !String::from_utf8(old_bytes)
                .unwrap()
                .contains("content_sha256")
        );
        let manifest = generate_runtime_asset_manifest_with_identity(&paths, &output).unwrap();
        assert_eq!(manifest.version, 1);
        assert!(manifest.sources.maps.content_sha256.is_some());
        let persisted: RuntimeAssetManifest =
            serde_json::from_slice(&fs::read(&output).unwrap()).unwrap();
        assert_eq!(
            manifest.sources.maps.content_sha256,
            persisted.sources.maps.content_sha256
        );
        assert_eq!(manifest.map_ids, metadata.map_ids);
    }

    #[test]
    fn content_identity_rejects_output_inside_inventory_without_overwriting() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let output = paths.maps.join("existing.json");
        fs::write(&output, b"keep").unwrap();
        assert!(generate_runtime_asset_manifest_with_identity(&paths, &output).is_err());
        assert_eq!(fs::read(&output).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn content_identity_rejects_symlink_and_keeps_previous_manifest() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let output = fixture.0.join("existing.json");
        fs::write(&output, b"keep prior manifest").unwrap();
        let outside = fixture.0.join("synthetic-outside");
        fs::write(&outside, b"do not follow").unwrap();
        std::os::unix::fs::symlink(outside, paths.maps.join("alias")).unwrap();
        assert!(generate_runtime_asset_manifest_with_identity(&paths, &output).is_err());
        assert_eq!(fs::read(&output).unwrap(), b"keep prior manifest");
    }

    #[test]
    fn manifest_replaces_complete_output_and_cleans_up_failed_publish() {
        static NEXT_TEST: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wow-bot-manifest-publish-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let result = (|| -> io::Result<()> {
            let paths = ResolvedRuntimeDataPaths {
                dbc: dir.join("dbc"),
                maps: dir.join("maps"),
                vmaps: dir.join("vmaps"),
                mmaps: dir.join("mmaps"),
            };
            for path in [&paths.dbc, &paths.maps, &paths.vmaps, &paths.mmaps] {
                fs::create_dir(path)?;
            }
            let out = dir.join("manifest.json");
            for (name, ids) in [("0010000.map", vec![1]), ("5300000.map", vec![1, 530])] {
                fs::write(paths.maps.join(name), b"synthetic")?;
                generate_runtime_asset_manifest(&paths, &out)?;
                let decoded: RuntimeAssetManifest = serde_json::from_slice(&fs::read(&out)?)?;
                assert_eq!(decoded.map_ids, ids);
            }
            let blocked = dir.join("blocked.json");
            fs::create_dir(&blocked)?;
            fs::write(blocked.join("sentinel"), b"keep")?;
            assert!(generate_runtime_asset_manifest(&paths, &blocked).is_err());
            assert_eq!(fs::read(blocked.join("sentinel"))?, b"keep");
            assert_eq!(fs::read_dir(&dir)?.count(), 6);
            Ok(())
        })();
        fs::remove_dir_all(&dir).unwrap();
        result.unwrap();
    }

    #[test]
    fn map_id_uses_asset_filename_format() {
        let dir = std::env::temp_dir().join(format!("wow-bot-manifest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("0012345.map"), b"x").unwrap();
        fs::write(dir.join("530.mmap"), b"x").unwrap();
        let mut ids = BTreeSet::new();
        collect_map_ids(&dir, &mut ids).unwrap();
        assert!(ids.contains(&1));
        assert!(ids.contains(&530));
        assert_eq!(asset_map_id("12343209.map"), Some(1234));
        assert_eq!(asset_map_id("12343209.mmtile"), Some(1234));
        assert_eq!(asset_map_id("1234_09_32.vmtile"), Some(1234));
        assert_eq!(asset_map_id("1234.vmtree"), Some(1234));
        assert_eq!(asset_map_id("1234.mmap"), Some(1234));
        for name in [
            "1234.dat",
            "0019999.map",
            "1.mmap",
            "00é12.map",
            "1234_9_32.vmtile",
        ] {
            assert_eq!(asset_map_id(name), None, "{name}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Verify the selected runtime files against generated source hashes once, then
/// invalidate the proof if any regular file's length or modification time changes.
#[derive(Clone, Debug)]
pub struct HashedFileEvidence(Vec<(PathBuf, u64, std::time::SystemTime)>);
impl HashedFileEvidence {
    pub fn current(&self) -> bool {
        self.0.iter().all(|(path, len, modified)| {
            fs::metadata(path).is_ok_and(|m| {
                m.is_file() && m.len() == *len && m.modified().ok() == Some(*modified)
            })
        })
    }
}
pub fn verify_hashed_files(
    root: &Path,
    hashes: &std::collections::BTreeMap<String, String>,
) -> Option<HashedFileEvidence> {
    if hashes.is_empty() {
        return None;
    }
    let mut evidence = Vec::new();
    for (name, expected) in hashes {
        if std::path::Path::new(name).components().count() != 1 || name.contains(['/', '\\']) {
            return None;
        }
        let path = root.join(name);
        let before = fs::metadata(&path).ok()?;
        if !before.is_file() || before.len() > 256 * 1024 * 1024 {
            return None;
        }
        let mut file = fs::File::open(&path).ok()?;
        let mut digest = Sha256::new();
        let mut block = [0u8; 64 * 1024];
        loop {
            let count = std::io::Read::read(&mut file, &mut block).ok()?;
            if count == 0 {
                break;
            }
            digest.update(&block[..count]);
        }
        if format!("{:x}", digest.finalize()) != *expected {
            return None;
        }
        let modified = before.modified().ok()?;
        let after = fs::metadata(&path).ok()?;
        if after.len() != before.len() || after.modified().ok() != Some(modified) {
            return None;
        }
        evidence.push((path, before.len(), modified));
    }
    Some(HashedFileEvidence(evidence))
}
