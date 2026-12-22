//! What a merged pull request left on its base branch, as the commits to cherry-pick.

use forgejo_core::Result;
use forgejo_core::context::git::{GitCtx, Rev};

use crate::cmd::support::usage;

/// A commit, with what a rebase keeps of it and a squash does not.
struct Commit {
    id: String,
    /// The author, and when they wrote it.
    author: String,
    subject: String,
}

/// Oldest first, the commits that the merge of a pull request left on the base branch, where it
/// ends at `merge`. `head` is what was merged, which started from `merge_base`.
///
/// Forgejo says neither which style it merged with nor which commits it made. A merge commit names
/// them itself. A fast-forward leaves the pull request's own. A squash and a rebase look alike when
/// there is one commit, and that is the one; with more, a rebase is known by the authors, dates and
/// subjects it kept.
///
/// Merges of the base into the head are left out: picking one takes what the base brought too.
pub fn landed(git: &dyn GitCtx, merge: &str, merge_base: &str, head: &str) -> Result<Vec<String>> {
    // It would answer with those it has, and nothing says that there are more.
    if git.stdout_of(&["rev-parse", "--is-shallow-repository"])? == "true" {
        return Err(usage(
            "this clone is shallow, so it may not have all commits of the pull request; fetch the \
             rest with `git fetch --unshallow`",
        ));
    }
    // The server's word for all three.
    for commit in [merge, head, merge_base].into_iter().filter(|c| !c.is_empty()) {
        Rev::new(commit)?;
    }
    let ids = |commits: Vec<Commit>| commits.into_iter().map(|c| c.id).collect::<Vec<_>>();
    let parents = git.stdout_of(&["rev-list", "--parents", "--max-count=1", merge, "--"])?;
    let parents: Vec<&str> = parents.split_whitespace().skip(1).collect();
    if let [base, _] = parents[..]
        && merge != head
        && base != head
    {
        // The second parent is the head, or for `rebase-merge` what that was rebased to.
        let merged = ids(commits(git, &[&format!("{merge}^1..{merge}^2")])?);
        return if merged.is_empty() { Err(unclear(merge)) } else { Ok(merged) };
    }
    let found;
    let merge_base = if merge_base.is_empty() && merge != head {
        let out = git.try_run(&["merge-base", &format!("{merge}^"), head])?;
        found = out.stdout.trim().to_owned();
        &found
    } else {
        merge_base
    };
    if merge_base.is_empty() {
        return Err(unclear(merge));
    }
    let pulled = commits(git, &[&format!("{merge_base}..{head}")])?;
    if merge == head {
        return if pulled.is_empty() { Err(unclear(merge)) } else { Ok(ids(pulled)) };
    }
    if parents.len() > 1 {
        return Err(unclear(merge));
    }
    if pulled.len() < 2 {
        return Ok(vec![merge.to_owned()]);
    }
    // No more than that can be the pull request's, and none from before it started.
    let max = format!("--max-count={}", pulled.len());
    let on_base = commits(git, &["--first-parent", &max, merge, &format!("^{merge_base}")])?;
    // Both from the newest back. A rebase drops a commit whose change the base has already, so
    // the base may lack some; the first of its commits that is none of these is from before.
    let mut rebased = Vec::new();
    let mut left = pulled.as_slice();
    for commit in on_base.iter().rev() {
        // Forgejo gives the last one another message where the repository has a template for it.
        let same = |other: &Commit| {
            other.author == commit.author && (other.subject == commit.subject || commit.id == merge)
        };
        let Some(at) = left.iter().rposition(same) else { break };
        left = &left[..at];
        rebased.push(commit.id.clone());
    }
    if rebased.is_empty() {
        return Ok(vec![merge.to_owned()]);
    }
    rebased.reverse();
    Ok(rebased)
}

fn unclear(merge: &str) -> forgejo_core::Error {
    usage(format!(
        "which commits landed with {merge} cannot be told; pick them yourself with \
         `git cherry-pick -x`"
    ))
}

/// The commits `range` selects but for merges, oldest first.
fn commits(git: &dyn GitCtx, range: &[&str]) -> Result<Vec<Commit>> {
    let mut argv = vec!["rev-list", "--reverse", "--no-merges", "--format=%an <%ae> %at%n%s"];
    argv.extend_from_slice(range);
    argv.push("--");
    let out = git.stdout_of(&argv).map_err(|e| {
        e.with_hint(
            "in a shallow clone, `git fetch --unshallow` fetches the commits it is short of",
        )
    })?;
    let lines: Vec<&str> = out.lines().collect();
    let commit = |of: &[&str]| {
        let line = |n: usize| of.get(n).copied().unwrap_or_default().to_owned();
        Commit { id: line(0).replacen("commit ", "", 1), author: line(1), subject: line(2) }
    };
    Ok(lines.chunks(3).map(commit).collect())
}
