//! The one loop that prints job logs as they are written: `run logs --follow` and
//! `workflow run --follow`.
//!
//! Forgejo has no route that streams a log, only `GET …/actions/jobs/{id}/logs`, which answers
//! with the log so far. It serves ranges of it (`http.ServeContent`), so each poll asks for what
//! comes after the part already printed. Three rules keep that honest:
//!
//! * **Exact.** The range starts with the last line printed, whose timestamp no other line has. An
//!   answer that does not is of another log (the job was rerun): the follow stops and says so,
//!   rather than print the middle of a second log as the end of the first.
//! * **Whole lines.** An answer can end within a line, or within a character. That line is held
//!   until the rest of it arrives, or the job ends.
//! * **To the end.** A job's log is complete only when it is read after the job was seen to have
//!   ended, so the follow of a job ends with the first log read after that.
//!
//! Jobs are followed one after another in the run's order. A later one that ran meanwhile has its
//! log so far printed at once when its turn comes. With several jobs every line starts with
//! `name\t`, so the output can be searched by job.

use std::collections::BTreeSet;

use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, Resource, Result};
use forgejo_core::http::{Accept, RawResponse, Redirects, Request, encode};
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::{JobId, RunId};
use forgejo_model::{ActionRun, ActionRunJob};

use super::log_shape::without_stamp;
use super::view::exit_status;
use super::wait::Wait;
use super::watch;
use crate::args::ActionsOutcome;
use crate::cmd::support::{self, Emit, Outage, Tick};

/// The `--interval` of a follow that was given none.
pub(crate) const INTERVAL: &str = "3s";

/// How many polls in a row the log of a job that ran may read as missing: it moves from the
/// database to the log storage as its job ends.
const VANISHED_POLLS: u32 = 3;

/// What to follow.
#[derive(Debug, Clone, Copy)]
pub(super) struct Follow {
    pub(super) run: RunId,
    /// Only this job.
    pub(super) only: Option<JobId>,
    pub(super) timestamps: bool,
}

/// `workflow run --follow`: print the logs of the run just started and, once it ended, fail unless
/// it passed. At the deadline the answer is the command that waits on and reports how it ends.
pub(crate) async fn follow_to_its_end(
    emit: &mut Emit,
    api: &Api,
    here: &RepoContext,
    run: RunId,
    interval: support::Interval,
    timeout: Option<support::Timeout>,
) -> Result<()> {
    let (owner, name) = (&here.slug.owner, &here.slug.name);
    let mut wait = Wait::start(api, here, interval, timeout)?;
    let follow = Follow { run, only: None, timestamps: false };
    let mut ended = follow.print(emit, &mut wait, None).await?;
    let mut outage = wait.outage().answered();
    let last = loop {
        // Read even when time is up: the run may have ended with its last line.
        let now = api.run().view(owner, name, run.get()).await;
        if matches!(ended, Followed::TimedOut(_)) {
            break now;
        }
        if let Some(run) = outage.record(now)? {
            break Ok(run);
        }
        if wait.next(&[&outage]).await == Tick::TimedOut {
            ended = Followed::TimedOut(outage.take_failure());
        }
    };
    let pending = |run: &ActionRun, failed| watch::still_pending(&wait, run, failed, true, None);
    match (ended, last) {
        (Followed::TimedOut(failed), Ok(run)) if !run.run_status().is_finished() => {
            Err(pending(&run, failed))
        }
        (Followed::TimedOut(failed), Err(e)) => {
            let unread =
                ActionRun { id: run, status: "not known".to_owned(), ..Default::default() };
            Err(pending(&unread, failed.or(Some(e))))
        }
        (Followed::Done(_), Err(e)) => Err(e),
        (_, Ok(run)) => match watch::poll(emit.term(), &mut wait, run).await? {
            watch::Watched::Finished(run) => exit_status(true, here, &run, &[]),
            watch::Watched::TimedOut { run, failed } => {
                Err(watch::still_pending(&wait, &run, failed, true, None))
            }
        },
    }
}

/// How a follow ended.
#[derive(Debug)]
pub(super) enum Followed {
    /// Every job ended and its whole log was printed; or, when not one had a log, why.
    Done(Option<Error>),
    /// The deadline came first, with the latest failure when it came inside an outage.
    TimedOut(Option<Error>),
}

impl Follow {
    /// `fjo run logs RUN --follow` as this one was given, for `job` or for every job.
    fn again(self, wait: &Wait<'_>, job: Option<JobId>) -> Command {
        let run = self.run.to_string();
        let mut again = wait.here.command_with("run logs", &[&run]).flag("--follow");
        if let Some(job) = job {
            again = again.flag_value("--job", &job.to_string());
        }
        if self.timestamps {
            again = again.flag("--timestamps");
        }
        wait.again(again, INTERVAL)
    }

    /// The error of a follow that reached its deadline.
    pub(super) fn still_pending(self, wait: &Wait<'_>, failed: Option<Error>) -> Error {
        wait.still_pending(format!("run {}", self.run), failed, self.again(wait, self.only))
    }

    /// Print the log of every job (or of the one asked for) as it is written, until each ends.
    ///
    /// `jobs` are the run's as they were just read, or `None` before that. They are listed again afterwards, since Forgejo adds
    /// the jobs of a matrix that needs another job's output only once that job is done.
    pub(super) async fn print(
        self,
        emit: &mut Emit,
        wait: &mut Wait<'_>,
        jobs: Option<Vec<ActionRunJob>>,
    ) -> Result<Followed> {
        let (api, slug) = (wait.api, &wait.here.slug);
        let run = self.run.get();
        let mut followed: BTreeSet<JobId> = BTreeSet::new();
        let mut prefixed = false;
        let mut announced = false;
        // Whether any job had a log, and what was answered for the first that had none.
        let mut logged = false;
        let mut missing: Option<Error> = None;
        // The first listing can say that this instance has no such route. Whatever is read after it
        // was seen to be there.
        let mut outage = if jobs.is_some() { wait.outage().answered() } else { wait.outage() };
        let mut run_outage = wait.outage().answered();
        let mut job_outages =
            Outages { status: wait.outage().answered(), log: wait.outage().answered() };
        let mut jobs = jobs.unwrap_or_default();
        loop {
            jobs.retain(|j| self.only.is_none_or(|only| only == j.id) && !followed.contains(&j.id));
            prefixed |= jobs.len() + followed.len() > 1;
            for job in &jobs {
                let prefix = if prefixed { format!("{}\t", job.name) } else { String::new() };
                let mut lines = Lines { prefix, timestamps: self.timestamps, ..Lines::default() };
                match self.print_job(emit, wait, job, &mut lines, &mut job_outages).await? {
                    Followed::Done(None) => logged = true,
                    Followed::Done(Some(e)) => {
                        missing.get_or_insert(e);
                    }
                    timed_out @ Followed::TimedOut(_) => return Ok(timed_out),
                }
                followed.insert(job.id);
            }
            if self.only.is_some_and(|only| followed.contains(&only)) {
                return Ok(Followed::Done(missing));
            }
            let listed = outage.record(api.run().jobs(&slug.owner, &slug.name, run).await)?;
            let settled = listed.is_some_and(|now| {
                jobs = now;
                jobs.iter().all(|j| followed.contains(&j.id))
            });
            if settled && !followed.is_empty() {
                return Ok(Followed::Done(missing.filter(|_| !logged)));
            }
            if settled {
                // No job at all: Forgejo has not made them yet, or the run ended without any (its
                // workflow could not be read).
                let now = api.run().view(&slug.owner, &slug.name, run).await;
                let ended = run_outage.record(now)?.filter(|r| r.run_status().is_finished());
                if let Some(ended) = ended {
                    return Ok(Followed::Done(Some(support::usage(format!(
                        "run {run} ended ({}) without any job, so there is no log",
                        ended.status
                    )))));
                }
                if !announced {
                    support::note(emit.term(), &format!("run {run} has no jobs yet…"));
                    announced = true;
                }
            } else if !jobs.iter().all(|j| followed.contains(&j.id)) {
                continue;
            }
            if wait.next(&[&outage, &run_outage]).await == Tick::TimedOut {
                let failed = outage.take_failure().or_else(|| run_outage.take_failure());
                return Ok(Followed::TimedOut(failed));
            }
        }
    }

    /// `job` as it is now, or `None` when the run no longer has it.
    ///
    /// The run's list tells when the job's own route does not: Forgejo 16 has none. A list that
    /// cannot be read either is a failure like any other.
    async fn now(self, api: &Api, slug: &RepoSlug, job: JobId) -> Result<Option<ActionRunJob>> {
        match api.repo().get_action_job(&slug.owner, &slug.name, job.get()).await {
            Err(e) if e.not_found().is_some() => {
                let jobs = api.run().jobs(&slug.owner, &slug.name, self.run.get()).await?;
                Ok(jobs.into_iter().find(|j| j.id == job))
            }
            now => now.map(Some),
        }
    }

    /// One job, to its end or the deadline.
    async fn print_job(
        self,
        emit: &mut Emit,
        wait: &mut Wait<'_>,
        job: &ActionRunJob,
        lines: &mut Lines,
        outages: &mut Outages,
    ) -> Result<Followed> {
        let (api, slug) = (wait.api, &wait.here.slug);
        let mut started = false;
        let mut announced = false;
        let mut vanished = 0;
        // Whether it had a runner when last seen, which a rerun takes away.
        let mut taken = true;
        let mut ended: Option<ActionRunJob> = None;
        loop {
            if ended.is_none() {
                match outages.status.record(self.now(api, slug, job.id).await)? {
                    Some(Some(now)) => {
                        taken = ran(&now);
                        ended = Some(now).filter(|j| j.run_status().is_finished());
                    }
                    Some(None) => {
                        let gone = support::not_found(Resource::Job, job.id, slug);
                        if started {
                            return Err(gone);
                        }
                        // Forgejo puts the jobs of a matrix in the place of the one that stood for
                        // them, which are followed next.
                        let replaced = format!("{}: no longer a job of run {}", job.name, self.run);
                        support::note(emit.term(), &replaced);
                        return Ok(Followed::Done(Some(gone)));
                    }
                    None => {}
                }
            }
            // A job no runner has taken has no log, which Forgejo answers with a 404.
            let read = match log_from(api, slug, job.id, lines.resume_at()).await {
                Err(e) if e.answered_not_found() => Ok(Err(e)),
                read => read.map(Ok),
            };
            let read = outages.log.record(read)?;
            let expected = started || ended.as_ref().is_some_and(ran);
            let log = match read {
                Some(Err(_)) if expected && vanished < VANISHED_POLLS => {
                    vanished += 1;
                    None
                }
                read => read,
            };
            if let Some(read) = log {
                let (log, mut missing) = match read {
                    Ok(log) => (log, None),
                    Err(e) => (LogPart::default(), Some(e)),
                };
                vanished = 0;
                if let Some(e) = missing.take_if(|_| started && taken) {
                    support::warn(&format!(
                        "{}: its log is gone, and what was printed may not be all of it",
                        job.name
                    ));
                    return Err(e);
                }
                let Some(text) = lines.next(&log, ended.is_some()) else {
                    let again = self.again(wait, Some(job.id));
                    return Err(support::usage(format!(
                        "the log of job {} is not the one that was followed (was the job rerun?); \
                         `{again}` follows it from its start",
                        job.id
                    )));
                };
                if !text.is_empty() {
                    emit.text(&text)?;
                }
                if let Some(job) = ended {
                    match &missing {
                        Some(_) if ran(&job) => support::warn(&no_log(&job)),
                        Some(_) => support::note(emit.term(), &no_log(&job)),
                        None => {}
                    }
                    return Ok(Followed::Done(missing));
                }
                started |= !log.bytes.is_empty();
            }
            if ended.is_none() && !started && !announced {
                support::note(emit.term(), &format!("{}: waiting for it to start…", job.name));
                announced = true;
            }
            if wait.next(&[&outages.status, &outages.log]).await == Tick::TimedOut {
                let failed = outages.status.take_failure().or_else(|| outages.log.take_failure());
                return Ok(Followed::TimedOut(failed));
            }
        }
    }
}

/// The failures in a row of the two routes the jobs are read from, over every job.
#[derive(Debug)]
struct Outages {
    status: Outage,
    log: Outage,
}

/// Whether a runner took the job, which its log cannot tell: that of a job that ran can read as
/// missing for a moment.
fn ran(job: &ActionRunJob) -> bool {
    job.task_id != 0 || job.steps.iter().any(|s| s.started.is_some())
}

fn no_log(job: &ActionRunJob) -> String {
    let (name, status) = (&job.name, &job.status);
    if ran(job) {
        format!("{name}: ended ({status}), but has no log to read")
    } else {
        format!("{name}: never started ({status})")
    }
}

/// What the server sent of a log.
#[derive(Debug, Default)]
struct LogPart {
    /// The byte of the log it starts at.
    from: u64,
    bytes: Vec<u8>,
}

/// The log of `job` from byte `from` on, or all of it when the server sends all: one that serves no
/// ranges, or whose log is no longer that long.
async fn log_from(api: &Api, slug: &RepoSlug, job: JobId, from: u64) -> Result<LogPart> {
    let (owner, name) = (encode::seg(&slug.owner)?, encode::seg(&slug.name)?);
    let path = format!("/repos/{owner}/{name}/actions/jobs/{job}/logs");
    let mut whole = Request::get(path).scope("read:repository").accept(Accept::Text);
    // A download, as it is for `run logs` without `--follow`.
    whole.redirects = Redirects::Anywhere;
    if from > 0 {
        // A range of the compressed log would be another part of it.
        let rest = whole
            .clone()
            .header("range", format!("bytes={from}-"))
            .header("accept-encoding", "identity");
        let answer = api.client().raw(rest).await?;
        let range = answer.header("content-range").unwrap_or_default();
        match answer.status {
            206 if is_rest(range, from, answer.body.len()) => {
                return Ok(LogPart { from, bytes: answer.body.to_vec() });
            }
            // Another part, or no log this long: the whole log tells.
            206 | 416 => {}
            _ => return all(api, &whole, answer).await,
        }
    }
    let answer = api.client().raw(whole.clone()).await?;
    all(api, &whole, answer).await
}

/// Whether `range`, the `Content-Range` of an answer of `len` bytes, is all of the log from byte
/// `from` on. One that ends earlier would drop the end of the log of a job that is done.
fn is_rest(range: &str, from: u64, len: usize) -> bool {
    let parts = range.strip_prefix("bytes ").and_then(|r| r.split_once('/'));
    let Some(((start, end), total)) = parts.and_then(|(r, t)| Some((r.split_once('-')?, t))) else {
        return false;
    };
    let number = |s: &str| s.trim().parse::<u64>().ok();
    let past = number(end).and_then(|end| end.checked_add(1));
    number(start) == Some(from)
        && past.is_some()
        && past == number(total)
        && past == from.checked_add(len as u64)
}

/// The whole log, which `answer` to `asked` is unless it is an error.
async fn all(api: &Api, asked: &Request, answer: RawResponse) -> Result<LogPart> {
    match api.client().classify_raw(asked, &answer).await {
        Some(e) => Err(e),
        None => Ok(LogPart { from: 0, bytes: answer.body.to_vec() }),
    }
}

/// Turns the log so far into the lines of it not given before.
#[derive(Debug, Default)]
struct Lines {
    /// What each line starts with.
    prefix: String,
    timestamps: bool,
    /// The last whole line given, as the server sent it, and the byte of the log it starts at.
    last: Vec<u8>,
    at: u64,
}

impl Lines {
    /// Where the next part of the log has to start for [`Lines::next`].
    fn resume_at(&self) -> u64 {
        self.at
    }

    /// The whole lines of `log` that are new, or all the rest of it when the job has `ended`.
    /// `None` when `log` is another than the one before.
    fn next(&mut self, log: &LogPart, ended: bool) -> Option<String> {
        let skip = usize::try_from(self.at.checked_sub(log.from)?).ok()?;
        let new = log.bytes.get(skip..)?.strip_prefix(self.last.as_slice())?;
        let whole = match new.iter().rposition(|b| *b == b'\n') {
            _ if ended => new,
            Some(end) => &new[..=end],
            None => &[],
        };
        let mut text = String::with_capacity(whole.len());
        for line in whole.split_inclusive(|b| *b == b'\n') {
            self.at += self.last.len() as u64;
            self.last = line.to_vec();
            let line = String::from_utf8_lossy(line);
            text.push_str(&self.prefix);
            text.push_str(if self.timestamps { &line } else { without_stamp(&line) });
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing::{self as t, method, on};

    const RUN: &str = "/api/v1/repos/o/r/actions/runs/7";
    const JOBS: &str = "/api/v1/repos/o/r/actions/jobs";

    fn job(status: &str, task: i64) -> Canned {
        Canned::json(200, format!(r#"{{"id":11,"status":"{status}","task_id":{task}}}"#))
    }

    fn missing() -> Canned {
        Canned::json(404, r#"{"message":"job has not been executed yet"}"#)
    }

    /// `run logs 7 --follow` of a run whose one job reads as each of `jobs`, and its log as each of
    /// `logs`, poll by poll.
    fn follow(jobs: Vec<Canned>, logs: Vec<Canned>, more: &[&str]) -> (Result<()>, String) {
        let listed = r#"[{"id":11,"run_id":7,"name":"build","status":"running"}]"#;
        let fake = t::transport()
            .on_sequence(method("GET"), &format!("{JOBS}/11"), jobs)
            .on_sequence(method("GET"), &format!("{JOBS}/11/logs"), logs);
        followed(on(fake, "GET", &format!("{RUN}/jobs"), Canned::json(200, listed)), more)
    }

    fn followed(fake: FakeTransport, more: &[&str]) -> (Result<()>, String) {
        let fake = on(fake, "GET", RUN, Canned::json(200, r#"{"id":7,"status":"running"}"#));
        let argv = [&["run", "logs", "7", "-f", "-i", "1"][..], more].concat();
        t::run_captured(&argv, Arc::new(fake), t::checkout)
    }

    #[test]
    fn each_poll_prints_what_is_new_and_the_last_line_when_the_job_ends() {
        let log = |s: &str| Canned::text(200, s.to_owned());
        let (result, out) = follow(
            vec![job("running", 1), job("running", 1), job("success", 1)],
            vec![log("a\n"), log("a\nb"), log("a\nb\nlast")],
            &[],
        );
        result.unwrap();
        assert_eq!(out, "a\nb\nlast\n");
    }

    /// Bug this prevents: the end of a log lost because the read after the job ended failed, or
    /// answered 404 while the log moved to the log storage.
    #[test]
    fn the_end_of_the_log_is_read_until_it_is_there() {
        for late in [Canned::json(502, r#"{"message":"bad gateway"}"#), missing()] {
            let (result, out) = follow(
                vec![job("running", 1), job("failure", 1)],
                vec![Canned::text(200, "a\n"), late, Canned::text(200, "a\nlast\n")],
                &[],
            );
            result.unwrap();
            assert_eq!(out, "a\nlast\n");
        }
    }

    /// Bug this prevents: a proxy's page in place of the first answer about a job ending the follow
    /// of a run that was read a moment before.
    #[test]
    fn a_page_from_a_proxy_in_place_of_the_first_answer_is_ridden_out() {
        let page = || Canned::html(404, "<html>starting</html>");
        let (result, out) =
            follow(vec![page(), job("success", 1)], vec![page(), Canned::text(200, "a\n")], &[]);
        result.unwrap();
        assert_eq!(out, "a\n");
    }

    /// Bug this prevents: a follow on Forgejo 16, which has no route for one job, failing after five
    /// minutes of waiting for that route to come back.
    #[test]
    fn a_server_without_the_route_of_a_job_tells_its_status_in_the_list() {
        for absent in [Canned::text(404, "404 page not found\n"), Canned::html(404, "<html>")] {
            let lists = ["running", "running", "running", "success"].map(|status| {
                let job =
                    format!(r#"[{{"id":11,"name":"build","status":"{status}","task_id":1}}]"#);
                Canned::json(200, job)
            });
            let logs = ["a\n", "a\nb", "a\nb\nlast"].map(|log| Canned::text(200, log));
            let fake = t::transport()
                .on_sequence(method("GET"), &format!("{RUN}/jobs"), lists.to_vec())
                .on_sequence(method("GET"), &format!("{JOBS}/11/logs"), logs.to_vec());
            let fake = on(fake, "GET", &format!("{JOBS}/11"), absent);
            let (result, out) = followed(fake, &["--timeout", "1m"]);
            result.unwrap();
            assert_eq!(out, "a\nb\nlast\n");
        }
    }

    /// Bug this prevents: five minutes of polling for a job that is not there any more, which its
    /// run's list says at once.
    #[test]
    fn a_job_its_run_no_longer_has_ends_the_follow_at_once() {
        let gone = || Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
        let listed = r#"[{"id":11,"name":"build","status":"running","task_id":1}]"#;
        let vanishing = |job: Vec<Canned>, logs: Vec<Canned>| {
            let lists = vec![Canned::json(200, listed), Canned::json(200, "[]")];
            t::transport()
                .on_sequence(method("GET"), &format!("{RUN}/jobs"), lists)
                .on_sequence(method("GET"), &format!("{JOBS}/11"), job)
                .on_sequence(method("GET"), &format!("{JOBS}/11/logs"), logs)
        };
        // Before it wrote anything, and in the middle of its log.
        for (job, log, printed) in [
            (vec![gone()], missing(), ""),
            (vec![job("running", 1), gone()], Canned::text(200, "a\n"), "a\n"),
        ] {
            let fake = vanishing(job, vec![log]);
            let (result, out) = followed(fake, &["--job", "11", "--timeout", "1m"]);
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 5, "{e}");
            assert_eq!(out, printed);
        }
        // The log of another job does not make up for the half that was printed of this one.
        let other = r#"{"id":12,"name":"test","status":"success","task_id":2}"#;
        let fake = t::transport()
            .on_sequence(
                method("GET"),
                &format!("{RUN}/jobs"),
                vec![Canned::json(200, listed), Canned::json(200, format!("[{other}]"))],
            )
            .on_sequence(method("GET"), &format!("{JOBS}/11"), vec![job("running", 1), gone()]);
        let fake = on(fake, "GET", &format!("{JOBS}/11/logs"), Canned::text(200, "a\n"));
        let fake = on(fake, "GET", &format!("{JOBS}/12"), Canned::json(200, other));
        let fake = on(fake, "GET", &format!("{JOBS}/12/logs"), Canned::text(200, "b\n"));
        let (result, out) = followed(fake, &["--timeout", "1m"]);
        assert_eq!(result.unwrap_err().exit_code(), 5);
        assert_eq!(out, "a\n");
    }

    /// Bug this prevents: five minutes of polling for a run that was deleted meanwhile.
    #[test]
    fn a_run_that_is_gone_ends_the_follow_at_once() {
        crate::runtime::testing::probe_404();
        let gone = || Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
        let listed = r#"[{"id":11,"name":"build","status":"running","task_id":1}]"#;
        let lists = vec![Canned::json(200, listed), gone()];
        let fake = t::transport()
            .on_sequence(method("GET"), &format!("{RUN}/jobs"), lists)
            .on_sequence(method("GET"), &format!("{JOBS}/11"), vec![job("running", 1), gone()])
            .on_sequence(method("GET"), &format!("{JOBS}/11/logs"), vec![missing()]);
        // The repository is still there, so it is the run that is not.
        let fake = on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, r#"{"id":1}"#));
        let (result, _) = followed(fake, &["--timeout", "1m"]);
        assert_eq!(result.unwrap_err().exit_code(), 5);
    }

    /// Forgejo deletes the job that stood for a matrix over another job's output as it adds the
    /// matrix's own. Bug this prevents: the follow of the run ending there.
    #[test]
    fn the_jobs_in_place_of_one_that_is_gone_are_followed() {
        let shard = r#"{"id":12,"name":"shard (1)","status":"success","task_id":2}"#;
        let lists = vec![
            Canned::json(200, r#"[{"id":11,"name":"shard","status":"blocked"}]"#),
            Canned::json(200, format!("[{shard}]")),
        ];
        let mut fake = t::transport().on_sequence(method("GET"), &format!("{RUN}/jobs"), lists);
        fake = on(fake, "GET", &format!("{JOBS}/11"), Canned::json(404, "{}"));
        fake = on(fake, "GET", &format!("{JOBS}/12"), Canned::json(200, shard));
        fake = on(fake, "GET", &format!("{JOBS}/12/logs"), Canned::text(200, "one\n"));
        let (result, out) = followed(fake, &["--timeout", "1m"]);
        result.unwrap();
        assert_eq!(out, "shard (1)\tone\n");
    }

    /// Bug this prevents: a log deleted meanwhile said to be another one, of a job that was rerun.
    #[test]
    fn a_log_that_stays_missing_is_gone() {
        for last in [job("running", 1), job("success", 1)] {
            let (result, out) = follow(
                vec![job("running", 1), last],
                vec![Canned::text(200, "a\nhalf"), missing()],
                &["--timeout", "1m"],
            );
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 5, "{e}");
            assert_eq!(out, "a\n");
        }
        // One that waits for a runner again was rerun.
        let (result, _) = follow(
            vec![job("running", 1), job("waiting", 0)],
            vec![Canned::text(200, "a\n"), missing()],
            &["--timeout", "1m"],
        );
        let e = result.unwrap_err();
        assert!(e.to_string().contains("is not the one that was followed"), "{e}");
    }

    /// Bug this prevents: a rerun's log printed from its middle as the end of the log before it.
    #[test]
    fn another_log_in_its_place_ends_the_follow() {
        let (result, out) = follow(
            vec![job("running", 1)],
            vec![Canned::text(200, "first attempt\n"), Canned::text(200, "second\n")],
            &["--timestamps", "--timeout", "10m"],
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let again = "-R o/r --follow --job 11 --timestamps -i 1s --timeout 10m`";
        assert!(e.to_string().contains(again), "{e}");
        assert_eq!(out, "first attempt\n");
    }

    /// Bug this prevents: a follow that ran out of time ending as though the run had.
    #[test]
    fn the_deadline_is_still_pending() {
        let (result, out) = follow(vec![job("waiting", 0)], vec![missing()], &["--timeout", "1"]);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 8, "{e}");
        assert_eq!(out, "");
    }

    /// A job cancelled before a runner took it has nothing to print, and does not hold up the
    /// next. Each line names its job.
    #[test]
    fn several_jobs_are_followed_in_turn_under_their_names() {
        let listed = r#"[{"id":10,"name":"plan","status":"cancelled"},
            {"id":11,"name":"build","status":"success"},{"id":12,"name":"test","status":"failure"}]"#;
        let mut fake = on(t::transport(), "GET", &format!("{RUN}/jobs"), Canned::json(200, listed));
        for (id, status, log) in [
            (10, r#""cancelled""#, missing()),
            (11, r#""success","task_id":1"#, Canned::text(200, "one\n")),
            (12, r#""failure","task_id":2"#, Canned::text(200, "two\nthree\n")),
        ] {
            let job = format!(r#"{{"id":{id},"status":{status}}}"#);
            fake = on(fake, "GET", &format!("{JOBS}/{id}"), Canned::json(200, job));
            fake = on(fake, "GET", &format!("{JOBS}/{id}/logs"), log);
        }
        let (result, out) = followed(fake, &[]);
        result.unwrap();
        assert_eq!(out, "build\tone\ntest\ttwo\ntest\tthree\n");
    }

    /// Bug this prevents: a proxy's page in place of the first look at a run without jobs ending the
    /// follow of it, although its list of jobs was read a moment before.
    #[test]
    fn a_page_in_place_of_a_run_without_jobs_is_ridden_out() {
        let fake = on(t::transport(), "GET", &format!("{RUN}/jobs"), Canned::json(200, "[]"));
        let run = |status: &str| Canned::json(200, format!(r#"{{"id":7,"status":"{status}"}}"#));
        let reads = vec![run("running"), Canned::html(404, "<html>"), run("failure")];
        let fake = fake.on_sequence(method("GET"), RUN, reads);
        let argv = ["run", "logs", "7", "-f", "-i", "1"];
        let e = t::run_captured(&argv, Arc::new(fake), t::checkout).0.unwrap_err();
        assert!(e.to_string().contains("run 7 ended (failure) without any job"), "{e}");
    }

    /// Bug this prevents: `workflow run --follow` failing for a proxy's page in place of the run,
    /// once every log was printed.
    #[tokio::test(start_paused = true)]
    async fn a_page_in_place_of_the_run_after_its_logs_is_ridden_out() {
        let done = r#"{"id":11,"name":"build","status":"success","task_id":1}"#;
        let run = Canned::json(200, r#"{"id":7,"status":"success"}"#);
        let fake =
            t::transport().on_sequence(method("GET"), RUN, vec![Canned::html(404, "<html>"), run]);
        let fake = on(fake, "GET", &format!("{RUN}/jobs"), Canned::json(200, format!("[{done}]")));
        let fake = on(fake, "GET", &format!("{JOBS}/11"), Canned::json(200, done));
        let fake = on(fake, "GET", &format!("{JOBS}/11/logs"), Canned::text(200, "a\n"));
        let (api, here) = (t::api(Arc::new(fake)), t::here("o", "r"));
        let (mut emit, printed) = t::buffered(
            &Default::default(),
            crate::cmd::support::FieldTable::Prose("logs"),
            &t::term(),
        );
        follow_to_its_end(&mut emit, &api, &here, 7.into(), "1".parse().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(printed.text(), "a\n");
    }

    /// Bug this prevents: jobs Forgejo adds while the run goes on (a matrix over another job's
    /// output) left out of a follow that ended before they existed.
    #[test]
    fn jobs_added_meanwhile_are_followed_too() {
        let plan = r#"{"id":11,"name":"plan","status":"success","task_id":1}"#;
        let shard = r#"{"id":12,"name":"shard","status":"success","task_id":2}"#;
        let lists = vec![
            Canned::json(200, format!("[{plan}]")),
            Canned::json(200, format!("[{plan},{shard}]")),
        ];
        let mut fake = t::transport().on_sequence(method("GET"), &format!("{RUN}/jobs"), lists);
        for (id, job) in [(11, plan), (12, shard)] {
            fake = on(fake, "GET", &format!("{JOBS}/{id}"), Canned::json(200, job));
            let log = Canned::text(200, format!("log of {id}\n"));
            fake = on(fake, "GET", &format!("{JOBS}/{id}/logs"), log);
        }
        let (result, out) = followed(fake, &[]);
        result.unwrap();
        assert_eq!(out, "log of 11\nshard\tlog of 12\n");
    }

    /// Bug this prevents: `run logs --follow` of a run whose logs are gone, or that never had a
    /// job, ending as though they had been printed.
    #[test]
    fn a_follow_without_one_log_fails_as_the_logs_do() {
        let (result, out) = follow(vec![job("cancelled", 0)], vec![missing()], &[]);
        assert_eq!(result.unwrap_err().exit_code(), 5);
        assert_eq!(out, "");
        // One that is empty is there.
        follow(vec![job("success", 1)], vec![Canned::text(200, "")], &[]).0.unwrap();

        let fake = on(t::transport(), "GET", &format!("{RUN}/jobs"), Canned::json(200, "[]"));
        let run = Canned::json(200, r#"{"id":7,"status":"failure"}"#);
        let argv = ["run", "logs", "7", "-f"];
        let (result, _) = t::run_captured(&argv, Arc::new(on(fake, "GET", RUN, run)), t::checkout);
        let e = result.unwrap_err();
        assert!(e.to_string().contains("run 7 ended (failure) without any job"), "{e}");
    }

    #[test]
    fn a_line_waits_for_its_end() {
        let mut lines = Lines { prefix: "b\t".into(), ..Lines::default() };
        let whole = |s: &str| LogPart { from: 0, bytes: s.into() };
        let at = "2026-09-10T12:00:00.0000000Z";
        let one = format!("{at} one\n");
        assert_eq!(lines.next(&whole(&format!("{one}{at} tw")), false).unwrap(), "b\tone\n");
        assert_eq!(lines.next(&whole(&format!("{one}{at} two\n")), false).unwrap(), "b\ttwo\n");
        // Only what follows, from the last line given on.
        assert_eq!(lines.resume_at(), one.len() as u64);
        let mut cut = format!("{at} two\n{at} h").into_bytes();
        cut.push(0xc3);
        let part = LogPart { from: lines.resume_at(), bytes: cut };
        assert_eq!(lines.next(&part, false).unwrap(), "", "a line cut within a character");
        let part = LogPart { from: lines.resume_at(), bytes: format!("{at} two\n{at} hé").into() };
        assert_eq!(lines.next(&part, true).unwrap(), "b\thé\n");

        let mut lines = Lines::default();
        lines.next(&whole("a\nb\n"), false).unwrap();
        for other in ["a\nc\n", "a", ""] {
            assert_eq!(lines.next(&whole(other), false), None, "{other:?}");
        }
    }

    /// Bug this prevents: every poll of a long log downloading it from its start again. A server
    /// that sends all of it anyway, and one whose log is shorter now, are read as they are.
    #[test]
    fn a_poll_asks_for_what_follows_the_last_line() {
        fn ran(
            third: impl Fn(Option<&str>) -> Canned + Send + Sync + 'static,
        ) -> (Result<()>, String) {
            let polls = std::sync::atomic::AtomicUsize::new(0);
            let logs = move |call: &forgejo_core::http::transport::RecordedCall| {
                let range = call.header("range");
                match polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                    0 => Canned::text(200, "one\ntwo\n"),
                    1 => {
                        assert_eq!(range, Some("bytes=4-"));
                        assert_eq!(call.header("accept-encoding"), Some("identity"));
                        Canned::text(206, "two\nthree\n")
                            .with_header("content-range", "bytes 4-13/14")
                    }
                    _ => third(range),
                }
            };
            let listed = r#"[{"id":11,"name":"build","status":"running"}]"#;
            let fake = t::transport()
                .on_sequence(
                    method("GET"),
                    &format!("{JOBS}/11"),
                    vec![job("running", 1), job("running", 1), job("success", 1)],
                )
                .on_fn(method("GET"), &format!("{JOBS}/11/logs"), logs);
            followed(on(fake, "GET", &format!("{RUN}/jobs"), Canned::json(200, listed)), &[])
        }
        let (result, out) = ran(|range| {
            assert_eq!(range, Some("bytes=8-"));
            Canned::text(206, "three\nend").with_header("content-range", "bytes 8-16/17")
        });
        result.unwrap();
        assert_eq!(out, "one\ntwo\nthree\nend\n");
        let (result, out) = ran(|_| Canned::text(200, "one\ntwo\nthree\n"));
        result.unwrap();
        assert_eq!(out, "one\ntwo\nthree\n");
        // Bug this prevents: another part of the log, or a part that ends before the log does, taken
        // for the rest of it, and the end of the log lost.
        for part in ["bytes 9-16/17", "bytes 8-16/20", "bytes 8-16/*", "bytes 8-15/16", ""] {
            let fake = move |range: Option<&str>| match range {
                Some(_) => Canned::text(206, "three\nend").with_header("content-range", part),
                None => Canned::text(200, "one\ntwo\nthree\nend\nlast\n"),
            };
            let (result, out) = ran(fake);
            result.unwrap();
            assert_eq!(out, "one\ntwo\nthree\nend\nlast\n", "{part:?}");
        }
        let (result, _) = ran(|range| match range {
            Some(_) => Canned::text(416, "invalid range"),
            None => Canned::text(200, "other\n"),
        });
        assert!(result.unwrap_err().to_string().contains("is not the one that was followed"));
    }
}
