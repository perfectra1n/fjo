//! Which commit a `fjo commit` verb is about.
//!
//! Every verb takes an optional REF, which the server resolves. Without one:
//!
//! | where | the commit is |
//! | --- | --- |
//! | a checkout of the repository, on a branch | the server's tip of that branch, with a note when local `HEAD` differs |
//! | a checkout of the repository, with a detached HEAD | that commit |
//! | anywhere else (outside a checkout, or `-R` naming a repository this is no checkout of) | the tip of the default branch |
//!
//! The server's tip rather than the working tree's, because that is the commit CI ran on and
//! other people see; the note keeps "the checks are green" from being read as being about
//! unpushed work. In a checkout it is the commit `fjo ci` reports on too.

use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::{Resource, Result};
use forgejo_core::types::{CommitSha, RepoSlug};

use crate::args::RevArg;
use crate::cmd::support::resolve::{self, Here};
use crate::cmd::support::{self, not_found};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// What to pass when a detached HEAD names no commit: completes `pass …`.
const INSTEAD: &str = "a REF: a branch, a tag or a commit SHA";

/// What a verb was pointed at, by a REF or by where it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum At {
    /// The commit a REF or a detached HEAD names.
    Commit(CommitSha),
    /// The branch checked out here, and the server's tip of it.
    Branch(String, CommitSha),
    /// The default branch, whichever that is: the server knows, and has not been asked.
    Default,
}

/// Where `rev` points in the repository `ctx` names. Whatever it is, the server has it: a REF, a
/// branch or a detached commit it lacks is `ResourceNotFound` naming that.
pub async fn at(rt: &Runtime, api: &Api, ctx: &RepoContext, rev: Option<&RevArg>) -> Result<At> {
    let slug = &ctx.slug;
    if let Some(rev) = rev {
        return Ok(At::Commit(resolve::commit_of(api, slug, rev).await?));
    }
    // Another repository's checkout says nothing about this one.
    if !crate::cmd::repo::is_checkout_of(rt.git(), ctx).unwrap_or(false) {
        return Ok(At::Default);
    }
    match resolve::here(rt.git(), INSTEAD)? {
        Here::Detached(sha) => {
            on_server(api, slug, &sha).await?;
            Ok(At::Commit(sha))
        }
        Here::Branch(branch) => {
            let tip = resolve::branch_tip(api, slug, &branch).await?;
            resolve::note_if_local_differs(resolve::local_head(rt.git()).as_ref(), &branch, &tip);
            Ok(At::Branch(branch, tip))
        }
    }
}

/// A verb's one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rev {
    /// The repository the commit lives in.
    pub slug: RepoSlug,
    /// The whole commit id.
    pub sha: CommitSha,
    /// The REF as typed, or `None` for the commit "here".
    given: Option<RevArg>,
}

impl Rev {
    /// How a hint or an error names this commit so that it can be typed back: the REF as typed,
    /// or the full id for "here" (a short one may match a second commit by the time it is pasted).
    pub fn named(&self) -> String {
        match &self.given {
            Some(rev) => rev.to_string(),
            None => self.sha.to_string(),
        }
    }

    /// The commit's web page.
    pub fn web_page(&self, rt: &Runtime) -> Result<support::WebUrl> {
        support::WebUrl::root(rt).repo(&self.slug)?.segment("commit")?.segment(self.sha.as_str())
    }
}

/// The commit `rev`, or "here", names in the repository the command is about.
pub async fn resolve(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    rev: Option<&RevArg>,
) -> Result<Rev> {
    let ctx = rt.repo(globals)?;
    let sha = match at(rt, api, ctx, rev).await? {
        At::Commit(sha) | At::Branch(_, sha) => sha,
        At::Default => {
            let branch = resolve::default_branch(api, &ctx.slug).await?;
            resolve::branch_tip(api, &ctx.slug, &branch).await?
        }
    };
    Ok(Rev { slug: ctx.slug.clone(), sha, given: rev.cloned() })
}

/// Whether the server has `sha`, as an error when it does not: a detached HEAD may be a commit
/// nobody pushed, and Forgejo answers for the statuses of a commit it lacks with none at all,
/// which would make `commit status` exit 0 for work CI never saw.
async fn on_server(api: &Api, slug: &RepoSlug, sha: &CommitSha) -> Result<()> {
    match resolve::server_commit(api, slug, sha.as_str()).await {
        Ok(_) => Ok(()),
        Err(e) if e.answered_not_found() => Err(not_found(Resource::Commit, sha.short(), slug)
            .with_hint(format!(
                "HEAD is detached at {}, which {slug} does not have; push it, or pass a REF",
                sha.short()
            ))),
        Err(e) => Err(e),
    }
}
