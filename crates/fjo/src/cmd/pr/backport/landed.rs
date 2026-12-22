//! What a merged pull request left on its base branch, as the commits to cherry-pick.

use forgejo_core::Result;
use forgejo_core::context::git::{GitCtx, Rev};

use crate::cmd::support::usage;

/// What is to be backported.
#[derive(Debug, Default)]
pub struct Landed {
    /// Oldest first.
    pub picks: Vec<String>,
    /// The merges among the commits that landed. They are left out: picking one takes what the
    /// branch it merged brought too.
    pub merges: Vec<Merge>,
}

/// A merge commit.
#[derive(Debug, PartialEq, Eq)]
pub struct Merge {
    /// Its short id and subject.
    pub name: String,
    /// The files in which it is not what git makes of its parents: conflicts resolved by hand, and
    /// changes that somebody added.
    pub changes: Vec<String>,
}

impl Landed {
    /// The commits of `range` as they are.
    fn all_of(git: &dyn GitCtx, commits: Vec<Commit>, range: &str) -> Result<Self> {
        Ok(Self { picks: ids(commits), merges: merges(git, range)? })
    }

    /// What the backport lacks of the merges, as a warning, and that there were any, as a note.
    pub fn say_what_is_left_out(&self, of: &str, term: &crate::output::Term) {
        let changed: Vec<&Merge> = self.merges.iter().filter(|m| !m.changes.is_empty()).collect();
        if !changed.is_empty() {
            let list = changed.iter().map(|m| format!("\n  {}: {}", m.name, m.changes.join(", ")));
            super::support::warn(&format!(
                "{of} has changes in merge commits, which are not backported; make them again where \
                 the backport needs them:{}",
                list.collect::<String>()
            ));
        } else if !self.merges.is_empty() {
            let said = match self.merges.len() {
                1 => "a merge commit".to_owned(),
                n => format!("{n} merge commits"),
            };
            super::support::note(term, &format!("{said} in {of} left out"));
        }
    }
}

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
pub fn landed(git: &dyn GitCtx, merge: &str, merge_base: &str, head: &str) -> Result<Landed> {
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
    // A squash has the changes of the merges in it, and a rebase left them out before.
    let only = |picks: Vec<String>| Landed { picks, ..Landed::default() };
    let parents = git.stdout_of(&["rev-list", "--parents", "--max-count=1", merge, "--"])?;
    let parents: Vec<&str> = parents.split_whitespace().skip(1).collect();
    if let [base, _] = parents[..]
        && merge != head
        && base != head
    {
        // The second parent is the head, or for `rebase-merge` what that was rebased to.
        let range = format!("{merge}^1..{merge}^2");
        let merged = commits(git, &[&range])?;
        if merged.is_empty() {
            return Err(unclear(merge));
        }
        return Landed::all_of(git, merged, &range);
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
    let range = format!("{merge_base}..{head}");
    let pulled = commits(git, &[&range])?;
    if merge == head {
        if pulled.is_empty() {
            return Err(unclear(merge));
        }
        return Landed::all_of(git, pulled, &range);
    }
    if parents.len() > 1 {
        return Err(unclear(merge));
    }
    if pulled.len() < 2 {
        return Ok(only(vec![merge.to_owned()]));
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
        return Ok(only(vec![merge.to_owned()]));
    }
    rebased.reverse();
    Ok(only(rebased))
}

fn unclear(merge: &str) -> forgejo_core::Error {
    usage(format!(
        "which commits landed with {merge} cannot be told, so this one has to be backported by hand"
    ))
}

fn ids(commits: Vec<Commit>) -> Vec<String> {
    commits.into_iter().map(|c| c.id).collect()
}

/// The merges in `range`, oldest first.
fn merges(git: &dyn GitCtx, range: &str) -> Result<Vec<Merge>> {
    let argv = ["log", "--reverse", "--merges", "--format=%H %h %s", range, "--"];
    let list = git.stdout_of(&argv)?;
    let merge = |line: &str| {
        let (id, name) = line.split_once(' ').unwrap_or((line, line));
        let differs = |how: &str| git.try_run(&["show", how, "--format=", "--name-only", id, "--"]);
        let mut out = differs("--remerge-diff")?;
        if !out.ok {
            // Before git 2.35: the files that are like none of the parents'.
            out = differs("--cc")?;
        }
        let changes = out.stdout.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
        Ok(Merge { name: name.to_owned(), changes })
    };
    list.lines().map(merge).collect()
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
