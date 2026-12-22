//! Running `git cherry-pick` to its end, however often it stops on the way.

use forgejo_core::context::git::GitCtx;
use forgejo_core::{Error, ErrorKind, Result};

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

/// `git cherry-pick -x` of `picks`, passing over those that change nothing any more.
pub fn cherry_pick(tree: &dyn GitCtx, picks: &[String]) -> Result<(), Stopped> {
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
        out = tree.try_run(&["cherry-pick", "--skip"])?;
        if !out.ok && stopped_at(tree)? == at {
            return failure;
        }
    }
    Ok(())
}

/// The commit that a pick is stopped at.
fn stopped_at(tree: &dyn GitCtx) -> Result<Option<String>> {
    let out = tree.try_run(&["rev-parse", "--verify", "--quiet", "CHERRY_PICK_HEAD"])?;
    Ok(out.ok.then(|| out.stdout.trim().to_owned()))
}

/// Pick the rest in `tree`, now that what the pick stopped at is resolved.
pub fn go_on(tree: &dyn GitCtx) -> Result<(), Stopped> {
    // No editor: the message is the one of the commit that is picked.
    pick_with(tree, &["cherry-pick", "--continue", "--no-edit"])
}
