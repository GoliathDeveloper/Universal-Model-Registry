//! Unix file-permission hardening helpers (spec §13, M10 MED-1 / MED-2).
//!
//! UMR writes files that may contain credential material (agent configs and
//! their backups). On Unix we restrict newly created files to owner read/write
//! (`0o600`) and UMR's backup directories to owner-only (`0o700`), so a
//! shared-host user cannot read them. Existing target files keep their own
//! mode rather than being widened by an atomic temp-and-rename.
//!
//! All helpers are best-effort where noted (a chmod failure does not fail the
//! surrounding operation) and compile to no-ops on non-Unix platforms.

use std::path::Path;

/// Write `bytes` to `path`, creating it owner-only (`0o600`) on Unix.
///
/// On non-Unix platforms this is a plain `std::fs::write`.
#[cfg(unix)]
pub(crate) fn write_owner_only(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)
}

#[cfg(not(unix))]
pub(crate) fn write_owner_only(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

/// Best-effort restrict a file to owner read/write (`0o600`) on Unix.
#[cfg(unix)]
pub(crate) fn restrict_file_to_owner(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o600);
        let _ = std::fs::set_permissions(path, perms);
    }
}

#[cfg(not(unix))]
pub(crate) fn restrict_file_to_owner(_path: &Path) {}

/// Best-effort restrict a directory to owner-only (`0o700`) on Unix.
#[cfg(unix)]
pub(crate) fn restrict_dir_to_owner(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o700);
        let _ = std::fs::set_permissions(path, perms);
    }
}

#[cfg(not(unix))]
pub(crate) fn restrict_dir_to_owner(_path: &Path) {}

/// Best-effort copy the permission mode of an existing `from` onto `to` (Unix).
///
/// Used by an atomic temp-and-rename write so an existing target's restrictive
/// permissions are preserved instead of being replaced by the temp file's mode.
#[cfg(unix)]
pub(crate) fn copy_mode(from: &Path, to: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(from) {
        let mode = meta.permissions().mode();
        let _ = std::fs::set_permissions(to, std::fs::Permissions::from_mode(mode));
    }
}

#[cfg(not(unix))]
pub(crate) fn copy_mode(_from: &Path, _to: &Path) {}

/// Return an error message when `path` is an existing symlink (spec §13, M10
/// MED-3). An atomic temp-and-rename write would otherwise replace the symlink
/// itself with a regular file (breaking a dotfiles-managed config) rather than
/// following it. A missing target is fine (new file).
pub(crate) fn symlink_error(path: &Path) -> Option<String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Some(format!(
            "refusing to write through symlink '{}' (replace the link with a regular file or point UMR at its resolved path)",
            path.display()
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_owner_only_then_restrict_helpers_do_not_error() {
        let dir = std::env::temp_dir().join(format!(
            "umr-perms-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("f.txt");
        write_owner_only(&file, b"hello").expect("write");
        restrict_file_to_owner(&file);
        restrict_dir_to_owner(&dir);
        let other = dir.join("g.txt");
        std::fs::write(&other, b"x").expect("write other");
        copy_mode(&file, &other);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dmode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dmode, 0o700);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_error_detects_symlink_target_only() {
        let dir = std::env::temp_dir().join(format!(
            "umr-symlink-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let real = dir.join("real.json");
        std::fs::write(&real, b"{}").expect("write real");
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        assert!(symlink_error(&link).is_some());
        assert!(symlink_error(&real).is_none());
        assert!(symlink_error(&dir.join("missing.json")).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
