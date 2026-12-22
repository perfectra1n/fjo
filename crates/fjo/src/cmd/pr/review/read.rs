//! `fjo pr review list` and `fjo pr review view`: the reviews a pull request has.
//!
//! `list` shows every review, and every request for one, a team's included (its reviewer is
//! `org/team`). `view` shows one, with its inline comments under it.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::Resource;
use forgejo_core::error::render::Command;
use forgejo_core::types::ids::ReviewId;
use forgejo_core::{Error, Result};
use forgejo_model::{PullReview, PullReviewComment};

use super::super::common::{self, Found};
use super::super::threads;
use crate::args::PrSelector;
use crate::cmd::support::render::{self, Blank};
use crate::cmd::support::{self, Emit, Shown};
use crate::global::GlobalOpts;
use crate::output::table::Table;
use crate::output::{Term, escape};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List the reviews of a pull request: who reviewed, the verdict, how many inline comments,
and when. A pending review is listed for its author alone. What it says is not always
theirs alone: Forgejo sent it to everybody who watches the pull request when it was
started with a body (fjo pr review --pending -b).

  fjo pr review list
  fjo pr review list 42 --json id,state,user")]
pub struct ListArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show one review and its inline comments.

  fjo pr review view --review 9
  fjo pr review view 42 --review 9 --json state,body")]
pub struct ViewArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// The review's id, from `fjo pr review list`
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<ReviewId>)]
    pub review: ReviewId,
}

pub async fn run_list(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ListArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let query = forgejo_client::query::RepoListPullReviewsQuery::default();
    let window = support::Window::new(globals);
    let reviews = window
        .drain(api.repo().list_pull_reviews(
            &found.slug.owner,
            &found.slug.name,
            found.index(),
            &query,
        ))
        .await?;
    let noun = format!("reviews on #{}", found.pr.number);
    let term = *emit.term();
    emit.list(&reviews, Shown::counted(&noun).window(window), |t| {
        t.headers(["ID", "REVIEWER", "STATE", "COMMENTS", "SUBMITTED", "FLAGS"]);
        for r in &reviews {
            t.row([
                r.id.to_string(),
                reviewer(r, &found.slug.owner),
                render::state_cell(&term, r.state.as_str()),
                r.comments_count.to_string(),
                render::ago(r.submitted_at.as_ref(), Blank::Dash),
                render::dash(&flags(r)),
            ]);
        }
    })
}

/// The user, or `org/team` for a review asked of a team of `owner`'s, the organization the
/// repository belongs to.
pub(super) fn reviewer(r: &PullReview, owner: &str) -> String {
    match (&r.user, &r.team) {
        (Some(user), _) => user.login.clone(),
        (None, Some(team)) => format!("{owner}/{}", team.name),
        (None, None) => render::dash(""),
    }
}

/// `stale`, `dismissed`, `official`, as they apply.
fn flags(r: &PullReview) -> String {
    [(r.stale, "stale"), (r.dismissed, "dismissed"), (r.official, "official")]
        .into_iter()
        .filter_map(|(on, word)| on.then_some(word))
        .collect::<Vec<_>>()
        .join(",")
}

pub async fn run_view(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ViewArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let review = get(&api, &found, args.review).await?;
    if emit.machine() {
        return emit.json(&review);
    }
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    let comments =
        api.repo().get_pull_review_comments(owner, name, found.index(), args.review.get()).await?;
    let term = *emit.term();
    let (review, comments) = (escape::shown(&term, review)?, escape::shown(&term, comments)?);
    emit.text(&detail(&review, &comments, owner, &term))
}

/// One review, by id; a 404 names the review.
pub(super) async fn get(api: &Api, found: &Found, id: ReviewId) -> Result<PullReview> {
    api.repo()
        .get_pull_review(&found.slug.owner, &found.slug.name, found.index(), id.get())
        .await
        .map_err(|e| missing_review(e, found, id))
}

/// The command that shows review `id` of `found`.
pub(super) fn view(found: &Found, id: ReviewId) -> Command {
    let view = found.command("pr review view").operand(&found.pr.number.to_string());
    view.flag_value("--review", &id.to_string())
}

/// A 404 from a review route as "review N does not exist": the pull request was just found.
pub(in crate::cmd::pr) fn missing_review(e: Error, found: &Found, id: ReviewId) -> Error {
    if !e.answered_not_found() {
        return e;
    }
    let n = found.pr.number;
    let list = found.command("pr review list").operand(&n.to_string());
    support::not_found(Resource::Review, id, &found.slug)
        .with_hint(format!("#{n} has no review {id} you can see; `{list}` lists the ones it has"))
}

/// The review's fields, its body, then each inline comment under where it is.
fn detail(review: &PullReview, comments: &[PullReviewComment], owner: &str, term: &Term) -> String {
    let mut t = Table::new(term);
    let rows = [
        ("Review", review.id.to_string()),
        ("Reviewer", reviewer(review, owner)),
        ("State", render::state_cell(term, review.state.as_str())),
        ("Submitted", render::ago(review.submitted_at.as_ref(), Blank::Dash)),
        ("Commit", render::dash(&review.commit_id)),
        ("Flags", render::dash(&flags(review))),
        ("URL", render::dash(&review.html_url)),
    ];
    for (label, value) in rows {
        t.row([label.to_owned(), value]);
    }
    let mut out = t.render_to_string();
    if !review.body.trim().is_empty() {
        out.push_str(&format!("\n{}\n", render::markdown(term, &review.body)));
    }
    for c in comments {
        let who = c.user.as_ref().map_or_else(String::new, |u| format!("  {}", u.login));
        let body = render::markdown(term, &c.body);
        out.push_str(&format!("\n{}{who}\n{body}\n", threads::location(c)));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing;

    const PR: &str = r#"{"number":42,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/42","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
    const REVIEWS: &str = r#"[{"id":9,"state":"APPROVED","comments_count":0,"user":{"login":"bob"},"official":true},
        {"id":10,"state":"REQUEST_REVIEW","comments_count":0,"team":{"name":"core","organization":{"name":"acme","username":"acme-login"}}},
        {"id":12,"state":"REQUEST_REVIEW","comments_count":0,"team":{"name":"docs"}},
        {"id":11,"state":"COMMENT","comments_count":1,"user":{"login":"carol"},"stale":true,"dismissed":true,"body":"see inline"}]"#;
    const REVIEW: &str = r#"{"id":11,"state":"COMMENT","comments_count":1,"user":{"login":"carol"},"body":"see **inline**","commit_id":"abc","html_url":"https://forge.test/o/r/pulls/42#pullrequestreview-11"}"#;
    const COMMENTS: &str = r#"[{"id":5,"pull_request_review_id":11,"path":"src/a.rs","position":3,"original_position":0,"body":"rename this","user":{"login":"carol"}}]"#;

    fn fake() -> Arc<forgejo_core::http::FakeTransport> {
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, PR),
        );
        let f =
            testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42/reviews", testing::one_page(REVIEWS));
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/11",
            Canned::json(200, REVIEW),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/11/comments",
            Canned::json(200, COMMENTS),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/99",
            Canned::json(404, r#"{"message":"not found"}"#),
        );
        Arc::new(f)
    }

    #[test]
    fn list_columns_and_json() {
        let runs: &[&[&str]] = &[
            &["pr", "review", "list", "42", "-R", "o/r"],
            &["pr", "review", "list", "42", "-R", "o/r", "--json", "id,state"],
        ];
        insta::assert_snapshot!(testing::output_report(runs, &fake(), testing::checkout));
    }

    #[test]
    fn view_shows_comments_under_the_review() {
        let runs: &[&[&str]] = &[
            &["pr", "review", "view", "42", "-R", "o/r", "--review", "11"],
            &["pr", "review", "view", "42", "-R", "o/r", "--review", "11", "--json", "id,body"],
            &["pr", "review", "view", "42", "-R", "o/r", "--review", "99"],
        ];
        insta::assert_snapshot!(testing::output_report(runs, &fake(), testing::checkout));
    }
}
