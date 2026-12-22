use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

/// Gate protected filesystem operations before any data is read or written.
/// No platform lacking verified owner-only enforcement may silently downgrade.
pub fn require_private_fs_support() -> io::Result<()> {
    require_private_fs_support_for(cfg!(unix))
}

fn require_private_fs_support_for(supported: bool) -> io::Result<()> {
    if supported {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "private ACL enforcement is not implemented on this platform",
        ))
    }
}

pub fn safe_join(root: &Path, rel: &Path) -> Result<PathBuf, String> {
    if rel.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err("unsafe path".into());
    }
    Ok(root.join(rel))
}

pub fn reject_symlink_path(path: &Path) -> io::Result<()> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        // A Windows volume/UNC prefix isn't itself a filesystem object. Query
        // metadata only after the root is attached; still reject ambiguous
        // drive-relative paths and propagate all actual component errors.
        if matches!(component, Component::Prefix(_)) {
            if !path.has_root() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "protected path uses a drive-relative prefix",
                ));
            }
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("protected path traverses symlink: {}", current.display()),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(unix)]
pub fn secure_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    reject_symlink_path(path)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    reject_symlink_path(path)?;
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "private directory is not a directory",
        ));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    let mode = fs::metadata(path)?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private directory is accessible by group or others",
        ));
    }
    Ok(())
}

/// Shared metadata checks for a private regular file. A multiply linked file
/// may refer to an object outside the owned directory; never chmod/read it here.
#[cfg(unix)]
fn single_regular_file(path: &Path) -> io::Result<Option<fs::Metadata>> {
    use std::os::unix::fs::MetadataExt;
    reject_symlink_path(path)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.nlink() == 1 => Ok(Some(metadata)),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "protected file must be regular and singly linked",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Inspect without creating files or changing their mode. This is a metadata
/// guard for trusted local paths, not protection against concurrent replacement.
#[cfg(unix)]
pub fn inspect_private_regular_file(path: &Path) -> io::Result<Option<fs::Metadata>> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = single_regular_file(path)?;
    if metadata
        .as_ref()
        .is_some_and(|m| m.permissions().mode() & 0o077 != 0)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private file is accessible by group or others",
        ));
    }
    Ok(metadata)
}

#[cfg(not(unix))]
pub fn inspect_private_regular_file(_path: &Path) -> io::Result<Option<fs::Metadata>> {
    require_private_fs_support().map(|_| None)
}

#[cfg(unix)]
pub fn secure_private_file(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    // Check existing objects before even modifying their parent directory.
    single_regular_file(path)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        secure_private_dir(parent)?;
    }
    if single_regular_file(path)?.is_none() {
        fs::OpenOptions::new()
            .create_new(true)
            .mode(0o600)
            .write(true)
            .open(path)?;
    }
    single_regular_file(path)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "private file disappeared"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    inspect_private_regular_file(path)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "private file disappeared"))?;
    Ok(())
}

#[cfg(not(unix))]
pub fn secure_private_dir(_path: &Path) -> io::Result<()> {
    require_private_fs_support()
}
#[cfg(not(unix))]
pub fn secure_private_file(_path: &Path) -> io::Result<()> {
    require_private_fs_support()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_private_fs_fails_closed() {
        let error = require_private_fs_support_for(false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(require_private_fs_support_for(true).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn windows_verbatim_path_checks_components_after_volume_prefix() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let fixture = root.join(format!(
            "private-path-prefix-fixture-{}",
            std::process::id()
        ));
        fs::create_dir(&fixture).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(fixture.clone());
        let file = fixture.join("public-synthetic.txt");
        fs::write(&file, b"synthetic fixture").unwrap();
        assert!(reject_symlink_path(&file).is_ok());
        assert_eq!(
            reject_symlink_path(Path::new("C:relative"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn unsupported_platform_leaves_private_target_absent() {
        let root =
            std::env::temp_dir().join(format!("private-fs-unsupported-{}", std::process::id()));
        assert!(!root.exists(), "synthetic location unexpectedly exists");
        assert_eq!(
            secure_private_dir(&root).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            secure_private_file(&root.join("fixture"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        assert!(!root.exists());
    }

    #[cfg(unix)]
    #[test]
    fn linked_and_nonprivate_files_are_rejected_without_mode_mutation() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("private-link-fixture-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let outside = root.join("synthetic-original");
        fs::write(&outside, b"synthetic").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
        let owned = root.join("owned");
        fs::create_dir(&owned).unwrap();
        let link = owned.join("link");
        fs::hard_link(&outside, &link).unwrap();
        assert!(inspect_private_regular_file(&link).is_err());
        assert!(secure_private_file(&link).is_err());
        assert_eq!(
            fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(fs::read(&outside).unwrap(), b"synthetic");
        assert!(inspect_private_regular_file(&outside).is_err());
        assert!(
            inspect_private_regular_file(&owned.join("absent"))
                .unwrap()
                .is_none()
        );
        fs::remove_file(&link).unwrap();
        secure_private_file(&link).unwrap();
        assert!(inspect_private_regular_file(&link).unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn private_paths_have_restricted_modes_and_reject_wrong_type() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::var_os("WOW_PRIVATE_FS_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().canonicalize().unwrap());
        let root = base.join(format!("private-fs-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let fixture = root.join("owned").join("fixture");
        secure_private_file(&fixture).unwrap();
        assert_eq!(
            fs::metadata(fixture.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&fixture).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(secure_private_file(fixture.parent().unwrap()).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
