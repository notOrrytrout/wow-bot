use super::runtime_data::{RuntimeConfig, RuntimeDataPaths};
use std::{fs, path::Path};

pub fn validate(config: &RuntimeConfig) -> Result<(), String> {
    if config.worker_queue == 0 {
        return Err("worker_queue must be positive".into());
    }
    if config.handshake_timeout_ms == 0 {
        return Err("handshake_timeout_ms must be positive".into());
    }
    if config.control_bind.trim().is_empty() {
        return Err("control_bind is required".into());
    }
    config
        .control_bind
        .parse::<std::net::SocketAddr>()
        .map_err(|e| format!("invalid control_bind: {e}"))?;
    Ok(())
}

pub fn validate_runtime_data(config: &RuntimeConfig) -> Result<(), String> {
    validate_runtime_data_paths(config.runtime_data.resolved())
}

pub fn validate_runtime_data_root(root: impl AsRef<Path>) -> Result<(), String> {
    let paths = RuntimeDataPaths {
        root: root.as_ref().to_path_buf(),
        dbc: None,
        maps: None,
        vmaps: None,
        mmaps: None,
    };
    validate_runtime_data_paths(paths.resolved())
}

pub(super) fn validate_runtime_data_paths(
    paths: super::runtime_data::ResolvedRuntimeDataPaths,
) -> Result<(), String> {
    for (kind, path) in [
        ("dbc", paths.dbc),
        ("maps", paths.maps),
        ("vmaps", paths.vmaps),
        ("mmaps", paths.mmaps),
    ] {
        validate_data_directory(kind, &path)?;
    }
    Ok(())
}

pub(super) fn validate_data_directory(kind: &str, path: &Path) -> Result<(), String> {
    let md = fs::metadata(path)
        .map_err(|e| format!("missing required {kind} data at {}: {e}", path.display()))?;
    if !md.is_dir() {
        return Err(format!(
            "required {kind} data path is not a directory: {}",
            path.display()
        ));
    }
    let err = |e| {
        format!(
            "failed to read required {kind} data at {}: {e}",
            path.display()
        )
    };
    for entry in fs::read_dir(path).map_err(err)? {
        if entry.map_err(err)?.file_type().map_err(err)?.is_file() {
            return Ok(());
        }
    }
    Err(format!(
        "required {kind} data directory has no files: {}",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_alone_do_not_count_as_runtime_assets() {
        let root =
            std::env::temp_dir().join(format!("wow-runtime-validate-{}", std::process::id()));
        fs::create_dir_all(root.join("nested")).unwrap();
        let invalid = validate_data_directory("maps", &root);
        fs::write(root.join("0010000.map"), b"fixture").unwrap();
        let valid = validate_data_directory("maps", &root);
        fs::remove_dir_all(root).unwrap();
        assert!(invalid.unwrap_err().contains("has no files"));
        assert!(valid.is_ok());
    }
}
