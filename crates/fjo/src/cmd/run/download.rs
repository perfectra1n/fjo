//! `run download`: a run's artifacts, unpacked, or the archive of its logs.
//!
//! * **Artifacts.** Forgejo serves each as a ZIP archive, those `actions/upload-artifact` v3 stored
//!   file by file included. They are unpacked, as `gh run download` does: into `<dir>/<name>/`, or
//!   straight into `<dir>` when `-n` picks one. `--zip` keeps the archive as `<dir>/<name>.zip`.
//!   Within one run a name is one artifact: Forgejo puts the uploads of one name together
//!   (`GetAggregatedArtifactByID` in `models/actions`).
//! * **`--logs`.** `GET …/actions/runs/{id}/logs`, a ZIP of the latest attempt of each
//!   job, as `run-<id>-logs.zip`. `run logs` prints them instead.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use forgejo_client::{Api, query};
use forgejo_core::context::RepoContext;
use forgejo_core::error::Result;
use forgejo_model::{ActionArtifact, ActionRun};
use futures::TryStreamExt;

use super::DownloadArgs;
use super::pick::{Pickable, run_or_pick};
use super::run_ref::{Fallback, resolve_run};
use crate::cmd::support::resolve::{Matching, Miss, Noun, pick};
use crate::cmd::support::transfer::Sink;
use crate::cmd::support::unzip::{self, Unpack};
use crate::cmd::support::{self, Emit, usage};
use crate::global::GlobalOpts;
use crate::output::{Dest, Term};
use crate::runtime::Runtime;

const ARTIFACT: Noun =
    Noun { one: "artifact", many: "artifacts", called: "named", keys: "names", field: "name" };

pub(super) async fn download(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &DownloadArgs,
) -> Result<()> {
    if args.dest.output.is_some() && !args.logs && !(args.zip && args.name.len() == 1) {
        return Err(usage(
            "-O writes one file: use it with --logs, or with --zip and one -n/--name; -D/--dir \
             takes any number of artifacts",
        ));
    }
    let (here, given) = &run_or_pick(rt, globals, api, args.run.as_ref(), Pickable::Any).await?;
    let slug = &here.slug;
    let run = resolve_run(api, here, given, Fallback::ToNumber).await?;
    let term = rt.term();
    let save = &args.dest;
    let mut sink = Sink { emit, term, save, force: globals.force, debug: globals.debug };
    if args.logs {
        let name = format!("run-{}-logs.zip", run.id);
        let to = save.destination(&name)?;
        if !save.proceed(term, &to)? {
            return Ok(());
        }
        let id = run.id.get();
        let (mime, body) = api.repo().get_action_run_logs(&slug.owner, &slug.name, id).await?;
        return sink.save(mime.as_str(), body, &to, &name, None).await;
    }
    let q = query::ListActionRunArtifactsQuery::default();
    let id = run.id.get();
    let all: Vec<ActionArtifact> =
        api.run().artifacts(&slug.owner, &slug.name, id, &q).try_collect().await?;
    let chosen = choose(here, &run, &all, &args.name)?;
    if args.zip {
        keep(api, here, &chosen, &mut sink).await
    } else {
        unpack(api, here, &chosen, args.name.len() == 1, &mut sink).await
    }
}

/// The artifacts to download: those `names` names, or every one that has not expired. None at all
/// is an error, as it is to `gh`: a script goes on to use the files.
fn choose<'a>(
    here: &RepoContext,
    run: &ActionRun,
    all: &'a [ActionArtifact],
    names: &[String],
) -> Result<Vec<&'a ActionArtifact>> {
    let place = format!("run {}", run.id);
    let gone =
        |which: &str| usage(format!("{which} of {place} expired, and Forgejo has deleted it"));
    if names.is_empty() {
        let (expired, live): (Vec<_>, Vec<_>) = all.iter().partition(|a| a.expired);
        if live.is_empty() {
            return Err(match expired.is_empty() {
                true => usage(format!("{place} has no artifacts")),
                false => gone("every artifact"),
            });
        }
        for a in expired {
            support::warn(&format!("artifact {} has expired; skipping it", a.name));
        }
        return Ok(live);
    }
    let mut chosen: Vec<&ActionArtifact> = Vec::with_capacity(names.len());
    let collection = format!("repos/{}/actions/artifacts", here.slug);
    for name in names {
        let a =
            pick(all, name, |a| a.name.as_str(), Matching::IgnoreCase).map_err(
                |miss| match miss {
                    // One name is one artifact of a run, so these differ in case, which picks one.
                    Miss::Ambiguous { hits } => {
                        let names: Vec<&str> = hits.iter().map(|a| a.name.as_str()).collect();
                        let names = names.join(", ");
                        usage(format!(
                            "{place} has {names}; pass the one you mean in its exact case"
                        ))
                    }
                    none @ Miss::None { .. } => {
                        none.into_error(ARTIFACT, name, &place, &collection, |a| a.id.to_string())
                    }
                },
            )?;
        if a.expired {
            return Err(gone(&format!("artifact {}", a.name)));
        }
        if !chosen.iter().any(|c| c.id == a.id) {
            chosen.push(a);
        }
    }
    Ok(chosen)
}

/// `--zip`: each archive as it is, every destination checked before any is written.
async fn keep(
    api: &Api,
    here: &RepoContext,
    chosen: &[&ActionArtifact],
    sink: &mut Sink<'_>,
) -> Result<()> {
    let slug = &here.slug;
    let mut taken = Taken::default();
    let mut wanted = Vec::with_capacity(chosen.len());
    for artifact in chosen {
        let name = format!("{}.zip", artifact.name);
        let to = sink.save.destination(&name)?;
        if let Dest::File(path) = &to {
            taken.take(path, &artifact.name)?;
        }
        if sink.save.proceed(sink.term, &to)? {
            wanted.push((artifact, name, to));
        }
    }
    for (artifact, name, to) in wanted {
        let id = artifact.id.get();
        let (mime, body) = api.artifact().download(&slug.owner, &slug.name, id).await?;
        sink.save(mime.as_str(), body, &to, &name, None).await?;
    }
    Ok(())
}

/// Unpack each into its own directory, or `one` into `-D` itself. All of them are downloaded and
/// placed before the first file is written, so one that cannot be leaves nothing behind.
async fn unpack(
    api: &Api,
    here: &RepoContext,
    chosen: &[&ActionArtifact],
    one: bool,
    sink: &mut Sink<'_>,
) -> Result<()> {
    let slug = &here.slug;
    let dir = sink.save.dir.clone().unwrap_or_else(|| PathBuf::from("."));
    let mut taken = Taken::default();
    let mut planned = Vec::with_capacity(chosen.len());
    let mut places = Vec::with_capacity(chosen.len());
    for artifact in chosen {
        let into = if one { dir.clone() } else { dir.join(directory(&artifact.name)?) };
        // Whoever uploaded it chose the name, and with it which link in `-D` would be followed.
        // `-D` is the user's own choice.
        if !one && into.is_symlink() {
            return Err(usage(format!(
                "{} is a link, which is not followed; move it, or pick {} with -n to unpack it \
                 into -D itself",
                into.display(),
                artifact.name
            )));
        }
        places.push(into);
    }
    for (artifact, into) in chosen.iter().zip(places) {
        let id = artifact.id.get();
        note_download(sink.term, artifact);
        let (_, body) = api.artifact().download(&slug.owner, &slug.name, id).await?;
        let archive = unzip::spool(body, &dir).await?;
        let plan = Unpack::plan(archive, &into, sink.save, sink.term)?;
        for path in plan.files() {
            taken.take(path, &artifact.name)?;
        }
        planned.push((artifact, into, plan));
    }
    for (artifact, into, plan) in planned {
        let (new, kept) = (plan.files().count(), plan.kept());
        plan.write()?;
        let files = if new == 1 { "file" } else { "files" };
        let kept = if kept == 0 { String::new() } else { format!(", {kept} already there") };
        // One line, whatever is in a name.
        let line =
            format!("Downloaded {} into {} ({new} {files}{kept})", artifact.name, into.display());
        sink.emit.line(&line.replace('\n', "^J"))?;
    }
    Ok(())
}

/// An archive can take minutes, and its files are reported only once all of them are there.
fn note_download(term: &Term, artifact: &ActionArtifact) {
    let size = crate::args::bytes::human(artifact.size_in_bytes);
    support::note(term, &format!("downloading {} ({size})…", artifact.name));
}

/// The files this download writes, by artifact: a second one in the same place would replace the
/// first, whatever `--clobber` says.
#[derive(Debug, Default)]
struct Taken(BTreeMap<String, String>);

impl Taken {
    fn take(&mut self, path: &Path, artifact: &str) -> Result<()> {
        match self.0.insert(unzip::same_file_key(path), artifact.to_owned()) {
            Some(other) => Err(usage(format!(
                "artifacts {other} and {artifact} would both write {}; download them one at a \
                 time with -n, each into its own -D",
                path.display()
            ))),
            None => Ok(()),
        }
    }
}

/// The directory an artifact is unpacked into: its name, which whoever uploaded it chose, as one
/// component of a path and nothing more.
fn directory(name: &str) -> Result<&str> {
    match Path::new(name).file_name() {
        // On Windows a colon begins a stream of another file.
        Some(base) if base == name && !(cfg!(windows) && name.contains(':')) => Ok(name),
        Some(_) | None => Err(usage(format!(
            "the artifact name {name:?} is no name for a directory; pick it with -n to unpack it \
             into -D itself, or keep it as an archive with --zip -O"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing::{self as t, on};
    use crate::cmd::support::unzip::tests::archive;

    const REPO: &str = "/api/v1/repos/o/r/actions";

    fn zipped(bytes: Vec<u8>) -> Canned {
        Canned::bytes(200, "application/zip", bytes)
    }

    /// An artifact: its name, whether it has expired, and the files in its archive.
    type Upload<'a> = (&'a str, bool, &'a [(&'a str, &'a str)]);

    /// Run 7 with these artifacts, ids from 1.
    fn run_with(artifacts: &[Upload<'_>]) -> FakeTransport {
        let run = Canned::json(200, r#"{"id":7,"index_in_repo":3,"status":"success"}"#);
        let mut fake = on(t::transport(), "GET", &format!("{REPO}/runs/7"), run);
        let mut listed = Vec::new();
        for (id, (name, expired, entries)) in (1..).zip(artifacts) {
            listed.push(serde_json::json!({
                "id": id, "run_id": 7, "name": name, "expired": expired, "size_in_bytes": 10,
            }));
            let path = format!("{REPO}/artifacts/{id}/zip");
            fake = on(fake, "GET", &path, zipped(archive(entries)));
        }
        let listed = serde_json::Value::Array(listed).to_string();
        fake = on(fake, "GET", &format!("{REPO}/runs/7/artifacts"), t::one_page(&listed));
        on(fake, "GET", &format!("{REPO}/runs/7/logs"), zipped(archive(&[("a.log", "log")])))
    }

    fn download(fake: FakeTransport, dir: &Path, more: &[&str]) -> (Result<()>, String) {
        let dir = dir.to_str().unwrap();
        let argv = [&["run", "download", "7", "-D", dir][..], more].concat();
        t::run_captured(&argv, Arc::new(fake), t::checkout)
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut left = vec![dir.to_owned()];
        while let Some(at) = left.pop() {
            for entry in std::fs::read_dir(at).into_iter().flatten() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    left.push(path);
                } else {
                    found.push(path.strip_prefix(dir).unwrap().to_str().unwrap().to_owned());
                }
            }
        }
        found.sort();
        found
    }

    const TWO: &[Upload<'static>] =
        &[("dist", false, &[("a", "1"), ("sub/b", "2")]), ("report", false, &[("a", "3")])];

    #[test]
    fn each_artifact_has_its_directory_and_one_picked_has_dir_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let (result, out) = download(run_with(TWO), &tmp.path().join("all"), &[]);
        result.unwrap();
        assert_eq!(files(&tmp.path().join("all")), ["dist/a", "dist/sub/b", "report/a"]);
        assert!(out.contains("Downloaded dist into ") && out.contains("(2 files)"), "{out}");

        let one = tmp.path().join("one");
        download(run_with(TWO), &one, &["-n", "DIST"]).0.unwrap();
        assert_eq!(files(&one), ["a", "sub/b"]);

        let zips = tmp.path().join("zips");
        download(run_with(TWO), &zips, &["--zip"]).0.unwrap();
        assert_eq!(files(&zips), ["dist.zip", "report.zip"]);

        let logs = tmp.path().join("logs");
        download(run_with(TWO), &logs, &["--logs"]).0.unwrap();
        assert_eq!(files(&logs), ["run-7-logs.zip"]);
        assert_eq!(std::fs::read(logs.join("run-7-logs.zip")).unwrap()[..2], *b"PK");
    }

    /// Bug this prevents: the first artifact unpacked when the second cannot be, or a download
    /// refused that leaves the directory it was to be in.
    #[test]
    fn a_download_that_is_refused_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let bad: &[Upload<'_>] =
            &[("dist", false, &[("a", "1")]), ("evil", false, &[("../../out", "x")])];
        let dir = tmp.path().join("d");
        assert_eq!(download(run_with(bad), &dir, &[]).0.unwrap_err().exit_code(), 2);
        assert_eq!(files(tmp.path()), Vec::<String>::new());
        assert!(!dir.exists());
        // A name that is a path is no directory.
        let named: &[Upload<'_>] = &[("..", false, &[("a", "1")])];
        download(run_with(named), &dir, &[]).0.unwrap_err();
        assert!(!dir.exists());
    }

    /// Bug this prevents: an artifact named like a link in the directory (`current`, `latest`)
    /// written over what the link points at.
    #[cfg(unix)]
    #[test]
    fn a_link_named_like_an_artifact_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, outside) = (tmp.path().join("d"), tmp.path().join("outside"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("report")).unwrap();
        for more in [&["--clobber"][..], &["-n", "dist", "-n", "report"]] {
            let e = download(run_with(TWO), &dir, more).0.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains("report is a link"), "{e}");
            assert_eq!(files(tmp.path()), Vec::<String>::new(), "{more:?}");
        }
        // The directory given is followed, whatever it is.
        download(run_with(TWO), &dir.join("report"), &["-n", "report"]).0.unwrap();
        assert_eq!(files(&outside), ["a"]);
    }

    /// Bug this prevents: a script told its files were downloaded when there were none.
    #[test]
    fn nothing_to_download_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let fails = |artifacts, more: &[&str], said: &str| {
            let e = download(run_with(artifacts), tmp.path(), more).0.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains(said), "{e}");
        };
        fails(&[], &[], "run 7 has no artifacts");
        let old: &[Upload<'_>] = &[("dist", true, &[])];
        fails(old, &[], "every artifact of run 7 expired");
        fails(old, &["-n", "dist"], "artifact dist of run 7 expired");
        fails(TWO, &["-n", "docs"], "has no artifact named \"docs\"; it has: dist, report");
        fails(TWO, &["-O", "x.zip"], "-O writes one file");
        let cased: &[Upload<'_>] = &[("Dist", false, &[]), ("DIST", false, &[("a", "1")])];
        fails(cased, &["-n", "dist"], "run 7 has Dist, DIST; pass the one you mean in its exact");
        download(run_with(cased), &tmp.path().join("one"), &["-n", "DIST"]).0.unwrap();
        assert_eq!(files(tmp.path()), ["one/a"]);
        // Among several, one that expired is left out and said.
        let some: &[Upload<'_>] = &[("old", true, &[]), ("new", false, &[("a", "1")])];
        download(run_with(some), tmp.path(), &[]).0.unwrap();
        assert_eq!(files(tmp.path()), ["new/a", "one/a"]);
    }
}
