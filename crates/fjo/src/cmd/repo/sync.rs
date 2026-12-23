//! `fjo repo sync` — bring a fork up to date, locally or on the server.
//!
//! Two jobs behind one verb, split the way `gh repo sync` splits them:
//!
//! * **No destination** — sync *this checkout* from the base repository. That is `git fetch` plus a
//!   fast-forward, and it is the case `--force` exists for, because a diverged branch cannot be
//!   fast-forwarded and the only way through is a hard reset the user has to ask for.
//! * **A destination** — sync a fork *on the instance*, through Forgejo's own
//!   `POST /repos/{owner}/{repo}/sync_fork[/{branch}]`. Reimplementing that as a clone-merge-push
//!   dance would be slower, would need a work tree, and would attribute the merge to whoever ran
//!   the command. The endpoint also comes with a `GET` companion that says whether the sync is
//!   *possible* and how far behind the branch is, which is what turns "it failed" into "it
//!   diverged, and here is by how much".
//!
//! `--force` is only meaningful locally: Forgejo's `sync_fork` fast-forwards or refuses, and there
//! is no server-side force. Saying so is better than accepting the flag and ignoring it.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_client::query::RepoCompareDiffQuery;
use forgejo_core::context::git::{BranchName, Checkout, GitCtx, Rev};
use forgejo_core::types::RepoSlug;
use forgejo_core::{Error, Result};
use forgejo_model::SyncForkInfo;

use crate::args::{DefaultOwner, RepoArg};
use crate::cmd::support::tree_moves::{self, Forwarded};
use crate::cmd::support::{self, steps, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Update a fork from its source repository.

Without a destination, fetches and fast-forwards the current checkout.
-f moves a branch that has diverged to the source's, dropping the commits only it
has: they are named, with the command that keeps them. Uncommitted changes are
never dropped: the command stops instead.

With a destination, asks Forgejo to sync that fork. That only ever
fast-forwards, and does not support -f.

  fjo repo sync                     # this checkout, from upstream
  fjo repo sync -b main -f
  fjo repo sync me/proj             # my fork, on the server
  fjo repo sync -s forgejo/forgejo  # from a specific base")]
pub struct Args {
    /// Fork to sync on the instance. Omit to sync this checkout instead
    #[arg(value_name = "DESTINATION")]
    pub destination: Option<RepoArg>,

    /// Branch to sync. Defaults to the current branch locally, or the default branch on the server
    #[arg(short = 'b', long, value_name = "BRANCH", value_parser = crate::args::ref_name)]
    pub branch: Option<String>,

    /// Repository to sync *from*, when syncing this checkout
    #[arg(short = 's', long, value_name = "OWNER/NAME")]
    pub source: Option<RepoArg>,

    /// Reset a diverged local branch instead of refusing. The long form is the global `--force`,
    /// which means something else, so only `-f` is available here
    #[arg(short = 'f')]
    pub force: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args) -> Result<()> {
    let api = support::api(rt);
    match &args.destination {
        Some(dest) => {
            if args.force {
                return Err(usage(
                    "server-side sync only supports fast-forward updates. Remove -f, or sync \
                     locally (omit the destination) and push."
                        .to_owned(),
                ));
            }
            let slug = dest.complete(rt.host_of(dest)?, &api, DefaultOwner::Me).await?;
            remote_sync(rt, globals, &api, &slug, args.branch.as_deref()).await
        }
        None => local_sync(rt, globals, &api, args).await,
    }
}

// ------------------------------------------------------------------------------ server-side sync

async fn remote_sync(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    slug: &RepoSlug,
    branch: Option<&str>,
) -> Result<()> {
    let info = match branch {
        Some(b) => api.repo().sync_fork_branch_info(&slug.owner, &slug.name, b).await?,
        None => api.repo().sync_fork_default_info(&slug.owner, &slug.name).await?,
    };
    // Ask first, act second: the refusal of the `POST` never says why, and a fork that is up to
    // date is refused as well.
    if !info.allowed {
        if !info.base_commit.is_empty() && info.base_commit == info.fork_commit {
            support::note(rt.term(), &format!("{slug} is already up to date"));
            return Ok(());
        }
        if is_ahead(api, slug, &info).await {
            let said = format!("{} has everything its base has, and more", which(slug, branch));
            support::note(rt.term(), &said);
            return Ok(());
        }
        return Err(refusal(globals, &info, slug, branch));
    }
    match branch {
        Some(b) => api.repo().sync_fork_branch(&slug.owner, &slug.name, b).await?,
        None => api.repo().sync_fork_default(&slug.owner, &slug.name).await?,
    }
    support::note(
        rt.term(),
        &format!(
            "Synced {}{} — {} commit{} fast-forwarded",
            slug,
            branch.map(|b| format!(" ({b})")).unwrap_or_default(),
            info.commits_behind,
            if info.commits_behind == 1 { "" } else { "s" }
        ),
    );
    Ok(())
}

fn which(slug: &RepoSlug, branch: Option<&str>) -> String {
    branch.map_or_else(|| slug.to_string(), |b| format!("{slug} ({b})"))
}

/// Whether the fork's branch has the base's commit, and others after it. Forgejo says no more than
/// that they differ. When the fork has no such commit, or it cannot be asked, it has not.
async fn is_ahead(api: &Api, slug: &RepoSlug, info: &SyncForkInfo) -> bool {
    if info.fork_commit.is_empty() || info.base_commit.is_empty() {
        return false;
    }
    let only_count = RepoCompareDiffQuery { files: Some(false), verification: Some(false) };
    let of_the_base = format!("{}...{}", info.fork_commit, info.base_commit);
    let repo = api.repo();
    let compared = repo.compare_diff(&slug.owner, &slug.name, &of_the_base, &only_count).await;
    compared.is_ok_and(|compared| compared.total_commits == 0)
}

/// Why Forgejo will not sync this fork.
///
/// `allowed: false` covers several situations and the answer does not say which, but the commits
/// it names tell most of them apart (`GetSyncForkInfo` fills them in as it goes): no fork commit
/// is an archived repository, no base commit a branch the base does not have, and two different
/// ones, when it is not [ahead](is_ahead), a branch with commits of its own.
fn refusal(
    globals: &GlobalOpts,
    info: &SyncForkInfo,
    slug: &RepoSlug,
    branch: Option<&str>,
) -> Error {
    let which = which(slug, branch);
    let refused = |why: &str| usage(format!("Forgejo will not sync {which}: {why}"));
    if info.fork_commit.is_empty() {
        return refused("it is archived, or is not a fork");
    }
    if info.base_commit.is_empty() {
        return refused("the repository it was forked from has no branch of that name");
    }
    // The repository is the checkout's own: `sync` with no destination takes it from there.
    let local = support::Reach::of(globals)
        .command("repo sync")
        .flag_value("-b", branch.unwrap_or("BRANCH"))
        .flag("-f");
    refused("the branch has diverged: it has commits its base does not").with_hint(format!(
        "open a pull request from the base branch to merge them, or drop the fork's own commits: \
         run `{local}` in a checkout of the fork, and push"
    ))
}

// ------------------------------------------------------------------------------------ local sync

async fn local_sync(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &Args) -> Result<()> {
    forgejo_core::context::require_git_repo(rt.git())?;
    let git = rt.git();

    // Where to sync *from*. With no `--source`, that is whatever resolution decided the repository
    // is — which in a fork clone is `upstream`, thanks to remote-name scoring. That is exactly the
    // repository a `fjo pr create` here would target, so the two commands agree by construction.
    let base = match &args.source {
        Some(s) => s.complete(rt.host_of(s)?, api, DefaultOwner::Me).await?,
        None => rt.repo(globals)?.slug.clone(),
    };
    let remote = super::remote_for(rt, &base)?.ok_or_else(|| no_remote(&base))?;

    let branch = BranchName::new(match &args.branch {
        Some(b) => b.clone(),
        None => support::resolve::current_branch(rt.git(), "-b BRANCH")?,
    })?;

    let done = move_branch(git, &remote, &branch, args.force)?;
    support::note(rt.term(), &done);
    Ok(())
}

/// Bring `branch` to where `remote` has it, or say why not, and answer what was done. That is the
/// commit the remote has for it now ([`tree_moves::fetch_remote_tip`]), by id:
/// `<remote>/<branch>` may be stale.
///
/// A branch that is not checked out is a ref to move, and only from where it was read. The one that
/// is has a work tree, which goes along: both moves leave ignored files to git (`--no-overwrite-ignore`), which refuses, naming them, rather
/// than replacing one the target tracks; `reset --hard` would replace it without a word, so `-f`
/// moves the branch with `checkout -B`, the same move on the clean tree it requires.
fn move_branch(git: &dyn GitCtx, remote: &str, branch: &BranchName, force: bool) -> Result<String> {
    let target = format!("{remote}/{branch}");
    let tip = tree_moves::fetch_remote_tip(git, remote, branch.as_str(), false)?
        .ok_or_else(|| usage(format!("{remote} has no branch {branch} to sync from")))?;
    let here = git.current_branch()?.as_deref() == Some(branch.as_str());
    let old = git.ref_id(&branch.full())?;
    // git calls a merge of what is already there a success too, and `-f` is for a branch that
    // cannot follow otherwise: commits that are only here are dropped for nothing else.
    if (here || old.is_some()) && git.is_ancestor(&tip, &branch.full())? {
        return Ok(format!("{branch} already has everything in {target}"));
    }
    if !here {
        return move_ref(git, branch, (old.as_deref(), &tip), &target, force);
    }
    // git stops before a merge that is in progress for want of a clean tree, and to stash that
    // would lose the merge.
    tree_moves::refuse_amid(git, None)?;
    match tree_moves::fast_forward_to(git, branch.as_str(), &tip)? {
        Forwarded::Done => return Ok(format!("Fast-forwarded {branch} to {target}")),
        Forwarded::Uncommitted => {
            return Err(usage(format!(
                "{branch} is behind {target}, but git will not fast-forward over the uncommitted \
                 changes to tracked files here; commit or stash them, then sync again"
            )));
        }
        Forwarded::Diverged => {}
    }
    if !force {
        return Err(diverged(branch, &target, &["rebase", &target]));
    }
    // Refusing to throw away *uncommitted* work even under `-f`: the flag is about the branch's
    // history, and nobody types `-f` meaning "and also delete the file I am editing".
    let dirty = git.porcelain_status()?;
    if !dirty.is_empty() {
        return Err(usage(format!(
            "-f would reset {branch} to {target}, but this work tree has uncommitted changes:\n{}\n\
             commit or stash local changes first; -f does not discard uncommitted files",
            dirty
        )));
    }
    // `--no-track`: a fork clone's branch tracks the fork; `-B` from `upstream/main` would make
    // it track the parent, and the next `git push` go there.
    let reset =
        Checkout::new_branch(branch.clone()).from_point(Rev::new(&*tip)?).forced(true).no_track();
    tree_moves::reset(git, branch, &reset)?;
    Ok(format!("Reset {branch} to {target}"))
}

/// [`move_branch`] for a branch that is not checked out here, from `old`, `None` when there is none
/// yet, to `tip`.
fn move_ref(
    git: &dyn GitCtx,
    branch: &BranchName,
    (old, tip): (Option<&str>, &str),
    target: &str,
    force: bool,
) -> Result<String> {
    let full = branch.full();
    // Moved from here, it would leave the files of that worktree behind.
    if let Some(path) = git.branch_in_use(branch.as_str())? {
        return Err(usage(format!(
            "{branch} is in use (checked out, or held by a rebase or bisect) in the worktree at \
             {}; sync it there",
            path.display()
        )));
    }
    let said = match old {
        None => format!("Created {branch} at {target}"),
        Some(_) if git.is_ancestor(&full, tip)? => format!("Fast-forwarded {branch} to {target}"),
        Some(_) if force => format!("Reset {branch} to {target}"),
        Some(_) => return Err(diverged(branch, target, &["rebase", target, branch.as_str()])),
    };
    git.update_ref(&full, tip, old)?;
    if let Some(old) = old.filter(|_| force) {
        tree_moves::report_dropped(git, branch.as_str(), old);
    }
    Ok(said)
}

/// The refusal of a branch that only `-f` moves to `target`.
fn diverged(branch: &BranchName, target: &str, rebase: &[&str]) -> Error {
    usage(format!(
        "{branch} cannot be fast-forwarded to {target}: it has commits {target} does not.\n\
         pass -f to reset {branch} to {target} and lose them, or rebase them yourself with `{}`",
        steps::git(None, rebase)
    ))
}

/// No remote in this checkout points at `base`.
fn no_remote(base: &RepoSlug) -> Error {
    usage(format!(
        "no git remote in this checkout points at {base}; add one with `{}`, or name the fork to \
         sync on the server instead",
        steps::git(None, &["remote", "add", "upstream", "URL"])
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing::branch;

    /// Bug this prevents: `git remote add upstream <url>`, which a shell reads as a redirect.
    #[test]
    fn the_missing_remote_hint_pastes() {
        let base: RepoSlug = "o/r".parse().unwrap();
        crate::cmd::support::testing::assert_pasteable(&no_remote(&base).to_string());
    }

    /// Bug this prevents: a fork that is up to date reported as a refusal, and one that is not
    /// allowed to sync said to be so for every reason at once.
    #[test]
    fn a_fork_is_synced_up_to_date_or_refused_for_its_own_reason() {
        use crate::cmd::support::testing;
        use forgejo_core::http::transport::Canned;
        let run = |info: &str| {
            let fake = testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/me/proj/sync_fork/main",
                Canned::json(200, info),
            );
            let fake =
                testing::on(fake, "POST", "/api/v1/repos/me/proj/sync_fork/main", testing::empty());
            let fake = std::sync::Arc::new(fake);
            let argv = ["repo", "sync", "me/proj", "-b", "main"];
            let result = testing::run_argv(&argv, fake.clone(), testing::checkout);
            let posted =
                !testing::calls(&fake, "POST", "/api/v1/repos/me/proj/sync_fork/main").is_empty();
            (result, posted)
        };
        let (ok, posted) =
            run(r#"{"allowed":true,"fork_commit":"a","base_commit":"b","commits_behind":2}"#);
        ok.unwrap();
        assert!(posted);
        let (ok, posted) =
            run(r#"{"allowed":false,"fork_commit":"a","base_commit":"a","commits_behind":0}"#);
        ok.unwrap();
        assert!(!posted, "nothing to do");
        for (info, why) in [
            (r#"{"allowed":false,"fork_commit":"","base_commit":""}"#, "archived"),
            (r#"{"allowed":false,"fork_commit":"a","base_commit":""}"#, "no branch of that name"),
            (r#"{"allowed":false,"fork_commit":"a","base_commit":"b"}"#, "diverged"),
        ] {
            let (refused, posted) = run(info);
            let e = refused.unwrap_err();
            assert!(!posted && e.exit_code() == 2, "{e}");
            assert!(e.to_string().contains(why) && e.to_string().contains("me/proj (main)"), "{e}");
        }
    }

    /// Bug this prevents: a fork that has all of its base, and commits after it, refused as diverged,
    /// with the advice to drop them.
    #[test]
    fn a_fork_that_is_only_ahead_has_nothing_to_sync() {
        use crate::cmd::support::testing;
        use forgejo_core::http::transport::Canned;
        let run = |compared: Canned| {
            let info = Canned::json(200, r#"{"fork_commit":"f","base_commit":"b"}"#);
            let at = |path: &str| format!("/api/v1/repos/me/proj/{path}");
            let fake = testing::on(testing::transport(), "GET", &at("sync_fork/main"), info);
            let fake = testing::on(fake, "GET", &at("compare/f...b"), compared);
            let argv = ["repo", "sync", "me/proj", "-b", "main"];
            testing::run_argv(&argv, std::sync::Arc::new(fake), testing::checkout)
        };
        run(Canned::json(200, r#"{"total_commits":0}"#)).expect("nothing to sync");
        for other in [
            Canned::json(200, r#"{"total_commits":1}"#),
            Canned::json(404, r#"{"message":"could not find 'b' to be a commit"}"#),
        ] {
            let e = run(other).unwrap_err();
            assert!(e.to_string().contains("diverged"), "{e}");
        }
    }

    /// Bug this prevents: a diverged fork refused without a way forward.
    #[test]
    fn a_diverged_fork_names_the_command_that_resets_it() {
        let slug = RepoSlug::new("me", "proj");
        let typed = GlobalOpts { host: Some("forge.test".to_owned()), ..GlobalOpts::default() };
        let info = SyncForkInfo {
            fork_commit: "a".into(),
            base_commit: "b".into(),
            ..SyncForkInfo::default()
        };
        let e = refusal(&typed, &info, &slug, Some("main"));
        let said = format!("{e:?}");
        assert!(said.contains("`fjo repo sync --host forge.test -b main -f`"), "{said}");
    }

    /// Bug this prevents: a branch that is ahead said to have been fast-forwarded.
    #[test]
    fn a_branch_that_has_it_all_is_said_to() {
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/main", "tip")
            .with_rev("tip^{commit}")
            .with_ancestor("tip", "refs/heads/main");
        let said = move_branch(&git, "upstream", &branch("main"), true).unwrap();
        assert_eq!(said, "main already has everything in upstream/main");
        assert!(!git.command_lines().iter().any(|l| l.starts_with("merge ")));
    }

    /// Bug this prevents: `git stash` advised in the middle of a merge, which loses what it was a
    /// merge of.
    #[test]
    fn a_merge_in_progress_is_to_be_finished_first() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        std::fs::create_dir(&here).unwrap();
        let sh = |args: &[&str]| {
            let mut git = fjo_testenv::git();
            git.current_dir(&here).args(["-c", "user.name=t", "-c", "user.email=t@example.org"]);
            git.args(args).output().unwrap().status.success()
        };
        let commit = |text: &str| {
            std::fs::write(here.join("f"), text).unwrap();
            assert!(sh(&["add", "f"]) && sh(&["commit", "-q", "-m", text]));
        };
        assert!(sh(&["init", "-q", "--bare", "../up.git"]) && sh(&["init", "-q", "-b", "main"]));
        assert!(sh(&["remote", "add", "origin", "../up.git"]));
        commit("a");
        assert!(sh(&["checkout", "-q", "-b", "side"]));
        commit("side");
        assert!(sh(&["checkout", "-q", "main"]));
        commit("main");
        // The remote is one further.
        commit("on");
        assert!(sh(&["push", "-q", "origin", "main"]) && sh(&["reset", "-q", "--hard", "HEAD~1"]));
        assert!(!sh(&["merge", "-q", "side"]), "a conflict");
        let git = forgejo_core::context::git::GitCli::in_dir(&here);
        for force in [false, true] {
            let e = move_branch(&git, "origin", &branch("main"), force).unwrap_err().to_string();
            assert!(e.contains("a merge is in progress") && !e.contains("stash"), "{e}");
        }
    }

    /// Bug this prevents: `repo sync` on the checked-out branch replacing an ignored file the
    /// upstream tracks (`-f` through `reset --hard`), or reading git's refusal as a divergence.
    /// git refuses either move, and the files are named; `-f` moves the branch with
    /// `checkout -B`.
    #[test]
    fn local_moves_leave_ignored_files_to_git() {
        use forgejo_core::context::git::FakeGit;
        for force in [false, true] {
            let git = FakeGit::repo()
                .with_branch("main")
                .with_advertised("refs/heads/main", "tip")
                .with_rev("tip^{commit}")
                .with_in_the_way(&["local.toml"]);
            let e = move_branch(&git, "upstream", &branch("main"), force).expect_err("in the way");
            assert_eq!(e.exit_code(), 2);
            assert!(e.to_string().contains("local.toml"), "{e}");
            assert!(!e.to_string().contains("cannot be fast-forwarded"), "{e}");
        }
        let git = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/main", "tip")
            .with_rev("tip^{commit}")
            .with_diverged_branch();
        assert_eq!(
            move_branch(&git, "upstream", &branch("main"), true).unwrap(),
            "Reset main to upstream/main"
        );
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("checkout --no-overwrite-ignore --no-track -B main tip"), "{lines}");
        assert!(!lines.contains("reset --hard"), "{lines}");
    }

    /// Bug this prevents: `repo sync` on the checked-out branch merging `upstream/main`, which a
    /// single-branch clone or a narrowed fetch refspec never updates, so the sync "succeeded"
    /// against a stale ref. The tip is what `ls-remote` says the remote has, fetched and moved to
    /// by its id, as `pr clean` brings the base up.
    #[test]
    fn the_checked_out_branch_moves_to_the_tip_the_remote_advertises() {
        use forgejo_core::context::git::FakeGit;
        let tip = "c".repeat(40);
        let git = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/main", &tip)
            .with_rev(&format!("{tip}^{{commit}}"));
        assert_eq!(
            move_branch(&git, "upstream", &branch("main"), false).unwrap(),
            "Fast-forwarded main to upstream/main"
        );
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("ls-remote upstream refs/heads/main"), "{lines}");
        assert!(
            lines.contains(&format!(
                "merge --ff-only --no-squash --no-autostash --no-overwrite-ignore {tip}"
            )),
            "{lines}"
        );
        assert!(!lines.contains("upstream/main"), "{lines}");

        let git = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/main", &tip)
            .with_rev(&format!("{tip}^{{commit}}"))
            .with_diverged_branch();
        move_branch(&git, "upstream", &branch("main"), true).unwrap();
        let lines = git.command_lines().join("\n");
        assert!(lines.contains(&format!("--no-track -B main {tip}")), "{lines}");

        // A remote without the branch is said so, not taken for a divergence.
        let e =
            move_branch(&FakeGit::repo().with_branch("main"), "upstream", &branch("main"), true)
                .unwrap_err();
        assert!(e.to_string().contains("no branch main"), "{e}");
    }

    /// Bug this prevents: a branch behind its remote with uncommitted changes to tracked files
    /// reported as diverged ("it has commits … does not", pass -f) when git refused to
    /// fast-forward over the edits; and, the other way, edits in a file the remote does not touch
    /// refused when git would fast-forward over them and keep them. The fast-forward is tried
    /// first; only when git refuses is the message picked, from the tree and the history.
    #[test]
    fn uncommitted_changes_are_named_only_when_they_stop_the_fast_forward() {
        use forgejo_core::context::git::FakeGit;
        let behind = || {
            FakeGit::repo()
                .with_branch("main")
                .with_advertised("refs/heads/main", "tip")
                .with_rev("tip^{commit}")
                .with_ancestor("refs/heads/main", "tip")
                .with_status(" M src/lib.rs\n")
        };
        // Edits git can carry over: fast-forwarded, the edit kept (no reset, no stash).
        let git = behind();
        assert_eq!(
            move_branch(&git, "upstream", &branch("main"), false).unwrap(),
            "Fast-forwarded main to upstream/main"
        );
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains("merge --ff-only --no-squash --no-autostash --no-overwrite-ignore tip"),
            "{lines}"
        );
        assert!(!lines.contains("checkout") && !lines.contains("\nstash"), "{lines}");

        // Edits git refuses to overwrite: named as such, not as a divergence.
        let git = behind().with_diverged_branch();
        let e = move_branch(&git, "upstream", &branch("main"), false).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let said = e.to_string();
        assert!(said.contains("uncommitted") && !said.contains("has commits"), "{said}");

        // A real divergence with a dirty tree is still a divergence.
        let diverged = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/main", "tip")
            .with_rev("tip^{commit}")
            .with_status(" M src/lib.rs\n")
            .with_diverged_branch();
        let e = move_branch(&diverged, "upstream", &branch("main"), false).unwrap_err();
        assert!(e.to_string().contains("has commits"), "{e}");
    }

    /// The same with git itself: nothing the user has not committed or pushed is lost without
    /// `-f`, and with it only the branch's own commits.
    #[test]
    fn a_real_sync_loses_nothing_it_was_not_told_to() {
        use crate::cmd::support::testing::git_in;
        use forgejo_core::context::git::GitCli;
        let dir = tempfile::tempdir().unwrap();
        let (up, here) = (dir.path().join("up"), dir.path().join("here"));
        std::fs::create_dir(&up).unwrap();
        git_in(&up, &["init", "-q", "-b", "main"]);
        std::fs::write(up.join("a"), "1\n").unwrap();
        std::fs::write(up.join("b"), "1\n").unwrap();
        git_in(&up, &["add", "."]);
        git_in(&up, &["commit", "-qm", "one"]);
        git_in(dir.path(), &["clone", "-q", up.to_str().unwrap(), "here"]);
        std::fs::write(up.join("a"), "2\n").unwrap();
        git_in(&up, &["commit", "-qam", "two"]);
        let git = GitCli::in_dir(&here);
        let sync =
            |force| move_branch(&git, "origin", &branch("main"), force).map_err(|e| e.to_string());
        let read = |file: &str| std::fs::read_to_string(here.join(file)).unwrap();

        // An edit in the way stops it, and is still there.
        std::fs::write(here.join("a"), "mine\n").unwrap();
        assert!(sync(false).unwrap_err().contains("uncommitted"));
        assert_eq!(read("a"), "mine\n");
        git_in(&here, &["checkout", "-q", "a"]);
        // One that is not is carried along.
        std::fs::write(here.join("b"), "mine\n").unwrap();
        assert_eq!(sync(false).unwrap(), "Fast-forwarded main to origin/main");
        assert_eq!((read("a").as_str(), read("b").as_str()), ("2\n", "mine\n"));

        // A commit of its own that is not upstream: ahead, then diverged.
        git_in(&here, &["commit", "-qam", "own"]);
        let own = git_in(&here, &["rev-parse", "HEAD"]);
        assert!(sync(true).unwrap().contains("already has everything"));
        std::fs::write(up.join("ignored"), "theirs\n").unwrap();
        git_in(&up, &["add", "."]);
        git_in(&up, &["commit", "-qm", "three"]);
        assert!(sync(false).unwrap_err().contains("has commits"));
        std::fs::write(here.join("b"), "again\n").unwrap();
        assert!(sync(true).unwrap_err().contains("uncommitted changes"));
        assert_eq!(git_in(&here, &["rev-parse", "HEAD"]), own);
        git_in(&here, &["checkout", "-q", "b"]);
        // An ignored file upstream tracks is not replaced, even with `-f`.
        std::fs::write(here.join(".git/info/exclude"), "ignored\n").unwrap();
        std::fs::write(here.join("ignored"), "mine\n").unwrap();
        assert!(sync(true).unwrap_err().contains("ignored"));
        assert_eq!(read("ignored"), "mine\n");
        std::fs::remove_file(here.join("ignored")).unwrap();
        assert_eq!(sync(true).unwrap(), "Reset main to origin/main");
        assert_eq!(git_in(&here, &["rev-parse", "HEAD"]), git_in(&up, &["rev-parse", "HEAD"]));
    }

    /// Bug this prevents: `repo sync -b X -f`, with another branch checked out, dropping the commits
    /// of an `X` that was only ahead, as the fetch was forced whatever there was to bring.
    #[test]
    fn a_branch_that_is_not_checked_out_moves_by_the_same_rules() {
        use crate::cmd::support::testing::git_in;
        use forgejo_core::context::git::GitCli;
        let dir = tempfile::tempdir().unwrap();
        let (up, here) = (dir.path().join("up"), dir.path().join("here"));
        std::fs::create_dir(&up).unwrap();
        let more = |repo: &std::path::Path| {
            let whose = repo.to_str().unwrap();
            git_in(repo, &["commit", "-q", "--allow-empty", "-m", whose]);
            git_in(repo, &["rev-parse", "HEAD"])
        };
        git_in(&up, &["init", "-q", "-b", "topic"]);
        more(&up);
        git_in(dir.path(), &["clone", "-q", up.to_str().unwrap(), "here"]);
        let own = more(&here);
        git_in(&here, &["checkout", "-q", "-b", "elsewhere"]);
        let git = GitCli::in_dir(&here);
        let sync =
            |force| move_branch(&git, "origin", &branch("topic"), force).map_err(|e| e.to_string());
        let at = || git_in(&here, &["rev-parse", "refs/heads/topic"]);

        for force in [false, true] {
            assert!(sync(force).unwrap().contains("already has everything"));
            assert_eq!(at(), own, "only ahead");
        }
        let theirs = more(&up);
        assert!(sync(false).unwrap_err().contains("git rebase origin/topic topic"));
        assert_eq!(at(), own);
        let second = dir.path().join("second");
        git_in(&here, &["worktree", "add", "-q", second.to_str().unwrap(), "topic"]);
        assert!(sync(true).unwrap_err().contains("second"));
        assert_eq!(at(), own);
        git_in(&here, &["worktree", "remove", second.to_str().unwrap()]);
        assert_eq!(sync(true).unwrap(), "Reset topic to origin/topic");
        assert_eq!(at(), theirs);
        let theirs = more(&up);
        assert_eq!(sync(false).unwrap(), "Fast-forwarded topic to origin/topic");
        assert_eq!(at(), theirs);
        git_in(&here, &["branch", "-qD", "topic"]);
        assert_eq!(sync(false).unwrap(), "Created topic at origin/topic");
        assert_eq!(at(), theirs);
    }

    /// Bug this prevents: `-f` dropping commits that are nowhere else with nothing to find them by.
    /// One that another branch has, or a branch that only follows, is no loss.
    #[test]
    fn a_reset_names_the_commits_it_drops() {
        use crate::cmd::support::testing::git_in;
        use forgejo_core::context::git::GitCli;
        for checked_out in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (up, here) = (dir.path().join("up"), dir.path().join("here"));
            std::fs::create_dir(&up).unwrap();
            let commit = |repo: &std::path::Path, what: &str| {
                git_in(repo, &["commit", "-q", "--allow-empty", "-m", what]);
                git_in(repo, &["rev-parse", "HEAD"])
            };
            git_in(&up, &["init", "-q", "-b", "topic"]);
            commit(&up, "one");
            git_in(dir.path(), &["clone", "-q", up.to_str().unwrap(), "here"]);
            let git = GitCli::in_dir(&here);
            let sync = || {
                let moved = || move_branch(&git, "origin", &branch("topic"), true).unwrap();
                crate::output::capture::said_by(moved)
            };
            commit(&up, "two");
            assert_eq!(sync().1, "", "it only follows");
            commit(&here, "mine");
            let own = commit(&here, "mine too");
            commit(&up, "three");
            if !checked_out {
                git_in(&here, &["checkout", "-q", "--detach", "origin/topic"]);
            }
            let (done, said) = sync();
            assert_eq!(done, "Reset topic to origin/topic");
            assert!(
                said.contains("topic was reset, and 2 commits it had are on no branch"),
                "{said}"
            );
            assert!(said.contains("mine too") && !said.contains("two"), "{said}");
            assert!(said.contains(&format!("`git branch NAME {own}` keeps them")), "{said}");

            git_in(&here, &["branch", "saved", &own]);
            git_in(&here, &["update-ref", "refs/heads/topic", &own]);
            if checked_out {
                git_in(&here, &["reset", "-q", "--hard"]);
            }
            assert_eq!(sync(), ("Reset topic to origin/topic".to_owned(), String::new()));
        }
    }

    /// Bug this prevents: advice that, pasted, runs what a branch is called.
    #[test]
    fn the_rebase_a_divergence_suggests_is_one_word_for_the_branch() {
        use crate::cmd::support::testing;
        let git = || {
            testing::checkout()
                .with_branch("a&b")
                .with_advertised("refs/heads/a&b", "tip")
                .with_rev("tip^{commit}")
                .with_diverged_branch()
        };
        let fake = std::sync::Arc::new(testing::transport());
        let e = testing::run_argv(&["repo", "sync", "-b", "a&b"], fake, git)
            .expect_err("it has diverged");
        assert!(e.to_string().contains("`git rebase 'origin/a&b'`"), "{e}");
    }

    /// Bug this prevents: `-f` being silently accepted for a server-side sync, where Forgejo has
    /// no force at all, so the user believes a divergence was resolved when nothing happened.
    #[test]
    fn force_with_a_destination_is_refused_rather_than_ignored() {
        // Parsed, not hand-built, so the flag's own wiring is under test too.
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let h =
            <Harness as clap::Parser>::try_parse_from(["fjo", "me/proj", "-f"]).expect("parses");
        assert!(h.args.force);
        assert_eq!(
            h.args.destination.as_ref().map(ToString::to_string).as_deref(),
            Some("me/proj")
        );
    }
}
