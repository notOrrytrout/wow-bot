//! Bot-owned character development preference, independent of account/lane.
use crate::config::app::UpstreamConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{io, path::PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DevelopmentStore {
    directory: PathBuf,
    namespace: [u8; 32],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    version: u8,
    namespace: [u8; 32],
    character: u64,
    class: u8,
    tree: u8,
}
impl DevelopmentStore {
    pub fn configured(state: PathBuf, upstream: &UpstreamConfig) -> Self {
        let mut digest = Sha256::new();
        for field in [
            "wow-development-realm-v1".to_owned(),
            upstream.auth_host.trim().to_ascii_lowercase(),
            upstream.auth_port.to_string(),
            upstream.world_host.trim().to_ascii_lowercase(),
            upstream.world_port.to_string(),
            upstream.realm_name.clone(),
        ] {
            digest.update((field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        Self {
            directory: state.join("development"),
            namespace: digest.finalize().into(),
        }
    }
    fn record(&self, character: u64, class: u8) -> Record {
        // Discard 255 rather than introducing a modulo bias. A stable domain
        // and identity keep concurrent first observations and restarts equal.
        let mut counter = 0u64;
        let tree = loop {
            let mut hash = Sha256::new();
            hash.update(b"wow-development-tree-v1");
            hash.update(self.namespace);
            hash.update(character.to_be_bytes());
            hash.update([class]);
            hash.update(counter.to_be_bytes());
            if let Some(byte) = hash.finalize().iter().find(|&&byte| byte < 255) {
                break byte % 3;
            }
            counter = counter.wrapping_add(1);
        };
        Record {
            version: 1,
            namespace: self.namespace,
            character,
            class,
            tree,
        }
    }
    fn path(&self, character: u64, class: u8) -> PathBuf {
        let namespace: String = self.namespace.iter().map(|b| format!("{b:02x}")).collect();
        self.directory
            .join(format!("{namespace}-{character}-{class}.json"))
    }
    // Call on a blocking worker, never in the lane tick. Only confirmed new
    // evidence may request creation. Corrupt/foreign records fail closed.
    pub fn load(&self, character: u64, class: u8, create: bool) -> io::Result<Option<u8>> {
        if character == 0 || !matches!(class, 1..=9 | 11) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let path = self.path(character, class);
        let expected = self.record(character, class);
        #[cfg(unix)]
        if let Some(metadata) = crate::security::paths::inspect_private_regular_file(&path)?
            && metadata.len() > 1024
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        #[cfg(not(unix))]
        if let Ok(metadata) = std::fs::symlink_metadata(&path)
            && (!metadata.is_file() || metadata.len() > 1024)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        match std::fs::read(&path) {
            Ok(bytes) => {
                let record: Record = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                if record != expected {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(Some(record.tree))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && create => {
                #[cfg(unix)]
                crate::security::paths::secure_private_dir(&self.directory)?;
                #[cfg(not(unix))]
                std::fs::create_dir_all(&self.directory)?;
                let bytes = serde_json::to_vec(&expected).map_err(io::Error::other)?;
                crate::logging::structured::publish_private_bytes(&path, &bytes)?;
                Ok(Some(expected.tree))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn durable_choice_is_scoped_and_stable_and_roughly_uniform() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("wow-development-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let upstream = UpstreamConfig::default();
        let store = DevelopmentStore::configured(root.clone(), &upstream);
        assert_eq!(store.load(42, 8, false).unwrap(), None);
        let chosen = store.load(42, 8, true).unwrap();
        assert_eq!(
            DevelopmentStore::configured(root.clone(), &upstream)
                .load(42, 8, false)
                .unwrap(),
            chosen
        );
        assert_eq!(store.load(42, 1, false).unwrap(), None);
        let mut other = upstream;
        other.realm_name.push_str("-other");
        assert_eq!(
            DevelopmentStore::configured(root.clone(), &other)
                .load(42, 8, false)
                .unwrap(),
            None
        );
        let mut counts = [0; 3];
        for guid in 1..=3000 {
            counts[store.record(guid, 8).tree as usize] += 1;
        }
        assert!(counts.into_iter().all(|n| (900..=1100).contains(&n)));
        std::fs::write(store.path(42, 8), b"invalid").unwrap();
        assert!(store.load(42, 8, true).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
