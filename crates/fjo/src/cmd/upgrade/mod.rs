//! `fjo upgrade` — replace this binary with a released one.
//!
//! # It runs when it is run, and at no other time
//!
//! There is no background check, no "a new version is available" line under some other
//! command's output, and no request to github.com from anything but this module. A tool that
//! talks to a self-hosted Forgejo is often run where reaching the public internet is unwelcome,
//! and a tool that is scripted must not grow a second stream of output on a schedule nobody
//! chose. `fjo upgrade --check` is the question; asking it is the user's decision.
//!
//! # What is trusted
//!
//! The download is verified against a SHA-256 published **in the same release**. That catches a
//! truncated or corrupted download, a bad mirror, a proxy that substituted an error page. It
//! does not catch a compromised release: whoever can replace the binary can replace the
//! checksum beside it. The trust here is HTTPS to github.com and nothing more — exactly what
//! `install.sh` has. The long help says so in those words, because a checksum that is described
//! as more than it is is worse than none.
//!
//! # The order of operations
//!
//! 1. Refuse where something else owns the binary ([`guard`]) — before any request.
//! 2. Find the version: the newest release ([`release::Source::latest`]) or the one named.
//! 3. Decide ([`version::decide`]). Most runs end here, having changed nothing.
//! 4. Fetch the published checksum, then stream the binary into a staging file beside the
//!    installed one, hashing as it goes ([`release::Source::download`], [`place::Staged`]).
//! 5. Compare hashes; run the staged binary and check it reports the expected version
//!    ([`verify`]).
//! 6. Rename it over the installed binary ([`place::Staged::install`]).
//! 7. Regenerate any completion scripts an installer put in place ([`completions`]).
//!
//! Everything before step 6 leaves the installed binary untouched, and step 6 is one rename.

pub mod completions;
pub mod guard;
pub mod place;
pub mod release;
pub mod target;
pub mod verify;
pub mod version;

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use forgejo_core::error::UpgradeProblem;
use forgejo_core::http::ReqwestTransport;
use forgejo_core::{Error, ErrorKind, Result};
use serde_json::{Value, json};

use crate::cmd::support::{self};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::project::{FieldKind, FieldSpec};

use crate::cmd::support::{Emit, FieldTable, Prepared};
use release::{Endpoints, Source};
use version::{Decision, Version};

#[derive(Debug, ClapArgs)]
pub struct Args {
    /// Version to install instead of the newest: v0.3.4 or 0.3.4. May be an older one
    #[arg(value_name = "VERSION", conflicts_with = "check")]
    pub version: Option<String>,

    /// Report whether a newer release exists and change nothing (exit 3 if one does)
    #[arg(long)]
    pub check: bool,
}

/// `--help`, as `long_about` rather than the `after_long_help` most groups use: it would
/// otherwise sit below seventeen global options, and the exit codes and the limits of the
/// checksum are the two things a reader must not have to scroll for.
pub const LONG_HELP: &str = "\
Replace this fjo with the newest release, or with the version you name.

  fjo upgrade              install the newest release, if it is newer than this one
  fjo upgrade --check      say whether there is a newer release; change nothing
  fjo upgrade v0.3.4       install exactly that version, including an older one
  fjo upgrade --force      reinstall even when that version is already installed

`--check` exits 0 when this is the newest release and 3 when a newer one is
available. Any other code means the check itself failed, never that fjo is
current:

  fjo upgrade --check; case $? in 0) ;; 3) fjo upgrade ;; *) echo 'check failed' ;; esac

fjo downloads the build for the platform this binary was compiled for (a glibc
build is replaced by a glibc build, a musl build by a musl build), checks its
SHA-256, runs it once to confirm it starts and reports the right version, and
only then renames it over the installed binary. A failure at any point leaves
the installed binary as it was. A binary run through a symlink is replaced at
the path the link points to. Completion scripts that install.sh put in place
are regenerated; none are created.

fjo checks for updates only when you run this command. Nothing else in fjo
contacts github.com, and no other command prints an update notice.

Trust: the checksum is published in the same release as the binary. It detects
a corrupted or truncated download, not a compromised release. What is trusted
is HTTPS to github.com, the same as install.sh. The requests are
unauthenticated: no Forgejo token and no GitHub token is sent.

fjo upgrade refuses, and says what to do instead, when the binary was
installed with cargo (use `cargo install`), when it is running in the official
container image (pull a newer image), and when its directory is not writable
by you. Releases up to v0.3.4 have no standalone binary to download; for those
it prints the install.sh command that installs that version.

Here `--force` means reinstall, and `--json` selects from: current_version,
target_version, tag, update_available, updated, path, symlink, platform.";

/// The fields `--json` can select.
///
/// A local table, as for `auth status` and `alias list`: this document describes fjo's own
/// state, so there is no API response to borrow names from.
pub(crate) const FIELDS: &[FieldSpec] = &[
    FieldSpec {
        name: "current_version",
        kind: FieldKind::Str,
        doc: "the version that ran this command",
    },
    FieldSpec {
        name: "target_version",
        kind: FieldKind::Str,
        doc: "the newest release, or the version named",
    },
    FieldSpec { name: "tag", kind: FieldKind::Str, doc: "the release tag of target_version" },
    FieldSpec {
        name: "update_available",
        kind: FieldKind::Bool,
        doc: "target_version is newer than current_version",
    },
    FieldSpec { name: "updated", kind: FieldKind::Bool, doc: "this run replaced the binary" },
    FieldSpec { name: "path", kind: FieldKind::Str, doc: "the binary, with symlinks resolved" },
    FieldSpec {
        name: "symlink",
        kind: FieldKind::Str,
        doc: "the symlink fjo was run through, if any",
    },
    FieldSpec { name: "platform", kind: FieldKind::Str, doc: "the target triple of this build" },
];

/// Everything one run needs to know, gathered before the first request.
#[derive(Debug, Clone)]
struct Job {
    current: Version,
    /// The version named on the command line, if one was.
    wanted: Option<Version>,
    triple: &'static str,
    /// The binary to replace: a real path, no symlinks.
    exe: PathBuf,
    check: bool,
    force: bool,
}

/// What a run found and did.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    target: Version,
    decision: Decision,
    updated: bool,
}

/// The version of the running binary.
fn running_version() -> Result<Version> {
    Version::parse(env!("CARGO_PKG_VERSION")).ok_or_else(|| {
        support::usage(format!(
            "this build's own version, {:?}, is not a release version, so it cannot be compared \
             with one; install a released fjo to use `fjo upgrade`",
            env!("CARGO_PKG_VERSION")
        ))
    })
}

fn parse_wanted(raw: &str) -> Result<Version> {
    Version::parse(raw.trim()).ok_or_else(|| {
        support::usage(format!(
            "{raw:?} is not a version. Pass one as v0.3.4 or 0.3.4, or pass nothing to get the \
             newest release"
        ))
    })
}

/// Printed when `--insecure-skip-tls-verify` is given to `fjo upgrade`, which never honours it.
const INSECURE_FLAG_IGNORED: &str = "note: fjo upgrade always verifies GitHub's TLS certificate; \
     --insecure-skip-tls-verify applies only to connections to a Forgejo instance";

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Field discovery and a malformed version both answer before anything else is looked at.
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Local(FIELDS))? else {
        return Ok(());
    };
    let wanted = args.version.as_deref().map(parse_wanted).transpose()?;
    if globals.insecure_skip_tls_verify {
        // Said, not silently ignored: the flag is for a self-hosted instance's certificate, and
        // the binary this downloads and runs must come from a verified GitHub connection.
        support::warn(INSECURE_FLAG_IGNORED);
    }

    let exe = place::real_path(&std::env::current_exe()?)?;
    let job = Job {
        current: running_version()?,
        wanted,
        triple: target::triple()?,
        exe,
        check: args.check,
        force: globals.force,
    };
    let host = guard::Host::from_env();
    let term = Term::detect();
    let endpoints = Endpoints::resolve();
    // Debug builds only, like the override itself: it can never be in effect silently, and a
    // release build carries neither the override nor this sentence about it.
    #[cfg(debug_assertions)]
    if endpoints.overridden {
        support::warn(&format!(
            "warning: this is a debug build and its release URLs are overridden from the \
             environment: listing {}, downloading from {}",
            endpoints.api, endpoints.download
        ));
    }

    if !job.check {
        place::sweep(&job.exe);
        guard::refuse(&job.exe, &host)?;
    }

    let mut outcome = None;
    crate::runtime::block_on(async {
        let transport = ReqwestTransport::new(&format!("fjo/{}", env!("CARGO_PKG_VERSION")))?;
        let source = Source { transport: &transport, endpoints: &endpoints, debug: globals.debug };
        outcome = Some(perform(&job, &source, &term).await?);
        Ok(())
    })?;
    let Some(outcome) = outcome else { return Ok(()) };

    let via = symlink_used(&job.exe);
    let mut emit = emit.bind(&term);
    if emit.machine() {
        emit.json(&document(&job, &outcome, via.as_deref()))?;
    } else {
        emit.line(&summary(&job, &outcome, via.as_deref()))?;
    }

    if outcome.updated {
        refresh_completions(&job.exe, &host, &term);
    }
    verdict(&job, &outcome)
}

/// The symlink this process was started through, for the note in the summary.
fn symlink_used(real: &Path) -> Option<PathBuf> {
    let argv0 = std::env::args_os().next()?;
    let cwd = std::env::current_dir().ok()?;
    place::invoked_through(&argv0, std::env::var_os("PATH").as_deref(), &cwd, real)
}

/// Find the target version, decide, and install it if that is what was decided.
async fn perform(job: &Job, source: &Source<'_>, term: &Term) -> Result<Outcome> {
    let target = match &job.wanted {
        Some(v) => v.clone(),
        None => source.latest().await?,
    };
    let decision = version::decide(&job.current, &target, job.wanted.is_some(), job.force);
    if job.check || decision != Decision::Install {
        return Ok(Outcome { target, decision, updated: false });
    }
    install(job, source, &target, term).await?;
    Ok(Outcome { target, decision, updated: true })
}

fn problem(p: UpgradeProblem) -> Error {
    Error::new(ErrorKind::Upgrade(p))
}

/// Steps 4 to 6 of the module docs. `staged` removes its file on every early return.
async fn install(job: &Job, source: &Source<'_>, target: &Version, term: &Term) -> Result<()> {
    let tag = target.tag();
    let dir = job.exe.parent().unwrap_or(Path::new("."));
    let asset = target::binary_asset(&tag, job.triple);

    let expected = source.published_checksum(&tag, job.triple, dir).await?;
    support::note(term, &format!("downloading {asset}"));
    let (staged, mut file) = place::Staged::create(dir).map_err(|e| {
        problem(UpgradeProblem::NotWritable { dir: dir.to_path_buf(), cause: e.to_string() })
    })?;
    let fetched = source.download(&source.endpoints.asset_url(&tag, &asset), &mut file).await?;
    file.sync_all()?;
    // Closed before it is run: a file open for writing cannot be executed.
    drop(file);

    if fetched.sha256 != expected {
        return Err(problem(UpgradeProblem::ChecksumMismatch {
            asset,
            expected,
            actual: fetched.sha256,
        }));
    }
    support::note(term, &format!("checksum ok ({} bytes)", fetched.bytes));

    staged.make_executable()?;
    verify::runs_as(staged.path(), &target.to_string()).map_err(|cause| {
        problem(UpgradeProblem::Unusable { asset, expected_version: target.to_string(), cause })
    })?;
    staged.install(&job.exe).map_err(|e| {
        problem(UpgradeProblem::Replace { path: job.exe.clone(), cause: e.to_string() })
    })
}

/// Step 7. Warnings only: the upgrade is already done.
fn refresh_completions(exe: &Path, host: &guard::Host, term: &Term) {
    let dir = exe.parent().unwrap_or(Path::new("."));
    for (file, result) in completions::refresh(exe, &completions::installed(host, dir)) {
        match result {
            Ok(()) => support::note(
                term,
                &format!("refreshed {} completions at {}", file.shell, file.path.display()),
            ),
            Err(cause) => support::warn(&format!(
                "warning: fjo was upgraded, but the {} completions at {} were not refreshed: \
                 {cause}. Write the output of `fjo {}` there.",
                file.shell,
                file.path.display(),
                completions::again(&file).join(" ")
            )),
        }
    }
}

/// The exit status. An available update under `--check` is the one non-zero success.
fn verdict(job: &Job, outcome: &Outcome) -> Result<()> {
    if job.check && outcome.target > job.current {
        return Err(Error::new(ErrorKind::UpdateAvailable {
            current: job.current.to_string(),
            latest: outcome.target.to_string(),
        }));
    }
    Ok(())
}

fn document(job: &Job, outcome: &Outcome, via: Option<&Path>) -> Value {
    json!({
        "current_version": job.current.to_string(),
        "target_version": outcome.target.to_string(),
        "tag": outcome.target.tag(),
        "update_available": outcome.target > job.current,
        "updated": outcome.updated,
        "path": job.exe.display().to_string(),
        "symlink": via.map(|p| p.display().to_string()),
        "platform": job.triple,
    })
}

/// What happened, in a sentence, for stdout.
fn summary(job: &Job, outcome: &Outcome, via: Option<&Path>) -> String {
    let (current, target) = (&job.current, &outcome.target);
    let path = job.exe.display();
    if outcome.updated {
        let what = match target.cmp(current) {
            Ordering::Greater => format!("upgraded fjo {current} -> {target}"),
            Ordering::Less => format!("downgraded fjo {current} -> {target}"),
            Ordering::Equal => format!("reinstalled fjo {target}"),
        };
        return match via {
            Some(link) => format!(
                "{what} at {path}\n{} is a symlink to that file and was left as it is",
                link.display()
            ),
            None => format!("{what} at {path}"),
        };
    }
    match (outcome.decision, job.wanted.is_some()) {
        (Decision::Install, _) if target > current => {
            format!("fjo {target} is available; this is {current}")
        }
        // `--check` cannot be combined with a version, so an `Install` that is not newer is
        // `--check --force` on the current release.
        (Decision::Install | Decision::Current, false) => {
            format!("fjo {current} is the newest release")
        }
        (Decision::Install | Decision::Current, true) => {
            format!("fjo {current} is already installed at {path}; pass --force to reinstall it")
        }
        (Decision::Ahead, _) => format!(
            "fjo {current} is newer than the newest release, {target}; to install that one, run \
             `fjo upgrade {}`",
            target.tag()
        ),
    }
}

#[cfg(test)]
mod tests;
