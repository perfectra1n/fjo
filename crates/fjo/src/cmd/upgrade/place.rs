//! The filesystem half of an upgrade: where the binary really is, and swapping it.
//!
//! This file uses the standard library only, on purpose. The Windows arm cannot be exercised on
//! the machines this is developed on, so the least that can be done is to make it cheap to
//! compile for Windows on its own.
//!
//! # The invariant
//!
//! The path the user runs `fjo` from holds a complete, verified binary at every instant. The new
//! one is written under a different name **in the same directory** — the same filesystem, so
//! the final step is a rename rather than a copy — and nothing is renamed until it has been
//! downloaded, checksummed and run. A failure at any earlier point removes the staged file and
//! leaves the installed one byte for byte as it was.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Every staged download is named with this prefix, which is also how a stale one is recognised.
const STAGE_PREFIX: &str = ".fjo-upgrade-";

/// Where the executable really is, with every symlink resolved.
///
/// `~/bin/fjo -> ~/.local/share/fjo/0.3.4/fjo` is an ordinary way to install a tool, and
/// replacing the *link* would leave the directory it points into holding the old version while
/// severing whatever manages it. The file is what gets replaced; the link is left alone.
pub fn real_path(exe: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(exe).map(plain)
}

/// Windows canonicalises to a verbatim path, `\\?\C:\Users\…`, which is correct and which
/// nobody recognises as the path they installed to. Where it is an ordinary drive path short
/// enough not to need the prefix, drop it, so the summary and the error messages show the path
/// the user knows. Everything here compares paths that all came through this function, so the
/// two spellings never meet.
#[cfg(windows)]
fn plain(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with("UNC\\") && rest.len() < 248 => PathBuf::from(rest),
        _ => path,
    }
}

#[cfg(not(windows))]
fn plain(path: PathBuf) -> PathBuf {
    path
}

/// The symlink this process was started through, if it was started through one.
///
/// Worked out from `argv[0]` because the operating system does not otherwise say: on Linux the
/// executable path a process can ask for is already the resolved one. A bare command name is
/// looked up on `PATH` the way the shell did. Returns `None` whenever the answer is not certain
/// — it only decides whether to print a note.
pub fn invoked_through(
    argv0: &OsStr,
    path_var: Option<&OsStr>,
    cwd: &Path,
    real: &Path,
) -> Option<PathBuf> {
    let typed = Path::new(argv0);
    let candidate = if typed.components().count() > 1 {
        cwd.join(typed)
    } else {
        std::env::split_paths(path_var?)
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.join(typed))
            .find(|p| p.is_file())?
    };
    let is_link = fs::symlink_metadata(&candidate).ok()?.file_type().is_symlink();
    (is_link && real_path(&candidate).ok()?.as_path() == real).then_some(candidate)
}

fn stage_name() -> String {
    // `.exe` on Windows because the staged file is *run* before it is installed, and Windows
    // decides what is runnable by extension.
    let ext = if cfg!(windows) { ".tmp.exe" } else { ".tmp" };
    format!("{STAGE_PREFIX}{}{ext}", std::process::id())
}

/// A downloaded binary that is not installed yet.
///
/// Removes its file when dropped. That is the whole cleanup story for every failure path — a
/// bad checksum, a binary that will not run, a failed rename, an early `?` — which is why it is
/// a guard and not a `remove_file` at each of them.
#[derive(Debug)]
pub struct Staged {
    path: PathBuf,
    armed: bool,
}

impl Staged {
    /// Create the staging file in `dir`, which must be the directory of the binary it will
    /// replace.
    pub fn create(dir: &Path) -> io::Result<(Self, File)> {
        let path = dir.join(stage_name());
        // A leftover with this exact name can only be from a dead process that had this pid.
        let _ = fs::remove_file(&path);
        let file = OpenOptions::new().write(true).create_new(true).open(&path)?;
        Ok((Self { path, armed: true }, file))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Mode 0755, what `install.sh` gives the binary. A no-op where there are no mode bits.
    pub fn make_executable(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.path, fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }

    /// Move the staged file over `dest`. On failure the staged file is removed and `dest` is
    /// whatever it was.
    pub fn install(mut self, dest: &Path) -> io::Result<()> {
        swap_in(&self.path, dest)?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// One rename, which on a single filesystem is atomic: any process that opens `dest` gets the
/// old binary or the new one, never part of either. A process already running the old one
/// keeps it, because the rename replaces the directory entry and not the file.
#[cfg(not(windows))]
fn swap_in(staged: &Path, dest: &Path) -> io::Result<()> {
    fs::rename(staged, dest)
}

/// Where the running executable is parked on Windows while the new one takes its name.
#[cfg(any(windows, test))]
fn parked(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}

/// Windows will not let a running `.exe` be overwritten or deleted, but it will let it be
/// renamed. So the running one is moved aside to `<name>.old`, the new one is moved into its
/// place, and the `.old` is removed whenever that next succeeds — which is not now, since it is
/// still running, but on a later `fjo upgrade` ([`sweep`]).
///
/// If the second rename fails the first is undone, so a failure cannot leave `dest` missing.
#[cfg(windows)]
fn swap_in(staged: &Path, dest: &Path) -> io::Result<()> {
    let old = parked(dest);
    // A stale one from the previous upgrade; the rename below would fail on it.
    let _ = fs::remove_file(&old);
    fs::rename(dest, &old)?;
    if let Err(e) = fs::rename(staged, dest) {
        let _ = fs::rename(&old, dest);
        return Err(e);
    }
    let _ = fs::remove_file(&old);
    Ok(())
}

/// Whether this user can create a file in `dir`, found out by creating one.
///
/// Asked directly rather than inferred from mode bits, which know nothing about ACLs, read-only
/// mounts, or an immutable store.
pub fn probe_writable(dir: &Path) -> io::Result<()> {
    let probe = dir.join(format!("{STAGE_PREFIX}{}.probe", std::process::id()));
    let _ = fs::remove_file(&probe);
    OpenOptions::new().write(true).create_new(true).open(&probe)?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

/// How old a staged file has to be before it is taken for abandoned. Long enough that a second
/// `fjo upgrade` running at the same moment in the same directory is never mistaken for one.
const STALE_AFTER: Duration = Duration::from_secs(60 * 60);

/// Remove what an earlier upgrade could not: staged files from a run that was killed, and on
/// Windows the previous executable, which could not be deleted while it was running.
///
/// Best effort and silent. Nothing here is needed for the upgrade to work, and a leftover that
/// still cannot be removed is not worth a word.
pub fn sweep(exe: &Path) {
    #[cfg(windows)]
    {
        let _ = fs::remove_file(parked(exe));
    }
    let Some(dir) = exe.parent() else { return };
    let Ok(entries) = fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(STAGE_PREFIX) {
            continue;
        }
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok());
        if age.is_some_and(|a| a > STALE_AFTER) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    /// Bug this prevents: a failed upgrade leaving `.fjo-upgrade-1234.tmp` beside the binary
    /// for ever. Dropping the guard is every failure path there is.
    #[test]
    fn a_staged_file_that_is_never_installed_removes_itself() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("fjo"), b"old").unwrap();
        {
            let (staged, mut file) = Staged::create(dir.path()).unwrap();
            io::Write::write_all(&mut file, b"new").unwrap();
            assert!(staged.path().exists());
            assert_eq!(staged.path().parent(), Some(dir.path()), "staged beside the binary");
        }
        assert_eq!(names(dir.path()), ["fjo"]);
        assert_eq!(fs::read(dir.path().join("fjo")).unwrap(), b"old");
    }

    #[test]
    #[cfg(unix)]
    fn installing_replaces_the_binary_with_mode_0755_and_leaves_nothing_else() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("fjo");
        fs::write(&dest, b"old").unwrap();

        let (staged, mut file) = Staged::create(dir.path()).unwrap();
        io::Write::write_all(&mut file, b"new").unwrap();
        drop(file);
        staged.make_executable().unwrap();
        staged.install(&dest).unwrap();

        assert_eq!(fs::read(&dest).unwrap(), b"new");
        assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(names(dir.path()), ["fjo"]);
    }

    /// Bug this prevents: replacing the symlink instead of the file. The link must still be a
    /// link afterwards, and the new bytes must be where it points.
    #[test]
    #[cfg(unix)]
    fn a_symlinked_binary_is_resolved_and_the_link_survives_the_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let bin = dir.path().join("bin");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let file = store.join("fjo");
        fs::write(&file, b"old").unwrap();
        let link = bin.join("fjo");
        std::os::unix::fs::symlink(&file, &link).unwrap();

        let real = real_path(&link).unwrap();
        assert_eq!(real, fs::canonicalize(&file).unwrap());
        assert_ne!(real, link, "the link itself is not the target");

        let real_dir = real.parent().unwrap();
        let (staged, mut f) = Staged::create(real_dir).unwrap();
        io::Write::write_all(&mut f, b"new").unwrap();
        drop(f);
        staged.install(&real).unwrap();

        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&link).unwrap(), b"new");
        assert_eq!(names(&bin), ["fjo"], "nothing was staged in the link's directory");
    }

    #[test]
    #[cfg(unix)]
    fn the_symlink_a_command_was_run_through_is_found_by_path_or_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let (store, bin) = (root.join("store"), root.join("bin"));
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let real = store.join("fjo");
        fs::write(&real, b"x").unwrap();
        let link = bin.join("fjo");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let path_var = std::env::join_paths([root.join("empty"), bin.clone()]).unwrap();

        // By bare name, through PATH — how it is nearly always run.
        let found = invoked_through(OsStr::new("fjo"), Some(&path_var), &root, &real);
        assert_eq!(found.as_deref(), Some(link.as_path()));
        // By a relative path.
        let found = invoked_through(OsStr::new("bin/fjo"), None, &root, &real);
        assert_eq!(found.as_deref(), Some(link.as_path()));
        // Run directly: no link was involved, so there is nothing to say.
        assert_eq!(invoked_through(OsStr::new("store/fjo"), None, &root, &real), None);
        // A link to some *other* file is not ours to mention.
        let other = store.join("other");
        fs::write(&other, b"y").unwrap();
        assert_eq!(invoked_through(OsStr::new("fjo"), Some(&path_var), &root, &other), None);
        // No PATH and a bare name: unknown, so silent.
        assert_eq!(invoked_through(OsStr::new("fjo"), None, &root, &real), None);
    }

    #[test]
    fn the_windows_parking_name_keeps_the_whole_file_name() {
        assert_eq!(parked(Path::new("bin/fjo.exe")), Path::new("bin/fjo.exe.old"));
    }

    /// A killed run's staging file is removed once it is old; a fresh one — another upgrade in
    /// progress — and every unrelated file are left alone.
    #[test]
    fn only_abandoned_staging_files_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("fjo");
        fs::write(&exe, b"bin").unwrap();
        let stale = dir.path().join(format!("{STAGE_PREFIX}999.tmp"));
        let fresh = dir.path().join(format!("{STAGE_PREFIX}1000.tmp"));
        let unrelated = dir.path().join("notes.tmp");
        for p in [&stale, &fresh, &unrelated] {
            fs::write(p, b"x").unwrap();
        }
        let long_ago = SystemTime::now() - Duration::from_secs(3 * 60 * 60);
        File::options().write(true).open(&stale).unwrap().set_modified(long_ago).unwrap();
        File::options().write(true).open(&unrelated).unwrap().set_modified(long_ago).unwrap();

        sweep(&exe);
        let left = names(dir.path());
        assert!(!left.iter().any(|n| n.ends_with("999.tmp")), "{left:?}");
        assert!(left.iter().any(|n| n.ends_with("1000.tmp")), "{left:?}");
        assert!(left.contains(&"notes.tmp".to_owned()) && left.contains(&"fjo".to_owned()));
    }

    #[test]
    fn a_directory_that_can_be_written_passes_the_probe_and_keeps_nothing() {
        let dir = tempfile::tempdir().unwrap();
        probe_writable(dir.path()).unwrap();
        assert!(names(dir.path()).is_empty());
        assert!(probe_writable(&dir.path().join("does-not-exist")).is_err());
    }
}
