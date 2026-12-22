//! Unpacking a ZIP archive the server sent: every entry is placed and checked before any is
//! written, and nothing is written outside the directory chosen. What becomes of a file already
//! there is [`Save`]'s, as for every other download.
//!
//! What an archive holds was chosen by whoever could change the workflow that made it, which for a
//! pull request is anybody. So an entry whose path is absolute or climbs out with `..` refuses the
//! whole archive; an entry that is a symbolic link is written as the plain file its target is
//! stored as; and an entry that would go through a link already in the directory is refused.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufReader, Read, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use forgejo_core::error::{Error, Result};
use forgejo_core::http::ByteStream;
use futures::StreamExt;
use zip::ZipArchive;

use super::transfer::Save;
use super::usage;
use crate::output::{Dest, Term, Whole};

/// `body` in a temporary file with no name, which is gone once it is dropped: an archive has to be
/// whole before it can be read, and can be larger than memory.
///
/// It is made in the part of `dir` that exists, not in the system's temporary directory, which is
/// often a file system in memory where the destination has the room.
pub async fn spool(mut body: ByteStream, dir: &Path) -> Result<File> {
    let there = dir.ancestors().find(|a| a.is_dir()).unwrap_or(Path::new("."));
    let mut file = tempfile::tempfile_in(there)
        .map_err(|e| usage(format!("cannot write in {}: {e}", there.display())))?;
    while let Some(chunk) = body.next().await {
        file.write_all(&chunk?)?;
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

/// An archive whose every entry has a place, and of which nothing is written yet.
pub struct Unpack {
    archive: ZipArchive<File>,
    dir: PathBuf,
    dirs: Vec<PathBuf>,
    /// The entries to write, by index, and where.
    files: Vec<(usize, PathBuf)>,
    /// How many files `--skip-existing` left as they were.
    kept: usize,
}

impl Unpack {
    /// Place every entry of `file` below `dir`, and settle what becomes of each file already
    /// there. One that cannot be written refuses the archive.
    pub fn plan(file: File, dir: &Path, save: &Save, term: &Term) -> Result<Self> {
        let names = file.try_clone()?;
        let mut archive = ZipArchive::new(file).map_err(unreadable)?;
        // The crate keeps only the last entry of a name, which for a directory loses nothing.
        if archive.has_duplicate_names() && !only_directories_repeat(names, &archive)? {
            return Err(usage(
                "the archive holds two entries of one name; nothing was unpacked. --zip keeps it \
                 as it is",
            ));
        }
        let mut dirs = Vec::new();
        let mut placed: Vec<(usize, PathBuf)> = Vec::new();
        for i in 0..archive.len() {
            let entry = archive.by_index(i).map_err(unreadable)?;
            let name = entry.name().map_err(unreadable)?;
            // The crate knows more of what Windows cannot write, and elsewhere drops the `a:` of a
            // file named `a:b`.
            let writable = !cfg!(windows) || entry.enclosed_name().is_some();
            // Many archivers put the directory they packed in as an entry of its own (`./`).
            let placed_at = inside(&name, cfg!(windows))
                .filter(|at| writable && (entry.is_dir() || !at.as_os_str().is_empty()));
            let Some(inside) = placed_at else {
                return Err(usage(format!(
                    "the archive holds {name:?}, which is no path below {}; nothing was unpacked",
                    dir.display()
                )));
            };
            if inside.as_os_str().is_empty() {
                continue;
            }
            let path = dir.join(inside);
            if entry.is_dir() { dirs.push(path) } else { placed.push((i, path)) }
        }
        check_places(dir, &dirs, &placed)?;
        let mut files = Vec::with_capacity(placed.len());
        let mut kept = 0;
        for (i, path) in placed {
            if save.proceed(term, &Dest::File(path.clone()))? {
                files.push((i, path));
            } else {
                kept += 1;
            }
        }
        Ok(Self { archive, dir: dir.to_owned(), dirs, files, kept })
    }

    /// Where [`Unpack::write`] will write.
    pub fn files(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(|(_, path)| path.as_path())
    }

    pub fn kept(&self) -> usize {
        self.kept
    }

    /// Write what was placed, each file whole or not at all.
    pub fn write(mut self) -> Result<()> {
        let make = |dir: &Path| {
            std::fs::create_dir_all(dir)
                .map_err(|e| usage(format!("cannot make {}: {e}", dir.display())))
        };
        make(&self.dir)?;
        for dir in &self.dirs {
            make(dir)?;
        }
        for (i, path) in &self.files {
            if let Some(parent) = path.parent() {
                make(parent)?;
            }
            let mut entry = self.archive.by_index(*i).map_err(unreadable)?;
            let mut out = Whole::open(&Dest::File(path.clone()))?;
            // Read to its end, where its checksum is compared, before it is put in place.
            std::io::copy(&mut entry, &mut out)
                .map_err(|e| usage(format!("{} could not be unpacked: {e}", path.display())))?;
            out.finish()?;
        }
        Ok(())
    }
}

/// Whether each name the archive holds twice is that of a directory.
///
/// The crate tells only how many entries it dropped, so the names are read from the central
/// directory itself: 46 bytes with the lengths of what follows, then the name, more fields and a
/// comment. What does not add up to the entries the crate kept is not of directories alone.
fn only_directories_repeat(mut file: File, archive: &ZipArchive<File>) -> Result<bool> {
    const ENTRY: &[u8] = b"PK\x01\x02";
    file.seek(SeekFrom::Start(archive.central_directory_start()))?;
    let mut central = BufReader::new(file);
    let mut names = BTreeSet::new();
    let mut entries = 0usize;
    let mut again = 0usize;
    loop {
        let mut fixed = Vec::new();
        central.by_ref().take(46).read_to_end(&mut fixed)?;
        let length = |at: usize| {
            fixed
                .get(at..at + 2)
                .map_or(0, |b| b.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b)))
        };
        if fixed.len() < 46 || !fixed.starts_with(ENTRY) {
            break;
        }
        let mut name = Vec::new();
        central.by_ref().take(length(28)).read_to_end(&mut name)?;
        std::io::copy(&mut central.by_ref().take(length(30) + length(32)), &mut std::io::sink())?;
        entries += 1;
        let directory = name.ends_with(b"/") || name.ends_with(b"\\");
        if !names.insert(name) && directory {
            again += 1;
        }
    }
    Ok(entries - again == archive.len())
}

/// The path an entry's name gives below a directory, empty when it is the directory itself, or
/// `None` when it gives none: it is absolute or climbs out. `\` separates as `/` does, as in an archive made
/// on Windows, where a `:` is refused too: it begins a drive or a stream of another file.
fn inside(name: &str, windows: bool) -> Option<PathBuf> {
    if name.starts_with(['/', '\\']) || name.contains('\0') || (windows && name.contains(':')) {
        return None;
    }
    let mut parts = Vec::new();
    for part in name.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.iter().collect())
}

fn unreadable(e: zip::result::ZipError) -> Error {
    usage(format!("what the server sent is not a ZIP archive that can be read: {e}"))
}

/// Whether two paths name one file where fjo runs: Windows and macOS ignore case.
pub fn same_file_key(path: &Path) -> String {
    let path = path.to_string_lossy();
    if cfg!(any(windows, target_os = "macos")) { path.to_lowercase() } else { path.into_owned() }
}

/// Refuse, before anything is written, what would fail halfway or leave `dir`: two entries in one
/// place, a file where a directory is needed or the reverse, and a link on the way.
fn check_places(dir: &Path, dirs: &[PathBuf], placed: &[(usize, PathBuf)]) -> Result<()> {
    let shown = |p: &Path| p.display().to_string();
    let mut files = BTreeSet::new();
    for (_, path) in placed {
        if !files.insert(same_file_key(path)) {
            return Err(usage(format!(
                "the archive holds {} twice; nothing was unpacked",
                shown(path)
            )));
        }
    }
    let below = |path: &'_ Path| path != dir && path.starts_with(dir);
    let parents = placed.iter().flat_map(|(_, p)| p.ancestors().skip(1));
    let needed: BTreeSet<&Path> =
        dirs.iter().flat_map(|d| d.ancestors()).chain(parents).filter(|p| below(p)).collect();
    if let Some(both) = needed.iter().find(|d| files.contains(&same_file_key(d))) {
        return Err(usage(format!(
            "the archive holds {} as a file and as a directory; nothing was unpacked",
            shown(both)
        )));
    }
    if dir.exists() && !dir.is_dir() {
        return Err(usage(format!("{} is not a directory", shown(dir))));
    }
    // What is there itself, not what a link points at.
    let there = |p: &Path| std::fs::symlink_metadata(p).ok();
    for d in &needed {
        if there(d).is_some_and(|m| !m.is_dir()) {
            return Err(usage(format!(
                "{} is there and is not a directory (a link to one is not followed); move it, or \
                 pick another directory with -D",
                shown(d)
            )));
        }
    }
    for (_, path) in placed {
        if there(path).is_some_and(|m| !m.is_file()) {
            return Err(usage(format!(
                "{} is there and is not a regular file; move it, or pick another directory with -D",
                shown(path)
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cmd::support::testing;

    /// A ZIP archive of `entries`; a name that ends in `/` is a directory.
    pub(crate) fn archive(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let how = zip::write::SimpleFileOptions::default();
        for (name, content) in entries {
            if let Some(dir) = name.strip_suffix('/') {
                zip.add_directory(dir, how).unwrap();
            } else {
                zip.start_file(*name, how).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
        }
        zip.finish().unwrap().into_inner()
    }

    fn spooled(bytes: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file
    }

    fn unpack(bytes: &[u8], dir: &Path, save: &Save) -> Result<usize> {
        let plan = Unpack::plan(spooled(bytes), dir, save, &testing::term())?;
        let kept = plan.kept();
        plan.write()?;
        Ok(kept)
    }

    fn read(path: PathBuf) -> String {
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    #[test]
    fn an_archive_is_unpacked_with_its_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("new/deep");
        let bytes = archive(&[("empty/", ""), ("a.txt", "a"), ("sub/b.txt", "b")]);
        unpack(&bytes, &dir, &Save::default()).unwrap();
        assert!(dir.join("empty").is_dir());
        assert_eq!(read(dir.join("a.txt")) + &read(dir.join("sub/b.txt")), "ab");
    }

    /// Bug this prevents: an artifact of somebody's pull request writing `~/.ssh/authorized_keys`.
    /// Not even its harmless entries are unpacked.
    #[test]
    fn an_entry_outside_the_directory_refuses_the_archive() {
        for bad in ["../evil", "sub/../../evil", "/tmp/fjo-evil", ".."] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("in");
            let e = unpack(&archive(&[("ok.txt", "ok"), (bad, "evil")]), &dir, &Save::default())
                .unwrap_err();
            assert_eq!(e.exit_code(), 2, "{bad}: {e}");
            assert!(e.to_string().contains(&format!("holds {bad:?}, which")), "{e}");
            assert!(!dir.exists(), "{bad} was unpacked");
            assert!(!tmp.path().join("evil").exists(), "{bad} was unpacked");
        }
    }

    /// Bug this prevents: a link in the archive, or one already in the directory, carrying what is
    /// written after it out of the directory.
    #[cfg(unix)]
    #[test]
    fn links_lead_nowhere() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, outside) = (tmp.path().join("in"), tmp.path().join("outside"));
        std::fs::create_dir(&outside).unwrap();
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.add_symlink("link", "../outside", zip::write::SimpleFileOptions::default()).unwrap();
        let link = zip.finish().unwrap().into_inner();
        unpack(&link, &dir, &Save::default()).unwrap();
        let kind = std::fs::symlink_metadata(dir.join("link")).unwrap();
        assert!(kind.is_file(), "a link in the archive is not made: {kind:?}");

        let over = Save { clobber: true, ..Save::default() };
        std::os::unix::fs::symlink(&outside, dir.join("there")).unwrap();
        std::os::unix::fs::symlink(outside.join("file"), dir.join("file")).unwrap();
        for entry in ["there/evil", "there/", "file"] {
            unpack(&archive(&[(entry, "evil")]), &dir, &over).expect_err(entry);
        }
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        // The directory chosen may itself be a link: that is the user's own.
        unpack(&archive(&[("fine", "f")]), &dir.join("there"), &over).unwrap();
        assert_eq!(read(outside.join("fine")), "f");
    }

    #[test]
    fn what_would_fail_halfway_is_refused_first() {
        let clash = |entries: &[(&str, &str)]| {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::create_dir(tmp.path().join("d")).unwrap();
            std::fs::write(tmp.path().join("f"), "mine").unwrap();
            let over = Save { clobber: true, ..Save::default() };
            unpack(&archive(entries), tmp.path(), &over).expect_err("a clash");
            let left: BTreeSet<_> =
                std::fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(left, ["d", "f"].map(Into::into).into(), "{entries:?}");
            assert_eq!(read(tmp.path().join("f")), "mine");
        };
        clash(&[("ok", ""), ("a", ""), ("a/b", "")]);
        clash(&[("ok", ""), ("f/b", "")]);
        clash(&[("ok", ""), ("d", "")]);
        let tmp = tempfile::tempdir().unwrap();
        unpack(b"<html>502</html>", tmp.path(), &Save::default()).expect_err("no archive");
    }

    /// Bug this prevents: one file of the archive silently replacing another whose name is
    /// written differently and means the same place.
    #[test]
    fn two_entries_in_one_place_are_refused() {
        for again in ["./a.txt", "sub/../a.txt", ".//a.txt"] {
            let tmp = tempfile::tempdir().unwrap();
            let bytes = archive(&[("a.txt", "first"), (again, "second")]);
            let e = unpack(&bytes, tmp.path(), &Save::default()).expect_err(again);
            assert!(e.to_string().contains("a.txt twice; nothing was unpacked"), "{again}: {e}");
            assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "{again}");
        }
    }

    /// Bug this prevents: an archive with two files of one name unpacked as one of them, and
    /// reported as whole.
    #[test]
    fn two_entries_of_one_name_are_refused() {
        let with_a_directory = renamed(
            archive(&[("a.txt", "first"), ("b.txt", "second"), ("c/", ""), ("d/", "")]),
            &[("b.txt", "a.txt"), ("d/", "c/")],
        );
        let alone =
            renamed(archive(&[("a.txt", "first"), ("b.txt", "second")]), &[("b.txt", "a.txt")]);
        for bytes in [with_a_directory, alone] {
            let tmp = tempfile::tempdir().unwrap();
            let e = unpack(&bytes, tmp.path(), &Save::default()).unwrap_err();
            assert!(e.to_string().contains("two entries of one name; nothing was unpacked"), "{e}");
            assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
        }
    }

    /// `bytes` with entries under another name of the same length: the writer refuses to make two
    /// of one name.
    fn renamed(mut bytes: Vec<u8>, names: &[(&str, &str)]) -> Vec<u8> {
        for (from, to) in names {
            assert_eq!(from.len(), to.len());
            let mut found = 0;
            for at in 0..=bytes.len() - from.len() {
                if bytes[at..].starts_with(from.as_bytes()) {
                    bytes[at..at + to.len()].copy_from_slice(to.as_bytes());
                    found += 1;
                }
            }
            assert_eq!(found, 2, "{from}: in its own header and in the central directory");
        }
        bytes
    }

    /// Bug this prevents: an archive refused for naming one of its directories twice, or the
    /// directory that was packed, as archivers do. A file cannot be that directory.
    #[test]
    fn a_directory_may_be_named_twice_or_be_the_one_packed() {
        let entries = [
            ("./", ""),
            ("sub/", ""),
            ("sub/a", "a"),
            ("bus/", ""),
            ("bus/b", "b"),
            ("x/..//", ""),
        ];
        let bytes = archive(&entries);
        let tmp = tempfile::tempdir().unwrap();
        unpack(&bytes, tmp.path(), &Save::default()).unwrap();
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 2);

        let twice = archive(&[("sub/", ""), ("sub/a", "a"), ("bus/", ""), ("sub/b", "b")]);
        let twice = renamed(twice, &[("bus/", "sub/")]);
        let tmp = tempfile::tempdir().unwrap();
        unpack(&twice, tmp.path(), &Save::default()).unwrap();
        assert_eq!(read(tmp.path().join("sub/a")) + &read(tmp.path().join("sub/b")), "ab");

        for file in [".", "a/.."] {
            let tmp = tempfile::tempdir().unwrap();
            let e = unpack(&archive(&[(file, "x")]), tmp.path(), &Save::default()).unwrap_err();
            assert!(e.to_string().contains("which is no path below"), "{e}");
        }
    }

    /// Bug this prevents: `a:b` written as `b`, where a colon is a letter like any other; and
    /// written into a stream of `a`, or to the drive `a:`, where it is not.
    #[test]
    fn a_name_with_a_colon_is_kept_or_refused() {
        for (name, unix) in [
            ("a:b", Some("a:b")),
            ("sub/c:x", Some("sub/c:x")),
            ("log 12:30.txt", Some("log 12:30.txt")),
            ("a:../b", Some("a:../b")),
        ] {
            assert_eq!(inside(name, false), unix.map(PathBuf::from), "{name}");
            assert_eq!(inside(name, true), None, "{name}");
        }
        for (name, to) in [
            ("sub\\x", Some("sub/x")),
            ("./a//b/", Some("a/b")),
            ("a/..", Some("")),
            ("./", Some("")),
            ("/a", None),
        ] {
            for windows in [false, true] {
                assert_eq!(inside(name, windows), to.map(PathBuf::from), "{name}");
            }
        }
        if cfg!(not(windows)) {
            let tmp = tempfile::tempdir().unwrap();
            unpack(&archive(&[("a:b", "1"), ("b", "2")]), tmp.path(), &Save::default()).unwrap();
            assert_eq!(read(tmp.path().join("a:b")) + &read(tmp.path().join("b")), "12");
        }
    }

    #[test]
    fn a_file_already_there_is_treated_as_every_download_treats_it() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a"), "mine").unwrap();
        let bytes = archive(&[("a", "theirs"), ("b", "new")]);
        unpack(&bytes, tmp.path(), &Save::default()).unwrap_err();
        assert!(!tmp.path().join("b").exists(), "refused before anything was written");
        let skip = Save { skip_existing: true, ..Save::default() };
        assert_eq!(unpack(&bytes, tmp.path(), &skip).unwrap(), 1);
        assert_eq!(read(tmp.path().join("a")) + &read(tmp.path().join("b")), "minenew");
        let over = Save { clobber: true, ..Save::default() };
        assert_eq!(unpack(&bytes, tmp.path(), &over).unwrap(), 0);
        assert_eq!(read(tmp.path().join("a")), "theirs");
    }

    /// Bug this prevents: an archive damaged on its way unpacked as though it were whole, over the
    /// file that was there.
    #[test]
    fn a_damaged_entry_replaces_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a"), "mine").unwrap();
        let how = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file("a", how).unwrap();
        zip.write_all(b"content").unwrap();
        let mut bytes = zip.finish().unwrap().into_inner();
        let at = bytes.windows(7).position(|w| w == b"content").unwrap();
        bytes[at] = b'C';
        let over = Save { clobber: true, ..Save::default() };
        unpack(&bytes, tmp.path(), &over).unwrap_err();
        assert_eq!(read(tmp.path().join("a")), "mine");
    }
}
