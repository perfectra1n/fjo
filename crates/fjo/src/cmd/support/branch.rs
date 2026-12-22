//! Deleting a branch on the server.

use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::types::RepoSlug;

/// What became of a branch that was to be deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deleted {
    Now,
    /// It was not there any more: deleted by somebody else, or by a request whose answer was lost.
    Before,
}

/// Delete `branch`, which every command that deletes one goes through.
///
/// Forgejo answers a branch that is not there with a 500, as it does a real failure, and not with
/// a 404. So after a failure that may be either, or whose request may have been carried out, the
/// branch is asked for, and the deletion is repeated only while it is there.
pub async fn delete_branch(api: &Api, slug: &RepoSlug, branch: &str) -> Result<Deleted> {
    let (owner, name) = (&slug.owner, &slug.name);
    let once = Api::new(api.client().repeating_only_refused());
    let mut deleted = once.repo().delete_branch(owner, name, branch).await;
    // A 429 was waited out already, as often as it may be.
    let mut left = api.client().retries();
    loop {
        match deleted {
            Ok(()) => return Ok(Deleted::Now),
            Err(e) if e.answered_not_found() => return Ok(Deleted::Before),
            Err(e) if e.may_have_arrived() => {
                let there = api.repo().get_branch(owner, name, branch).await;
                if there.is_err_and(|e| e.answered_not_found()) {
                    return Ok(Deleted::Before);
                }
                if !left {
                    return Err(e);
                }
            }
            Err(e) if left && e.never_sent() => {}
            Err(e) => return Err(e),
        }
        left = false;
        deleted = api.repo().delete_branch(owner, name, branch).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};

    use super::*;
    use crate::cmd::support::testing;

    const PATH: &str = "/api/v1/repos/o/r/branches/fix%2Fa";

    /// What `delete_branch` makes of `answer`, with a client that repeats what failed, and how
    /// often the deletion was sent.
    async fn deleting(answer: Canned, there: Canned) -> (Result<Deleted>, usize) {
        let fake = testing::on(FakeTransport::new(), "DELETE", PATH, answer);
        delete_with(testing::on(fake, "GET", PATH, there)).await
    }

    async fn delete_with(fake: FakeTransport) -> (Result<Deleted>, usize) {
        let fake = Arc::new(fake);
        let client = Client::builder(testing::BASE, Auth::token("t"))
            .transport(fake.clone())
            .retry(RetryPolicy { base: Duration::from_millis(1), ..RetryPolicy::default() })
            .probe_404(false)
            .build()
            .expect("test client");
        let slug = RepoSlug::new("o", "r");
        let result = delete_branch(&Api::new(client), &slug, "fix/a").await;
        (result, testing::requests(&fake).iter().filter(|r| r.starts_with("DELETE")).count())
    }

    #[tokio::test]
    async fn a_branch_is_deleted_again_only_while_it_is_there() {
        for answer in [Canned::lost(), Canned::json(500, "{}")] {
            let (gone, sent) = deleting(answer, Canned::json(404, "{}")).await;
            assert_eq!((gone.unwrap(), sent), (Deleted::Before, 1));
        }
        let there = Canned::json(200, r#"{"name":"fix/a"}"#);
        let (failed, sent) = deleting(Canned::json(500, "{}"), there).await;
        assert_eq!(failed.unwrap_err().exit_code(), 7);
        assert!(sent > 1, "{sent}");
    }

    /// Bug this prevents: "already gone", exit 0, for a branch that is there, because something
    /// before Forgejo answered with a page of its own.
    #[tokio::test]
    async fn a_404_that_is_not_forgejos_is_no_deletion() {
        let page = || Canned::html(404, "<html>404</html>");
        let (failed, _) = deleting(page(), page()).await;
        failed.unwrap_err();
        let (failed, _) = deleting(Canned::json(500, "{}"), page()).await;
        failed.unwrap_err();
        let (gone, _) = deleting(Canned::json(404, "{}"), page()).await;
        assert_eq!(gone.unwrap(), Deleted::Before);
    }

    /// Bug this prevents: a rate limit, which refuses before anything is done, ending the command.
    #[tokio::test]
    async fn a_deletion_is_sent_again_after_a_rate_limit() {
        let sent = AtomicUsize::new(0);
        let fake = testing::on_fn(FakeTransport::new(), "DELETE", PATH, move |_| {
            match sent.fetch_add(1, Ordering::Relaxed) {
                0 => Canned::json(429, "{}").with_header("retry-after", "0"),
                _ => testing::empty(),
            }
        });
        let (gone, sent) = delete_with(fake).await;
        assert_eq!((gone.unwrap(), sent), (Deleted::Now, 2));
    }

    /// A refusal is the answer: nothing is asked for and nothing is sent again.
    #[tokio::test]
    async fn a_refused_deletion_is_sent_once() {
        let (refused, sent) = deleting(Canned::json(403, "{}"), Canned::lost()).await;
        assert_eq!(sent, 1);
        refused.unwrap_err();
    }
}
