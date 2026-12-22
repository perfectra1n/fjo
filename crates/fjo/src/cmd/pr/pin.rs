//! `fjo pr pin` and `fjo pr unpin`: a pull request at the top of the repository's list.
//!
//! The pin itself is [`crate::cmd::conversation::pin`], shared with `fjo issue pin`. A pull
//! request already in the state asked for is left alone, with a note, and exits 0.

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_model::PullRequest;

use super::common;
use crate::args::PrSelector;
use crate::cmd::conversation::{self, Kind};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct PinArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Where among the pinned pull requests, counting from 1
    #[arg(long, value_name = "N")]
    pub position: Option<i64>,
}

#[derive(Debug, ClapArgs)]
pub struct UnpinArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,
}

pub async fn run_pin(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &PinArgs,
    emit: &mut Emit,
) -> Result<()> {
    conversation::check_position(args.position)?;
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let command = |words: &str| found.command(words);
    let (now, before) =
        conversation::pin(&api, &found.slug, Kind::Pull, found.pr.number, args.position, command)
            .await?;
    // The pin's place is all that changed.
    let pr = PullRequest { pin_order: now.pin_order, ..found.pr };
    let what = match (before, args.position) {
        (0, _) => format!("Pinned pull request {}", named(&pr)),
        (_, None) => format!("Pull request {} is already pinned, at {before}", named(&pr)),
        // Where it is, not where it was asked to be: past the last one, Forgejo puts it last.
        (_, Some(_)) => format!("Moved pull request {} to position {}", named(&pr), now.pin_order),
    };
    emit.one_text(&pr, |_| format!("{what}\n{}\n", pr.html_url))
}

pub async fn run_unpin(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &UnpinArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let what = if found.pr.pin_order == 0 {
        format!("Pull request {} is not pinned", named(&found.pr))
    } else {
        api.issue().unpin_issue(&found.slug.owner, &found.slug.name, found.index()).await?;
        format!("Unpinned pull request {}", named(&found.pr))
    };
    let pr = PullRequest { pin_order: 0, ..found.pr };
    emit.one_text(&pr, |_| format!("{what}\n{}\n", pr.html_url))
}

fn named(pr: &PullRequest) -> String {
    format!("#{} ({})", pr.number, pr.title)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing;

    const PR: &str = "/api/v1/repos/o/r/pulls/5";
    const ISSUE: &str = "/api/v1/repos/o/r/issues/5";

    fn serving(pin_order: i64) -> Arc<forgejo_core::http::FakeTransport> {
        let pr = format!(
            r#"{{"number":5,"title":"t","state":"open","pin_order":{pin_order},"html_url":"https://forge.test/o/r/pulls/5"}}"#
        );
        let issue = format!(r#"{{"number":5,"title":"t","pin_order":{pin_order}}}"#);
        let fake = testing::on(testing::transport(), "GET", PR, Canned::json(200, pr));
        let fake = testing::on(fake, "GET", ISSUE, Canned::json(200, issue));
        let fake = testing::on(fake, "POST", &format!("{ISSUE}/pin"), testing::empty());
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/new_pin_allowed",
            Canned::json(200, r#"{"issues":true,"pull_requests":true}"#),
        );
        let fake = testing::on(fake, "PATCH", &format!("{ISSUE}/pin/1"), testing::empty());
        Arc::new(testing::on(fake, "DELETE", &format!("{ISSUE}/pin"), testing::empty()))
    }

    fn run(
        fake: &Arc<forgejo_core::http::FakeTransport>,
        argv: &[&str],
    ) -> forgejo_core::Result<()> {
        testing::run_argv(argv, fake.clone(), testing::checkout)
    }

    /// `pr pin` is `issue pin`'s read-then-write, on the pull request's number.
    #[test]
    fn pin_reuses_the_issue_pin_logic_and_position() {
        let fake = serving(0);
        run(&fake, &["pr", "pin", "5", "-R", "o/r", "--position", "1"]).unwrap();
        assert_eq!(testing::calls(&fake, "POST", &format!("{ISSUE}/pin")).len(), 1);
        assert_eq!(testing::calls(&fake, "PATCH", &format!("{ISSUE}/pin/1")).len(), 1);

        // Already pinned and no position: nothing written, exit 0.
        let fake = serving(2);
        run(&fake, &["pr", "pin", "5", "-R", "o/r"]).unwrap();
        assert!(testing::calls(&fake, "POST", &format!("{ISSUE}/pin")).is_empty());
    }

    /// Bug this prevents: `pr pin 5 --position 1` on a pull request already pinned saying
    /// "Pinned pull request #5", which it did not do: it moved it. The place printed is the one the
    /// server put it at.
    #[test]
    fn a_pinned_pull_request_given_a_position_is_moved() {
        let fake = serving(2);
        let (result, out) = testing::run_captured(
            &["pr", "pin", "5", "-R", "o/r", "--position", "1"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(out.starts_with("Moved pull request #5 (t) to position 2"), "{out}");
        assert!(testing::calls(&fake, "POST", &format!("{ISSUE}/pin")).is_empty());

        let fake = serving(2);
        let (result, out) = testing::run_captured(
            &["pr", "pin", "5", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(out.contains("is already pinned, at 2"), "{out}");
        assert_eq!(testing::calls(&fake, "GET", PR).len(), 1, "read once, written nothing");
    }

    #[test]
    fn position_zero_is_refused_before_any_request() {
        let fake = serving(0);
        let err = run(&fake, &["pr", "pin", "5", "-R", "o/r", "--position", "0"]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert_eq!(fake.call_count(), 0);
    }

    #[test]
    fn unpin_of_an_unpinned_pr_writes_nothing() {
        let fake = serving(0);
        run(&fake, &["pr", "unpin", "5", "-R", "o/r"]).unwrap();
        assert!(testing::calls(&fake, "DELETE", &format!("{ISSUE}/pin")).is_empty());
        let fake = serving(4);
        run(&fake, &["pr", "unpin", "5", "-R", "o/r"]).unwrap();
        assert_eq!(testing::calls(&fake, "DELETE", &format!("{ISSUE}/pin")).len(), 1);
    }
}
