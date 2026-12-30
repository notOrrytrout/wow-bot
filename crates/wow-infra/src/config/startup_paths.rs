//! Filesystem-only path selection. The caller owns interaction and persistence.

use super::{
    data_dir::AppPaths,
    runtime_data::RuntimeDataPaths,
    validation::{
        validate_data_directory, validate_runtime_data_paths, validate_runtime_data_root,
    },
};
use anyhow::{Result, anyhow};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// Prefer the user TOML beside the workspace, independent of the writable
/// bot root. Only an absent TOML falls back to the bot-owned JSON file.
pub fn default_config_path(paths: &AppPaths, workspace: Option<&Path>) -> PathBuf {
    workspace
        .and_then(Path::parent)
        .map(|parent| parent.join("config.toml"))
        .filter(|candidate| {
            // Let the loader reject an invalid or inaccessible configured
            // path. Do not silently launch a different roster.
            !matches!(fs::symlink_metadata(candidate), Err(error) if error.kind() == ErrorKind::NotFound)
        })
        .unwrap_or_else(|| paths.config.clone())
}

/// An explicit config is an input file, not a request to create defaults.
pub fn select_explicit_config(
    mut candidate: PathBuf,
    interactive: bool,
    mut ask: impl FnMut(&Path, &str) -> Result<String>,
) -> Result<PathBuf> {
    loop {
        let reason = match fs::metadata(&candidate) {
            Ok(metadata) if metadata.is_file() => return Ok(candidate),
            Ok(_) => "not a regular file".to_owned(),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                error.to_string()
            }
            // Do not turn a permissions or other I/O failure into a successful check.
            Err(error) => {
                return Err(anyhow!(
                    "cannot read --config path {:?}: {error}",
                    candidate
                ));
            }
        };
        if !interactive {
            return Err(anyhow!("invalid --config path {:?}: {reason}", candidate));
        }
        let replacement = ask(&candidate, &reason)?;
        if replacement.trim().is_empty() {
            return Err(anyhow!("configuration path selection cancelled"));
        }
        candidate = PathBuf::from(replacement.trim());
    }
}

#[derive(Debug)]
pub enum RuntimePathProblem {
    Root {
        path: PathBuf,
        reason: String,
    },
    Directory {
        kind: &'static str,
        path: PathBuf,
        reason: String,
    },
}

/// Repair only failing paths in a working copy; never write configuration.
pub fn repair_runtime_paths(
    configured: &RuntimeDataPaths,
    mut ask: impl FnMut(RuntimePathProblem) -> Result<PathBuf>,
) -> Result<RuntimeDataPaths> {
    let mut paths = configured.clone();
    loop {
        let Err(reason) = validate_runtime_data_paths(paths.resolved()) else {
            return Ok(paths);
        };
        let mut repaired_override = false;
        for (kind, setting) in [
            ("dbc", &mut paths.dbc),
            ("maps", &mut paths.maps),
            ("vmaps", &mut paths.vmaps),
            ("mmaps", &mut paths.mmaps),
        ] {
            if let Some(path) = setting
                && let Err(reason) = validate_data_directory(kind, path)
            {
                let chosen = ask(RuntimePathProblem::Directory {
                    kind,
                    path: path.clone(),
                    reason,
                })?;
                *setting = Some(require_runtime_path(chosen)?);
                repaired_override = true;
                break;
            }
        }
        if !repaired_override {
            let selected = ask(RuntimePathProblem::Root {
                path: paths.root.clone(),
                reason,
            })?;
            let selected = require_runtime_path(selected)?;
            paths.root = detect_runtime_data_root(&selected, Some(&paths)).unwrap_or(selected);
        }
    }
}

/// An empty picker response is a cancellation, never an implicit working directory.
fn require_runtime_path(path: PathBuf) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(anyhow!("runtime data path selection cancelled"));
    }
    Ok(path)
}

/// A caller can select a runtime root, a standard asset subfolder, or a
/// server folder with a `data/` child. Configured overrides remain in effect
/// during a root repair; an explicit CLI root probes without overrides.
pub fn detect_runtime_data_root(
    selected: &Path,
    configured: Option<&RuntimeDataPaths>,
) -> Option<PathBuf> {
    let mut candidates = Vec::with_capacity(3);
    candidates.push(selected.to_path_buf());
    if selected
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "dbc" | "maps" | "vmaps" | "mmaps"
            )
        })
        && let Some(parent) = selected.parent()
    {
        candidates.push(parent.to_path_buf());
    }
    candidates.push(selected.join("data"));
    candidates.into_iter().find(|candidate| {
        if let Some(configured) = configured {
            let mut paths = configured.clone();
            paths.root = candidate.clone();
            validate_runtime_data_paths(paths.resolved()).is_ok()
        } else {
            validate_runtime_data_root(candidate).is_ok()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "wow-startup-path-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn asset_dir(&self, name: &str) -> PathBuf {
            let dir = self.0.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("fixture"), b"synthetic").unwrap();
            dir
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn paths(root: PathBuf) -> RuntimeDataPaths {
        RuntimeDataPaths {
            root,
            dbc: None,
            maps: None,
            vmaps: None,
            mmaps: None,
        }
    }

    #[test]
    fn explicit_config_retries_bad_paths_and_keeps_spaces() {
        let fixture = Fixture::new();
        let missing = fixture.0.join("missing.toml");
        let good = fixture.0.join("existing config.toml");
        fs::write(&good, b"synthetic").unwrap();
        let prompts = RefCell::new(Vec::new());
        let selected = select_explicit_config(missing.clone(), true, |bad, _| {
            prompts.borrow_mut().push(bad.to_path_buf());
            let next = if bad == missing { &fixture.0 } else { &good };
            Ok(format!("{}\n", next.display()))
        })
        .unwrap();
        assert_eq!(selected, good);
        assert_eq!(prompts.into_inner(), [missing, fixture.0.clone()]);
    }

    #[test]
    fn noninteractive_missing_config_does_not_prompt_or_create() {
        let fixture = Fixture::new();
        let missing = fixture.0.join("missing.json");
        let error =
            select_explicit_config(missing.clone(), false, |_, _| panic!("no prompt")).unwrap_err();
        assert!(error.to_string().contains("--config"));
        assert!(!missing.exists());
    }

    #[test]
    fn empty_config_response_cancels_without_selecting_a_fallback() {
        let fixture = Fixture::new();
        let missing = fixture.0.join("missing.toml");
        let error = select_explicit_config(missing, true, |_, _| Ok("\n".into())).unwrap_err();
        assert!(error.to_string().contains("cancelled"));
    }

    #[test]
    fn bad_explicit_asset_is_retried_without_touching_good_siblings() {
        let fixture = Fixture::new();
        let mut config = paths(fixture.0.join("data"));
        fixture.asset_dir("data/dbc");
        fixture.asset_dir("data/mmaps");
        let good_vmaps = fixture.asset_dir("separate vmaps");
        let good_maps = fixture.asset_dir("separate maps");
        let bad_maps = fixture.0.join("first missing maps");
        let still_bad = fixture.0.join("second missing maps");
        config.maps = Some(bad_maps.clone());
        config.vmaps = Some(good_vmaps.clone());

        let corrected = repair_runtime_paths(&config, |problem| {
            let RuntimePathProblem::Directory { kind, path, .. } = problem else {
                panic!("only a single directory was invalid");
            };
            assert_eq!(kind, "maps");
            if path == bad_maps {
                return Ok(still_bad.clone());
            }
            assert_eq!(path, still_bad);
            Ok(good_maps.clone())
        })
        .unwrap();
        assert_eq!(corrected.root, config.root);
        assert_eq!(config.maps, Some(bad_maps));
        assert_eq!(corrected.maps, Some(good_maps));
        assert_eq!(corrected.vmaps, Some(good_vmaps));
    }

    #[test]
    fn cancellation_after_partial_repair_leaves_configuration_and_files_unchanged() {
        let fixture = Fixture::new();
        let mut config = paths(fixture.0.join("root"));
        let valid_dbc = fixture.asset_dir("valid dbc");
        let invalid_dbc = fixture.0.join("missing dbc");
        let invalid_maps = fixture.0.join("missing maps");
        config.dbc = Some(invalid_dbc.clone());
        config.maps = Some(invalid_maps.clone());
        let before = serde_json::to_vec(&config).unwrap();
        let config_file = fixture.0.join("untouched.json");
        fs::write(&config_file, &before).unwrap();
        let calls = RefCell::new(Vec::new());
        let error = repair_runtime_paths(&config, |problem| {
            let RuntimePathProblem::Directory { kind, path, .. } = problem else {
                panic!("invalid override should be presented before the root");
            };
            calls.borrow_mut().push((kind, path.clone()));
            match kind {
                "dbc" => Ok(valid_dbc.clone()),
                "maps" => Err(anyhow!("picker cancelled")),
                _ => panic!("unexpected prompt"),
            }
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "picker cancelled");
        assert_eq!(
            calls.into_inner(),
            [("dbc", invalid_dbc.clone()), ("maps", invalid_maps.clone())]
        );
        assert_eq!(serde_json::to_vec(&config).unwrap(), before);
        assert_eq!(fs::read(config_file).unwrap(), before);
        assert!(!invalid_dbc.exists() && !invalid_maps.exists() && !config.root.exists());
        assert_eq!(fs::read(valid_dbc.join("fixture")).unwrap(), b"synthetic");
    }

    #[test]
    fn empty_runtime_path_cancels_root_and_override_without_reprompting() {
        let fixture = Fixture::new();
        let missing = fixture.0.join("missing root");
        let mut config = paths(missing.clone());
        for override_configured in [false, true] {
            if override_configured {
                config.dbc = Some(fixture.0.join("missing override"));
            }
            let before = serde_json::to_vec(&config).unwrap();
            let mut calls = 0;
            let error = repair_runtime_paths(&config, |problem| {
                calls += 1;
                assert_eq!(calls, 1, "cancellation should not prompt again");
                assert_eq!(
                    matches!(problem, RuntimePathProblem::Directory { .. }),
                    override_configured
                );
                Ok(PathBuf::new())
            })
            .unwrap_err();
            assert!(error.to_string().contains("cancelled"));
            assert_eq!(calls, 1);
            assert_eq!(serde_json::to_vec(&config).unwrap(), before);
            assert!(!missing.exists());
        }
    }

    #[test]
    fn root_picker_preserves_a_valid_split_location_and_existing_aliases() {
        let fixture = Fixture::new();
        fixture.asset_dir("server/data/dbc");
        fixture.asset_dir("server/data/vmaps");
        fixture.asset_dir("server/data/mmaps");
        let maps = fixture.asset_dir("separate maps");
        let mut config = paths(fixture.0.join("broken"));
        config.maps = Some(maps.clone());

        for selected in ["server", "server/data", "server/data/vmaps"] {
            let corrected = repair_runtime_paths(&config, |problem| {
                let RuntimePathProblem::Root { path, .. } = problem else {
                    panic!("only the shared root was invalid");
                };
                assert_eq!(path, config.root);
                Ok(fixture.0.join(selected))
            })
            .unwrap();
            assert_eq!(corrected.root, fixture.0.join("server/data"));
            assert_eq!(corrected.maps, Some(maps.clone()));
        }

        // A CLI override still requires all four dirs in that root.
        assert!(detect_runtime_data_root(&fixture.0.join("server"), None).is_none());
    }
}
