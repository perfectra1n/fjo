//! The commit a revision names, as the whole id Forgejo compares.

use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::context::git::GitCtx;
use forgejo_core::error::{Resource, Result};
use forgejo_core::types::{AbbrevSha, CommitSha};

use crate::args::LocalRev;
use crate::cmd::support::{self, resolve};

/// The commit `rev` names in the repository `here` is.
///
/// * A whole id is used as typed, with no request.
/// * A short one is that commit's, looked up in the checkout and then on the server. Only when no
///   commit starts with it is it read as a branch or a tag called that.
/// * Anything else is looked up in the checkout, so that `HEAD` is the commit on screen, and a
///   branch or a tag it does not know on the server.
///
/// The checkout says nothing about any repository but its own, so `-R other/repo` asks the server
/// alone, and refuses what only a checkout can resolve.
pub(super) async fn named(
    git: &dyn GitCtx,
    api: &Api,
    here: &RepoContext,
    rev: &LocalRev,
) -> Result<CommitSha> {
    let (typed, slug) = (rev.as_str(), &here.slug);
    if let Ok(whole) = typed.parse::<CommitSha>() {
        return Ok(whole);
    }
    let local = crate::cmd::repo::is_checkout_of(git, here).unwrap_or(false).then_some(git);
    if let Ok(short) = typed.parse::<AbbrevSha>() {
        match resolve::expand_sha(local, api, slug, &short).await {
            Err(e) if e.answered_not_found() => {}
            found => return found,
        }
    } else if let Some(git) = local
        && let Some(found) = resolve::local_commit(git, typed)?
    {
        return Ok(found);
    }
    if rev.needs_checkout() {
        return Err(support::usage(match local {
            Some(_) => format!("{typed} names no commit in this checkout"),
            None => format!(
                "{typed} is a commit only a checkout of {slug} can name, and this is not one; \
                 pass a commit SHA, a branch or a tag"
            ),
        }));
    }
    let found = resolve::named_commit(api, slug, typed).await?;
    found.parse().map_err(|_| support::not_found(Resource::Commit, typed, slug))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::context::git::{FakeGit, GitOutput};
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing::{self, on};

    const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";
    const OTHER: &str = "0123456789abcdef0123456789abcdef01234567";

    async fn ask(git: &FakeGit, fake: FakeTransport, rev: &str) -> (Result<CommitSha>, usize) {
        let fake = Arc::new(fake);
        let here = testing::here("o", "r");
        let found = named(git, &testing::api(fake.clone()), &here, &rev.parse().unwrap()).await;
        (found, fake.call_count())
    }

    fn server(rev: &str, sha: &str) -> FakeTransport {
        let commit = Canned::json(200, format!(r#"{{"sha":"{sha}"}}"#));
        on(testing::transport(), "GET", &format!("/api/v1/repos/o/r/git/commits/{rev}"), commit)
    }

    /// Bug this prevents: `--commit f36d1a7` sent as typed, which Forgejo compares with the whole
    /// id, so it answers an empty list that reads as "CI never ran".
    #[tokio::test]
    async fn a_short_sha_is_expanded_and_a_whole_one_costs_nothing() {
        let elsewhere = FakeGit::not_a_repo();
        let (found, asked) = ask(&elsewhere, testing::transport(), SHA).await;
        assert_eq!((found.unwrap().as_str(), asked), (SHA, 0));
        let (found, _) = ask(&elsewhere, server("f36d1a7", SHA), "f36d1a7").await;
        assert_eq!(found.unwrap().as_str(), SHA);
        // A branch called `deadbeef`, and no such commit.
        let (found, _) = ask(&elsewhere, server("deadbeef", OTHER), "deadbeef").await;
        assert_eq!(found.unwrap().as_str(), OTHER);
    }

    /// Bug this prevents: `-R o/r --commit HEAD` in a checkout of another repository naming that
    /// one's commit, or the server's own HEAD, its default branch, taken for the one on screen.
    #[tokio::test]
    async fn head_is_the_checkouts_and_only_its_own_repositorys() {
        let git = |url: &str| {
            FakeGit::repo()
                .with_remote("origin", url)
                .with_response(GitOutput::success().with_stdout(format!("{SHA}\n")))
        };
        let own = git("https://git.example.org/o/r.git");
        let (found, asked) = ask(&own, testing::transport(), "HEAD").await;
        assert_eq!((found.unwrap().as_str(), asked), (SHA, 0));
        for elsewhere in [git("https://git.example.org/x/y.git"), FakeGit::not_a_repo()] {
            let (found, asked) = ask(&elsewhere, server("HEAD", OTHER), "HEAD").await;
            let e = found.unwrap_err();
            assert_eq!((e.exit_code(), asked), (2, 0), "{e}");
            assert!(e.to_string().contains("a checkout of o/r"), "{e}");
        }
    }
}
