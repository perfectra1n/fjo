//! `fjo pr checkout` — get the code onto your disk, wherever it came from.
//!
//! # Why `refs/pull/<n>/head` and not the head branch
//!
//! The obvious implementation is "fetch the head branch from the head repository". It is also wrong
//! for the most common case: a pull request from a **fork** lives in a repository you may have no
//! remote for, may not be able to read anonymously, and whose owner can force-push at will.
//!
//! Forgejo — like Gitea and GitHub — publishes every pull request's tip inside the *base* repository
//! as `refs/pull/<index>/head`. Fetching that means one remote, one refspec, and identical handling
//! for a same-repository pull request, a fork's, and an **AGit** one, which has no head branch
//! anywhere at all and would be unreachable by any other route.
//!
//! For a same-repository pull request the local branch is additionally wired up
//! (`branch.<name>.remote` and `.merge`) so `git push` afterwards does the right thing. That is
//! deliberately *not* done for a fork's or an AGit pull request: pushing to `refs/pull/<n>/head`
//! would be rejected, and a push configuration that cannot work is worse than none.

use std::path::Path;

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_core::context::git::{
    BranchName, Checkout, FetchSpec, GitCtx, LocalBranch, Refspec, Rev,
};
use forgejo_core::error::render::Command;
use forgejo_core::types::RepoSlug;
use forgejo_model::PullRequest;

use super::common;
use crate::args::PrSelector;
use crate::cmd::support;
use crate::cmd::support::{steps, tree_moves, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Check out a pull request locally.

Supports forks and AGit pull requests by fetching refs/pull/<number>/head from
the base repository. Use -f to reset a local branch that has other commits; those
that only it had are named, with the command that keeps them. --force is a
separate global option.

  fjo pr checkout 42
  fjo pr checkout 42 -b review/42
  fjo pr checkout 42 --detach
  fjo pr checkout 42 --worktree ../review-42")]
pub struct Args {
    /// Pull request number, URL, or branch
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Local branch name. Defaults to the head branch of a pull request from this repository.
    /// For a fork's or an AGit one, and where git here can have no branch of that name beside the
    /// others or it is that of the base or the default branch, it is `pr/<number>`
    #[arg(short = 'b', long, value_name = "NAME", value_parser = crate::args::ref_name)]
    pub branch: Option<String>,

    /// Check out a detached HEAD instead of creating a branch
    #[arg(long, conflicts_with_all = ["branch", "worktree"])]
    pub detach: bool,

    /// Reset an existing local branch to the pull request's tip. `-f` only: `--force` is global
    #[arg(short = 'f')]
    pub force: bool,

    /// Update submodules after checking out
    #[arg(long)]
    pub recurse_submodules: bool,

    /// Check out into a new git worktree at this path instead of switching branches
    #[arg(long, value_name = "PATH")]
    pub worktree: Option<String>,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args) -> Result<()> {
    forgejo_core::context::require_git_repo(rt.git())?;
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let remote = crate::cmd::repo::remote_for(rt, &found.slug).ok().flatten().ok_or_else(|| {
        usage(format!(
            "no git remote in this checkout points at {}, and that is where \
                 refs/pull/{}/head lives; add one with `{}`",
            found.slug,
            found.index(),
            common::add_remote(&found.pr)
        ))
    })?;
    checkout(rt, globals, args, &remote, &found.slug, &found.pr)
}

fn checkout(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    remote: &str,
    slug: &RepoSlug,
    pr: &PullRequest,
) -> Result<()> {
    let git = rt.git();
    let index = pr.number.get();
    let pull_ref = format!("refs/pull/{index}/head");
    // What a refusal advises running again, reaching this pull request from anywhere.
    let again = retry(args, index, &support::Reach::of(globals), slug).to_string();

    if args.worktree.is_none() {
        let worktree = format!("check out #{index} into a new worktree with `--worktree PATH`");
        tree_moves::refuse_amid(git, Some(&worktree))?;
    }
    if args.detach {
        // No local ref at all: fetch the pull request's head and detach onto its commit, named by
        // id rather than through `FETCH_HEAD`, which a dry run's fetch does not write. `--detach`
        // is for reading and testing, and leaving a branch behind after it would be litter.
        let adrift = tree_moves::Adrift::of(git)?;
        let head = fetch_head_commit(git, remote, &pull_ref, pr, &again)?;
        tree_moves::in_the_way(
            tree_moves::switch(git, &Checkout::Detach(Rev::new(head)?)),
            "checkout",
        )?;
        adrift.report(git);
        support::note(rt.term(), &format!("checked out #{index} at a detached HEAD"));
        return post(rt, git, args);
    }

    let branch = local_branch(git, args, slug, pr)?;
    if let Some(path) = &args.worktree {
        let placed = into_worktree(git, remote, pr, &branch, args.force, &again, path)?;
        if placed == Placed::Branch {
            track(rt.term(), git, remote, slug, pr, branch.as_str())?;
        }
        let said = placed_note(index, path, branch.as_str(), &placed);
        support::note(rt.term(), &said);
        return post(rt, rt.git_in(path).as_ref(), args);
    }
    refuse_checked_out_elsewhere(git, branch.as_str(), index)?;
    let adrift = tree_moves::Adrift::of(git)?;
    let before = git.ref_id(&branch.full())?;
    update_branch(git, remote, pr, &branch, args.force, &again)?;
    place(rt.term(), git, remote, slug, pr, &branch, before.as_deref())?;
    adrift.report(git);
    support::note(rt.term(), &format!("checked out #{index} as {branch}"));
    post(rt, git, args)
}

/// Check out `branch` ([`switch_to`]), then give it its upstream and record ([`track`]): only
/// once it is checked out, so a refused switch leaves the branch as it was configured, with
/// only its move to undo.
fn place(
    term: &crate::output::Term,
    git: &dyn GitCtx,
    remote: &str,
    slug: &RepoSlug,
    pr: &PullRequest,
    branch: &BranchName,
    before: Option<&str>,
) -> Result<()> {
    switch_to(git, branch, before)?;
    track(term, git, remote, slug, pr, branch.as_str())
}

/// Check out `branch`, which [`update_branch`] has just moved from `before` (`None`: made new).
/// git can still refuse the switch (an untracked or ignored file in the way); the branch has
/// moved by then, so the refusal says so, and how to put it back.
fn switch_to(git: &dyn GitCtx, branch: &BranchName, before: Option<&str>) -> Result<()> {
    tree_moves::in_the_way(tree_moves::switch(git, &Checkout::Branch(branch.clone())), "checkout")
        .map_err(|e| moved_before(e, branch.as_str(), before, "the switch was refused"))
}

/// `e`, a failure after [`update_branch`] moved `branch` from `before` (`None`: made new), with
/// a hint saying so and how to put it back. A dry run's withheld write is returned as it is.
fn moved_before(
    e: forgejo_core::Error,
    branch: &str,
    before: Option<&str>,
    what: &str,
) -> forgejo_core::Error {
    if forgejo_core::dry_run::withheld(&e) {
        return e;
    }
    let restore = match before {
        Some(old) => steps::git(None, &["update-ref", &format!("refs/heads/{branch}"), old]),
        None => steps::git(None, &["branch", "-D", branch]),
    };
    e.with_hint(format!(
        "{branch} was already moved to the pull request's head before {what}; `{restore}` puts \
         it back"
    ))
}

/// Make `branch` track the pull request's head branch, for a pull request whose head branch is in
/// the base repository (see the module docs); for another, say why `git push` is not set up.
fn track(
    term: &crate::output::Term,
    git: &dyn GitCtx,
    remote: &str,
    slug: &RepoSlug,
    pr: &PullRequest,
    branch: &str,
) -> Result<()> {
    let index = pr.number.get();
    // Found again by `pr clean`, `pr merge -d` and `pr list --local` whatever it is named and
    // tracks (`pr/N` tracking a `develop` that is the default branch).
    super::record::record_checkout(git, branch, slug, pr.number)?;
    if common::head_in_repo(slug, pr) {
        // A deleted head branch is no upstream: `git push` would make it again.
        let head = common::head_branch(pr);
        if !head.is_empty() && !common::head_is_deleted(pr) {
            git.config_set_local(&format!("branch.{branch}.remote"), remote)?;
            git.config_set_local(&format!("branch.{branch}.merge"), &format!("refs/heads/{head}"))?;
        }
    } else {
        support::note(
            term,
            &format!(
                "#{index} comes from {}; `git push` is not configured, because refs/pull/{index}/head \
                 is read-only",
                common::head_repo_name(pr)
            ),
        );
    }

    Ok(())
}

/// Where [`into_worktree`] put the worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Placed {
    /// On `branch` (not detached), its ref brought to the pull request's head.
    Branch,
    /// At the pull request's head commit, detached: `branch` is in use in the worktree at this
    /// path (this one or another), checked out or held by a rebase or bisect, and moving it
    /// would move that work tree under it.
    Detached(std::path::PathBuf),
}

/// The note for the worktree [`into_worktree`] placed at `path` for #`index`.
fn placed_note(index: impl std::fmt::Display, path: &str, branch: &str, placed: &Placed) -> String {
    match placed {
        Placed::Branch => format!("worktree for #{index} at {path}"),
        Placed::Detached(at) => format!(
            "worktree for #{index} at {path}, detached at the pull request's head, because \
             {branch} is in use in the worktree at {} (checked out, or held by a rebase or \
             bisect)",
            at.display()
        ),
    }
}

/// `--worktree`: a worktree at `path` for the pull request, leaving this checkout as it is.
///
/// Its branch's ref is brought to the head ([`update_branch`]) and the worktree made *from* it,
/// so it works for a fork and for AGit as well; `git worktree add` refuses a branch already
/// checked out elsewhere, which is why the worktree gets a detached copy of its tip. When the
/// branch is checked out in any worktree (this one included), its ref is not touched at all:
/// bringing it up would fast-forward (or with `-f`, reset) that work tree, and refuse over its
/// edits. The worktree is made at the fetched head commit instead.
fn into_worktree(
    git: &dyn GitCtx,
    remote: &str,
    pr: &PullRequest,
    branch: &BranchName,
    force: bool,
    again: &str,
    path: &str,
) -> Result<Placed> {
    // A path already there and not an empty directory is one `git worktree add` refuses: said
    // before anything moves, rather than after the branch was brought to the head.
    let at = crate::session::checkout_path(Some(Path::new(path)));
    if let Some(at) = at.as_ref().map(crate::session::ResolvedPath::as_path)
        && (at.is_file() || std::fs::read_dir(at).is_ok_and(|mut d| d.next().is_some()))
    {
        return Err(usage(format!(
            "{path} is already there and not an empty directory; choose another --worktree path"
        )));
    }
    let there = at.map_or_else(|| Path::new(path).to_owned(), |at| at.as_path().to_owned());
    if let Some(at) = git.branch_in_use(branch.as_str())? {
        let pull_ref = format!("refs/pull/{}/head", pr.number.get());
        let head = fetch_head_commit(git, remote, &pull_ref, pr, again)?;
        let at_head = Rev::new(head)?;
        let made = git.worktree_add_detached(Path::new(path), &at_head);
        tree_moves::made_worktree(git, &there, &Checkout::Detach(at_head), made)?;
        return Ok(Placed::Detached(at));
    }
    let before = git.ref_id(&branch.full())?;
    update_branch(git, remote, pr, branch, force, again)?;
    // On the branch itself, which no worktree has: what `track` then configures is the branch
    // the new worktree is on. Refused anyway, the branch has moved: said, with how to undo it.
    let made = git.worktree_add(Path::new(path), branch);
    let on = Checkout::Branch(branch.clone());
    tree_moves::made_worktree(git, &there, &on, made).map_err(|e| {
        moved_before(e, branch.as_str(), before.as_deref(), "the worktree was made")
    })?;
    Ok(Placed::Branch)
}

/// `fjo pr checkout <n>` with the `-b`, `--detach`, `-f`, `--worktree` and
/// `--recurse-submodules` this run was typed with, and the `--host` and `-R` that reach the pull
/// request from anywhere: what a refusal worth retrying names.
fn retry(args: &Args, index: i64, reach: &support::Reach<'_>, slug: &RepoSlug) -> Command {
    let cmd = reach.in_repo("pr checkout", slug).operand(&index.to_string());
    let cmd = match &args.branch {
        Some(name) => cmd.flag_value("-b", name),
        None => cmd,
    };
    let cmd = if args.detach { cmd.flag("--detach") } else { cmd };
    let cmd = if args.force { cmd.flag("-f") } else { cmd };
    let cmd = match &args.worktree {
        Some(path) => cmd.flag_value("--worktree", path),
        None => cmd,
    };
    if args.recurse_submodules { cmd.flag("--recurse-submodules") } else { cmd }
}

/// Bring the local `branch` to the pull request's head: create it, fast-forward it, or with
/// `force` reset it. A branch that has commits the pull request does not is refused without `-f`.
///
/// The branch that is
/// checked out needs another route: `git fetch` will not write the current branch, forced or not,
/// so its head is fetched into no ref and the branch moved by `merge --ff-only` (or, with `-f`,
/// `checkout -B` onto it, only on a working tree with no changes and no untracked files). Both
/// leave an ignored file the head tracks alone (`--no-overwrite-ignore`) and refuse, naming it,
/// where `reset --hard` would replace it. A refusal that is worth retrying names `again`, the
/// command that does.
fn update_branch(
    git: &dyn GitCtx,
    remote: &str,
    pr: &PullRequest,
    branch: &BranchName,
    force: bool,
    again: &str,
) -> Result<()> {
    let index = pr.number.get();
    let pull_ref = format!("refs/pull/{index}/head");
    // Named fully wherever git reads it as a revision: a tag of the same name would otherwise
    // answer for it.
    let full = branch.full();
    if git.current_branch()?.as_deref() == Some(branch.as_str()) {
        let head = fetch_head_commit(git, remote, &pull_ref, pr, again)?;
        if git.is_ancestor(&head, &full)? && git.is_ancestor(&full, &head)? {
            // Already the pull request's head: nothing to do, whatever the working tree holds.
            return Ok(());
        }
        // A branch that only lags the head fast-forwards, `-f` or not: `-f` is for history.
        let lags = git.is_ancestor(&full, &head)?;
        if force && !lags {
            // `-f` is about the branch's history, not the files being edited: a change or an
            // untracked file stops it. An ignored file the head tracks is git's to refuse.
            if !git.is_clean()? {
                return Err(usage(format!(
                    "{branch} is checked out and has uncommitted changes or untracked files, \
                     which -f could discard; commit or stash them (`git stash -u`) first"
                )));
            }
            // `reset --hard` would replace an ignored file the head tracks without a word;
            // `checkout -B` onto the head is the same move on a clean tree, and refuses it.
            let reset =
                Checkout::new_branch(branch.clone()).from_point(Rev::new(head)?).forced(true);
            return tree_moves::reset(git, branch, &reset);
        }
        // Asked before merging, so each refusal says which of the two it is.
        if !lags {
            return Err(diverged(branch.as_str(), index));
        }
        return match tree_moves::fast_forward_to(git, branch.as_str(), &head)? {
            tree_moves::Forwarded::Done => Ok(()),
            tree_moves::Forwarded::Uncommitted => Err(usage(format!(
                "{branch} is checked out and git will not fast-forward over its uncommitted \
                 changes; commit or stash them, then run `{again}` again to fast-forward it"
            ))),
            tree_moves::Forwarded::Diverged => Err(diverged(branch.as_str(), index)),
        };
    }
    // The head checked against the branch is the one written, by `update-ref` and only from
    // where the branch was read (or only if it does not exist yet): a fetch by name would write
    // whatever the ref had moved to by then, and over a branch moved meanwhile.
    let head = fetch_head_commit(git, remote, &pull_ref, pr, again)?;
    let old = git.ref_id(&full)?;
    if old.is_some() && !force {
        guard_existing_branch(git, branch.as_str(), &head, index)?;
    }
    git.update_ref(&full, &head, old.as_deref())?;
    if let Some(old) = old.filter(|_| force) {
        tree_moves::report_dropped(git, branch.as_str(), &old);
    }
    Ok(())
}

/// Fetch the pull request's head into no ref, and name its commit, as `<id>^{commit}`.
///
/// The commit is whatever `refs/pull/N/head` points at on the remote — `git ls-remote`, asked
/// before the fetch — not the API's `head.sha`, which can lag a push by a moment and, for a
/// fork, name a commit the fetch does not bring. Named by id rather than through `FETCH_HEAD`,
/// which a dry run's fetch does not write.
///
/// The advertised commit must be present after the fetch. If it is not, the ref moved between
/// the two (a force-push raced the fetch): it is asked once more and fetched again, and if it
/// still cannot be had the command says so — never a divergence claim about a commit it does not
/// have. A server that advertises no such ref (AGit, an odd proxy) falls back to the API's id,
/// never fetching the ref it does not have: used when it is here already, or once the head
/// branch (for a head in the repository `remote` points at) has brought it.
fn fetch_head_commit(
    git: &dyn GitCtx,
    remote: &str,
    pull_ref: &str,
    pr: &PullRequest,
    again: &str,
) -> Result<String> {
    // Only a head that kept moving is called force-pushed; any other failure is git's own.
    match tree_moves::fetch_ref_commit(git, remote, pull_ref, false)? {
        tree_moves::RemoteCommit::At(id) => return Ok(format!("{id}^{{commit}}")),
        tree_moves::RemoteCommit::NoRef => {}
        tree_moves::RemoteCommit::Moving => {
            return Err(usage(format!(
                "could not resolve the pull request's head commit (it may have just been \
                 force-pushed); retry `{again}`"
            )));
        }
    }
    // Not advertised, so not fetched by that name: the API's commit, if it is here already or
    // the head branch, in the repository `remote` points at, brings it.
    let head = pr.head.as_ref();
    let from_api = head.map(|h| h.sha.as_str()).filter(|sha| !sha.is_empty());
    if let Some(sha) = from_api {
        let commit = format!("{sha}^{{commit}}");
        if git.rev_exists(&commit)? {
            return Ok(commit);
        }
        let name = |side: Option<&forgejo_model::PrBranchInfo>| {
            side.and_then(|b| b.repo.as_ref()).map(|r| r.full_name.to_lowercase())
        };
        let in_base = name(head).is_some() && name(head) == name(pr.base.as_ref());
        if let Some(branch) = head.map(|h| h.r#ref.as_str()).filter(|b| in_base && !b.is_empty()) {
            let refname = Refspec::new(format!("refs/heads/{branch}"))?;
            // A fallback: a failure falls through to the explanation below, except a dry run's
            // withheld fetch, which is what the preview stops at.
            match git.fetch(&FetchSpec::new(remote).with_refspec(refname)) {
                Ok(()) if git.rev_exists(&commit)? => return Ok(commit),
                Err(e) if forgejo_core::dry_run::withheld(&e) => return Err(e),
                Ok(()) | Err(_) => {}
            }
        }
    }
    Err(usage(format!(
        "could not resolve the pull request's head commit: {remote} advertises no {pull_ref}, and \
         the commit the server reports for #{} is not in this checkout and could not be fetched",
        pr.number.get()
    )))
}

/// git checks a branch out in one worktree at a time, and fetching into one checked out in
/// another would move that worktree under it. So a `branch` checked out in another worktree (not
/// this one, whose branch is brought up in place) is refused before anything is fetched, naming
/// that worktree and the ways round it.
fn refuse_checked_out_elsewhere(git: &dyn GitCtx, branch: &str, index: i64) -> Result<()> {
    if git.current_branch()?.as_deref() == Some(branch) {
        return Ok(());
    }
    // In use as git reckons it: checked out, or held by a rebase or bisect stopped there.
    let Some(path) = git.branch_in_use(branch)? else { return Ok(()) };
    if is_this_worktree(git, &path) {
        // Not `--detach` or `-b`: either would move this worktree's HEAD from under the
        // rebase or bisect it is in the middle of.
        return Err(usage(format!(
            "{branch} is held by a rebase or bisect stopped in this worktree; finish or abort it \
             here first (`git rebase --continue` or `git rebase --abort`, `git bisect reset`), \
             or check out #{index} into a new worktree with `--worktree PATH`"
        )));
    }
    Err(usage(format!(
        "{branch} is in use (checked out, or held by a rebase or bisect) in the worktree at {}; \
         check out #{index} there, or here with `--detach`, under another name with `-b NAME`, \
         or into a new worktree with `--worktree PATH`",
        path.display()
    )))
}

/// Whether `path`, a worktree `git worktree list` named, is the one `git` works in.
fn is_this_worktree(git: &dyn GitCtx, path: &Path) -> bool {
    let Ok(here) = git.try_run(&["rev-parse", "--show-toplevel"]) else { return false };
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    here.ok && canonical(Path::new(here.stdout.trim_end())) == canonical(path)
}

/// Fetching over an existing branch that has diverged loses commits. So the head is fetched
/// first (objects only, into no ref) and the branch compared with it by commit id; refusing and
/// naming the two ways out beats either silently discarding work or silently doing nothing.
fn guard_existing_branch(git: &dyn GitCtx, branch: &str, head: &str, index: i64) -> Result<()> {
    if git.is_ancestor(&format!("refs/heads/{branch}"), head)? {
        return Ok(());
    }
    Err(diverged(branch, index))
}

fn diverged(branch: &str, index: i64) -> forgejo_core::Error {
    usage(format!(
        "local branch {branch} already exists and has commits #{index} does not; pass -f to reset \
         it to the pull request's tip, or `-b NAME` to check out under another name"
    ))
}

fn post(rt: &Runtime, git: &dyn GitCtx, args: &Args) -> Result<()> {
    if args.recurse_submodules {
        git.update_submodules()?;
        support::note(rt.term(), "submodules updated");
    }
    Ok(())
}

/// The local branch name: `-b`, the pull request's own head branch, or `pr/<number>`.
///
/// `pr/<number>` is the fallback for a fork's or an AGit pull request, where the head branch name is
/// either somebody else's or does not exist. It is also collision-proof, which a contributor's
/// `patch-1` very much is not: a fork's `main` taken for the local `main` would move it onto the
/// fork's unmerged commits. A head in this repository named like the base or the default branch
/// ([`super::record::protected_name`]) is `pr/<number>` too; only `-b` names one of those.
fn local_branch(
    git: &dyn GitCtx,
    args: &Args,
    slug: &RepoSlug,
    pr: &PullRequest,
) -> Result<BranchName> {
    let others = git.local_branches()?;
    if let Some(name) = &args.branch {
        return with_room(BranchName::new(name)?, &others);
    }
    let own = match pr.head.as_ref() {
        Some(head)
            if common::head_in_repo(slug, pr)
                && !head.r#ref.is_empty()
                && !head.r#ref.starts_with("refs/")
                && !super::record::protected_name(&head.r#ref, pr) =>
        {
            // The server may have a name that git here takes for something else, such as `-f`.
            BranchName::new(&head.r#ref).ok()
        }
        _ => None,
    };
    let numbered = BranchName::new(format!("pr/{}", pr.number))?;
    // One that is checked out as `numbered` already goes on there.
    let taken = others.iter().any(|other| other.name == numbered.as_str());
    match own {
        Some(own)
            if in_the_way_of(own.as_str(), &others).is_none()
                && !(taken && own.as_str().contains('/')) =>
        {
            Ok(own)
        }
        _ => with_room(numbered, &others),
    }
}

/// `name`, unless git can have no such branch, which it says in terms of its lock files.
fn with_room(name: BranchName, others: &[LocalBranch]) -> Result<BranchName> {
    match in_the_way_of(name.as_str(), others) {
        None => Ok(name),
        Some(other) => Err(usage(format!(
            "git can have no branch {name} beside the branch {other}; name another with -b"
        ))),
    }
}

/// The branch beside which there can be none called `name`: git keeps them as files, so there is no
/// `fix/a` beside a branch `fix`, or beside a `fix/a/b`.
fn in_the_way_of<'a>(name: &str, others: &'a [LocalBranch]) -> Option<&'a str> {
    let under =
        |name: &str, dir: &str| name.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'));
    let mut others = others.iter().map(|other| other.name.as_str());
    others.find(|other| under(name, other) || under(other, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing::{branch, git_in};
    use forgejo_core::context::git::FakeGit;
    use forgejo_core::types::ids::IssueIndex;
    use forgejo_model::{PrBranchInfo, Repository};

    /// What a refusal worth retrying names, as `checkout` builds it.
    const AGAIN: &str = "fjo pr checkout 5 --host h -R o/r";

    fn args(words: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        <Harness as clap::Parser>::try_parse_from(words)
            .unwrap_or_else(|e| panic!("{words:?}: {e}"))
            .args
    }

    /// `flow` is `1` for an AGit pull request, shaped the way Forgejo reports one: a label with the
    /// user and the topic, and a `refs/pull/<n>/head` ref.
    fn pr(head_ref: &str, head_repo: Option<&str>, flow: i64) -> PullRequest {
        let (r#ref, label) = if flow == 1 {
            ("refs/pull/42/head".to_owned(), "alice/topic".to_owned())
        } else {
            (head_ref.to_owned(), head_ref.to_owned())
        };
        PullRequest {
            number: IssueIndex::new(42),
            flow,
            head: Some(PrBranchInfo {
                r#ref,
                label,
                repo: head_repo
                    .map(|full| Repository { full_name: full.to_owned(), ..Repository::default() }),
                ..PrBranchInfo::default()
            }),
            ..PullRequest::default()
        }
    }

    /// The repository the pull requests above are into.
    fn base() -> RepoSlug {
        RepoSlug::new("them", "proj")
    }

    #[test]
    fn the_local_branch_is_the_head_branch_when_there_is_one() {
        let at = |words: &[&str], p: &PullRequest| {
            local_branch(&FakeGit::repo(), &args(words), &base(), p).unwrap().to_string()
        };
        assert_eq!(at(&["fjo"], &pr("tabs", Some("them/proj"), 0)), "tabs");
        assert_eq!(at(&["fjo", "-b", "mine"], &pr("tabs", None, 0)), "mine");
    }

    /// Bug this prevents: `feat/tabs` of the repository itself checked out as `pr/42`, against the
    /// help of `-b`.
    #[test]
    fn a_head_branch_with_a_slash_keeps_its_name_where_git_has_room_for_it() {
        let with = |name: &str| FakeGit::repo().with_local_branch(name, "1", None);
        for (there, name) in [
            ("main", "feat/tabs"),
            ("feat/other", "feat/tabs"),
            ("feat/tabs", "feat/tabs"),
            ("feat/tabs2", "feat/tabs"),
            ("feat", "pr/42"),
            ("feat/tabs/more", "pr/42"),
            // As an earlier checkout named it.
            ("pr/42", "pr/42"),
        ] {
            let p = pr("feat/tabs", Some("them/proj"), 0);
            let own = local_branch(&with(there), &args(&["fjo"]), &base(), &p).unwrap();
            assert_eq!(own.as_str(), name, "beside {there}");
        }
    }

    /// Bug this prevents: `cannot lock ref 'refs/heads/pr/42'` where a branch `pr` is in the way,
    /// without a word of `-b`.
    #[test]
    fn a_name_git_has_no_room_for_is_refused_with_the_flag_for_another() {
        let git = FakeGit::repo().with_local_branch("pr", "1", None);
        let fork = pr("main", Some("alice/proj"), 0);
        for (words, name) in [(&["fjo"][..], "pr/42"), (&["fjo", "-b", "pr/x"], "pr/x")] {
            let e = local_branch(&git, &args(words), &base(), &fork).unwrap_err();
            let why = format!("no branch {name} beside the branch pr; name another with -b");
            assert!(e.to_string().contains(&why), "{e}");
            assert_eq!(e.exit_code(), 2);
        }
        let own = local_branch(&git, &args(&["fjo", "-b", "x"]), &base(), &fork).unwrap();
        assert_eq!(own.as_str(), "x");
        let git = FakeGit::repo().with_local_branch("tabs/more", "1", None);
        let here = pr("tabs", Some("them/proj"), 0);
        let own = local_branch(&git, &args(&["fjo"]), &base(), &here).unwrap();
        assert_eq!(own.as_str(), "pr/42");
    }

    /// Bug this prevents: a fork's pull request from its own `main` checked out as the local
    /// `main`, which the checkout then fast-forwarded onto the fork's unmerged commits. A fork's
    /// head branch name is somebody else's: it is `pr/<number>`. So is a head named like the base
    /// or the default branch, even in this repository; only `-b` names one of those.
    #[test]
    fn a_forks_head_or_a_protected_name_is_never_the_local_branch() {
        let at = |words: &[&str], p: &PullRequest| {
            local_branch(&FakeGit::repo(), &args(words), &base(), p).unwrap().to_string()
        };
        assert_eq!(at(&["fjo"], &pr("main", Some("alice/proj"), 0)), "pr/42");
        assert_eq!(at(&["fjo"], &pr("patch-1", Some("alice/proj"), 0)), "pr/42");
        assert_eq!(at(&["fjo"], &pr("tabs", None, 0)), "pr/42", "a deleted fork");
        let mut into_main = pr("main", Some("them/proj"), 0);
        into_main.base = Some(PrBranchInfo { r#ref: "main".to_owned(), ..PrBranchInfo::default() });
        assert_eq!(at(&["fjo"], &into_main), "pr/42", "named like the base");
        let mut default = pr("trunk", Some("them/proj"), 0);
        default.base = Some(PrBranchInfo {
            r#ref: "release".to_owned(),
            repo: Some(Repository { default_branch: "trunk".to_owned(), ..Repository::default() }),
            ..PrBranchInfo::default()
        });
        assert_eq!(at(&["fjo"], &default), "pr/42", "named like the default branch");
        assert_eq!(at(&["fjo", "-b", "main"], &into_main), "main", "-b is what was asked for");
    }

    /// Bug this prevents: naming a local branch after an AGit pull request's internal ref, which is
    /// not a branch name and would make `git checkout` fail with a confusing message.
    #[test]
    fn an_agit_pull_request_gets_a_pr_number_branch() {
        assert_eq!(
            local_branch(&FakeGit::repo(), &args(&["fjo"]), &base(), &pr("", None, 1))
                .unwrap()
                .as_str(),
            "pr/42"
        );
        // A head "ref" with a slash in it is not a branch we should reuse either.
        let named_like_a_ref = pr("refs/pull/42/head", Some("them/proj"), 0);
        assert_eq!(
            local_branch(&FakeGit::repo(), &args(&["fjo"]), &base(), &named_like_a_ref)
                .unwrap()
                .as_str(),
            "pr/42"
        );
    }

    /// Bug this prevents: configuring `git push` for a branch fetched from `refs/pull/<n>/head`,
    /// which is read-only — so the user's next `git push` fails and blames them.
    #[test]
    fn push_configuration_is_only_written_for_a_same_repository_pull_request() {
        let slug = RepoSlug::new("them", "proj");
        assert!(common::head_in_repo(&slug, &pr("tabs", Some("them/proj"), 0)));
        assert!(!common::head_in_repo(&slug, &pr("tabs", Some("alice/proj"), 0)), "a fork");
        assert!(!common::head_in_repo(&slug, &pr("tabs", None, 0)), "a deleted fork");
        assert!(!common::head_in_repo(&slug, &pr("", None, 1)), "AGit");
    }

    /// Bug this prevents: a pull request from the repository itself being taken for a fork
    /// when `-R` (or the remote) spells the owner in another case — so no push is configured,
    /// and the checkout says the branch came from somewhere else. Forgejo's names are
    /// case-insensitive.
    #[test]
    fn the_head_repository_is_compared_ignoring_case() {
        let slug = RepoSlug::new("Them", "Proj");
        assert!(common::head_in_repo(&slug, &pr("tabs", Some("them/proj"), 0)));
        assert!(!common::head_in_repo(&slug, &pr("tabs", Some("them/proj2"), 0)));
    }

    /// Bug this prevents: the same with a repository given by a name it had before: Forgejo
    /// answers for that name with the new one.
    #[test]
    fn the_head_repository_is_compared_by_id() {
        let mut renamed = pr("tabs", Some("them/new"), 0);
        renamed.head.as_mut().unwrap().repo_id = 5;
        let base = |repo_id| Some(PrBranchInfo { repo_id, ..PrBranchInfo::default() });
        renamed.base = base(5);
        assert!(common::head_in_repo(&RepoSlug::new("them", "old"), &renamed));
        renamed.base = base(6);
        assert!(!common::head_in_repo(&RepoSlug::new("them", "new"), &renamed));
    }

    #[test]
    fn the_note_says_where_a_foreign_pull_request_came_from() {
        assert_eq!(common::head_repo_name(&pr("", None, 1)), "an AGit push (no branch)");
        assert_eq!(common::head_repo_name(&pr("tabs", Some("alice/proj"), 0)), "alice/proj");
        assert!(common::head_repo_name(&pr("tabs", None, 0)).contains("no longer exists"));
    }

    /// `--detach` creates no branch, so `-b` and `--worktree` have nothing to name.
    fn with_sha(sha: &str) -> PullRequest {
        let mut p = pr("feature", None, 0);
        if let Some(h) = p.head.as_mut() {
            h.sha = sha.to_owned();
        }
        p
    }

    /// Bug this prevents: trusting the API's `head.sha`, which lags a push and, for a fork, may
    /// name a commit the fetch never brings — so the existing-branch check compared with the
    /// wrong commit and reported divergence that was not there. The ref the fetch takes is what
    /// names the commit; nothing names `FETCH_HEAD`.
    #[test]
    fn the_head_commit_is_the_one_the_pull_ref_advertises() {
        use forgejo_core::context::git::FakeGit;
        let pull = "refs/pull/5/head";
        let git = FakeGit::repo()
            .with_advertised(pull, "fresh")
            .with_rev("fresh^{commit}")
            .with_ancestor("refs/heads/feature", "fresh^{commit}");
        let head = fetch_head_commit(&git, "origin", pull, &with_sha("stale"), AGAIN).unwrap();
        assert_eq!(head, "fresh^{commit}", "the advertised commit, not the API's");
        guard_existing_branch(&git, "feature", &head, 5).expect("behind the real head: fine");
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("ls-remote origin refs/pull/5/head"), "{lines}");
        assert!(!lines.contains("FETCH_HEAD") && !lines.contains("stale"), "{lines}");

        let diverged = FakeGit::repo().with_advertised(pull, "fresh");
        let e = guard_existing_branch(&diverged, "feature", "fresh^{commit}", 5).unwrap_err();
        assert!(e.to_string().contains("`-b NAME`"), "{e}");
        crate::cmd::support::testing::assert_pasteable(&e.to_string());
    }

    /// Bug this prevents: a force-push between `ls-remote` and the fetch leaving fjo holding an
    /// id it never fetched, and reporting the existing branch as diverged from a commit it does
    /// not have. The ref is asked once more and fetched again; failing that, a clear refusal.
    #[test]
    fn a_head_that_moves_under_the_fetch_is_asked_for_once_more() {
        use forgejo_core::context::git::FakeGit;
        let pull = "refs/pull/5/head";
        let raced = FakeGit::repo()
            .with_advertised(pull, "gone")
            .with_advertised(pull, "new")
            .with_rev("new^{commit}");
        let head = fetch_head_commit(&raced, "origin", pull, &with_sha("api"), AGAIN).unwrap();
        assert_eq!(head, "new^{commit}");
        let lines = raced.command_lines();
        assert_eq!(lines.iter().filter(|l| l.starts_with("ls-remote")).count(), 2, "{lines:?}");

        let lost = FakeGit::repo().with_advertised(pull, "gone").with_advertised(pull, "also-gone");
        let e = fetch_head_commit(&lost, "origin", pull, &with_sha("api"), AGAIN).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("may have just been force-pushed"), "{e}");
        assert!(
            !e.to_string().contains("diverged") && !e.to_string().contains("has commits"),
            "{e}"
        );
    }

    /// Bug this prevents: every failure of the head's fetch (a refused login, a network error, a
    /// remote gone) reported as "it may have just been force-pushed", with exit 2. Only a ref
    /// that kept moving says that; any other failure is git's own, with its exit code.
    #[test]
    fn only_a_moving_head_is_called_force_pushed() {
        use forgejo_core::context::git::{FakeGit, GitOutput};
        let pull = "refs/pull/5/head";
        let refused =
            FakeGit::repo().with_advertised(pull, "fresh").with_response(GitOutput::failure(
                128,
                "fatal: Authentication failed for 'https://forge.test/o/r.git/'",
            ));
        let e = fetch_head_commit(&refused, "origin", pull, &with_sha("api"), AGAIN).unwrap_err();
        assert!(
            e.to_string().contains("Authentication failed")
                || format!("{e:?}").contains("Authentication failed"),
            "{e:?}"
        );
        assert!(!e.to_string().contains("force-pushed"), "{e}");
        assert_ne!(e.exit_code(), 2, "git's own failure, not a usage error");
    }

    /// Bug this prevents: the fallback fetch of the head branch failing (the branch deleted
    /// since, say) and its bare git error ending the checkout, where the explanation of what
    /// could not be resolved is the useful answer. Only a dry run's withheld fetch passes.
    #[test]
    fn a_failed_fallback_fetch_is_explained() {
        use forgejo_core::context::git::{FakeGit, GitOutput};
        let pull = "refs/pull/5/head";
        let mut same_repo = with_sha("apisha");
        let repo = |full: &str| {
            Some(forgejo_model::Repository { full_name: full.to_owned(), ..Default::default() })
        };
        same_repo.head.as_mut().unwrap().repo = repo("o/r");
        same_repo.base = Some(PrBranchInfo {
            r#ref: "main".to_owned(),
            repo: repo("o/r"),
            ..Default::default()
        });
        let git = FakeGit::repo().with_response(GitOutput::failure(
            128,
            "fatal: couldn't find remote ref refs/heads/feature",
        ));
        let e = fetch_head_commit(&git, "origin", pull, &same_repo, AGAIN).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e:?}");
        assert!(e.to_string().contains("could not resolve the pull request's head commit"), "{e}");
    }

    /// No advertised ref (AGit): the API's commit, but only if the fetch made it present; if not,
    /// a clear refusal rather than a divergence claim based on a commit that is not there.
    #[test]
    fn an_unadvertised_head_falls_back_to_the_api_commit_only_when_present() {
        use forgejo_core::context::git::FakeGit;
        let pull = "refs/pull/5/head";
        let present = FakeGit::repo().with_rev("apisha^{commit}");
        let head = fetch_head_commit(&present, "origin", pull, &with_sha("apisha"), AGAIN).unwrap();
        assert_eq!(head, "apisha^{commit}");

        for p in [with_sha("apisha"), with_sha("")] {
            let e = fetch_head_commit(&FakeGit::repo(), "origin", pull, &p, AGAIN).unwrap_err();
            assert_eq!(e.exit_code(), 2);
            assert!(
                e.to_string().contains("could not resolve the pull request's head commit"),
                "{e}"
            );
        }
    }

    /// Bug this prevents: a remote that advertises no `refs/pull/N/head` fetched by that name
    /// anyway, a fetch that can only fail and stopped the checkout with git's "couldn't find
    /// remote ref". The API's commit is used: present already, or fetched through the head
    /// branch when the head is in this repository; otherwise a clear refusal.
    #[test]
    fn an_unadvertised_head_is_never_fetched_by_its_pull_ref() {
        use forgejo_core::context::git::FakeGit;
        let pull = "refs/pull/5/head";
        let mut same_repo = with_sha("apisha");
        let repo = |full: &str| {
            Some(forgejo_model::Repository { full_name: full.to_owned(), ..Default::default() })
        };
        same_repo.head.as_mut().unwrap().repo = repo("o/r");
        same_repo.base = Some(PrBranchInfo {
            r#ref: "main".to_owned(),
            repo: repo("o/r"),
            ..Default::default()
        });
        let git = FakeGit::repo();
        let e = fetch_head_commit(&git, "origin", pull, &same_repo, AGAIN).unwrap_err();
        assert!(e.to_string().contains("could not resolve"), "{e}");
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("fetch origin refs/heads/feature"), "{lines}");
        assert!(!lines.contains(&format!("fetch origin {pull}")), "{lines}");

        let present = FakeGit::repo().with_rev("apisha^{commit}");
        fetch_head_commit(&present, "origin", pull, &with_sha("apisha"), AGAIN).unwrap();
        assert!(!present.command_lines().iter().any(|l| l.starts_with("fetch")), "already here");
    }

    #[test]
    fn detach_excludes_the_flags_that_need_a_branch() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        assert!(<Harness as clap::Parser>::try_parse_from(["fjo", "--detach", "-b", "x"]).is_err());
        assert!(
            <Harness as clap::Parser>::try_parse_from(["fjo", "--detach", "--worktree", "p"])
                .is_err()
        );
    }

    /// On `feature`, whose pull request's head `fresh` is ahead of it.
    fn current_feature() -> forgejo_core::context::git::FakeGit {
        diverged_feature().with_ancestor("refs/heads/feature", "fresh^{commit}")
    }

    /// Bug this prevents: plain `pr checkout 42` with `feature` checked out in another worktree
    /// failing on git's own refusal mid-way. It is a usage error before anything is fetched,
    /// naming that worktree and the three ways round it. The branch checked out here is not
    /// "elsewhere": that one is fast-forwarded in place.
    #[test]
    fn a_branch_checked_out_in_another_worktree_is_refused_naming_it() {
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_worktree_branch("feature");
        let e = refuse_checked_out_elsewhere(&git, "feature", 42).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let said = e.to_string();
        crate::cmd::support::testing::assert_pasteable(&said);
        for part in ["/fake/feature", "--detach", "-b NAME", "--worktree PATH"] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert!(git.command_lines().iter().all(|l| !l.starts_with("fetch")));
        refuse_checked_out_elsewhere(&git, "main", 42).expect("checked out here");
        refuse_checked_out_elsewhere(&git, "other", 42).expect("checked out nowhere");
    }

    /// Bug this prevents: a tag named like the branch (`feature`) answering for it in the
    /// ancestry checks, so the branch was judged by the tag's commit. The branch is named as
    /// `refs/heads/feature`, here and in the refspec that writes it.
    #[test]
    fn the_branch_is_named_fully_where_a_tag_could_shadow_it() {
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_local_branch("feature", "old", None)
            .with_rev("refs/heads/feature")
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}")
            .with_ancestor("refs/heads/feature", "fresh^{commit}");
        update_branch(&git, "origin", &pr("feature", None, 0), &branch("feature"), false, AGAIN)
            .unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains("merge-base --is-ancestor refs/heads/feature fresh^{commit}"),
            "{lines}"
        );
        assert!(lines.contains("update-ref refs/heads/feature fresh^{commit} old"), "{lines}");
    }

    /// Bug this prevents: the branch force-fetched by name to whatever the ref was at by then,
    /// not to the head fjo had checked it against, and over a branch moved meanwhile. The
    /// checked head is written with `update-ref`, only from where the branch was read (or only
    /// if it does not exist yet), and no fetch writes `refs/heads/feature`.
    #[test]
    fn the_checked_head_is_written_with_a_compare_and_swap() {
        let fresh = || {
            forgejo_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_advertised("refs/pull/42/head", "fresh")
                .with_rev("fresh^{commit}")
        };
        let new = fresh();
        update_branch(&new, "origin", &pr("feature", None, 0), &branch("feature"), false, AGAIN)
            .unwrap();
        let lines = new.command_lines().join("\n");
        assert!(
            lines.contains("update-ref refs/heads/feature fresh^{commit} \n")
                || lines.ends_with("update-ref refs/heads/feature fresh^{commit} "),
            "{lines}"
        );
        assert!(!lines.contains(":refs/heads/feature"), "{lines}");
        // -f over a diverged branch: still from where it was.
        let forced =
            fresh().with_local_branch("feature", "mine", None).with_rev("refs/heads/feature");
        update_branch(&forced, "origin", &pr("feature", None, 0), &branch("feature"), true, AGAIN)
            .unwrap();
        let lines = forced.command_lines().join("\n");
        assert!(lines.contains("update-ref refs/heads/feature fresh^{commit} mine"), "{lines}");
    }

    /// Bug this prevents: the branch moved to the pull request's head, then the switch to it
    /// refused (an untracked file in the way), and the error not saying the branch had already
    /// moved. It says so, and how to put it back: where it was, or deleting it if it is new.
    #[test]
    fn a_switch_refused_after_the_branch_moved_says_how_to_restore_it() {
        let render = |e: &forgejo_core::Error| {
            forgejo_core::error::render::render(e, forgejo_core::error::render::Color::Never)
        };
        let git = forgejo_core::context::git::FakeGit::repo().with_in_the_way(&["local.toml"]);
        let e = switch_to(&git, &branch("feature"), Some("0ld")).unwrap_err();
        let said = render(&e);
        assert!(said.contains("local.toml"), "{said}");
        assert!(said.contains("git update-ref refs/heads/feature 0ld"), "{said}");
        let e = switch_to(&git, &branch("feature"), None).unwrap_err();
        assert!(render(&e).contains("git branch -D feature"), "{}", render(&e));
        assert!(render(&e).contains("switch was refused"), "{}", render(&e));
        let fine = forgejo_core::context::git::FakeGit::repo();
        switch_to(&fine, &branch("feature"), Some("0ld")).unwrap();
    }

    /// Bug this prevents: the branch's upstream rewritten for the pull request before a switch
    /// to it that git then refused, leaving it reconfigured with nothing checked out. The switch
    /// comes first; only a branch now checked out gets its upstream and record.
    #[test]
    fn a_refused_switch_leaves_the_branch_configuration_alone() {
        let git = forgejo_core::context::git::FakeGit::repo().with_in_the_way(&["local.toml"]);
        let slug = RepoSlug::new("them", "proj");
        let pr = pr("tabs", Some("them/proj"), 0);
        let e = place(&testing_term(), &git, "origin", &slug, &pr, &branch("tabs"), Some("0ld"))
            .expect_err("refused");
        assert!(e.to_string().contains("local.toml"), "{e}");
        assert!(git.config_snapshot().is_empty(), "{:?}", git.config_snapshot());
        let fine = forgejo_core::context::git::FakeGit::repo();
        place(&testing_term(), &fine, "origin", &slug, &pr, &branch("tabs"), Some("0ld")).unwrap();
        assert_eq!(
            fine.config_snapshot().get("branch.tabs.merge").map(String::as_str),
            Some("refs/heads/tabs")
        );
    }

    fn testing_term() -> crate::output::Term {
        crate::cmd::support::testing::term()
    }

    /// Bug this prevents, with real git: `pr checkout` moving a branch a rebase is stopped on in
    /// another worktree (its `HEAD` detached there, so not "checked out"), which `update-ref`
    /// does not refuse as `git branch -f` would. It is refused, naming that worktree.
    #[test]
    fn a_branch_a_rebase_holds_in_another_worktree_is_refused() {
        use forgejo_core::context::git::GitCli;
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path().join("main");
        std::fs::create_dir(&root).unwrap();
        let sh = |dir: &Path, args: &[&str]| {
            let out = fjo_testenv::git()
                .current_dir(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            out.status.success()
        };
        assert!(sh(&root, &["init", "-q", "-b", "main"]));
        std::fs::write(root.join("a"), "a\n").unwrap();
        assert!(sh(&root, &["add", "a"]) && sh(&root, &["commit", "-q", "-m", "a"]));
        assert!(sh(&root, &["branch", "feature"]));
        std::fs::write(root.join("a"), "main\n").unwrap();
        assert!(sh(&root, &["commit", "-q", "-am", "main"]));
        let other = repo.path().join("other");
        assert!(sh(&root, &["worktree", "add", "-q", other.to_str().unwrap(), "feature"]));
        std::fs::write(other.join("a"), "feature\n").unwrap();
        assert!(sh(&other, &["commit", "-q", "-am", "feature"]));
        assert!(!sh(&other, &["rebase", "main"]), "stopped on the conflict");
        let git = GitCli::in_dir(&root);
        let e = refuse_checked_out_elsewhere(&git, "feature", 42).expect_err("in use");
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("other"), "{e}");
        // Bug this prevents: the rebase in the worktree the command runs in named as "the
        // worktree at <here>", as if it were another one. It is this one: finish it here.
        let here = GitCli::in_dir(&other);
        let e = refuse_checked_out_elsewhere(&here, "feature", 42).expect_err("in use");
        let said = e.to_string();
        assert!(said.contains("stopped in this worktree; finish or abort it"), "{said}");
        // Bug this prevents: `--detach` or `-b` offered here, which would move this worktree's
        // HEAD from under the rebase. Only finishing it, or another worktree, is offered.
        assert!(said.contains("`--worktree PATH`"), "{said}");
        assert!(!said.contains("--detach") && !said.contains("-b "), "{said}");
        crate::cmd::support::testing::assert_pasteable(&said);
    }

    /// On `feature`, which has commits its pull request's head `fresh` does not.
    fn diverged_feature() -> forgejo_core::context::git::FakeGit {
        forgejo_core::context::git::FakeGit::repo()
            .with_branch("feature")
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}")
    }

    /// Bug this prevents: re-running `fjo pr checkout 42` on the branch it checked out, after the
    /// author pushed again, failing because `git fetch` refuses to write the current branch. It
    /// fast-forwards instead, and never fetches into `refs/heads/feature`.
    #[test]
    fn rechecking_out_the_current_branch_fast_forwards_it() {
        let git = current_feature();
        update_branch(&git, "origin", &pr("feature", None, 0), &branch("feature"), false, AGAIN)
            .unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains(
                "merge --ff-only --no-squash --no-autostash --no-overwrite-ignore fresh^{commit}"
            ),
            "{lines}"
        );
        assert!(!lines.contains(":feature"), "no refspec into the checked-out branch: {lines}");
    }

    #[test]
    fn a_diverged_current_branch_is_refused() {
        let git = diverged_feature();
        let e = update_branch(
            &git,
            "origin",
            &pr("feature", None, 0),
            &branch("feature"),
            false,
            AGAIN,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("pass -f"), "{e}");
        assert!(
            !git.command_lines().join("\n").contains("merge --ff-only"),
            "refused before merging"
        );
        // With -f, a clean checkout is moved onto the pull request's tip.
        let git = diverged_feature();
        update_branch(&git, "origin", &pr("feature", None, 0), &branch("feature"), true, AGAIN)
            .unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains("checkout --no-overwrite-ignore -B feature fresh^{commit}"),
            "{lines}"
        );
    }

    /// Edits git can carry across the fast-forward (in files the head does not touch) are
    /// kept and the branch moved; only edits git refuses to overwrite stop it, and then as their
    /// own refusal, not a "diverged" one, as `repo sync` reads them.
    #[test]
    fn a_dirty_current_branch_fast_forwards_unless_git_refuses_over_the_edits() {
        let git = current_feature().with_status(" M f.txt\n");
        update_branch(&git, "origin", &pr("feature", None, 0), &branch("feature"), false, AGAIN)
            .unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains(
                "merge --ff-only --no-squash --no-autostash --no-overwrite-ignore fresh^{commit}"
            ),
            "{lines}"
        );

        let refused = current_feature().with_status(" M f.txt\n").with_diverged_branch();
        let e = update_branch(
            &refused,
            "origin",
            &pr("feature", None, 0),
            &branch("feature"),
            false,
            AGAIN,
        )
        .unwrap_err();
        assert!(e.to_string().contains("uncommitted changes"), "{e}");
        assert!(!e.to_string().contains("has commits"), "{e}");
        assert!(e.to_string().contains(AGAIN), "the retry reaches the pull request: {e}");
    }

    /// Bug this prevents (round 1 regression): re-running `pr checkout` on a branch already at
    /// the pull request's head refused because of a dirty tree. Nothing to do is success.
    #[test]
    fn a_branch_already_at_the_head_is_up_to_date_whatever_the_tree() {
        let git = current_feature()
            .with_ancestor("fresh^{commit}", "refs/heads/feature")
            .with_status(" M f.txt\n");
        update_branch(&git, "origin", &pr("feature", None, 0), &branch("feature"), false, AGAIN)
            .unwrap();
        assert!(!git.command_lines().join("\n").contains("merge --ff-only"));
    }

    /// Bug this prevents: `-f` (and a fast-forward, which treats ignored files as expendable too)
    /// silently replacing an ignored local file, say a `config/local.toml` the pull request
    /// starts tracking. Both moves leave it to git (`--no-overwrite-ignore`), and git's refusal
    /// is a usage error naming the file; nothing is reset with `reset --hard`.
    #[test]
    fn an_ignored_file_the_head_tracks_blocks_a_reset_and_a_fast_forward() {
        for (git, force) in [(diverged_feature(), true), (current_feature(), false)] {
            let git = git.with_in_the_way(&["config/local.toml"]);
            let e = update_branch(
                &git,
                "origin",
                &pr("feature", None, 0),
                &branch("feature"),
                force,
                AGAIN,
            )
            .unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains("config/local.toml"), "{e}");
            let lines = git.command_lines().join("\n");
            assert!(!lines.contains("reset --hard"), "{lines}");
        }
        // With nothing in the way, `-f` moves the branch onto the head.
        let git = diverged_feature();
        update_branch(&git, "origin", &pr("feature", None, 0), &branch("feature"), true, AGAIN)
            .unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains("checkout --no-overwrite-ignore -B feature fresh^{commit}"),
            "{lines}"
        );
    }

    /// Bug this prevents: `-f` dropping commits that are nowhere else with nothing to find them by,
    /// on the branch that is checked out and on another.
    #[test]
    fn a_reset_names_the_commits_it_drops() {
        use crate::cmd::support::testing::git_in;
        use forgejo_core::context::git::GitCli;
        for checked_out in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (up, here) = (dir.path().join("up"), dir.path().join("here"));
            std::fs::create_dir(&up).unwrap();
            let commit = |repo: &Path, what: &str| {
                git_in(repo, &["commit", "-q", "--allow-empty", "-m", what]);
                git_in(repo, &["rev-parse", "HEAD"])
            };
            git_in(&up, &["init", "-q", "-b", "main"]);
            commit(&up, "one");
            git_in(dir.path(), &["clone", "-q", up.to_str().unwrap(), "here"]);
            commit(&up, "theirs");
            git_in(&up, &["update-ref", "refs/pull/42/head", "HEAD"]);
            git_in(&here, &["checkout", "-q", "-b", "feature"]);
            let own = commit(&here, "mine");
            if !checked_out {
                git_in(&here, &["checkout", "-q", "main"]);
            }
            let git = GitCli::in_dir(&here);
            let pr = pr("feature", None, 0);
            let reset = || {
                update_branch(&git, "origin", &pr, &branch("feature"), true, AGAIN).unwrap();
            };
            let ((), said) = crate::output::capture::said_by(reset);
            assert!(said.contains("feature was reset, and a commit it had is on no"), "{said}");
            assert!(said.contains(&format!("`git branch NAME {own}` keeps it")), "{said}");
            assert_eq!(crate::output::capture::said_by(reset).1, "", "nothing left to drop");
        }
    }

    /// Untracked files do not block a fast-forward, which refuses to overwrite one itself. They
    /// do block `-f`, which is about the branch's history and leaves the files being worked on
    /// to the user.
    #[test]
    fn untracked_files_block_a_reset_but_not_a_fast_forward() {
        let git = current_feature().with_status("?? scratch.txt\n");
        update_branch(&git, "origin", &pr("feature", None, 0), &branch("feature"), false, AGAIN)
            .unwrap();
        assert!(git.command_lines().join("\n").contains(
            "merge --ff-only --no-squash --no-autostash --no-overwrite-ignore fresh^{commit}"
        ));
        let git = diverged_feature().with_status("?? scratch.txt\n");
        let e =
            update_branch(&git, "origin", &pr("feature", None, 0), &branch("feature"), true, AGAIN)
                .unwrap_err();
        assert!(e.to_string().contains("untracked files"), "{e}");
        assert!(!git.command_lines().join("\n").contains("-B feature"), "nothing reset");
    }

    /// Bug this prevents: `-f` refusing an untracked file, or moving the branch with
    /// `checkout -B`, when the branch only lags the pull request's head: that is a fast-forward,
    /// which leaves untracked files alone, `-f` or not.
    #[test]
    fn force_fast_forwards_a_branch_that_only_lags() {
        let git = current_feature().with_status("?? scratch.txt\n");
        update_branch(&git, "origin", &pr("feature", None, 0), &branch("feature"), true, AGAIN)
            .unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains(
                "merge --ff-only --no-squash --no-autostash --no-overwrite-ignore fresh^{commit}"
            ),
            "{lines}"
        );
        assert!(!lines.contains("-B feature"), "{lines}");
    }

    /// Bug this prevents: a refusal's "run it again" dropping the `-b`, `--detach` or `-f` the
    /// command was typed with, so the retry checked out another branch, or refused again.
    #[test]
    fn the_retry_carries_the_flags_typed() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let parse = |argv: &[&str]| <Harness as clap::Parser>::try_parse_from(argv).unwrap().args;
        let globals = GlobalOpts { host: Some("h".parse().unwrap()), ..GlobalOpts::default() };
        let slug = RepoSlug::new("o", "r");
        let reach = support::Reach::of(&globals);
        let said = |argv: &[&str]| retry(&parse(argv), 5, &reach, &slug).to_string();
        assert_eq!(said(&["x", "5"]), "fjo pr checkout 5 --host h -R o/r");
        assert_eq!(
            said(&["x", "5", "-b", "my work", "-f"]),
            "fjo pr checkout 5 --host h -R o/r -b 'my work' -f"
        );
        assert_eq!(said(&["x", "5", "--detach"]), "fjo pr checkout 5 --host h -R o/r --detach");
    }

    /// Bug this prevents: `pr checkout 42 --worktree ../review` switching this checkout to the
    /// pull request's branch first, then adding the worktree: the point of `--worktree` is to
    /// leave this checkout as it is. The branch's ref is updated and the worktree made from it;
    /// nothing here is checked out.
    #[test]
    fn a_worktree_checkout_leaves_this_checkout_alone() {
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}");
        let placed = into_worktree(
            &git,
            "origin",
            &pr("feature", None, 0),
            &branch("feature"),
            false,
            AGAIN,
            "../review",
        )
        .unwrap();
        assert_eq!(placed, Placed::Branch);
        let lines = git.command_lines();
        // On the branch, not detached at its tip: the branch is free, and the push configuration
        // `track` writes is for the branch the worktree is on.
        assert!(lines.iter().any(|l| l == "worktree add ../review feature"), "{lines:?}");
        assert!(!lines.iter().any(|l| l.starts_with("checkout")), "{lines:?}");
    }

    /// Bug this prevents: `--worktree` at a path already taken moving the branch to the pull
    /// request's head and only then failing in `git worktree add`. A path that is there and not
    /// an empty directory is refused before anything moves; a `worktree add` that fails anyway
    /// says the branch moved, and how to put it back.
    #[test]
    fn a_worktree_path_already_taken_moves_nothing() {
        let taken = tempfile::tempdir().unwrap();
        std::fs::write(taken.path().join("file"), "x").unwrap();
        let path = taken.path().to_str().unwrap();
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}");
        let e = into_worktree(
            &git,
            "origin",
            &pr("feature", None, 0),
            &branch("feature"),
            false,
            AGAIN,
            path,
        )
        .expect_err("taken");
        assert!(e.to_string().contains("already"), "{e}");
        assert!(
            !git.command_lines()
                .iter()
                .any(|l| l.starts_with("update-ref") || l.starts_with("fetch")),
            "{:?}",
            git.command_lines()
        );

        let refused = forgejo_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_local_branch("feature", "0ld", None)
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}")
            .with_ancestor("refs/heads/feature", "fresh^{commit}")
            .with_response(forgejo_core::context::git::GitOutput::success()) // fetch
            .with_response(forgejo_core::context::git::GitOutput::success()) // update-ref
            .with_response(forgejo_core::context::git::GitOutput::failure(
                128,
                "fatal: could not create",
            ));
        let e = into_worktree(
            &refused,
            "origin",
            &pr("feature", None, 0),
            &branch("feature"),
            false,
            AGAIN,
            "../new",
        )
        .expect_err("worktree add failed");
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(said.contains("git update-ref refs/heads/feature 0ld"), "{said}");
    }

    /// The same when the branch is checked out in another worktree of this clone: git would
    /// refuse a second checkout of it, and moving its ref would move that worktree.
    #[test]
    fn a_worktree_of_a_branch_checked_out_elsewhere_is_detached_at_the_head() {
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_worktree_branch("feature")
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}");
        let placed = into_worktree(
            &git,
            "origin",
            &pr("feature", None, 0),
            &branch("feature"),
            false,
            AGAIN,
            "../review",
        )
        .unwrap();
        assert_eq!(placed, Placed::Detached("/fake/feature".into()));
        let lines = git.command_lines();
        assert!(
            lines.iter().any(|l| l == "worktree add --detach ../review fresh^{commit}"),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.starts_with("fetch") && l.contains(":feature")),
            "{lines:?}"
        );
    }

    /// Bug this prevents: "because feature is checked out in a work tree already", when a
    /// rebase or bisect in some worktree was what held it, and with no word of which worktree.
    /// The note covers all three and names the worktree.
    #[test]
    fn a_detached_worktree_says_where_the_branch_is_in_use() {
        let said = placed_note(42, "../review", "feature", &Placed::Detached("/w/one".into()));
        assert!(said.contains("detached at the pull request's head"), "{said}");
        assert!(said.contains("feature is in use in the worktree at /w/one"), "{said}");
        assert!(said.contains("checked out, or held by a rebase or bisect"), "{said}");
        assert_eq!(
            placed_note(42, "../review", "feature", &Placed::Branch),
            "worktree for #42 at ../review"
        );
    }

    /// Bug this prevents: `pr checkout 42 --worktree ../review` on the pull request's own branch
    /// fast-forwarding (or with `-f`, resetting) this checkout, or refusing over the edits in it.
    /// This checkout is left alone, edits and all: the worktree is made at the pull request's
    /// head, detached, because the branch is checked out here.
    #[test]
    fn a_worktree_of_the_branch_checked_out_here_is_detached_at_the_head() {
        for force in [false, true] {
            let git = current_feature().with_status(" M f.txt\n");
            let placed = into_worktree(
                &git,
                "origin",
                &pr("feature", None, 0),
                &branch("feature"),
                force,
                AGAIN,
                "../review",
            )
            .unwrap();
            assert!(matches!(placed, Placed::Detached(_)), "{placed:?}");
            let lines = git.command_lines();
            assert!(
                lines.iter().any(|l| l == "worktree add --detach ../review fresh^{commit}"),
                "{lines:?}"
            );
            assert!(
                !lines.iter().any(|l| l.starts_with("checkout") || l.starts_with("merge")),
                "this checkout is not moved: {lines:?}"
            );
        }
    }

    /// Bug this prevents: a head branch that the server calls `-f` checked out as `git checkout -f`,
    /// which threw the uncommitted work away and exited 0. With git itself, here and in a
    /// worktree.
    #[test]
    fn a_head_branch_called_like_an_option_costs_no_work() {
        use forgejo_core::context::git::GitCli;
        let dir = tempfile::tempdir().unwrap();
        let (up, here) = (dir.path().join("up"), dir.path().join("here"));
        std::fs::create_dir(&up).unwrap();
        git_in(&up, &["init", "-q", "-b", "main"]);
        std::fs::write(up.join("a"), "1\n").unwrap();
        git_in(&up, &["add", "."]);
        git_in(&up, &["commit", "-qm", "one"]);
        for name in ["refs/heads/-f", "refs/pull/42/head"] {
            git_in(&up, &["update-ref", name, "HEAD"]);
        }
        git_in(dir.path(), &["clone", "-q", up.to_str().unwrap(), "here"]);
        std::fs::write(here.join("a"), "mine\n").unwrap();
        let git = GitCli::in_dir(&here);
        for (words, name) in [(&["fjo"][..], "pr/42"), (&["fjo", "-b", "x"][..], "x")] {
            let p = pr("-f", Some("them/proj"), 0);
            let branch = local_branch(&FakeGit::repo(), &args(words), &base(), &p).unwrap();
            assert_eq!(branch.as_str(), name);
            update_branch(&git, "origin", &p, &branch, false, AGAIN).unwrap();
            place(&testing_term(), &git, "origin", &base(), &p, &branch, None).unwrap();
            assert_eq!(git.current_branch().unwrap().as_deref(), Some(name));
            assert_eq!(std::fs::read_to_string(here.join("a")).unwrap(), "mine\n");
        }
        for typed in ["-f", "@{-1}", "HEAD"] {
            let e = local_branch(
                &FakeGit::repo(),
                &args(&["fjo", &format!("-b{typed}")]),
                &base(),
                &pr("x", None, 0),
            );
            assert_eq!(e.unwrap_err().exit_code(), 2, "{typed}");
        }
    }
}
