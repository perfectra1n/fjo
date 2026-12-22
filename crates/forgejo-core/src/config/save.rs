//! Saving a file of the configuration that another fjo may be saving at the same time.
//!
//! Each run reads the files once, at its start, and may ask a question or a server before it saves
//! what it changed. Writing back what it read would undo everything saved in between. So a save
//! takes the file's lock, reads the file again and applies to it only what this run changed: what
//! differs between the file as it was read (`base`) and as this run has it now (`ours`), applied to
//! the file as it is (`theirs`). The lock is held for that alone, never across a prompt or a
//! request.

use std::fs::{File, TryLockError};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use toml::{Table, Value};

use crate::error::{Error, ErrorKind, NotSaved, Result, local_failure};

/// How long a save waits for another one, which takes milliseconds.
pub(super) const PATIENCE: Duration = Duration::from_secs(5);

/// Where a file of the configuration is: `named`, or what that is a link to.
///
/// People keep these files elsewhere and link to them (a dotfiles repository, a secrets manager's
/// output). A save goes to the target and leaves the link: replacing it would leave the old
/// contents, and a token logged out of, where the link pointed.
#[derive(Debug)]
struct Place {
    named: PathBuf,
    file: PathBuf,
}

impl Place {
    /// A link to nothing yet is the place where its target will be.
    fn of(named: &Path) -> Result<Self> {
        let mut file = named.to_owned();
        // As many as Linux follows.
        for _ in 0..40 {
            match std::fs::read_link(&file) {
                Ok(to) => file = file.parent().unwrap_or(Path::new(".")).join(to),
                Err(_) => return Ok(Self { named: named.to_owned(), file }),
            }
        }
        Err(local_failure(&format!("could not save {}", named.display()), "it is a loop of links"))
    }

    fn is_link(&self) -> bool {
        self.file != self.named
    }

    fn dir(&self) -> &Path {
        self.file.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."))
    }

    /// The name of a file beside the real one.
    fn beside(&self, suffix: &str) -> PathBuf {
        let name = self.file.file_name().unwrap_or_default().to_string_lossy();
        self.file.with_file_name(format!(".{name}{suffix}"))
    }

    /// `e`, or for a link to where fjo may not write, that the file is somebody else's to change.
    fn failed(&self, e: std::io::Error) -> Error {
        use std::io::ErrorKind as Io;
        if self.is_link() && matches!(e.kind(), Io::PermissionDenied | Io::ReadOnlyFilesystem) {
            return self.managed();
        }
        e.into()
    }

    fn managed(&self) -> Error {
        let why = NotSaved::Managed { target: self.file.clone() };
        Error::new(ErrorKind::ConfigNotSaved { path: self.named.clone(), why })
    }

    /// A read-only target is as much a refusal as a directory that takes no new file: whoever
    /// rendered it does not expect it changed.
    fn may_change(&self) -> Result<()> {
        let there = std::fs::metadata(&self.file);
        if self.is_link() && there.is_ok_and(|m| m.permissions().readonly()) {
            return Err(self.managed());
        }
        Ok(())
    }
}

/// Writes `contents` to `path` through a temporary file and a rename: a crash or a full disk
/// partway leaves the previous file rather than a truncated `hosts.toml`, which would look like
/// "you are logged out".
///
/// `mode` is the new file's from its first byte, so one with a token in it is never readable by
/// others for a moment. Without one the file keeps the mode it has.
pub(super) fn write_atomic(path: &Path, contents: &str, mode: Option<u32>) -> Result<()> {
    let place = Place::of(path)?;
    place.may_change()?;
    write_to(&place, contents, mode).map_err(|e| place.failed(e))
}

fn write_to(place: &Place, contents: &str, mode: Option<u32>) -> std::io::Result<()> {
    std::fs::create_dir_all(place.dir())?;
    let temporary = Temporary::create(place, mode)?;
    let mut file = &temporary.file;
    file.write_all(contents.as_bytes())?;
    #[cfg(unix)]
    if let (None, Ok(old)) = (mode, std::fs::metadata(&place.file)) {
        file.set_permissions(old.permissions())?;
    }
    file.sync_all()?;
    std::fs::rename(&temporary.path, &place.file)
}

/// A new file beside a [`Place`], removed again unless it was renamed into it.
struct Temporary {
    path: PathBuf,
    file: File,
}

impl Temporary {
    fn create(place: &Place, mode: Option<u32>) -> std::io::Result<Self> {
        let path = place.beside(&format!(".{}.tmp", std::process::id()));
        // One left by a process that had this number before and was killed.
        let _ = std::fs::remove_file(&path);
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = mode {
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let file = options.open(&path)?;
        Ok(Self { path, file })
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        // Not there after a rename.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Whether a save of `path` would be refused as somebody else's file, asked before a command does
/// what only a save completes: makes a token, forgets a password.
pub(super) fn may_save(path: &Path) -> Result<()> {
    let place = Place::of(path)?;
    if !place.is_link() {
        return Ok(());
    }
    place.may_change()?;
    std::fs::create_dir_all(place.dir())
        .and_then(|()| Temporary::create(&place, Some(0o600)))
        .map(drop)
        .map_err(|e| place.failed(e))
}

/// Why a save of a file of the configuration would fail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsaveable {
    /// It is a link to `target`, which fjo may not change.
    Managed { target: PathBuf },
    /// The directory it is in takes no new file.
    Directory { dir: PathBuf },
}

/// Why a save of `path` would fail, as far as looking can tell, for a report that changes nothing:
/// [`may_save`] tries, which leaves a trace. A file that is not there yet, in a directory that is
/// not either, is one a save would make.
pub(super) fn refusal(path: &Path) -> Option<Unsaveable> {
    let place = Place::of(path).ok()?;
    let read_only = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.permissions().readonly());
    // Whether this process may, not whether anybody may: a directory can be somebody else's, or on
    // a file system that is mounted read-only. Windows says nothing of the kind about one.
    #[cfg(unix)]
    let closed = |dir: &Path| {
        use rustix::fs::Access;
        let may = rustix::fs::access(dir, Access::WRITE_OK | Access::EXEC_OK);
        may.is_err_and(|e| e != rustix::io::Errno::NOENT)
    };
    #[cfg(not(unix))]
    let closed = |_: &Path| false;
    if place.is_link() {
        // Opening to write changes nothing, and is refused for a file that is somebody else's.
        let refused = File::options().write(true).open(&place.file).is_err_and(|e| {
            use std::io::ErrorKind as Io;
            matches!(e.kind(), Io::PermissionDenied | Io::ReadOnlyFilesystem)
        });
        if refused || read_only(&place.file) || closed(place.dir()) {
            return Some(Unsaveable::Managed { target: place.file });
        }
        return None;
    }
    closed(place.dir()).then(|| Unsaveable::Directory { dir: place.dir().to_owned() })
}

/// A file's lock, until dropped; `None` where there can be none.
#[derive(Debug)]
pub(super) struct Lock(#[allow(dead_code, reason = "held, never read")] Option<File>);

/// Takes the lock for `path`, waiting up to `patience` for whoever has it.
///
/// It is on a file beside the real one: that one is replaced by every save, and a lock on it would
/// be one on a file that is gone. Where it cannot be taken at all (no locks on this file system, a
/// directory that cannot be written) the save goes on without it: reading the file again still
/// leaves only the moment of the save itself for another to fall in. Nor is one taken for a file
/// that is not fjo's to change: the save writes nothing, or is refused by [`write_atomic`].
pub(super) fn lock(path: &Path, patience: Duration) -> Result<Lock> {
    let place = Place::of(path)?;
    if place.may_change().is_err() {
        return Ok(Lock(None));
    }
    std::fs::create_dir_all(place.dir()).map_err(|e| place.failed(e))?;
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let Ok(mut file) = options.open(place.beside(".lock")) else { return Ok(Lock(None)) };
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => {
                // For whoever waits in vain, and of no other use: failing to say it is nothing.
                let _ = file.set_len(0).and_then(|()| write!(file, "{}", std::process::id()));
                return Ok(Lock(Some(file)));
            }
            Err(TryLockError::Error(_)) => return Ok(Lock(None)),
            Err(TryLockError::WouldBlock) if started.elapsed() < patience => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => {
                let mut holder = String::new();
                let _ = file.read_to_string(&mut holder);
                let why = NotSaved::Locked { by: holder.trim().parse().ok(), waited: patience };
                return Err(Error::new(ErrorKind::ConfigNotSaved { path: path.to_owned(), why }));
            }
        }
    }
}

/// `theirs` with what this run changed between `base` and `ours`, and the hosts and logins the
/// change was about that `theirs` no longer has. Those stay gone: another fjo logged them out.
pub(super) fn merged(base: &Table, ours: &Table, theirs: Table) -> (Table, Vec<String>) {
    let mut gone = Vec::new();
    let merged = tables(base, ours, theirs, "", &mut gone);
    (merged, gone)
}

fn tables(
    base: &Table,
    ours: &Table,
    mut theirs: Table,
    within: &str,
    gone: &mut Vec<String>,
) -> Table {
    for key in base.keys().chain(ours.keys().filter(|k| !base.contains_key(*k))) {
        let had = theirs.remove(key);
        if let Some(value) = one(base.get(key), ours.get(key), had, within, gone) {
            theirs.insert(key.clone(), value);
        }
    }
    theirs
}

/// One value, under any key: what this run has where it changed it, else what is there.
fn one(
    base: Option<&Value>,
    ours: Option<&Value>,
    theirs: Option<Value>,
    within: &str,
    gone: &mut Vec<String>,
) -> Option<Value> {
    if ours == base {
        return theirs;
    }
    let Some(ours) = ours else {
        return match (base, theirs?) {
            // A list left empty is not written at all.
            (Some(Value::Array(base)), Value::Array(theirs)) if named(base) && named(&theirs) => {
                let left = entries(base, &[], theirs, within, gone);
                (!left.is_empty()).then_some(Value::Array(left))
            }
            (base, theirs) => left(base, theirs),
        };
    };
    match (ours, theirs) {
        (Value::Table(ours), None) => {
            let base = base.and_then(Value::as_table);
            let merged = tables(base.unwrap_or(&Table::new()), ours, Table::new(), within, gone);
            Some(Value::Table(merged))
        }
        (Value::Table(ours), Some(Value::Table(theirs))) => {
            let base = base.and_then(Value::as_table);
            Some(Value::Table(tables(base.unwrap_or(&Table::new()), ours, theirs, within, gone)))
        }
        (Value::Array(ours), Some(Value::Array(theirs))) if named(ours) && named(&theirs) => {
            let base = base.and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            Some(Value::Array(entries(base, ours, theirs, within, gone)))
        }
        (Value::Array(ours), None) if named(ours) => {
            let base = base.and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            Some(Value::Array(entries(base, ours, Vec::new(), within, gone)))
        }
        _ => Some(ours.clone()),
    }
}

/// What is left of an entry this run removed: a host another fjo has logged in to meanwhile keeps
/// that login.
fn left(base: Option<&Value>, mut theirs: Value) -> Option<Value> {
    let logins = |v: &Value| v.get("logins").and_then(Value::as_array).cloned().unwrap_or_default();
    let before = base.map(&logins).unwrap_or_default();
    let mut since = logins(&theirs);
    since.retain(|l| !before.iter().any(|b| name(b) == name(l)));
    if since.is_empty() {
        return None;
    }
    theirs.as_table_mut()?.insert("logins".to_owned(), Value::Array(since));
    Some(theirs)
}

/// What an entry of `[[hosts]]` or `[[hosts.logins]]` is called.
fn name(entry: &Value) -> Option<&str> {
    entry.get("name").or_else(|| entry.get("user"))?.as_str()
}

fn named(entries: &[Value]) -> bool {
    entries.iter().all(|e| name(e).is_some())
}

/// The entry of `entries` that is the `nth` of its name: a file edited by hand can have two.
fn nth<'a>(entries: &'a [Value], called: &str, nth: usize) -> Option<&'a Value> {
    entries.iter().filter(|e| name(e) == Some(called)).nth(nth)
}

fn entries(
    base: &[Value],
    ours: &[Value],
    theirs: Vec<Value>,
    within: &str,
    gone: &mut Vec<String>,
) -> Vec<Value> {
    // Each entry's name, and how many of that name come before it.
    let ids = |of: &[Value]| -> Vec<(String, usize)> {
        let names: Vec<&str> = of.iter().filter_map(name).collect();
        let before = |i: usize| names[..i].iter().filter(|n| **n == names[i]).count();
        (0..names.len()).map(|i| (names[i].to_owned(), before(i))).collect()
    };
    let label = |called: &str| match within {
        "" => called.to_owned(),
        host => format!("{called} on {host}"),
    };
    let there = ids(&theirs);
    let mut out: Vec<Value> = Vec::new();
    for (value, (called, n)) in theirs.into_iter().zip(&there) {
        let (b, o) = (nth(base, called, *n), nth(ours, called, *n));
        out.extend(one(b, o, Some(value), called, gone));
    }
    for (value, id) in ours.iter().zip(ids(ours)).filter(|(_, id)| !there.contains(id)) {
        match nth(base, &id.0, id.1) {
            None => out.push(value.clone()),
            Some(before) if before == value => {}
            Some(_) => gone.push(label(&id.0)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a directory of somebody else's taken for writable, because it is to them.
    #[cfg(unix)]
    #[test]
    fn a_directory_of_somebody_elses_takes_no_save() {
        use rustix::fs::{Access, access};
        if access("/", Access::WRITE_OK).is_ok() {
            return; // Root may write anywhere.
        }
        let refused = refusal(Path::new("/hosts.toml"));
        assert!(matches!(&refused, Some(Unsaveable::Directory { dir }) if dir == Path::new("/")));
        // One that is not there yet is made by the first save.
        let dir = tempfile::tempdir().unwrap();
        assert!(refusal(&dir.path().join("new/hosts.toml")).is_none());
    }

    /// Bug this prevents: `fjo doctor` saying all is well with a `hosts.toml` no login can be
    /// saved in, or leaving a trace in finding out.
    #[cfg(unix)]
    #[test]
    fn a_save_that_would_be_refused_is_told_by_looking() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path, m| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        };
        let dir = tempfile::tempdir().unwrap();
        let (kept, own) = (dir.path().join("kept"), dir.path().join("own"));
        std::fs::create_dir(&kept).unwrap();
        std::fs::create_dir(&own).unwrap();
        let target = kept.join("hosts.toml");
        std::fs::write(&target, "").unwrap();
        let link = own.join("hosts.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(refusal(&link), None);
        mode(&target, 0o444);
        assert_eq!(refusal(&link), Some(Unsaveable::Managed { target: target.clone() }));
        // The file itself may be read-only: a save replaces it.
        assert_eq!(refusal(&target), None);
        mode(&kept, 0o555);
        assert_eq!(refusal(&target), Some(Unsaveable::Directory { dir: kept.clone() }));
        mode(&kept, 0o755);
        assert_eq!(refusal(&dir.path().join("not/there/yet.toml")), None);
        let names = |d: &Path| std::fs::read_dir(d).unwrap().count();
        assert_eq!((names(&kept), names(&own)), (1, 1), "looking leaves nothing behind");
    }

    fn table(text: &str) -> Table {
        toml::from_str(text).unwrap()
    }

    /// Bug this prevents: a save putting back what another fjo saved since this one started, for
    /// every kind of change: a value set, one removed, an alias, a host's setting, a login.
    #[test]
    fn a_save_changes_only_what_this_run_changed() {
        let base = "pager = \"less\"\neditor = \"vi\"\n[aliases]\na = \"pr list\"\n";
        let host = |more: &str| {
            format!("[[hosts]]\nname = \"h\"\n{more}[[hosts.logins]]\nuser = \"ada\"\n")
        };
        let cases = [
            (base.to_owned(), "editor = \"hx\"\n[aliases]\na = \"pr list\"\nb = \"issue list\"\n"
                .to_owned(), format!("{base}c = \"repo view\"\n"),
                "editor = \"hx\"\n[aliases]\na = \"pr list\"\nb = \"issue list\"\nc = \"repo view\"\n".to_owned()),
            // A section that is not there any more takes the one key that was set in it.
            ("[hosts.h]\npager = \"cat\"\n".to_owned(), "[hosts.h]\npager = \"cat\"\ncolor = \"never\"\n".to_owned(),
                String::new(), "[hosts.h]\ncolor = \"never\"\n".to_owned()),
            (host(""), host("ca_file = \"/ca\"\n"), host("ssh_host = \"x\"\n[hosts.headers]\nx-a = \"b\"\n"),
                host("ca_file = \"/ca\"\nssh_host = \"x\"\n[hosts.headers]\nx-a = \"b\"\n")),
            (host(""), format!("{}[[hosts]]\nname = \"i\"\n", host("")),
                format!("{}[[hosts.logins]]\nuser = \"bob\"\n", host("")),
                format!("{}[[hosts.logins]]\nuser = \"bob\"\n[[hosts]]\nname = \"i\"\n", host(""))),
            // Logged out of the only login here, while another was made there.
            (host(""), String::new(), format!("{}[[hosts.logins]]\nuser = \"bob\"\n", host("")),
                "[[hosts]]\nname = \"h\"\n[[hosts.logins]]\nuser = \"bob\"\n".to_owned()),
            // And while its token was renewed there.
            (host(""), String::new(), format!("{}token = \"new\"\n", host("")), String::new()),
        ];
        for (base, ours, theirs, want) in cases {
            let (got, gone) = merged(&table(&base), &table(&ours), table(&theirs));
            assert_eq!(got, table(&want), "{ours}\nonto\n{theirs}");
            assert!(gone.is_empty(), "{gone:?}");
        }
    }

    /// Bug this prevents: a login coming back, token and all, because a command that was running
    /// when it was logged out saved something about it.
    #[test]
    fn what_was_logged_out_meanwhile_stays_out_and_is_named() {
        let base = table("[[hosts]]\nname = \"h\"\n[[hosts.logins]]\nuser = \"ada\"\n");
        let ours = table(
            "[[hosts]]\nname = \"h\"\n[[hosts.logins]]\nuser = \"ada\"\ntoken = \"renewed\"\n",
        );
        let (got, gone) = merged(&base, &ours, Table::new());
        assert_eq!(gone, ["h"]);
        assert_eq!(got.get("hosts"), Some(&Value::Array(Vec::new())));
        let theirs = table("[[hosts]]\nname = \"h\"\n[[hosts.logins]]\nuser = \"bob\"\n");
        let (got, gone) = merged(&base, &ours, theirs.clone());
        assert_eq!((got, gone), (theirs, vec!["ada on h".to_owned()]));
    }

    /// Bug this prevents: a save that waits for ever behind one that hangs, or says nothing of
    /// who that is; or none at all where the file system has no locks.
    #[test]
    fn a_lock_is_waited_for_and_its_holder_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let held = lock(&path, PATIENCE).unwrap();
        assert!(held.0.is_some());
        let e = lock(&path, Duration::ZERO).unwrap_err();
        assert_eq!(e.exit_code(), 1);
        let ErrorKind::ConfigNotSaved { why: NotSaved::Locked { by, .. }, .. } = e.kind() else {
            panic!("{e:?}")
        };
        assert_eq!(*by, Some(std::process::id()));
        drop(held);
        assert!(lock(&path, Duration::ZERO).unwrap().0.is_some());

        let none = dir.path().join("other.toml");
        std::fs::create_dir(dir.path().join(".other.toml.lock")).unwrap();
        assert!(lock(&none, PATIENCE).unwrap().0.is_none());
    }

    fn names(dir: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(dir).unwrap();
        let mut names: Vec<String> =
            entries.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// Bug this prevents: a copy of every token left beside the file by each save that failed.
    #[test]
    fn a_save_that_fails_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        // A directory with something in it is no place to rename a file to.
        std::fs::create_dir_all(path.join("x")).unwrap();
        assert!(write_atomic(&path, "token", Some(0o600)).is_err());
        assert_eq!(names(dir.path()), ["hosts.toml"]);
    }

    #[cfg(unix)]
    mod links {
        use std::os::unix::fs::{PermissionsExt, symlink};

        use super::*;

        fn mode(path: &Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        fn chmod(path: &Path, mode: u32) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        /// Bug this prevents: a link replaced by a save, which left the old file, and the token
        /// logged out of, where the link pointed. Two fjos that reach the file by different links
        /// take the same lock.
        #[test]
        fn a_save_through_a_link_changes_its_target() {
            let dir = tempfile::tempdir().unwrap();
            let (here, there) = (dir.path().join("fjo"), dir.path().join("dotfiles"));
            for d in [&here, &there] {
                std::fs::create_dir(d).unwrap();
            }
            let (link, target) = (here.join("config.toml"), there.join("real.toml"));
            symlink("second", &link).unwrap();
            symlink("../dotfiles/real.toml", here.join("second")).unwrap();

            // Its target does not exist yet.
            write_atomic(&link, "one", Some(0o600)).unwrap();
            assert_eq!(
                (std::fs::read_to_string(&target).unwrap().as_str(), mode(&target)),
                ("one", 0o600)
            );
            // The mode is the file's, unless one is asked for.
            for (had, asked, has) in
                [(0o640, None, 0o640), (0o664, None, 0o664), (0o644, Some(0o600), 0o600)]
            {
                chmod(&target, had);
                write_atomic(&link, "two", asked).unwrap();
                assert_eq!(mode(&target), has, "{had:o}");
            }
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "two");
            assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("second"));

            let held = lock(&link, PATIENCE).unwrap();
            assert!(held.0.is_some() && lock(&target, Duration::ZERO).is_err());
            assert_eq!(names(&here), ["config.toml", "second"]);
            assert_eq!(names(&there), [".real.toml.lock", "real.toml"]);
        }

        /// A file somebody else keeps, behind a link, is not fjo's to change; which is said, with
        /// where it is.
        #[test]
        fn a_link_to_a_read_only_file_or_place_is_refused_untouched() {
            let dir = tempfile::tempdir().unwrap();
            let (link, secrets) = (dir.path().join("hosts.toml"), dir.path().join("secrets"));
            let target = secrets.join("hosts.toml");
            std::fs::create_dir(&secrets).unwrap();
            std::fs::write(&target, "rendered").unwrap();
            symlink(&target, &link).unwrap();
            assert!(may_save(&link).is_ok());
            for (file, place) in [(0o400, 0o700), (0o600, 0o500), (0o400, 0o500)] {
                chmod(&target, file);
                chmod(&secrets, place);
                for refused in [write_atomic(&link, "changed", Some(0o600)), may_save(&link)] {
                    let e = refused.expect_err("not fjo's");
                    let ErrorKind::ConfigNotSaved { path, why } = e.kind() else { panic!("{e:?}") };
                    assert_eq!((path, why), (&link, &NotSaved::Managed { target: target.clone() }));
                }
                // Reading through it needs nothing beside it.
                assert_eq!(std::fs::read_to_string(&link).unwrap(), "rendered");
                chmod(&secrets, 0o700);
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "rendered");
                assert_eq!(names(&secrets), ["hosts.toml"]);
                assert!(link.is_symlink());
            }
        }
    }
}
