//! How a user names an Actions run, and one of its jobs.
//!
//! # Two numbers, and a URL
//!
//! Every Actions run has two integers, and `fjo run list` prints both: `ID` (the database row,
//! 6442, which the API path wants) and `INDEX` (the per-repository counter, 3623 — the run's
//! *number*). Before this module, `fjo run view 3623` was a bare 404 that never said "that is a
//! run number", and a pasted `…/actions/runs/3623` was rejected as "not a number" — the two most
//! natural things to type were both dead ends.
//!
//! So a run reference is one of three shapes, parsed by [`RunRef`]'s `FromStr` (which is what
//! clap's `value_parser!` uses):
//!
//! | you type | means |
//! | --- | --- |
//! | `6442` | an id — and, only if no run has that id, the run whose number it is |
//! | `#3623` | explicitly the run number |
//! | `https://host/o/r/actions/runs/3623[/jobs/1]` | the run **number** in the URL, and optionally a job by its 0-based **position** |
//!
//! The URL row is where Forgejo and Gitea part ways, and both halves were measured on Forgejo
//! 16.0.5 rather than assumed: a run's `html_url` and the `target_url` of every commit status its
//! jobs post carry `index_in_repo`, not the id (run id 2, number 1 links as `runs/1`, and
//! `GET …/actions/runs/1` is then a 404), and `/jobs/<n>` is the job's position in the run (jobs
//! with ids 4 and 5 link as `jobs/0` and `jobs/1`). Gitea 1.27 puts ids in both places, so the
//! `gea` port of this module reads the same URL the other way round.
//!
//! The bare-number fallback is deliberately **one-way and loud**: the id is tried first, because
//! that is what every `fjo` output prints in its ID column and what the API means; the number is
//! consulted only on a 404, and when it is used a warning says so. Guessing silently would be
//! worse than the 404 it replaces — an id and a number that are both valid name two *different*
//! runs. For the same reason a command that changes something never falls back
//! ([`Fallback::Never`]): `fjo run delete 6442 --yes`, run again once 6442 is gone, must not
//! delete the unrelated run numbered 6442.
//!
//! # Jobs, by name
//!
//! `--job` used to take only a numeric job id, which nobody knows. A [`JobRef`] is an id when it
//! is all digits and a name otherwise. Names follow the rule `fjo milestone` and `fjo project`
//! already set (see `docs/porcelain-conventions.md`): an exact match wins, a unique substring is
//! accepted, and an **ambiguous** name is refused with the candidates listed — never guessed,
//! because a matrix build's `build (linux)` and `build (macos)` are both "build".

use std::str::FromStr;

use forgejo_client::{Api, query};
use forgejo_core::config::Instance;
use forgejo_core::context::RepoContext;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::types::ids::{JobId, RunId, RunNumber};
use forgejo_core::types::{InstanceUrl, OnInstance, RepoSlug};
use forgejo_model::{ActionRun, ActionRunJob};

use crate::args::Refusal;
use crate::cmd::support;
use crate::cmd::support::resolve::{Matching, Miss, pick};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// The accepted forms, as one clause. Shared by the parse error and the not-found hint, so the
/// two cannot come to describe different syntaxes.
pub(crate) const RUN_FORMS: &str =
    "expected a run id (`6442`), a run number (`#3623`), or a run URL";

/// A run, as the user named it. See the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunRef {
    /// `6442`: an id, falling back to the run number on a 404 when [`Fallback::ToNumber`].
    Bare(RunId),
    /// `#3623`: explicitly the per-repository run number.
    Number(RunNumber),
    /// A run's web URL, resolved like [`RunRef::Number`] in the repository it names
    /// ([`repo_of`]); its instance must be the one the command talks to, which
    /// [`InstanceUrl::on`] checks before the number can be read.
    Url(InstanceUrl<RunPage>),
}

/// What a run URL names after its repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunPage {
    /// The run segment of the URL: the run's **number**, not its id.
    pub run: RunNumber,
    /// `…/jobs/<n>`: the job at that 0-based **position** in the run, not a job id. See
    /// [`job_at`].
    pub job: Option<usize>,
}

impl RunRef {
    /// The URL's job position, when the reference was a job URL on `host`; a URL on another instance
    /// is a usage error.
    pub(crate) fn url_job(&self, host: &Instance) -> Result<Option<usize>> {
        match self {
            RunRef::Url(url) => Ok(url.clone().on(host)?.page.job),
            RunRef::Bare(_) | RunRef::Number(_) => Ok(None),
        }
    }
}

impl std::fmt::Display for RunRef {
    /// The reference as the user could type it back — what an error or a hint should quote.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunRef::Bare(id) => write!(f, "{id}"),
            RunRef::Number(n) => write!(f, "#{n}"),
            RunRef::Url(url) => write!(f, "{url}"),
        }
    }
}

impl FromStr for RunRef {
    type Err = Refusal;

    /// The refusal names every accepted form, which is the fix for the old "is not a number".
    fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
        let s = raw.trim();
        if let Some(n) = s.strip_prefix('#') {
            return positive(n)
                .map(|n| RunRef::Number(RunNumber::new(n)))
                .ok_or_else(|| reject(raw));
        }
        if let Some(n) = positive(s) {
            return Ok(RunRef::Bare(RunId::new(n)));
        }
        if let Some(url) = parse_run_url(s) {
            return Ok(RunRef::Url(url));
        }
        Err(reject(raw))
    }
}

fn reject(raw: &str) -> Refusal {
    Refusal::new(format!("{:?} is not a run: {RUN_FORMS}", forgejo_core::http::redact::typed(raw)))
}

/// A strictly positive decimal integer, and nothing else — no sign, no whitespace, no `0x`.
///
/// Stricter than `str::parse::<i64>`, which accepts `+42`: a run reference that parses in a way
/// the user cannot predict is a reference to the wrong run.
fn positive(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok().filter(|n| *n > 0)
}

/// `https://host[/subpath]/owner/name/actions/runs/3623[/jobs/1|/attempts/3][/][?…][#…]`, or the
/// same without scheme and host (`/owner/name/actions/runs/3623/jobs/1`).
///
/// The path-only form is what Forgejo puts in the `target_url` of every commit status its Actions
/// post, so a parser that insisted on `://` recognised no real check as an Actions run, and
/// `fjo pr checks` never pointed at `fjo ci`. Anything after the recognised segments is ignored
/// rather than refused, so a link copied from a deeper page still names its run.
pub(crate) fn parse_run_url(raw: &str) -> Option<InstanceUrl<RunPage>> {
    InstanceUrl::parse(raw, &["actions/runs"], |rest| {
        let mut segs = rest.split('/').filter(|s| !s.is_empty());
        let run = RunNumber::new(positive(segs.next()?)?);
        let job = match segs.next() {
            Some("jobs") => Some(position(segs.next()?)?),
            _ => None,
        };
        Some(RunPage { run, job })
    })
}

/// A job's position in its run: decimal digits only, and `0` is the first job.
fn position(s: &str) -> Option<usize> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Whether a bare number that is not a run id may be retried as a run number. See the module
/// docs for why the answer differs by command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fallback {
    /// Read-only commands (`view`, `logs`, `watch`, `jobs`, `artifacts`): a bare id that 404s is
    /// retried as `#N`, loudly. The worst a wrong guess does is show the wrong run, and the note
    /// says which one it showed.
    ToNumber,
    /// Commands that change something (`delete`, `rerun`): a bare id that 404s is the 404. The
    /// user can still name a number, by typing `#N`.
    Never,
}

/// The repository `r` is looked up in: the one a run URL names, wherever the command is run
/// ([`Runtime::repo_of_url`]), and otherwise the one the command resolves to.
pub(crate) fn repo_of(rt: &Runtime, globals: &GlobalOpts, r: &RunRef) -> Result<RepoContext> {
    match r {
        RunRef::Url(url) => Ok(rt.repo_of_url(globals, url)?.0),
        RunRef::Bare(_) | RunRef::Number(_) => rt.repo(globals).cloned(),
    }
}

/// Turn a [`RunRef`] into the run it names, in `slug`.
///
/// * [`RunRef::Bare`]: `GET …/actions/runs/{n}`. With [`Fallback::ToNumber`], on a 404 **only**,
///   the run whose `run_number` is `n` is used instead, with one note on stderr saying so; if
///   there is none, the original 404 is returned after a note naming both forms. With
///   [`Fallback::Never`] the 404 is returned as it is, after a note suggesting `#n`. Any other
///   error — a 403, a 5xx, a network failure — propagates unchanged in either mode: it says
///   nothing about whether `n` was the wrong kind of number, and retrying it as one would only
///   hide it.
/// * [`RunRef::Url`]: the run with the number the URL carries, and never `GET …/actions/runs/{n}`,
///   which would name another run, whatever `fallback` says. A usage error, before any request,
///   when it names a different instance or repository from `here`'s, which [`repo_of`] made the
///   URL's.
/// * [`RunRef::Number`]: the run with that number, or `ResourceNotFound`.
///
/// The notes go through `support::warn` (stderr, always): a script that typed one thing and got
/// another run, or a 404 it could have avoided, needs to be told even with nobody watching.
pub(crate) async fn resolve_run(
    api: &Api,
    here: &RepoContext,
    r: &RunRef,
    fallback: Fallback,
) -> Result<ActionRun> {
    let slug = &here.slug;
    let id = match r {
        RunRef::Number(n) => {
            return run_by_number(api, slug, *n).await?.ok_or_else(|| number_not_found(slug, *n));
        }
        RunRef::Bare(id) => *id,
        RunRef::Url(url) => {
            // One client speaks to one host: a run URL on another instance is refused rather
            // than its number looked up here, where it is some other run.
            let OnInstance { slug: named, page: RunPage { run, .. }, .. } =
                url.clone().on(&here.host)?;
            if !named.same_repo(slug) {
                return Err(support::usage(format!("{url} is in {named}, not in {slug}")));
            }
            return run_by_number(api, slug, run).await?.ok_or_else(|| number_not_found(slug, run));
        }
    };

    let miss = match api.run().view(&slug.owner, &slug.name, id.get()).await {
        Ok(run) => return Ok(run),
        Err(e) if e.answered_not_found() => e,
        Err(e) => return Err(e),
    };
    if fallback == Fallback::Never {
        support::warn(&format!("note: no run has id {id}; if {id} is a run number, pass #{id}"));
        return Err(miss);
    }
    // A failed scan is not reported in place of the 404: the 404 is the answer to what was
    // asked, and the scan was only ever a courtesy on top of it. The same digits, read as the
    // other kind of number.
    if let Ok(Some(run)) = run_by_number(api, slug, RunNumber::new(id.get())).await {
        support::warn(&format!("note: no run has id {id}; using run #{id} (id {})", run.id));
        return Ok(run);
    }
    support::warn(&format!(
        "note: {slug} has no run with id {id} and no run numbered #{id}. `{}` prints both: \
         pass an ID as it is, or an INDEX as #N.",
        here.command_with("run list", &[])
    ));
    Err(miss)
}

fn number_not_found(slug: &RepoSlug, n: RunNumber) -> Error {
    support::not_found(forgejo_core::error::Resource::WorkflowRun, format!("#{n}"), slug)
}

/// The run numbered `n`, or `Ok(None)` when there is none.
///
/// One request: Forgejo's run listing filters on `run_number` server-side. The answer is still
/// checked against `index_in_repo`, so a server that ignored the filter — and so answered with
/// its newest runs — reads as "not found" rather than as the wrong run.
async fn run_by_number(api: &Api, slug: &RepoSlug, n: RunNumber) -> Result<Option<ActionRun>> {
    let q = query::ListActionRunsQuery { run_number: Some(n.get()), ..Default::default() };
    let resp = api.run().list(&slug.owner, &slug.name, &q).await?;
    Ok(resp.workflow_runs.into_iter().find(|r| r.index_in_repo == n.get()))
}

// --------------------------------------------------------------------------------------- jobs

/// A job, as the user named it: `--job 33898` or `--job "Fast Checks"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobRef {
    /// All digits: a job id.
    Id(JobId),
    /// Anything else: matched against job names, see [`pick_job`].
    Name(String),
}

impl std::fmt::Display for JobRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobRef::Id(n) => write!(f, "{n}"),
            JobRef::Name(s) => write!(f, "{s:?}"),
        }
    }
}

impl FromStr for JobRef {
    type Err = Refusal;

    fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(Refusal::new("expected a job id (`33898`) or a job name (`build`)"));
        }
        if s.bytes().all(|b| b.is_ascii_digit()) {
            return s
                .parse::<i64>()
                .map(|id| JobRef::Id(JobId::new(id)))
                .map_err(|_| Refusal::new(format!("{s} is not a job id")));
        }
        Ok(JobRef::Name(s.to_owned()))
    }
}

/// The job of `jobs` that `r` names. See [`pick_job`] for the rules.
pub(crate) fn resolve_job<'a>(jobs: &'a [ActionRunJob], r: &JobRef) -> Result<&'a ActionRunJob> {
    pick_job(jobs, 1, |j| j, describe_job, r)
}

/// `build (id 11)`: how a job is named in a not-found or ambiguity message.
pub(crate) fn describe_job(job: &ActionRunJob) -> String {
    format!("{} (id {})", job.name, job.id)
}

/// The job at `pos` in a run's job listing — what a pasted `…/jobs/<pos>` URL names.
///
/// The listing is in the run's own job order (measured: ids 4 and 5, linked as `jobs/0` and
/// `jobs/1`, come back in that order), so the position indexes it directly. Past the end is
/// `ResourceNotFound`, listing the jobs that are there.
pub(crate) fn job_at(jobs: &[ActionRunJob], pos: usize) -> Result<&ActionRunJob> {
    jobs.get(pos).ok_or_else(|| {
        job_not_found(&format!("at position {pos}"), jobs.iter().map(describe_job).collect(), 1)
    })
}

/// [`resolve_job`] over any list that carries jobs — one run's, or several runs' at once.
///
/// Generic so that `fjo ci logs --job`, which matches across every run of a commit, applies the
/// same rules and describes its candidates with their workflow (`ci.yml / build (id 11)`)
/// without a second copy of the matching:
///
/// * [`JobRef::Id`]: the job with that id.
/// * [`JobRef::Name`]: [`Matching::IgnoreCaseThenUniqueSubstring`] — a case-insensitive
///   **exact** name match wins; otherwise a unique case-insensitive **substring** match. More
///   than one match at either stage is a usage error listing every candidate, because picking
///   one would be a guess.
///
/// Not found is `ResourceNotFound` (exit 5), listing what *is* there so the next attempt does not
/// need a separate `fjo run jobs`; `runs` is how many runs the candidates come from, which the
/// listing names.
pub(crate) fn pick_job<'a, T>(
    candidates: &'a [T],
    runs: usize,
    job_of: impl Fn(&T) -> &ActionRunJob,
    describe: impl Fn(&T) -> String,
    r: &JobRef,
) -> Result<&'a T> {
    let name = match r {
        // Job ids are global, so at most one candidate carries it.
        JobRef::Id(id) => {
            return candidates.iter().find(|c| job_of(c).id == *id).ok_or_else(|| {
                job_not_found(&r.to_string(), candidates.iter().map(&describe).collect(), runs)
            });
        }
        JobRef::Name(name) => name,
    };
    let rule = Matching::IgnoreCaseThenUniqueSubstring;
    pick(candidates, name, |c| job_of(c).name.as_str(), rule).map_err(|miss| match miss {
        Miss::None { .. } => {
            job_not_found(&r.to_string(), candidates.iter().map(&describe).collect(), runs)
        }
        Miss::Ambiguous { hits } => support::usage(format!(
            "job name {r} matches {} jobs: {}; pass the id to choose one",
            hits.len(),
            hits.iter().map(|c| describe(c)).collect::<Vec<_>>().join(", ")
        )),
    })
}

/// The id is what was asked for, a name the headline can show as one; the jobs there are, in
/// the one run or the `runs` searched, is the hint.
fn job_not_found(what: &str, have: Vec<String>, runs: usize) -> Error {
    let hint = match (have.is_empty(), runs) {
        (true, 0 | 1) => "the run has no jobs yet".to_owned(),
        (true, n) => format!("the {n} runs searched have no jobs yet"),
        (false, 0 | 1) => format!("the jobs are: {}", have.join(", ")),
        (false, n) => format!("the jobs in the {n} runs searched are: {}", have.join(", ")),
    };
    Error::new(ErrorKind::ResourceNotFound {
        kind: forgejo_core::error::Resource::Other("job"),
        id: forgejo_core::http::redact::name(what).into_owned(),
        slug: None,
        org: None,
        // Discovered locally: the job listing succeeded and nothing in it matched.
        server_message: None,
    })
    .with_hint(hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: the headline quoting prose as if it were a name, `there is no job
    /// "build (the jobs are: test, lint)"`. The id is what was asked for; the jobs there are
    /// is the hint.
    #[test]
    fn a_missing_job_is_named_as_asked_and_the_jobs_are_a_hint() {
        let e = job_not_found("build", vec!["test".into(), "lint".into()], 1);
        let ErrorKind::ResourceNotFound { id, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(id, "build");
        let text =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(text.starts_with("error: there is no job build\n"), "{text}");
        assert!(text.contains("the jobs are: test, lint"), "{text}");
        let e = job_not_found("build", Vec::new(), 1);
        assert_eq!(e.ctx.hint.as_deref(), Some("the run has no jobs yet"));
        let e = job_not_found("build", Vec::new(), 3);
        assert_eq!(e.ctx.hint.as_deref(), Some("the 3 runs searched have no jobs yet"));
    }
    use crate::cmd::support::testing::{self, on};
    use forgejo_core::http::transport::Canned;
    use std::sync::Arc;

    fn slug() -> RepoSlug {
        RepoSlug::new("o", "r")
    }

    /// `o/r` on `git.example.org`, where the command is working.
    fn here() -> RepoContext {
        testing::here("o", "r")
    }

    /// What a run URL names, checked against `host`.
    fn url_on(raw: &str, host: &str) -> Result<(RepoSlug, RunPage)> {
        let url = parse_run_url(raw).expect("a run URL");
        let url = url.on(&Instance::alone(host).expect("a host"))?;
        Ok((url.slug, url.page))
    }

    #[test]
    fn every_run_reference_form_parses() {
        let url = |run, job: Option<usize>| (RunNumber::new(run), job);
        let cases: &[(&str, RunRef)] = &[
            ("6442", RunRef::Bare(RunId::new(6442))),
            (" 6442 ", RunRef::Bare(RunId::new(6442))),
            ("#3623", RunRef::Number(RunNumber::new(3623))),
        ];
        let urls = [
            ("https://git.example.org/o/r/actions/runs/6442", url(6442, None)),
            ("https://git.example.org/o/r/actions/runs/6442/", url(6442, None)),
            ("https://git.example.org/o/r/actions/runs/3623/jobs/1", url(3623, Some(1))),
            ("https://git.example.org/o/r/actions/runs/3623/jobs/1/", url(3623, Some(1))),
            // The path-only form Forgejo puts in an Actions commit status's `target_url`.
            ("/o/r/actions/runs/6/jobs/1", url(6, Some(1))),
            // The first job is position 0, which a positive-only parse would refuse.
            ("https://git.example.org/o/r/actions/runs/3623/jobs/0", url(3623, Some(0))),
            ("https://git.example.org/o/r/actions/runs/6442/attempts/3", url(6442, None)),
            ("https://git.example.org/o/r/actions/runs/6442?tab=logs", url(6442, None)),
            ("https://git.example.org/o/r/actions/runs/6442/jobs/1#L12", url(6442, Some(1))),
            // A subpath install: the prefix is not part of the slug.
            ("https://example.org/forgejo/o/r/actions/runs/6442", url(6442, None)),
        ];
        let host = |raw: &str| {
            if raw.contains("/forgejo/") { "example.org/forgejo" } else { "git.example.org" }
        };
        for (raw, want) in cases {
            assert_eq!(raw.parse::<RunRef>().as_ref(), Ok(want), "{raw}");
        }
        for (raw, (run, job)) in urls {
            let Ok(RunRef::Url(url)) = raw.parse::<RunRef>() else { panic!("{raw} is a URL") };
            assert_eq!(url.as_str(), raw.trim(), "{raw}");
            let url = url.on(&Instance::alone(host(raw)).expect("a host")).expect(raw);
            assert_eq!((url.slug, url.page), (slug(), RunPage { run, job }), "{raw}");
        }
    }

    /// Bug this prevents: the old "is not a number", which never said what *would* be accepted.
    #[test]
    fn a_rejected_run_reference_names_every_accepted_form() {
        for raw in [
            "",
            "#",
            "0",
            "#0",
            "-5",
            "+5",
            "abc",
            "#x",
            "6442x",
            "https://git.example.org/o/r/actions/runs",
            "https://git.example.org/o/r/actions/runs/abc",
            "https://git.example.org/o/r/pulls/4",
            "https://git.example.org/o/r/actions/runs/6442/jobs/x",
            "https://git.example.org/o/r/actions/runs/6442/jobs/-1",
            "https://git.example.org/o/r/actions/runs/0",
            "o/r/actions/runs/6442",
        ] {
            let err = raw.parse::<RunRef>().expect_err(raw);
            assert!(err.to_string().contains(RUN_FORMS), "{raw}: {err}");
        }
    }

    #[test]
    fn a_run_reference_prints_as_it_would_be_typed() {
        assert_eq!(RunRef::Bare(RunId::new(6442)).to_string(), "6442");
        assert_eq!(RunRef::Number(RunNumber::new(3623)).to_string(), "#3623");
        // A URL prints as the URL: its ids mean nothing until its instance is checked.
        let u: RunRef = "https://h/o/r/actions/runs/7/jobs/1".parse().unwrap();
        assert_eq!(u.to_string(), "https://h/o/r/actions/runs/7/jobs/1");
    }

    /// For `pr checks`: a check's `target_url` is a run only when it really is an Actions run.
    #[test]
    fn a_run_is_read_out_of_a_check_url_and_nothing_else_is() {
        let run = |raw: &str| {
            parse_run_url(raw)
                .map(|u| u.on(&Instance::alone("h").expect("a host")))
                .map(|u| u.expect("on h").page.run.get())
        };
        assert_eq!(run("https://h/o/r/actions/runs/6442/jobs/1"), Some(6442));
        // Forgejo posts Actions statuses with a path-only `target_url`. Bug this prevents:
        // `fjo pr checks` treating every real Actions check as external CI, and so never
        // printing its `next: fjo ci …` hint (found by the live suite, not by a fixture).
        assert_eq!(run("/o/r/actions/runs/6/jobs/12"), Some(6));
        assert_eq!(run("/forgejo/o/r/actions/runs/6"), Some(6));
        assert_eq!(run("https://ci.example.org/builds/6442"), None);
        assert_eq!(run(""), None);
        let (named, _) = url_on("https://h/them/proj/actions/runs/9", "h").expect("on h");
        assert_eq!(named, RepoSlug::new("them", "proj"));
    }

    #[test]
    fn job_references_are_ids_when_all_digits_and_names_otherwise() {
        assert_eq!("33898".parse::<JobRef>(), Ok(JobRef::Id(JobId::new(33898))));
        assert_eq!("Fast Checks".parse::<JobRef>(), Ok(JobRef::Name("Fast Checks".into())));
        assert_eq!("build-2".parse::<JobRef>(), Ok(JobRef::Name("build-2".into())));
        assert!("".parse::<JobRef>().is_err());
        assert!("   ".parse::<JobRef>().is_err());
        assert!("99999999999999999999".parse::<JobRef>().is_err());
    }

    // ------------------------------------------------------------------------- resolve_run

    const RUN_6442: &str = r#"{"id":6442,"index_in_repo":3623,"workflow_id":"ci.yml"}"#;

    #[tokio::test]
    async fn a_bare_id_that_exists_is_one_request() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/6442",
            Canned::json(200, RUN_6442),
        ));
        let run = resolve_run(
            &testing::api(fake.clone()),
            &here(),
            &RunRef::Bare(RunId::new(6442)),
            Fallback::ToNumber,
        )
        .await
        .unwrap();
        assert_eq!(run.id.get(), 6442);
        assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
    }

    /// The reported bug: `fjo run view 3623` with the INDEX column's value was a bare 404.
    #[tokio::test]
    async fn a_bare_number_that_is_no_id_falls_back_to_the_run_number() {
        let fake = Arc::new(on(
            on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/actions/runs/3623",
                Canned::json(404, r#"{"message":"run not found"}"#),
            ),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(
                200,
                format!(
                    r#"{{"total_count":2,"workflow_runs":[{{"id":6443,"index_in_repo":3624}},{RUN_6442}]}}"#
                ),
            ),
        ));
        let run = resolve_run(
            &testing::api(fake.clone()),
            &here(),
            &RunRef::Bare(RunId::new(3623)),
            Fallback::ToNumber,
        )
        .await
        .unwrap();
        assert_eq!((run.id.get(), run.index_in_repo), (6442, 3623));
        let listed = testing::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs");
        assert_eq!(listed.len(), 1, "{:?}", fake.calls());
        assert_eq!(listed[0].query_param("run_number"), Some("3623"));
    }

    /// Neither an id nor a number: the 404 that came back is the one returned, unchanged — not
    /// a "run #N not found" that hides the id lookup having happened at all.
    #[tokio::test]
    async fn a_bare_number_that_is_neither_returns_the_original_404() {
        let fake = Arc::new(on(
            on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/actions/runs/99",
                Canned::json(404, r#"{"message":"run not found"}"#),
            ),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(200, format!(r#"{{"total_count":1,"workflow_runs":[{RUN_6442}]}}"#)),
        ));
        let err = resolve_run(
            &testing::api(fake),
            &here(),
            &RunRef::Bare(RunId::new(99)),
            Fallback::ToNumber,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err:?}");
        assert!(
            err.ctx.path.as_deref().is_some_and(|p| p.ends_with("/actions/runs/99")),
            "{err:?}"
        );
    }

    /// Bug this prevents: a 403 or a 5xx being "retried" as a run number, so a permissions
    /// problem surfaces as a confusing "no run numbered #N".
    #[tokio::test]
    async fn a_non_404_error_is_not_retried_as_a_run_number() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/6442",
            Canned::json(403, r#"{"message":"no"}"#),
        ));
        let err = resolve_run(
            &testing::api(fake.clone()),
            &here(),
            &RunRef::Bare(RunId::new(6442)),
            Fallback::ToNumber,
        )
        .await
        .unwrap_err();
        assert_ne!(err.exit_code(), 5, "{err:?}");
        assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
    }

    /// A server that ignores `run_number` answers with its newest runs. Bug this prevents:
    /// `#5` silently resolving to whatever run happened to be first on that page.
    #[tokio::test]
    async fn a_run_number_the_server_did_not_filter_on_is_not_found_rather_than_wrong() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(200, format!(r#"{{"total_count":1,"workflow_runs":[{RUN_6442}]}}"#)),
        ));
        let number = RunRef::Number(RunNumber::new(5));
        let err = resolve_run(&testing::api(fake), &here(), &number, Fallback::ToNumber)
            .await
            .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        assert!(err.to_string().contains("#5"), "{err}");
    }

    /// A pasted run URL carries the run's *number*, so it is looked up through the `run_number`
    /// filter and never as `GET …/actions/runs/{n}`, which would address a different run, or a 404.
    #[tokio::test]
    async fn a_run_url_is_looked_up_by_its_number_never_as_an_id() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(200, format!(r#"{{"total_count":1,"workflow_runs":[{RUN_6442}]}}"#)),
        ));
        let r: RunRef = "https://git.example.org/o/r/actions/runs/3623/jobs/1".parse().unwrap();
        for fallback in [Fallback::ToNumber, Fallback::Never] {
            let run = resolve_run(&testing::api(fake.clone()), &here(), &r, fallback).await;
            assert_eq!(run.unwrap().id.get(), 6442);
        }
        assert_eq!(fake.call_count(), 2, "{:?}", fake.calls());
        assert!(testing::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs/3623").is_empty());
        assert_eq!(r.url_job(&here().host).unwrap(), Some(1));
    }

    /// Bug this prevents: a run URL on another instance read as the run with that number in this
    /// instance's repository, which is some other run, and then rerun or deleted. Refused before
    /// any request, and so is the job a URL on another instance names.
    #[tokio::test]
    async fn a_run_url_on_another_instance_is_refused_before_any_request() {
        let fake = Arc::new(testing::transport());
        for raw in [
            "https://other.example/o/r/actions/runs/6442",
            "//other.example/o/r/actions/runs/6442",
            "https://git.example.org:3000/o/r/actions/runs/6442",
            "https://git.example.org/sub/o/r/actions/runs/6442",
        ] {
            let r: RunRef = raw.parse().unwrap();
            for fallback in [Fallback::ToNumber, Fallback::Never] {
                let err = resolve_run(&testing::api(fake.clone()), &here(), &r, fallback)
                    .await
                    .unwrap_err();
                assert_eq!(err.exit_code(), 2, "{raw}: {err}");
                assert!(err.to_string().contains("add --host"), "{raw}: {err}");
            }
            assert!(r.url_job(&here().host).is_err(), "{raw}");
        }
        assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
        // The same instance, spelled with its default port and another letter case, is this one.
        assert!(
            url_on("https://GIT.example.org:443/o/r/actions/runs/1", "git.example.org").is_ok()
        );
    }

    /// A 404 for `id`, and a run list in which a *different* run is numbered `id` — the trap the
    /// fallback can walk into.
    fn id_missing_but_number_exists(id: i64) -> Arc<forgejo_core::http::FakeTransport> {
        Arc::new(on(
            on(
                testing::transport(),
                "GET",
                &format!("/api/v1/repos/o/r/actions/runs/{id}"),
                Canned::json(404, r#"{"message":"run not found"}"#),
            ),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(
                200,
                format!(
                    r#"{{"total_count":1,"workflow_runs":[{{"id":9001,"index_in_repo":{id}}}]}}"#
                ),
            ),
        ))
    }

    /// The bug this prevents is `fjo run delete 6442 --yes`, run a second time after 6442 is
    /// gone, deleting the unrelated run numbered #6442. Without the fallback the 404 is the
    /// answer, and the run list is never even read.
    #[tokio::test]
    async fn without_the_fallback_a_missing_bare_id_is_the_original_404() {
        let fake = id_missing_but_number_exists(6442);
        let err = resolve_run(
            &testing::api(fake.clone()),
            &here(),
            &RunRef::Bare(RunId::new(6442)),
            Fallback::Never,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err:?}");
        assert!(
            err.ctx.path.as_deref().is_some_and(|p| p.ends_with("/actions/runs/6442")),
            "{err:?}"
        );
        assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
    }

    /// `#N` is explicit, so it still reaches a run by number where a bare id no longer does.
    #[tokio::test]
    async fn without_the_fallback_an_explicit_number_still_resolves() {
        let fake = id_missing_but_number_exists(6442);
        let run = resolve_run(
            &testing::api(fake),
            &here(),
            &RunRef::Number(RunNumber::new(6442)),
            Fallback::Never,
        )
        .await
        .unwrap();
        assert_eq!(run.id.get(), 9001);
    }

    // ------------------------------------------------------------------------- resolve_job

    fn job(id: i64, name: &str) -> ActionRunJob {
        ActionRunJob { id: JobId::new(id), name: name.into(), ..Default::default() }
    }

    fn jobs() -> Vec<ActionRunJob> {
        vec![
            job(11, "build"),
            job(12, "build (linux)"),
            job(13, "build (macos)"),
            job(14, "Fast Checks (fmt + static lints)"),
        ]
    }

    /// `build` is both an exact name and a substring of two others. Bug this prevents: the
    /// exact match being refused as ambiguous, which would make a job literally called `build`
    /// unreachable by name.
    #[test]
    fn an_exact_name_beats_substring_matches() {
        let jobs = jobs();
        let name = |s: &str| JobRef::Name(s.into());
        assert_eq!(resolve_job(&jobs, &name("BUILD")).unwrap().id.get(), 11);
        assert_eq!(resolve_job(&jobs, &name("fast checks")).unwrap().id.get(), 14);
        assert_eq!(resolve_job(&jobs, &name("macos")).unwrap().id.get(), 13);
        assert_eq!(resolve_job(&jobs, &JobRef::Id(JobId::new(12))).unwrap().name, "build (linux)");
    }

    /// Never guess: `build (` matches two jobs, and the refusal lists both with their ids.
    #[test]
    fn an_ambiguous_name_is_refused_with_the_candidates() {
        let err = resolve_job(&jobs(), &JobRef::Name("build (".into())).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        let msg = err.to_string();
        assert!(msg.contains("build (linux) (id 12)"), "{msg}");
        assert!(msg.contains("build (macos) (id 13)"), "{msg}");
        assert!(msg.contains("pass the id to choose one"), "{msg}");
    }

    #[test]
    fn a_missing_job_is_not_found_and_lists_what_is_there() {
        for r in [JobRef::Id(JobId::new(99)), JobRef::Name("deploy".into())] {
            let err = resolve_job(&jobs(), &r).unwrap_err();
            assert_eq!(err.exit_code(), 5, "{err}");
            let hint = err.ctx.hint.as_deref().unwrap_or_default();
            assert!(hint.contains("Fast Checks (fmt + static lints) (id 14)"), "{hint}");
        }
    }

    /// The candidates' description is the caller's, which is what lets `fjo ci logs` label them
    /// with their workflow.
    #[test]
    fn candidates_are_described_by_the_caller() {
        let pairs = [("ci.yml", job(1, "lint")), ("release.yml", job(2, "lint"))];
        let err = pick_job(
            &pairs,
            2,
            |p| &p.1,
            |p| format!("{} / {} (id {})", p.0, p.1.name, p.1.id),
            &JobRef::Name("lint".into()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("release.yml / lint (id 2)"), "{err}");
    }

    /// Bug this prevents: a pasted job URL acting on the wrong job. Forgejo links a job as
    /// `…/jobs/<position>` (measured: a run whose jobs are ids 4 and 5 links them as `jobs/0` and
    /// `jobs/1`), so treating the segment as an id — which is right on Gitea — picks a different
    /// job or none at all here.
    #[test]
    fn a_url_job_segment_is_a_position_not_an_id() {
        let u: RunRef = "https://h/o/r/actions/runs/7/jobs/2".parse().unwrap();
        let jobs = jobs();
        assert_eq!(
            job_at(&jobs, u.url_job(&Instance::alone("h").unwrap()).unwrap().unwrap())
                .unwrap()
                .name,
            "build (macos)"
        );
        assert_eq!(job_at(&jobs, 0).unwrap().id.get(), 11);
        let err = job_at(&jobs, 4).unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        assert!(err.to_string().contains("at position 4"), "{err}");
    }

    /// Bug this prevents: a run's URL acting on the run with that number in the checkout's own
    /// repository, so `fjo run delete https://forge/x/y/actions/runs/7` deleted a run of `o/r`.
    #[test]
    fn a_run_url_acts_on_the_repository_it_names() {
        use forgejo_core::context::git::FakeGit;

        let url = "https://forge.test/x/y/actions/runs/7";
        let answering = || {
            let runs = |slug: &str| {
                let run = RUN_6442.replace("3623", "7");
                let path = format!("/api/v1/repos/{slug}/actions/runs");
                (path, format!(r#"{{"total_count":1,"workflow_runs":[{run}]}}"#))
            };
            let mut fake = testing::transport();
            for (path, body) in [runs("x/y"), runs("o/r")] {
                fake = testing::on(fake, "GET", &path, Canned::json(200, body));
            }
            for slug in ["x/y", "o/r"] {
                let path = format!("/api/v1/repos/{slug}/actions/runs/6442");
                fake = testing::on(fake, "DELETE", &path, testing::empty());
                let ended = r#"{"id":6442,"status":"success"}"#;
                fake = testing::on(fake, "GET", &path, Canned::json(200, ended));
            }
            Arc::new(fake)
        };
        let delete = ["run", "delete", url, "--yes"];
        for git in [testing::checkout, FakeGit::not_a_repo] {
            let fake = answering();
            testing::run_argv(&delete, fake.clone(), git).expect("deleted");
            let asked: Vec<_> = fake.calls().iter().map(|c| c.path.clone()).collect();
            assert!(asked.iter().all(|p| p.starts_with("/api/v1/repos/x/y/")), "{asked:?}");
            let gone = "/api/v1/repos/x/y/actions/runs/6442";
            assert_eq!(testing::calls(&fake, "DELETE", gone).len(), 1, "{asked:?}");
        }

        // Every other command that takes a run reads the same repository.
        for args in [
            &["run", "view", url][..],
            &["run", "rerun", url],
            &["run", "cancel", url],
            &["run", "watch", url, "-i", "1"],
            &["run", "logs", url],
            &["run", "jobs", url],
            &["run", "artifacts", url],
        ] {
            let fake = answering();
            let _ = testing::run_argv(args, fake.clone(), testing::checkout);
            let asked: Vec<_> = fake.calls().iter().map(|c| c.path.clone()).collect();
            assert!(!asked.is_empty(), "{args:?}");
            assert!(!asked.iter().any(|p| p.contains("/o/r/")), "{args:?}: {asked:?}");
        }

        // Two repositories were named, so neither is guessed at.
        for named in ["o/r", "https://forge.test/o/r"] {
            let fake = answering();
            let argv = [&delete[..], &["-R", named]].concat();
            let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains("x/y") && e.to_string().contains("-R"), "{e}");
            assert!(fake.calls().is_empty());
        }
        // The same one twice is no contradiction.
        let argv = [&delete[..], &["-R", "X/Y"]].concat();
        testing::run_argv(&argv, answering(), testing::checkout).expect("the same repository");
    }
}
