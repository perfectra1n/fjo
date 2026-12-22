//! `fjo pr delete` — remove pull requests for good.
//!
//! Forgejo deletes a pull request through its issue route (`DELETE /issues/{index}`), with its
//! comments and reviews; the branches stay. Every pull request named is found before any is
//! deleted, and one confirmation names them all.

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_model::PullRequest;

use super::common;
use crate::args::{PrSelector, YesArg};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete pull requests permanently, with their comments and reviews.

The head and base branches are not touched. Every pull request named is found
before any is deleted; with none named, the branch you are on picks it.
`fjo pr close` is the reversible alternative.

  fjo pr delete 42
  fjo pr delete 42 43 --yes")]
pub struct DeleteArgs {
    /// Pull request numbers, URLs, or branches. Defaults to the branch you are on
    #[arg(value_name = "PR", num_args = 0..)]
    pub prs: Vec<PrSelector>,

    #[command(flatten)]
    pub yes: YesArg,
}

/// A pull request as it was named: the selector typed, or the current branch's.
struct Named<'a>(Option<&'a PrSelector>);

impl std::fmt::Display for Named<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(selector) => selector.fmt(f),
            None => f.write_str("the current branch's pull request"),
        }
    }
}

pub async fn run(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &DeleteArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let named: Vec<Named<'_>> = if args.prs.is_empty() {
        vec![Named(None)]
    } else {
        args.prs.iter().map(|p| Named(Some(p))).collect()
    };
    let plan = Plan::resolve(
        &named,
        async |n: &Named<'_>| common::find(rt, globals, &api, n.0).await,
        |found| found.pr.id,
    )
    .await?;
    plan.confirm(args.yes, |found| {
        format!("delete pull request #{} ({}) from {}", found.pr.number, found.pr.title, found.slug)
    })?;
    plan.run(async |found| {
        api.issue().delete(&found.slug.owner, &found.slug.name, found.index()).await?;
        emit.one_text(&found.pr, |_| said(&found.pr))
    })
    .await
}

fn said(pr: &PullRequest) -> String {
    format!("Deleted pull request #{} ({})\n", pr.number, pr.title)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing;

    fn pr(n: i64, head: &str) -> String {
        format!(
            r#"{{"id":{n}0,"number":{n},"title":"t{n}","state":"open","head":{{"ref":"{head}","label":"{head}","sha":"abc","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main","sha":"def","repo":{{"full_name":"o/r"}}}}}}"#
        )
    }

    fn serving() -> Arc<forgejo_core::http::FakeTransport> {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            Canned::json(200, pr(5, "feature")),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls/99",
            Canned::json(404, r#"{"message":"not found"}"#),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls",
            testing::one_page(&format!("[{}]", pr(5, "feature"))),
        );
        Arc::new(testing::on(fake, "DELETE", "/api/v1/repos/o/r/issues/5", testing::empty()))
    }

    /// Every target is found first, so one typo deletes nothing.
    #[test]
    fn delete_two_with_one_missing_deletes_nothing() {
        let fake = serving();
        let argv = ["pr", "delete", "5", "99", "-R", "o/r", "--yes"];
        testing::run_argv(&argv, fake.clone(), testing::checkout).expect_err("99 is missing");
        assert!(testing::calls(&fake, "DELETE", "/api/v1/repos/o/r/issues/5").is_empty());
    }

    #[test]
    fn delete_with_no_argument_uses_the_current_branch() {
        let fake = serving();
        testing::run_argv(&["pr", "delete", "-R", "o/r", "--yes"], fake.clone(), testing::checkout)
            .unwrap();
        assert_eq!(testing::calls(&fake, "DELETE", "/api/v1/repos/o/r/issues/5").len(), 1);
    }

    /// `pr delete 5 6 --json` prints one document, an array in the order typed, not one object
    /// per pull request; one target typed prints its object alone.
    #[test]
    fn several_deletions_print_one_array() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/6",
            Canned::json(200, pr(6, "other")),
        );
        let fake = testing::on(fake, "DELETE", "/api/v1/repos/o/r/issues/6", testing::empty());
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            Canned::json(200, pr(5, "feature")),
        );
        let fake =
            Arc::new(testing::on(fake, "DELETE", "/api/v1/repos/o/r/issues/5", testing::empty()));
        let argv = ["pr", "delete", "5", "6", "-R", "o/r", "--yes", "--json", "number"];
        let (result, out) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        let doc: serde_json::Value = serde_json::from_str(&out).expect("one JSON document");
        assert_eq!(doc, serde_json::json!([{"number": 5}, {"number": 6}]));
        let argv = ["pr", "delete", "5", "-R", "o/r", "--yes", "--json", "number"];
        let (result, out) = testing::run_captured(&argv, fake, testing::checkout);
        result.unwrap();
        let doc: serde_json::Value = serde_json::from_str(&out).expect("one JSON document");
        assert_eq!(doc, serde_json::json!({"number": 5}));
    }

    /// Bug this prevents: `pr delete` with no argument, on the local `main`, deleting
    /// `alice/r:main`'s pull request, a fork's head that merely shares the name.
    #[test]
    fn a_forks_head_of_the_same_name_is_not_deleted_for_the_current_branch() {
        let fork = r#"{"id":30,"number":3,"title":"t3","state":"open","head":{"ref":"main","label":"alice:main","sha":"9999","repo":{"full_name":"alice/r"}},"base":{"ref":"main","sha":"def","repo":{"full_name":"o/r"}}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            testing::one_page(&format!("[{fork}]")),
        );
        let fake =
            Arc::new(testing::on(fake, "DELETE", "/api/v1/repos/o/r/issues/3", testing::empty()));
        let git = || {
            forgejo_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_tracking_branch(
                    "main",
                    "1111111111111111111111111111111111111111",
                    "origin",
                    "main",
                )
        };
        let e = testing::run_argv(&["pr", "delete", "--yes"], fake.clone(), git)
            .expect_err("main has no pull request");
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(testing::calls(&fake, "DELETE", "/api/v1/repos/o/r/issues/3").is_empty());
    }

    /// The same pull request named twice (a number and its branch) is deleted once.
    #[test]
    fn one_pull_request_named_twice_is_deleted_once() {
        let fake = serving();
        let argv = ["pr", "delete", "5", "feature", "-R", "o/r", "--yes"];
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(testing::calls(&fake, "DELETE", "/api/v1/repos/o/r/issues/5").len(), 1);
    }
}
