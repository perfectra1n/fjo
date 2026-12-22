//! Running `git cherry-pick` to its end, however often it stops on the way.

use std::path::Path;

use forgejo_core::context::git::{GitCtx, Operation};
use forgejo_core::{Error, ErrorKind, Result};

use crate::cmd::support::fs::{Target, write_private};

/// The message of a commit is kept as it is. git would drop the lines that begin with `#` from the
/// one of a pick that it goes on with, and a `commit.cleanup` of the user's from every one.
const PICK: [&str; 3] = ["-c", "commit.cleanup=whitespace", "cherry-pick"];
/// Without a program of the user's that shows differences, which has a say in the answer.
const NOTHING_STAGED: [&str; 6] = ["diff", "--no-ext-diff", "--cached", "--quiet", "HEAD", "--"];

/// Why a cherry-pick stopped.
pub enum Stopped {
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

/// `git cherry-pick -x` of `picks`, passing over those that change nothing any more, which are added
/// to `passed`.
pub fn cherry_pick(
    tree: &dyn GitCtx,
    picks: &[String],
    passed: &mut Vec<String>,
) -> Result<(), Stopped> {
    // A commit that was made empty is kept; one that the target has already stops the pick.
    // What rerere resolves from memory has to be looked at like any other conflict: staged, it would
    // pass for a commit that changes nothing here.
    let mut argv = PICK.to_vec();
    argv.extend(["-x", "--allow-empty", "--no-rerere-autoupdate"]);
    argv.extend(picks.iter().map(String::as_str));
    pick_with(tree, &argv, passed)
}

/// Run `argv`, a `git cherry-pick`, to its end.
fn pick_with(tree: &dyn GitCtx, argv: &[&str], passed: &mut Vec<String>) -> Result<(), Stopped> {
    let failed = |argv: &[&str], stderr: &str, status: Option<i32>| {
        Error::new(ErrorKind::GitFailed {
            command: format!("git {}", argv.strip_prefix(&PICK[..2]).unwrap_or(argv).join(" ")),
            stderr: stderr.trim().to_owned(),
            status,
            redirects_off: tree.redirects_off(),
        })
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
        let at = stopped_at(tree)?;
        // With something to commit it is git that could not: no name to commit under, or a hook.
        if at.is_none() || !tree.succeeds(&NOTHING_STAGED)? {
            return failure;
        }
        out = tree.try_run(&[&PICK[..], &["--skip"]].concat())?;
        if !out.ok && stopped_at(tree)? == at {
            return failure;
        }
        passed.extend(at);
    }
    Ok(())
}

/// The commit that a pick is stopped at.
fn stopped_at(tree: &dyn GitCtx) -> Result<Option<String>> {
    let out = tree.try_run(&["rev-parse", "--verify", "--quiet", "CHERRY_PICK_HEAD"])?;
    Ok(out.ok.then(|| out.stdout.trim().to_owned()))
}

/// Commit what a pick stopped at in `tree`, at `dir`, now that it is resolved, and pick the rest.
///
/// Those that change nothing are added to `passed`. `cherry-pick --continue` would commit it as well, and drop every line of the message that begins
/// with `#`, along with the note about the conflicts it is meant for.
pub fn go_on(tree: &dyn GitCtx, dir: &Path, passed: &mut Vec<String>) -> Result<(), Stopped> {
    if stopped_at(tree)?.is_some() {
        let message = tree.stdout_of(&["rev-parse", "--git-path", "MERGE_MSG"])?;
        let message = dir.join(message);
        if let Ok(text) = std::fs::read(&message) {
            write_private(Target::Replace(&message), without_conflict_note(&text))
                .map_err(|e| Error::new(ErrorKind::Io(e)))?;
        }
        // No editor: the message is the one of the commit that is picked, as is its author.
        pick_with(tree, &["commit", "--no-edit", "--cleanup=whitespace"], passed)?;
    }
    if tree.operation()? == Some(Operation::CherryPick) {
        pick_with(tree, &[&PICK[..], &["--continue", "--no-edit"]].concat(), passed)?;
    }
    Ok(())
}

/// `message` without what git appends to it at a conflict, in whatever its comments begin with:
///
/// ```text
/// # Conflicts:
/// #\tsrc/lib.rs
/// ```
fn without_conflict_note(message: &[u8]) -> &[u8] {
    let mut kept = message;
    let mut comment: Option<&[u8]> = None;
    for line in message.split_inclusive(|b| *b == b'\n').rev() {
        kept = &kept[..kept.len() - line.len()];
        let line = line.trim_ascii_end();
        if let Some(title) = line.strip_suffix(b" Conflicts:") {
            return if comment == Some(title) { kept } else { message };
        }
        let Some(tab) = line.iter().position(|b| *b == b'\t').filter(|at| *at > 0) else {
            if line.is_empty() && comment.is_none() {
                continue;
            }
            return message;
        };
        if comment.is_some_and(|comment| comment != &line[..tab]) {
            return message;
        }
        comment = Some(&line[..tab]);
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_gits_own_note_is_cut_from_a_message() {
        for (message, kept) in [
            ("a\n\n# b\n\n# Conflicts:\n#\tx\n#\ty z\n", "a\n\n# b\n\n"),
            ("a\n\n; Conflicts:\n;\tx\n\n", "a\n\n"),
            ("a\n\n# Conflicts:\n", "a\n\n# Conflicts:\n"),
            ("a\n# Conflicts:\n;\tx\n", "a\n# Conflicts:\n;\tx\n"),
            ("a\n\n# Conflicts:\n#\tx\nb\n", "a\n\n# Conflicts:\n#\tx\nb\n"),
            ("a\n#\tx\n", "a\n#\tx\n"),
            ("", ""),
        ] {
            let cut = without_conflict_note(message.as_bytes());
            assert_eq!(std::str::from_utf8(cut).unwrap(), kept);
        }
    }
}
