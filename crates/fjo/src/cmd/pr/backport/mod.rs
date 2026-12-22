//! `fjo pr backport` — cherry-pick a merged pull request onto other branches, and open a pull
//! request for each.
//!
//! Each backport is made in a worktree of its own under the repository's git directory. A
//! cherry-pick replaces an ignored file that a commit adds, and cannot be told not to, so it never
//! runs in a work tree that is somebody's.
//!
//! From when its branch exists until its pull request is open, a backport is recorded on the
//! branch ([`Record`]), so that one left at a conflict, or whose push failed, is finished from
//! where it is instead of being made again.

mod landed;
mod record;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::context::git::{BranchName, Checkout, GitCtx, PushSpec, Refspec, Rev};
use forgejo_core::error::render::Command;
use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::{CreatePullRequestOption, PullRequest};

use self::landed::landed;
use self::record::Record;
use super::common::{self, Found};
use super::head_branch;
use crate::args::{PrSelector, RefName};
use crate::cmd::support::resolve::{self, IdFallback};
use crate::cmd::support::steps::{self, Steps};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::tree_moves::{fetch_ref_commit, made_worktree};
use crate::cmd::support::{self, Emit, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Cherry-pick a merged pull request onto other branches, and open a pull request for
each.

What the merge left on the base branch is cherry-picked (with -x) onto a new branch
started from each --to branch. The branch is pushed to the pull request's repository,
and the new pull request gets the labels and the milestone of the merged one. Your
checkout is not touched: each backport is made in a worktree of its own.

A backport that conflicts is undone, and the command fails after the others are made.
With --keep its worktree is left for you to resolve the conflicts in and `git add`
the files. Then `fjo pr backport --continue` picks what is left, pushes the branch
and opens the pull request. It also finishes a backport that could not be pushed.

  fjo pr backport 42 --to release/1.2
  fjo pr backport 42 --to release/1.1 --to release/1.2 -m 1.2.1
  fjo pr backport 42 --to release/1.2 --keep
  fjo pr backport --continue")]
pub struct Args {
    /// The merged pull request: number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Branch to backport to. Repeatable
    #[arg(long, value_name = "BRANCH")]
    pub to: Vec<RefName>,

    /// Name of the new branch [default: backport-NUMBER-BRANCH]; only with one --to. With
    /// --continue, the backport to finish
    #[arg(long, value_name = "NAME")]
    pub branch: Option<RefName>,

    /// Milestone of the new pull requests, by title [default: the merged one's]
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    /// At a conflict, leave the worktree for you to resolve it, instead of undoing the backport
    #[arg(long)]
    pub keep: bool,

    /// Finish a backport that stopped at a conflict or could not be pushed
    #[arg(long = "continue", id = "resume", conflicts_with_all = ["pr", "to", "keep"])]
    pub resume: bool,
}

/// Refuse what the command line alone contradicts.
pub fn check(args: &Args) -> Result<()> {
    if args.to.is_empty() && !args.resume {
        return Err(support::missing("--to", "the branch to backport to"));
    }
    if args.branch.is_some() && args.to.len() > 1 {
        return Err(usage("--branch names one branch, so it goes with one --to"));
    }
    Ok(())
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    forgejo_core::context::require_git_repo(rt.git())?;
    let api = support::api(rt);
    if args.resume {
        return resume(rt, globals, &api, args, emit).await;
    }
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let (pr, git) = (&found.pr, rt.git());
    let n = pr.number;
    if !pr.merged || pr.merge_commit_sha.is_empty() {
        return Err(usage(format!("#{n} is not merged, so there is nothing to backport")));
    }
    let base = common::base_ref(pr);
    if base.is_empty() {
        return Err(usage(format!("Forgejo does not say which branch #{n} was merged into")));
    }
    let remote = crate::cmd::repo::remote_for(rt, &found.slug)?
        .ok_or_else(|| no_remote(&found, "fetches from"))?;
    let pushing = Pushing::to(rt, &found)?;
    let milestone = milestone_of(&api, &found, args.milestone.as_deref()).await?;
    // The one brings the merged commits here, the other says which of them are the pull request's.
    tip(git, &remote, &format!("refs/heads/{base}"))?;
    let head = tip(git, &remote, &format!("refs/pull/{n}/head"))?;
    let landed = landed(git, &pr.merge_commit_sha, &pr.merge_base, &head)?;
    let open = |dir: &Path| rt.git_in(dir);
    let cx = Backport {
        open: &open,
        picks: &landed.picks,
        keep: args.keep,
        named_milestone: args.milestone.as_deref(),
        host: rt.host().to_string(),
        remote: &remote,
        to: Opening { git, api: &api, found: &found, pushing: &pushing, milestone },
    };
    let plan = Plan::resolve(
        &args.to,
        async |to: &RefName| cx.target(to.as_str(), args.branch.as_ref()),
        |target| target.to.clone(),
    )
    .await?;
    landed.say_what_is_left_out(&format!("#{n}"), rt.term());
    plan.run(async |target| match cx.make(&target).await? {
        Some(opened) => emit.one_text(&opened, |_| format!("{}\n", opened.html_url)),
        None => {
            support::warn(&format!("#{n} is on {} already, so it was left out", target.to));
            Ok(())
        }
    })
    .await
}

/// Where the pull requests are opened, and what they take over from the merged one.
struct Opening<'a> {
    git: &'a dyn GitCtx,
    api: &'a Api,
    found: &'a Found,
    pushing: &'a Pushing,
    milestone: Option<i64>,
}

/// The remote the backports are pushed to.
struct Pushing {
    remote: String,
    /// Whether it fetches from there as well, so that a branch can track what was pushed.
    tracks: bool,
}

impl Pushing {
    /// Asked before anything is made: `origin` may fetch from the repository and push to a fork.
    fn to(rt: &Runtime, found: &Found) -> Result<Self> {
        let (git, host) = (rt.git(), rt.host());
        let remote = crate::cmd::repo::push_remote_in(git, host, &found.slug)?
            .ok_or_else(|| no_remote(found, "pushes to"))?;
        let tracks = crate::cmd::repo::remotes_in(git, host, &found.slug)?.contains(&remote);
        Ok(Self { remote, tracks })
    }
}

/// One run of the command, with what it picks.
struct Backport<'a> {
    /// Git in another directory.
    open: &'a dyn Fn(&Path) -> Box<dyn GitCtx>,
    /// Oldest first.
    picks: &'a [String],
    keep: bool,
    /// `-m` as typed, for whoever finishes the backport.
    named_milestone: Option<&'a str>,
    host: String,
    /// What the commits are fetched from.
    remote: &'a str,
    to: Opening<'a>,
}

/// One `--to`.
#[derive(Debug)]
struct Target {
    to: String,
    /// The branch the backport is made on.
    branch: BranchName,
    /// The commit it starts from; `None` when `to` has the change.
    onto: Option<String>,
}

/// What became of a cherry-pick.
enum Picked {
    All,
    /// Every commit turned out empty: the target has the change in commits of its own.
    Nothing,
}

/// Why a cherry-pick stopped.
enum Stopped {
    /// At files with conflicts, which can be resolved.
    AtConflict(Error),
    /// In a way there is nothing to resolve about.
    Failed(Error),
}

impl From<Error> for Stopped {
    fn from(e: Error) -> Self {
        Self::Failed(e)
    }
}

impl Backport<'_> {
    /// Everything that can be known to be in the way of the backport to `to`, found before any is
    /// made.
    fn target(&self, to: &str, branch: Option<&RefName>) -> Result<Target> {
        let (git, remote) = (self.to.git, self.remote);
        let n = self.to.found.pr.number;
        let branch = match branch {
            Some(branch) => branch.branch().clone(),
            None => BranchName::new(format!("backport-{n}-{}", to.replace('/', "-")))?,
        };
        let onto = tip(git, remote, &format!("refs/heads/{to}"))?;
        if let Some(last) = self.picks.last()
            && git.is_ancestor(last, &onto)?
        {
            return Ok(Target { to: to.to_owned(), branch, onto: None });
        }
        if let Some(unfinished) = Record::of(git, branch.as_str())? {
            return Err(usage(format!(
                "{branch} is an unfinished backport of {}#{}; `{}` finishes it, and `{}` drops it",
                unfinished.slug,
                unfinished.number,
                finish_command(branch.as_str()),
                unfinished.drop_command()
            )));
        }
        if git.rev_exists(&branch.full())? {
            return Err(usage(format!(
                "there is a branch {branch} already; name another with --branch"
            )));
        }
        if git.ls_remote_ref(remote, &branch.full())?.is_some() {
            return Err(usage(format!(
                "{remote} has a branch {branch} already; name another with --branch"
            )));
        }
        Ok(Target { to: to.to_owned(), branch, onto: Some(onto) })
    }

    /// Make the backport and open its pull request; `None` when there turns out to be nothing to
    /// do.
    async fn make(&self, target: &Target) -> Result<Option<PullRequest>> {
        let Some(onto) = &target.onto else { return Ok(None) };
        let git = self.to.git;
        let name = target.branch.as_str().replace('/', "-");
        let mut record = Record {
            branch: target.branch.clone(),
            host: self.host.clone(),
            slug: self.to.found.slug.clone(),
            number: self.to.found.pr.number.get(),
            onto: onto.clone(),
            to: target.to.clone(),
            worktree: Some(common_dir(git)?.join("fjo").join("backport").join(name)),
            milestone: self.named_milestone.map(str::to_owned),
        };
        git.create_branch(&record.branch, Some(&Rev::new(onto)?), false)?;
        match self.pick(&record) {
            Ok(Picked::All) => {}
            Ok(Picked::Nothing) => {
                undo(git, &record);
                return Ok(None);
            }
            Err(Stopped::AtConflict(e)) if self.keep => return Err(left_open(&record, e)),
            Err(stopped) => {
                undo(git, &record);
                return Err(match stopped {
                    Stopped::AtConflict(e) => e.with_hint(format!(
                        "the backport to {} was undone; with --keep it is left for you to resolve \
                         the conflicts",
                        record.to
                    )),
                    Stopped::Failed(e) => e,
                });
            }
        }
        // The branch has it all now, and is what is pushed.
        if let Some(worktree) = record.worktree.take() {
            record.write(git)?;
            remove_worktree(git, &worktree, None);
        }
        self.to.finish(&record).await.map(Some)
    }

    /// Cherry-pick onto `record`'s branch, in its worktree.
    fn pick(&self, record: &Record) -> Result<Picked, Stopped> {
        let git = self.to.git;
        record.write(git)?;
        let Some(worktree) = &record.worktree else { return Ok(Picked::Nothing) };
        let made = git.worktree_add(worktree, &record.branch);
        made_worktree(git, worktree, &Checkout::Branch(record.branch.clone()), made)?;
        let tree = (self.open)(worktree);
        // A pick commits on whatever is checked out, so be sure of what that is.
        let on = tree.current_branch()?;
        if on.as_deref() != Some(record.branch.as_str()) {
            return Err(Stopped::Failed(usage(format!(
                "nothing was picked: git has {} checked out in {}, not {}",
                on.as_deref().unwrap_or("no branch"),
                worktree.display(),
                record.branch
            ))));
        }
        cherry_pick(tree.as_ref(), self.picks)?;
        Ok(if record.has_commits(git)? { Picked::All } else { Picked::Nothing })
    }
}

/// `git cherry-pick -x` of `picks`, passing over those that change nothing any more.
fn cherry_pick(tree: &dyn GitCtx, picks: &[String]) -> Result<(), Stopped> {
    // A commit that was made empty is kept; one that the target has already stops the pick.
    // What rerere resolves from memory has to be looked at like any other conflict: staged, it would
    // pass for a commit that changes nothing here.
    let mut argv = vec!["cherry-pick", "-x", "--allow-empty", "--no-rerere-autoupdate"];
    argv.extend(picks.iter().map(String::as_str));
    pick_with(tree, &argv)
}

/// Run `argv`, a `git cherry-pick`, to its end.
fn pick_with(tree: &dyn GitCtx, argv: &[&str]) -> Result<(), Stopped> {
    let failed = |argv: &[&str], stderr: &str, status: Option<i32>| {
        Error::new(ErrorKind::GitFailed {
            command: format!("git {}", argv.join(" ")),
            stderr: stderr.trim().to_owned(),
            status,
            redirects_off: tree.redirects_off(),
        })
    };
    let stopped_at = || -> Result<Option<String>> {
        let out = tree.try_run(&["rev-parse", "--verify", "--quiet", "CHERRY_PICK_HEAD"])?;
        Ok(out.ok.then(|| out.stdout.trim().to_owned()))
    };
    let mut out = tree.try_run(argv)?;
    while !out.ok {
        let files = tree.stdout_of(&["diff", "--name-only", "--diff-filter=U"])?;
        if !files.is_empty() {
            let files = files.lines().collect::<Vec<_>>().join(", ");
            let e = failed(argv, &format!("conflicts in {files}"), out.code);
            return Err(Stopped::AtConflict(e));
        }
        let failure = Err(Stopped::Failed(failed(argv, &out.stderr, out.code)));
        let at = stopped_at()?;
        // With something to commit it is git that could not: no name to commit under, or a hook.
        if at.is_none() || !tree.succeeds(&["diff", "--cached", "--quiet", "HEAD", "--"])? {
            return failure;
        }
        out = tree.try_run(&["cherry-pick", "--skip"])?;
        if !out.ok && stopped_at()? == at {
            return failure;
        }
    }
    Ok(())
}

impl Opening<'_> {
    /// Push `record`'s branch, open its pull request, and forget the record.
    async fn finish(&self, record: &Record) -> Result<PullRequest> {
        let Record { branch, to, .. } = record;
        let (slug, pr) = (&self.found.slug, &self.found.pr);
        let Pushing { remote, tracks } = self.pushing;
        let n = pr.number;
        let again = || [finish_command(branch.as_str()).into()];
        let mut steps = Steps::default();
        steps.done(format!("branch {branch} has the backport to {to}"));
        let refspec = Refspec::same_name(branch);
        self.git
            .push_or_fail(&PushSpec::new(remote).with_refspec(refspec).setting_upstream(*tracks))
            .map_err(|e| steps.failed(format!("push it to {remote}"), e, again()))?;
        let body = CreatePullRequestOption {
            title: Some(format!("{} (backport of #{n} to {to})", pr.title)),
            body: Some(format!("Backport of #{n} to {to}.\n\n{}", pr.body).trim_end().to_owned()),
            base: Some(to.clone()),
            head: Some(branch.as_str().to_owned()),
            labels: Some(pr.labels.iter().map(|l| l.id.get()).collect()),
            milestone: self.milestone,
            ..CreatePullRequestOption::default()
        };
        let opened = match self.api.repo().create_pull_request(&slug.owner, &slug.name, &body).await
        {
            Ok(opened) => opened,
            Err(e) => match self.opened_before(record, &e).await {
                Some(opened) => opened,
                None => return Err(steps.failed("open its pull request", e, again())),
            },
        };
        record.forget(self.git);
        Ok(opened)
    }

    /// The pull request that is open from `record`'s branch, where `e` says that there is one or
    /// may have lost the answer of the request that opened it.
    async fn opened_before(&self, record: &Record, e: &Error) -> Option<PullRequest> {
        let slug = &self.found.slug;
        if !e.may_have_arrived() && !matches!(e.kind(), ErrorKind::Conflict { .. }) {
            return None;
        }
        let from =
            head_branch::open_from(self.api, slug, slug, record.branch.as_str()).await.ok()?;
        for name in from {
            let number = name.rsplit('#').next()?.parse().ok()?;
            let pr =
                self.api.repo().get_pull_request(&slug.owner, &slug.name, number).await.ok()?;
            if common::base_ref(&pr) == record.to {
                return Some(pr);
            }
        }
        None
    }
}

/// `--continue`.
async fn resume(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &Args,
    emit: &mut Emit,
) -> Result<()> {
    let git = rt.git();
    let record = Record::unfinished(git, args.branch.as_ref())?;
    let Record { branch, slug, number, .. } = &record;
    if record.host != rt.host().to_string() {
        let there = finish_command(branch.as_str()).with_host(&record.host);
        return Err(usage(format!("{branch} is a backport on {}; run `{there}`", record.host)));
    }
    if globals.repo.as_ref().is_some_and(|r| !r.slug.same_repo(slug)) {
        return Err(usage(format!("{branch} is a backport of {slug}#{number}; leave out -R")));
    }
    finish_picking(git, &record, |dir| rt.git_in(dir))?;
    let pr = api.repo().get_pull_request(&slug.owner, &slug.name, *number).await?;
    if let Some(base) = pr.base.as_ref().and_then(|b| b.repo.as_ref()) {
        rt.learn_instance_root(base);
    }
    let found = Found { slug: slug.clone(), pr };
    let pushing = Pushing::to(rt, &found)?;
    let title = args.milestone.as_deref().or(record.milestone.as_deref());
    let milestone = milestone_of(api, &found, title).await?;
    let opening = Opening { git, api, found: &found, pushing: &pushing, milestone };
    let opened = opening.finish(&record).await?;
    // Last, since this may be running in it.
    if let Some(worktree) = &record.worktree {
        remove_worktree(git, worktree, Some(rt.git_in(worktree).as_ref()));
    }
    emit.one_text(&opened, |_| format!("{}\n", opened.html_url))
}

fn no_remote(found: &Found, does: &str) -> Error {
    usage(format!(
        "no git remote in this checkout {does} {}; add one with `{}`",
        found.slug,
        common::add_remote(&found.pr)
    ))
}

/// The milestone titled `title`, or the merged pull request's.
async fn milestone_of(api: &Api, found: &Found, title: Option<&str>) -> Result<Option<i64>> {
    match title {
        Some(title) => {
            let id = resolve::milestone_id(api, &found.slug, title, IdFallback::Accept).await?;
            Ok(Some(id.get()))
        }
        None => Ok(found.pr.milestone.as_ref().map(|m| m.id.get())),
    }
}

/// The commit `refname` is at on `remote`, fetched.
fn tip(git: &dyn GitCtx, remote: &str, refname: &str) -> Result<String> {
    fetch_ref_commit(git, remote, refname, true)?.found(remote, refname)?.ok_or_else(|| {
        let name = refname.trim_start_matches("refs/heads/");
        usage(format!("{remote} has no branch {name}"))
    })
}

/// The git directory that the worktrees of this clone share.
fn common_dir(git: &dyn GitCtx) -> Result<PathBuf> {
    // The answer is relative to where git runs, so it runs at the top.
    let top = git.stdout_of(&["rev-parse", "--show-toplevel"])?;
    let common = git.stdout_of(&["-C", &top, "rev-parse", "--git-common-dir"])?;
    Ok(Path::new(&top).join(common))
}

fn finish_command(branch: &str) -> Command {
    support::command("pr backport --continue").flag_value("--branch", branch)
}

/// Pick what is left of `record`'s backport, whose conflicts have been resolved, and refuse to go on
/// before its commits are all there.
fn finish_picking(
    git: &dyn GitCtx,
    record: &Record,
    open: impl Fn(&Path) -> Box<dyn GitCtx>,
) -> Result<()> {
    if let Some(tree) = record.to_go_on_in(open)? {
        // No editor: the message is the one of the commit that is picked.
        let goes_on = ["cherry-pick", "--continue", "--no-edit"];
        pick_with(tree.as_ref(), &goes_on).map_err(|stopped| match stopped {
            Stopped::AtConflict(e) => left_open(record, e),
            Stopped::Failed(e) => e,
        })?;
    }
    record.check_picked(git)
}

/// The backport stopped at conflicts, `e`, and is left for its user to resolve them.
fn left_open(record: &Record, e: Error) -> Error {
    let dir = record.worktree.as_deref().unwrap_or(Path::new("."));
    let mut steps = Steps::default();
    steps.done(format!("the backport to {} was started in {}", record.to, dir.display()));
    let e = e.with_hint(format!("resolve them in {} and `git add` them first", dir.display()));
    steps.failed("cherry-pick it", e, [finish_command(record.branch.as_str()).into()])
}

/// Leave nothing of a backport behind. All that is in its worktree and on its branch was put there
/// by this command.
fn undo(git: &dyn GitCtx, record: &Record) {
    if let Some(worktree) = &record.worktree {
        remove_worktree(git, worktree, None);
    }
    // Its record goes with it.
    if !git.delete_branch(&record.branch, true).unwrap_or(false) {
        record.forget(git);
        support::warn(&format!(
            "the backport was undone, but git did not delete its branch; `{}` does",
            record.drop_command()
        ));
    }
}

/// Remove a backport's worktree. `worked_in` is git there, when somebody has worked in it: then a
/// file that is not committed keeps it.
fn remove_worktree(git: &dyn GitCtx, worktree: &Path, worked_in: Option<&dyn GitCtx>) {
    let dir = worktree.to_string_lossy();
    let mut argv = vec!["worktree", "remove"];
    argv.extend(worked_in.is_none().then_some("--force"));
    argv.push(&dir);
    let remove = || match git.try_run(&argv) {
        Ok(out) if out.ok => Ok(()),
        // It was never made.
        _ if !worktree.exists() => Ok(()),
        Ok(out) => Err(out.stderr.trim().to_owned()),
        Err(e) => Err(e.to_string()),
    };
    let removed = worked_in.map_or(Ok(()), nothing_ignored).and_then(|()| remove());
    match removed {
        // `fjo/backport`, once the last is gone.
        Ok(()) => worktree.ancestors().skip(1).take(2).all(|d| std::fs::remove_dir(d).is_ok()),
        Err(why) => {
            support::warn(&format!(
                "the backport's worktree is still there ({why}); `{}` removes it",
                steps::git(None, &["worktree", "remove", "--force", &dir])
            ));
            false
        }
    };
}

/// git removes a worktree with the files it ignores in it, unforced as well.
fn nothing_ignored(tree: &dyn GitCtx) -> Result<(), String> {
    const SHOWN: usize = 5;
    let argv = ["ls-files", "--others", "--ignored", "--exclude-standard", "--directory"];
    let ignored = tree.stdout_of(&argv).map_err(|e| e.to_string())?;
    let files: Vec<&str> = ignored.lines().collect();
    if files.is_empty() {
        return Ok(());
    }
    let mut files: Vec<String> = files.iter().take(SHOWN).map(ToString::to_string).collect();
    match ignored.lines().count() - files.len() {
        0 => {}
        more => files.push(format!("and {more} more")),
    }
    Err(format!("it has files that git ignores: {}", files.join(", ")))
}
