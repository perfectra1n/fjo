//! What an issue and a pull request share beyond their own routes: being pinned.
//!
//! Forgejo pins both through the issue routes (`POST`/`DELETE /issues/{index}/pin`,
//! `PATCH /issues/{index}/pin/{position}`), a pull request under its own number, so `fjo issue pin`
//! and `fjo pr pin` are one read-then-write.

use forgejo_client::Api;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::IssueIndex;
use forgejo_model::Issue;

use crate::cmd::support;
use crate::cmd::support::steps::Steps;

/// Which of the two a command pins: each has places of its own on its list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Issue,
    Pull,
}

impl Kind {
    fn group(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::Pull => "pr",
        }
    }
}

/// `--position` counts from 1. Checked before anything is sent: refused *after* the pin, it left
/// the conversation pinned and the command exiting 2, which every user reads as "nothing happened".
pub fn check_position(position: Option<i64>) -> Result<()> {
    match position {
        Some(position) if position < 1 => Err(support::usage("--position counts from 1")),
        Some(_) | None => Ok(()),
    }
}

/// Pin `index` of `slug`, at `position` when one is given, and answer with it as it is afterwards
/// and with where it was pinned before (0 for nowhere).
///
/// `cmd` is `fjo <words>` in that repository, for the report of a step that fails after another.
pub async fn pin(
    api: &Api,
    slug: &RepoSlug,
    kind: Kind,
    index: IssueIndex,
    position: Option<i64>,
    cmd: impl Fn(&str) -> Command,
) -> Result<(Issue, i64)> {
    check_position(position)?;
    let (owner, name) = (&slug.owner, &slug.name);
    let command = |verb: &str| cmd(&format!("{} {verb}", kind.group())).operand(&index.to_string());
    let issue = api.issue().get_issue(owner, name, index.get()).await?;
    let before = issue.pin_order;
    let position = match position {
        Some(position) if position > 1 => {
            Some(position.min(last_position(api, slug, kind, before > 0).await?))
        }
        given => given,
    };
    let mut steps = Steps::default();
    if before == 0 {
        there_is_room(api, slug, kind).await?;
        api.issue().pin_issue(owner, name, index.get()).await?;
        steps.done(format!("#{index} was pinned"));
    } else if position.is_none() {
        return Ok((issue, before));
    }
    if let Some(position) = position {
        api.issue().move_issue_pin(owner, name, index.get(), position).await.map_err(|e| {
            // It is pinned by now, so this only moves it.
            let retry = command("pin").flag_value("--position", &position.to_string());
            steps.failed(format!("move the pin to position {position}"), e, [retry.into()])
        })?;
        steps.done(format!("the pin of #{index} was moved to position {position}"));
    }
    // Both writes answer with no body.
    let issue =
        api.issue().get_issue(owner, name, index.get()).await.map_err(|e| {
            steps.failed(format!("read #{index} back"), e, [command("view").into()])
        })?;
    Ok((issue, before))
}

/// The last position there is once the conversation is `pinned` too.
///
/// Forgejo takes one more (`MovePin` in `models/issues/issue.go` counts the one it moves twice),
/// which leaves a gap in the order. It goes by the highest position for whether another fits, so
/// each gap costs the repository a pin for good.
async fn last_position(api: &Api, slug: &RepoSlug, kind: Kind, pinned: bool) -> Result<i64> {
    let (api, owner, name) = (api.repo(), &slug.owner, &slug.name);
    let count = match kind {
        Kind::Issue => api.list_pinned_issues(owner, name).await?.len(),
        Kind::Pull => api.list_pinned_pull_requests(owner, name).await?.len(),
    };
    Ok(i64::try_from(count).unwrap_or(i64::MAX).saturating_add(i64::from(!pinned)))
}

/// Refuse a pin past the most the instance allows, which Forgejo answers with a 500 that says
/// nothing. An instance that cannot be asked gets the pin, and answers for itself.
async fn there_is_room(api: &Api, slug: &RepoSlug, kind: Kind) -> Result<()> {
    let Ok(allowed) = api.repo().new_pin_allowed(&slug.owner, &slug.name).await else {
        return Ok(());
    };
    let (room, what) = match kind {
        Kind::Issue => (allowed.issues, "issues"),
        Kind::Pull => (allowed.pull_requests, "pull requests"),
    };
    if room {
        return Ok(());
    }
    Err(Error::new(ErrorKind::StateConflict {
        resource: Some(slug.to_string()),
        state: None,
        server_message: format!(
            "{slug} has as many pinned {what} as this instance allows; unpin one first"
        ),
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing;

    const ROUTE: &str = "/api/v1/repos/o/r/issues/5";

    fn serving(pin_order: i64, room: bool) -> Arc<FakeTransport> {
        let issue = format!(r#"{{"number":5,"title":"t","pin_order":{pin_order}}}"#);
        let fake = testing::on(testing::transport(), "GET", ROUTE, Canned::json(200, issue));
        let fake = testing::on(fake, "POST", &format!("{ROUTE}/pin"), testing::empty());
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/new_pin_allowed",
            Canned::json(200, format!(r#"{{"issues":{room},"pull_requests":{room}}}"#)),
        );
        let three = r#"[{"number":1},{"number":2},{"number":5}]"#;
        let three = || Canned::json(200, three.to_owned());
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/pulls/pinned", three());
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/issues/pinned", three());
        let moves =
            |fake, to| testing::on(fake, "PATCH", &format!("{ROUTE}/pin/{to}"), testing::empty());
        Arc::new(moves(moves(moves(fake, 2), 3), 4))
    }

    async fn pinned(fake: &Arc<FakeTransport>, position: Option<i64>) -> Result<(Issue, i64)> {
        let (api, slug) = (testing::api(fake.clone()), RepoSlug::new("o", "r"));
        pin(&api, &slug, Kind::Pull, IssueIndex::new(5), position, support::command).await
    }

    #[tokio::test]
    async fn a_pinned_one_is_only_moved_and_never_pinned_twice() {
        let fake = serving(0, true);
        assert_eq!(pinned(&fake, None).await.unwrap().1, 0);
        assert_eq!(testing::calls(&fake, "POST", &format!("{ROUTE}/pin")).len(), 1);
        let fake = serving(3, true);
        assert_eq!(pinned(&fake, None).await.unwrap().1, 3);
        assert_eq!(fake.call_count(), 1, "one read, nothing written, nothing read again");
        pinned(&fake, Some(2)).await.unwrap();
        assert!(testing::calls(&fake, "POST", &format!("{ROUTE}/pin")).is_empty());
        assert_eq!(testing::calls(&fake, "PATCH", &format!("{ROUTE}/pin/2")).len(), 1);
    }

    /// Bug this prevents: `--position 9` with three pinned left at 4, so that Forgejo counted four.
    #[tokio::test]
    async fn a_position_past_the_last_is_the_last() {
        for (before, kind, to) in [(3, Kind::Pull, 3), (3, Kind::Issue, 3), (0, Kind::Pull, 4)] {
            let fake = serving(before, true);
            let (api, slug) = (testing::api(fake.clone()), RepoSlug::new("o", "r"));
            let index = IssueIndex::new(5);
            pin(&api, &slug, kind, index, Some(9), support::command).await.unwrap();
            assert_eq!(testing::calls(&fake, "PATCH", &format!("{ROUTE}/pin/{to}")).len(), 1);
        }
    }

    /// Bug this prevents: the fourth pin answered with "Forgejo had an internal error".
    #[tokio::test]
    async fn a_pin_past_the_limit_is_refused_before_it_is_sent() {
        let fake = serving(0, false);
        let e = pinned(&fake, None).await.unwrap_err();
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(said.contains("as many pinned pull requests"), "{said}");
        assert!(testing::calls(&fake, "POST", &format!("{ROUTE}/pin")).is_empty());
    }
}
