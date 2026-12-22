//! The one way fjo writes what a user typed to disk.
//!
//! An editor buffer, an issue draft kept after a failed create, a pull request's recovery file:
//! each holds text the user authored and may not want anyone else on the machine to read — a
//! hook script, a private issue, a description quoting a credential. `/tmp` is shared, and a
//! config directory is only as private as its umask. So every such write goes through
//! [`write_private`], which never follows or reuses a path somebody else could have prepared:
//!
//! - the bytes always land in a file this call *created* (`create_new`, which also refuses a
//!   symlink planted at the name), readable by its owner only (mode `0600` on Unix);
//! - a file with a fixed name ([`Target::Replace`]) is written to a fresh private sibling first
//!   and renamed over the destination, so the old file's permissions — or a symlink standing at
//!   the name — are replaced rather than written through.
//!
//! Output the user directed somewhere themselves (`--output FILE`) is not this module's
//! business: they chose the path and its permissions.

use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Where [`write_private`] puts the bytes.
#[derive(Debug, Clone, Copy)]
pub enum Target<'a> {
    /// A new file in the temporary directory, named `{prefix}-{unique}.{ext}`.
    Fresh { prefix: &'a str, ext: &'a str },
    /// Exactly this path, replacing whatever is there. Its directory is created if missing.
    Replace(&'a Path),
}

/// Write `contents` to a file only its owner can read, returning the path written.
pub fn write_private(target: Target<'_>, contents: &[u8]) -> std::io::Result<PathBuf> {
    match target {
        Target::Fresh { prefix, ext } => create_unique(&fresh_dir(), prefix, ext, contents),
        Target::Replace(path) => {
            let dir = match path.parent() {
                Some(dir) if !dir.as_os_str().is_empty() => dir,
                _ => Path::new("."),
            };
            std::fs::create_dir_all(dir)?;
            let staged = create_unique(dir, ".fjo-staged", "tmp", contents)?;
            std::fs::rename(&staged, path).inspect_err(|_| {
                let _ = std::fs::remove_file(&staged);
            })?;
            Ok(path.to_path_buf())
        }
    }
}

/// Where [`Target::Fresh`] files go.
#[cfg(not(test))]
fn fresh_dir() -> PathBuf {
    std::env::temp_dir()
}

/// Where [`Target::Fresh`] files go in a unit test: a directory of the test's own thread, gone
/// with it, so a draft no test cares about is not left behind.
#[cfg(test)]
fn fresh_dir() -> PathBuf {
    thread_local! {
        static DIR: tempfile::TempDir = tempfile::tempdir().unwrap();
    }
    DIR.with(|dir| dir.path().to_owned())
}

/// A file in `dir` that did not exist before this call, holding `contents`.
///
/// A taken name is retried with another; after a handful of collisions something other than
/// chance is squatting on the names, and that is reported rather than looped on.
fn create_unique(dir: &Path, prefix: &str, ext: &str, contents: &[u8]) -> std::io::Result<PathBuf> {
    for attempt in 0..16u32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or_default();
        let path = dir.join(format!("{prefix}-{}-{nanos:x}{attempt}.{ext}", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&path) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(contents).and_then(|()| file.sync_all()) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("could not create a private file in {}: every name tried was taken", dir.display()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// Bug this prevents: every run of the unit tests leaving drafts in the shared temporary
    /// directory.
    #[test]
    fn a_unit_test_leaves_nothing_in_the_temporary_directory() {
        let path = std::thread::spawn(|| {
            let target = Target::Fresh { prefix: "fjo-issue-draft", ext: "json" };
            let path = write_private(target, b"{}").unwrap();
            assert!(path.exists());
            path
        });
        let path = path.join().unwrap();
        assert_ne!(path.parent().unwrap(), std::env::temp_dir());
        assert!(!path.exists() && !path.parent().unwrap().exists(), "{}", path.display());
    }

    #[test]
    fn a_fresh_file_is_new_private_and_holds_the_contents() {
        let a = write_private(Target::Fresh { prefix: "fjo-test", ext: "md" }, b"draft").unwrap();
        let b = write_private(Target::Fresh { prefix: "fjo-test", ext: "md" }, b"draft").unwrap();
        assert_ne!(a, b, "two writes must not share a file");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "draft");
        assert!(a.extension().is_some_and(|e| e == "md"));
        #[cfg(unix)]
        assert_eq!(mode(&a), 0o600);
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
    }

    /// Bug this prevents: `std::fs::write` onto a fixed name keeps the existing file's mode, so
    /// a recovery file first written world-readable (or under a loose umask) stayed that way.
    #[test]
    fn replacing_a_file_makes_it_private_and_creates_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recover").join("pr.json");
        write_private(Target::Replace(&path), b"one").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let written = write_private(Target::Replace(&path), b"two").unwrap();
        assert_eq!(written, path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        #[cfg(unix)]
        assert_eq!(mode(&path), 0o600);
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "no staged file may be left behind: {left:?}");
    }

    /// Bug this prevents: writing through a symlink somebody planted at the fixed name, which
    /// would put the user's text wherever the link points.
    #[cfg(unix)]
    #[test]
    fn a_symlink_at_the_destination_is_replaced_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "untouched").unwrap();
        let path = dir.path().join("draft.json");
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        write_private(Target::Replace(&path), b"secret").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        assert!(!std::fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "secret");
    }

    /// Bug this prevents: a user-authored body written with `std::fs::write` somewhere in a
    /// command, bypassing the private-file rule. Writes the user aimed themselves (`--output`)
    /// and fjo's own non-user files are the listed exceptions.
    #[test]
    fn user_content_is_written_only_through_this_module() {
        const ALLOWED: &[&str] = &[
            "cmd/support/fs.rs",
            "output/mod.rs", // --output FILE: the user's path, the user's choice
            "cmd/upgrade/completions.rs", // generated completion scripts
            "cmd/upgrade/guard.rs", // an empty probe for a writable directory
        ];
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
                // Whole files that are test modules (`mod tests;` behind `#[cfg(test)]`).
                let test_file = rel.ends_with("/tests.rs") || rel.contains("_tests/");
                if !rel.ends_with(".rs") || test_file || ALLOWED.contains(&rel.as_str()) {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                // Test modules write fixtures freely; only shipping code is held to the rule.
                let shipping = text.split("#[cfg(test)]").next().unwrap_or("");
                for (n, line) in shipping.lines().enumerate() {
                    let code = line.split("//").next().unwrap_or("");
                    if code.contains("fs::write(") || code.contains("File::create(") {
                        offenders.push(format!("{rel}:{}: {}", n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "write user content with support::fs::write_private:\n{}",
            offenders.join("\n")
        );
    }
}
