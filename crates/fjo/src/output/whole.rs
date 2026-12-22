//! A body on its way from the server to its destination, which a file gets whole or not at all.
//!
//! [`std::fs::File::create`] empties the file before the first byte is known to arrive, so a
//! connection that breaks partway would cost what the file held. Collecting the body first costs
//! its size in memory instead. So a body for a file goes to a temporary file, which takes the
//! file's place once [`Whole::finish`] says that all of it is there; dropped before that, it is
//! removed and the file is as it was.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek as _, Write};
use std::path::{Path, PathBuf};

use super::{Dest, end_of_links, open_dest, parent_of};
use crate::cmd::support::fs::fresh_dir;

/// Where a body goes, piece by piece. Every use ends in [`Whole::finish`].
pub struct Whole<'a>(Kind<'a>);

enum Kind<'a> {
    /// Written as it arrives: stdout, or something that is not a regular file and holds nothing
    /// to lose (a FIFO, a device).
    Direct(Box<dyn Write + 'a>),
    Staged(Staged),
}

/// The body of `path`, in a temporary file until it is complete.
struct Staged {
    /// `None` once it has taken the target's place.
    temporary: Option<(File, PathBuf)>,
    /// The file as the user named it.
    path: PathBuf,
    /// The file at the end of `path`'s links.
    target: PathBuf,
    /// Whether the temporary file can be renamed over the target. Otherwise it is copied there.
    renames: bool,
}

impl<'a> Whole<'a> {
    /// Write to `out` as the body arrives.
    pub fn direct(out: Box<dyn Write + 'a>) -> Self {
        Self(Kind::Direct(out))
    }

    /// For `dest`: a regular file, or one that is not there yet, is written whole.
    pub fn open(dest: &Dest) -> io::Result<Self> {
        match dest {
            Dest::File(path) if !crate::session::report_owns_output(path) => {
                if let Some(staged) = Staged::new(path)? {
                    return Ok(Self(Kind::Staged(staged)));
                }
            }
            _ => {}
        }
        Ok(Self::direct(open_dest(dest)?))
    }

    /// All of the body has been written: put it in place.
    pub fn finish(self) -> io::Result<()> {
        match self.0 {
            Kind::Direct(mut out) => out.flush(),
            Kind::Staged(staged) => staged.finish(),
        }
    }
}

impl Write for Whole<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.0 {
            Kind::Direct(out) => out.write(buf),
            Kind::Staged(Staged { temporary: Some((file, _)), .. }) => file.write(buf),
            Kind::Staged(_) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.0 {
            Kind::Direct(out) => out.flush(),
            Kind::Staged(_) => Ok(()),
        }
    }
}

impl Staged {
    /// `None` when `path` is to be written as the body arrives.
    fn new(path: &Path) -> io::Result<Option<Self>> {
        let found = match std::fs::metadata(path) {
            Ok(found) if !found.is_file() || names_a_descriptor(path) => return Ok(None),
            Ok(found) => Some(found),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if found.is_some() {
            // A rename asks nothing of the file it replaces, and a read-only one is not to be
            // replaced.
            OpenOptions::new().write(true).open(path)?;
        }
        let target = end_of_links(path)?;
        let dir = parent_of(&target);
        let (temporary, renames) = match (unique(dir, ".fjo", "part", found.is_some()), &found) {
            (Ok(new), None) => (new, true),
            (Ok(new), Some(old)) => {
                let same = new.0.metadata().is_ok_and(|new| same_owner(&new, old));
                (new, same)
            }
            (Err(e), None) => return Err(e),
            // A file that can be written in a directory that cannot.
            (Err(_), Some(_)) => match unique(&fresh_dir(), "fjo", "part", true) {
                Ok(new) => (new, false),
                Err(e) => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!(
                            "no temporary file can be created in {} or in {}: {e}",
                            dir.display(),
                            fresh_dir().display()
                        ),
                    ));
                }
            },
        };
        Ok(Some(Self { temporary: Some(temporary), path: path.to_owned(), target, renames }))
    }

    fn finish(mut self) -> io::Result<()> {
        let Some((file, temporary)) = &mut self.temporary else { return Ok(()) };
        if self.renames {
            if let Ok(old) = std::fs::metadata(&self.target) {
                file.set_permissions(old.permissions())?;
            }
            if std::fs::rename(&*temporary, &self.target).is_ok() {
                self.temporary = None;
                crate::session::note_opened(&self.path);
                return Ok(());
            }
            // Not every file that can be written can be replaced: one a container mounts, or one
            // in a sticky directory.
        }
        file.rewind()?;
        let mut out = super::create_file(&self.path)?;
        io::copy(file, &mut out)?;
        out.flush()
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Some((file, path)) = self.temporary.take() {
            drop(file);
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Whether `path` names one of this process's open files (`/dev/stdout`, `/dev/fd/3`). What that
/// file is does not matter: whoever opened it goes on writing to it, not to one put in its place.
fn names_a_descriptor(path: &Path) -> bool {
    let mut at = path.to_path_buf();
    for _ in 0..40 {
        if ["/proc", "/dev/fd", "/dev/stdout", "/dev/stderr"].iter().any(|d| at.starts_with(d)) {
            return true;
        }
        match std::fs::read_link(&at) {
            Ok(next) => at = parent_of(&at).join(next),
            Err(_) => return false,
        }
    }
    false
}

/// Whether a rename of `new` over `old` keeps its owner and group and parts it from no other name.
#[cfg(unix)]
fn same_owner(new: &std::fs::Metadata, old: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    (new.uid(), new.gid()) == (old.uid(), old.gid()) && old.nlink() == 1
}

#[cfg(not(unix))]
fn same_owner(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    true
}

/// A file in `dir` that did not exist before this call, open for reading and writing. A `private`
/// one only its owner can read; another has the permissions of any new file.
///
/// A taken name is retried with another; after a handful of collisions something other than
/// chance is squatting on the names, and that is reported rather than looped on.
pub(crate) fn unique(
    dir: &Path,
    prefix: &str,
    ext: &str,
    private: bool,
) -> io::Result<(File, PathBuf)> {
    for attempt in 0..16u32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or_default();
        let path = dir.join(format!("{prefix}-{}-{nanos:x}{attempt}.{ext}", std::process::id()));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        if private {
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        match options.open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("could not create a new file in {}: every name tried was taken", dir.display()),
    ))
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    fn mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn names(dir: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(dir).unwrap().flatten();
        let mut names: Vec<_> =
            entries.map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// Write "today" to `path`, checking that `path` keeps `before` until the end.
    fn replace(path: &Path, before: Option<&str>) {
        let mut out = Whole::open(&Dest::File(path.to_owned())).unwrap();
        out.write_all(b"to").unwrap();
        out.write_all(b"day").unwrap();
        out.flush().unwrap();
        assert_eq!(std::fs::read_to_string(path).ok().as_deref(), before);
        out.finish().unwrap();
        assert_eq!(read(path), "today");
    }

    /// Bug this prevents: a body cut short costing the file what it held, or leaving half of a
    /// new one, or a temporary file.
    #[test]
    fn a_body_that_is_not_finished_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        std::fs::write(&old, "yesterday").unwrap();
        for path in [&old, &new] {
            let mut out = Whole::open(&Dest::File(path.clone())).unwrap();
            out.write_all(b"half").unwrap();
        }
        assert_eq!(read(&old), "yesterday");
        assert_eq!(names(dir.path()), ["old"]);
    }

    /// Bug this prevents: the file put in place of the old one having other permissions, taking
    /// the place of a symbolic link, or leaving the file's other names with the old content.
    #[test]
    fn the_file_replaced_stays_the_file_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::write(at("old"), "yesterday").unwrap();
        std::fs::write(at("twin"), "yesterday").unwrap();
        std::fs::hard_link(at("twin"), at("other")).unwrap();
        std::os::unix::fs::symlink("old", at("link")).unwrap();
        std::os::unix::fs::symlink("made", at("dangling")).unwrap();
        mode(&at("old"), 0o640);

        replace(&at("link"), Some("yesterday"));
        assert!(at("link").symlink_metadata().unwrap().is_symlink());
        assert_eq!(read(&at("old")), "today");
        assert_eq!(at("old").metadata().unwrap().mode() & 0o777, 0o640);
        replace(&at("twin"), Some("yesterday"));
        assert_eq!(read(&at("other")), "today");

        replace(&at("new"), None);
        replace(&at("dangling"), None);
        std::fs::write(at("plain"), "").unwrap();
        let plain = at("plain").metadata().unwrap().mode();
        assert_eq!(at("made").metadata().unwrap().mode(), plain, "as any new file");
        let all = ["dangling", "link", "made", "new", "old", "other", "plain", "twin"];
        assert_eq!(names(dir.path()), all);
    }

    /// Bug this prevents: `--output` refusing a file that can be written because its directory
    /// takes no new one, or replacing a read-only file because its directory does.
    #[test]
    fn the_files_own_permissions_decide() {
        let dir = tempfile::tempdir().unwrap();
        let (locked, old) = (dir.path().join("locked"), dir.path().join("locked/old"));
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(&old, "yesterday").unwrap();
        mode(&locked, 0o555);
        // Root writes there all the same, which leaves nothing to test.
        let root = std::fs::write(locked.join("probe"), "").is_ok();
        replace(&old, Some("yesterday"));
        mode(&locked, 0o755);
        mode(&old, 0o444);
        let refused = Whole::open(&Dest::File(old.clone()));
        assert!(root || refused.is_err());
        drop(refused);
        assert_eq!(read(&old), "today");
    }

    /// Bug this prevents: a file fjo was handed open, as `/dev/stdout` or `/dev/fd/3`, replaced
    /// under whoever opened it.
    #[test]
    fn an_open_file_is_written_to_and_not_replaced() {
        use std::os::fd::AsRawFd as _;
        if !Path::new("/dev/fd").exists() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("open");
        let file = File::create(&path).unwrap();
        let before = path.metadata().unwrap().ino();
        let named = dir.path().join("named");
        let descriptor = PathBuf::from(format!("/dev/fd/{}", file.as_raw_fd()));
        std::os::unix::fs::symlink(&descriptor, &named).unwrap();
        for given in [&descriptor, &named] {
            let mut out = Whole::open(&Dest::File(given.clone())).unwrap();
            out.write_all(b"today").unwrap();
            assert_eq!(read(&path), "today", "as it arrives");
            out.finish().unwrap();
        }
        assert_eq!(path.metadata().unwrap().ino(), before);
    }
}
