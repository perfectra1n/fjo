//! `fjo pr review submit|delete|dismiss|undismiss`: what becomes of a review after it is written.
//!
//! * **submit** finishes a pending review (`fjo pr review --pending`) with a verdict. Forgejo
//!   submits *the caller's* pending review, whatever id the route names (`SubmitPullReview` passes
//!   on the doer, not the review), so a review of somebody else's is refused here. It also
//!   replaces the review's text with the one sent, so the text it has is sent when no other is
//!   given; and it needs one for a comment even when there are inline comments.
//! * **delete** removes reviews, several at once (each looked up first, confirmed once). The server
//!   lets only their author and the site's administrators do it.
//! * **dismiss** marks an approval or a change request as no longer counting, with a reason.
//!   **undismiss** restores it. Forgejo records a dismissal each time it is asked for one, so a
//!   review that is as wanted already is left alone.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::error::Resource;
use forgejo_core::types::ids::ReviewId;
use forgejo_model::{
    DismissPullReviewOptions, PullReview, ReviewStateType, SubmitPullReviewOptions,
};

use super::super::common::{self, Found};
use super::last_look::{Goes, Heads, look};
use super::read::{get, missing_review, reviewer};
use super::{Verdict, conflict};
use crate::args::{MatchHead, PrSelector, PrState, YesArg};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, BodyOpts, Emit, interact, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Submit your pending review with a verdict.

Without --review, submits your own pending review on the pull request; start one with
`fjo pr review --pending`. It goes out with the text it has, unless you give another; a
comment or a change request has to have one. The editor (-e) starts with the text it
has, and one left empty submits nothing.

Forgejo records the verdict for the head as it is then. If that is not the commit you
started the review on, an approval or a change request is refused: look at what is new,
and give the head with --match-head-commit.

  fjo pr review submit --approve
  fjo pr review submit 42 --comment -b 'a few nits inline'
  fjo pr review submit 42 --review 9 -r -F notes.md")]
// No title here: the editor buffer is the body whole, so `-e` says so.
#[command(mut_arg("editor", |a| a.help(support::WHOLE_BUFFER_HELP)))]
pub struct SubmitArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// The pending review to submit (default: yours)
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<ReviewId>)]
    pub review: Option<ReviewId>,

    #[command(flatten)]
    pub verdict: Verdict,

    /// Submit only if this commit is the head
    #[arg(long, value_name = "SHA", value_parser = crate::args::refusing::<MatchHead>)]
    pub match_head_commit: Option<MatchHead>,

    #[command(flatten)]
    pub body: BodyOpts,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete reviews of your own, pending or not, with their inline comments. An administrator
of the instance can delete anyone's, so the question says whose each is. Every id is
checked before any is deleted.

  fjo pr review delete --review 9
  fjo pr review delete 42 --review 9 --review 10 --yes")]
pub struct DeleteArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// A review to delete, from `fjo pr review list`. Repeatable
    #[arg(
        long,
        value_name = "ID",
        value_parser = crate::args::refusing::<ReviewId>,
        required = true,
        action = clap::ArgAction::Append
    )]
    pub review: Vec<ReviewId>,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Dismiss an approval or a change request, so that it no longer counts. The reason is
required; the pull request shows it. Needs admin access to the repository.

  fjo pr review dismiss --review 9 -b 'superseded by the rewrite'
  fjo pr review dismiss 42 --review 9 -F reason.md")]
// No title here: the editor buffer is the reason whole, so `-e` says so.
#[command(mut_arg("editor", |a| a.help(support::WHOLE_BUFFER_HELP)))]
pub struct DismissArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// The review to dismiss, from `fjo pr review list`
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<ReviewId>)]
    pub review: ReviewId,

    #[command(flatten)]
    pub reason: BodyOpts,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Restore a dismissed review, so that it counts again.

  fjo pr review undismiss --review 9")]
pub struct UndismissArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// The dismissed review, from `fjo pr review list`
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<ReviewId>)]
    pub review: ReviewId,
}

pub async fn run_submit(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &SubmitArgs,
    event: ReviewStateType,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let review = to_submit(&api, &found, args.review).await?;
    let (id, n) = (review.id, found.pr.number);
    let verdict = event != ReviewStateType::Comment;
    // Forgejo records it for the pull request's own ref, whatever the branch is at.
    let head = if verdict {
        let heads = Heads::settled(&api, &found.slug, &found.pr).await?;
        heads.for_a_verdict(n)?.map(str::to_owned)
    } else {
        common::head_sha(&found.pr)
    };
    common::check_head(n, args.match_head_commit.as_ref(), head.as_deref())?;
    let of = Some(review.commit_id.as_str()).filter(|sha| !sha.is_empty()).or(head.as_deref());
    // Before the editor opens: no text is written for a review that is not sent.
    if verdict && args.match_head_commit.is_none() {
        same_head(&found, args, &event, (of, head.as_deref()), None)?;
    }

    let body = match args.body.given() {
        false if !review.body.trim().is_empty() => review.body.clone(),
        // Forgejo puts the text sent in place of the review's own.
        true if args.body.editor && !review.body.trim().is_empty() => {
            let text = super::given(rt, &args.body, &review.body)?.unwrap_or_default();
            if text.trim().is_empty() {
                return Err(interact::cancelled());
            }
            text
        }
        _ if event == ReviewStateType::Approved => {
            super::given(rt, &args.body, "")?.unwrap_or_default()
        }
        _ => {
            let why = format!("Forgejo requires a body for a {} review", event.as_str());
            super::words(rt, &args.body, "Review body", &why)?
        }
    };
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    // Forgejo takes the head as it is when the request arrives, and no commit with it.
    if verdict {
        let now = api.repo().get_pull_request(owner, name, found.index()).await?;
        let now = Heads::settled(&api, &found.slug, &now).await?;
        // The text the review has is sent by itself.
        let own = Some(body.as_str()).filter(|body| *body != review.body);
        same_head(&found, args, &event, (head.as_deref(), now.for_a_verdict(n)?), own)?;
    }
    look(&api, &found, Goes::Into(id)).await?;
    let options = SubmitPullReviewOptions { body: Some(body), event: Some(event.clone()) };
    let sent = api
        .repo()
        .submit_pull_review(owner, name, found.index(), id.get(), &options)
        .await
        .map_err(|e| missing_review(e, &found, id))?;
    interact::delivered();

    let ended = if sent.id == id && sent.state == event {
        Ok(())
    } else {
        let why = format!(
            "Forgejo answered with review {} as {}, not {id} as {}",
            sent.id,
            sent.state.as_str(),
            event.as_str()
        );
        Err(support::not_made(why).look_with(super::read::view(&found, id)))
    };
    if verdict {
        super::recorded(&found, &sent, head.as_deref(), false);
    } else if of != head.as_deref() {
        support::warn(&format!(
            "the head of #{n} has moved since you started the review; Forgejo shows it as a \
             review of the head as it is now"
        ));
    }
    support::print_and_end(ended, || {
        emit.one_text(&sent, |_| {
            format!("Submitted review {} on #{n} as {}\n", sent.id, sent.state.as_str())
        })
    })
}

/// Refuses a verdict on `seen` when the head is `now`: Forgejo would record it for that. `body` is
/// what has been written by then, for the command that sends it.
fn same_head(
    found: &Found,
    args: &SubmitArgs,
    event: &ReviewStateType,
    (seen, now): (Option<&str>, Option<&str>),
    body: Option<&str>,
) -> Result<()> {
    let (Some(seen), Some(now)) = (seen, now) else { return Ok(()) };
    if seen == now {
        return Ok(());
    }
    let n = found.pr.number;
    let look = found.command("pr diff").operand(&n.to_string());
    let flag = if *event == ReviewStateType::Approved { "--approve" } else { "--request-changes" };
    let mut again = found
        .command("pr review submit")
        .operand(&n.to_string())
        .flag(flag)
        .flag_value("--match-head-commit", now);
    if let Some(body) = body.filter(|body| !body.is_empty()) {
        let (file, typed) = (args.body.body_file.as_deref(), args.body.body.is_some());
        again = interact::body_again(again, body, file, typed);
    }
    Err(super::moved(n, seen, now)
        .with_hint(format!("`{look}` shows what it is now; `{again}` submits it for that")))
}

/// The pending review to submit: the one named, or the only one there is. Of the caller's.
async fn to_submit(api: &Api, found: &Found, named: Option<ReviewId>) -> Result<PullReview> {
    let n = found.pr.number;
    let mut mine = super::mine(api, found).await?;
    if let Some(id) = named {
        if let Some(at) = mine.iter().position(|r| r.id == id) {
            return Ok(mine.swap_remove(at));
        }
        let review = get(api, found, id).await?;
        let resource = format!("review {id} on #{n}");
        return Err(if review.state == ReviewStateType::Pending {
            let whose = review.user.as_ref().map_or("somebody else", |u| u.login.as_str());
            let why = format!(
                "it is {whose}'s, and Forgejo submits a pending review of the account that asks"
            );
            conflict(resource, "pending", why)
        } else {
            let why = "only a pending review can be submitted".to_owned();
            conflict(resource, review.state.as_str(), why)
        });
    }
    match mine.len() {
        1 => Ok(mine.remove(0)),
        0 => {
            let start = found.command("pr review").operand(&n.to_string()).flag("--pending");
            Err(support::not_found(Resource::Review, "pending", &found.slug).with_hint(format!(
                "you have no pending review on #{n}; `{start}` starts one, and `{}` sends one at \
                 once",
                found.command("pr review").operand(&n.to_string())
            )))
        }
        several => {
            let ids: Vec<String> = mine.iter().map(|r| r.id.to_string()).collect();
            Err(usage(format!(
                "you have {several} pending reviews on #{n} ({}); choose one with --review",
                ids.join(", ")
            )))
        }
    }
}

pub async fn run_delete(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &DeleteArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let n = found.pr.number;
    let plan = Plan::resolve(
        &args.review,
        async |id: &ReviewId| {
            let review = get(&api, &found, *id).await?;
            // A request for a review is in the same list, and Forgejo answers 500 to deleting one.
            if review.state == ReviewStateType::RequestReview {
                let edit = found.command("pr edit").operand(&n.to_string());
                return Err(conflict(
                    format!("review {id} on #{n}"),
                    "requested",
                    "it has not been written yet".to_owned(),
                )
                .with_hint(format!("take the request back with `{edit}` and --remove-reviewer")));
            }
            Ok(review)
        },
        |review| review.id,
    )
    .await?;
    // An administrator can delete anyone's, and an id says nothing about whose it is.
    let named = |r: &PullReview| {
        let whose = reviewer(r, &found.slug.owner);
        format!("review {} ({} by {whose}) on #{n}", r.id, r.state.as_str())
    };
    plan.confirm(args.yes, |r| format!("delete {}", named(r)))?;
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    plan.run(async |review| {
        let id = review.id;
        api.repo()
            .delete_pull_review(owner, name, found.index(), id.get())
            .await
            .map_err(|e| missing_review(e, &found, id))?;
        emit.one_text(&review, |_| format!("Deleted {}\n", named(&review)))
    })
    .await
}

/// The review `dismiss` or `undismiss` names, once it is one that can be dismissed.
///
/// Forgejo refuses the rest with a 403 that has no word about why, or not the right one.
async fn dismissible(api: &Api, found: &Found, id: ReviewId) -> Result<PullReview> {
    let review = get(api, found, id).await?;
    let n = found.pr.number;
    let state = PrState::from(&found.pr);
    if !matches!(review.state, ReviewStateType::Approved | ReviewStateType::RequestChanges) {
        return Err(conflict(
            format!("review {id} on #{n}"),
            review.state.as_str(),
            "only an approval or a change request can be dismissed".to_owned(),
        ));
    }
    if !state.is_open() {
        return Err(conflict(
            format!("pull request #{n}"),
            state.as_str(),
            "Forgejo dismisses reviews of open pull requests only".to_owned(),
        ));
    }
    Ok(review)
}

pub async fn run_dismiss(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &DismissArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let (id, n) = (args.review, found.pr.number);
    let review = dismissible(&api, &found, id).await?;
    if review.dismissed {
        support::warn(&format!("nothing to do: review {id} on #{n} is dismissed already"));
        return emit.one_text(&review, |_| String::new());
    }
    let why = "a dismissal needs a reason";
    let message = super::words(rt, &args.reason, "Reason for dismissing", why)?;
    let options = DismissPullReviewOptions { message: Some(message), priors: None };
    let review = api
        .repo()
        .dismiss_pull_review(&found.slug.owner, &found.slug.name, found.index(), id.get(), &options)
        .await
        .map_err(|e| missing_review(e, &found, id))?;
    interact::delivered();
    settled(&found, &review, true)?;
    emit.one_text(&review, |_| format!("Dismissed review {id} on #{n}\n"))
}

pub async fn run_undismiss(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &UndismissArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let (id, n) = (args.review, found.pr.number);
    let review = dismissible(&api, &found, id).await?;
    if !review.dismissed {
        support::warn(&format!("nothing to do: review {id} on #{n} is not dismissed"));
        return emit.one_text(&review, |_| String::new());
    }
    let review = api
        .repo()
        .un_dismiss_pull_review(&found.slug.owner, &found.slug.name, found.index(), id.get())
        .await
        .map_err(|e| missing_review(e, &found, id))?;
    settled(&found, &review, false)?;
    emit.one_text(&review, |_| format!("Restored review {id} on #{n}\n"))
}

/// Refuses `review`, the answer to a dismissal or to taking one back, that is not what was asked for.
fn settled(found: &Found, review: &PullReview, dismissed: bool) -> Result<()> {
    if review.dismissed == dismissed {
        return Ok(());
    }
    let now = if review.dismissed { "dismissed" } else { "not dismissed" };
    let why = format!("Forgejo answered that review {} is {now}", review.id);
    Err(support::not_made(why).look_with(super::read::view(found, review.id)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::super::testing::{OWN_REF, own_ref};
    use crate::cmd::support::testing;

    /// Bug this prevents: `--review` taking any number of values, so `delete --review 9 42`
    /// read 42 as a second review and the pull request from the current branch. One value per
    /// `--review`, repeated for more; the positional stays the pull request.
    #[test]
    fn review_takes_one_value_and_leaves_the_pull_request_positional() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: super::DeleteArgs,
        }
        let parse = |argv: &[&str]| {
            <Harness as clap::Parser>::try_parse_from(argv).unwrap_or_else(|e| panic!("{e}")).args
        };
        let a = parse(&["x", "--review", "9", "42"]);
        assert_eq!(a.review.iter().map(|r| r.get()).collect::<Vec<_>>(), [9]);
        assert_eq!(a.pr.map(|p| p.to_string()).as_deref(), Some("42"));
        let a = parse(&["x", "--review", "9", "--review", "10"]);
        assert_eq!(a.review.iter().map(|r| r.get()).collect::<Vec<_>>(), [9, 10]);
        assert!(a.pr.is_none());
    }

    const PR: &str = r#"{"number":42,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/42","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
    const BASE: &str = "/api/v1/repos/o/r/pulls/42/reviews";

    fn fake(reviews: &str) -> Arc<FakeTransport> {
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, PR),
        );
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f = testing::on(f, "GET", BASE, testing::one_page(reviews));
        let done = r#"{"id":9,"state":"COMMENT"}"#;
        let f =
            testing::on(f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9", Canned::json(200, done));
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/9",
            Canned::json(200, r#"{"id":9,"state":"PENDING"}"#),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/10",
            Canned::json(200, r#"{"id":10,"state":"COMMENT"}"#),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/77",
            Canned::json(404, r#"{"message":"no"}"#),
        );
        let f = testing::on(f, "DELETE", "/api/v1/repos/o/r/pulls/42/reviews/9", testing::empty());
        let f = testing::on(f, "DELETE", "/api/v1/repos/o/r/pulls/42/reviews/10", testing::empty());
        let f = testing::on(
            f,
            "POST",
            "/api/v1/repos/o/r/pulls/42/reviews/9/dismissals",
            Canned::json(200, done),
        );
        let f = testing::on(
            f,
            "POST",
            "/api/v1/repos/o/r/pulls/42/reviews/9/undismissals",
            Canned::json(200, done),
        );
        Arc::new(f)
    }

    const MINE: &str = r#"[{"id":8,"state":"PENDING","user":{"login":"someone"}},{"id":9,"state":"PENDING","user":{"login":"Me"},"comments_count":1}]"#;

    const PULL: &str = "/api/v1/repos/o/r/pulls/42";

    /// [`run`], with what it printed.
    fn say(argv: &[&str], fake: &Arc<FakeTransport>) -> testing::Said {
        let mut full = argv.to_vec();
        full.extend(["-R", "o/r"]);
        testing::run_both(&full, fake, testing::checkout)
    }

    fn shown(e: &forgejo_core::Error) -> String {
        use forgejo_core::error::render::{Color, render};
        render(e, Color::Never)
    }

    fn run(argv: &[&str], fake: &Arc<FakeTransport>) -> forgejo_core::Result<()> {
        let mut full = argv.to_vec();
        full.extend(["-R", "o/r"]);
        testing::run_argv(&full, fake.clone(), testing::checkout)
    }

    /// An empty `-b` on a submit that needs words is a usage error, not a cancel; so is one on a
    /// dismissal, which always needs a reason.
    #[test]
    fn an_empty_body_flag_on_submit_or_dismiss_is_a_usage_error() {
        let bare = r#"[{"id":9,"state":"PENDING","user":{"login":"Me"}}]"#;
        let f = fake(bare);
        let e = run(&["pr", "review", "submit", "42", "-c", "-b", ""], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e:?}");
        assert!(e.to_string().contains("-b/--body"), "{e}");
        let f = with_review(APPROVED);
        let e =
            run(&["pr", "review", "dismiss", "42", "--review", "9", "-b", " "], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e:?}");
        assert!(e.to_string().contains("-b/--body"), "{e}");
    }

    #[test]
    fn submit_with_two_pending_lists_both_ids() {
        let two = r#"[{"id":8,"state":"PENDING","user":{"login":"me"}},{"id":9,"state":"PENDING","user":{"login":"me"}}]"#;
        let f = fake(two);
        let e = run(&["pr", "review", "submit", "42", "-a"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("8, 9"), "{e}");
        assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").is_empty());
    }

    #[test]
    fn submit_needs_a_verdict() {
        let f = fake(MINE);
        let e = run(&["pr", "review", "submit", "42"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--approve"), "{e}");
        assert_eq!(f.call_count(), 0, "refused before any request");
    }

    #[test]
    fn delete_two_with_one_missing_deletes_nothing() {
        let f = fake(MINE);
        let e =
            run(&["pr", "review", "delete", "42", "--review", "9", "--review", "77", "--yes"], &f)
                .unwrap_err();
        // The one failure's own exit code: a missing review is a not-found.
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(format!("{e:?}").contains("77"), "{e:?}");
        assert!(testing::calls(&f, "DELETE", "/api/v1/repos/o/r/pulls/42/reviews/9").is_empty());
        run(&["pr", "review", "delete", "42", "--review", "9", "--review", "10", "--yes"], &f)
            .unwrap();
        assert_eq!(testing::calls(&f, "DELETE", "/api/v1/repos/o/r/pulls/42/reviews/10").len(), 1);
    }

    /// Bug this prevents: an administrator asked "delete review 9 on #42" of a colleague's approval,
    /// one digit off.
    #[test]
    fn deleting_a_review_says_whose_and_what_it_is() {
        let f = with_review(r#"{"id":9,"state":"APPROVED","user":{"login":"bob"}}"#);
        let argv = ["pr", "review", "delete", "42", "--review", "9"];
        let e = run(&argv, &f).unwrap_err();
        assert!(shown(&e).contains("delete review 9 (APPROVED by bob) on #42"), "{}", shown(&e));
        let f = Arc::new(testing::on(
            Arc::into_inner(f).expect("one owner"),
            "DELETE",
            &format!("{BASE}/9"),
            testing::empty(),
        ));
        let said = say(&[&argv[..], &["--yes"]].concat(), &f);
        assert_eq!(said.out, "Deleted review 9 (APPROVED by bob) on #42\n");
    }

    /// [`fake`] with one more review.
    fn with_review(json: &str) -> Arc<FakeTransport> {
        with_review_over(testing::transport(), json)
    }

    /// [`with_review`], after the routes of `first`.
    fn with_review_over(first: FakeTransport, json: &str) -> Arc<FakeTransport> {
        let f = testing::on(first, "GET", PULL, Canned::json(200, PR));
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f = testing::on(f, "GET", BASE, testing::one_page(&format!("[{json}]")));
        let f = testing::on(f, "GET", OWN_REF, own_ref("abc"));
        let f = testing::on(f, "GET", &format!("{BASE}/9"), Canned::json(200, json.to_owned()));
        let answer = |dismissed: bool| {
            Canned::json(200, format!(r#"{{"id":9,"state":"APPROVED","dismissed":{dismissed}}}"#))
        };
        let f = testing::on_fn(f, "POST", &format!("{BASE}/9"), |call| {
            let sent: serde_json::Value = serde_json::from_str(&call.body_str()).unwrap();
            Canned::json(200, format!(r#"{{"id":9,"state":{}}}"#, sent["event"]))
        });
        let f = testing::on(f, "POST", &format!("{BASE}/9/dismissals"), answer(true));
        Arc::new(testing::on(f, "POST", &format!("{BASE}/9/undismissals"), answer(false)))
    }

    /// The body of what was sent to review 9's `action`, `null` for a request without one.
    fn sent(fake: &Arc<FakeTransport>, action: &str) -> Option<serde_json::Value> {
        let call = testing::calls(fake, "POST", &format!("{BASE}/9{action}")).into_iter().next()?;
        Some(serde_json::from_str(&call.body_str()).unwrap_or_default())
    }

    const NOTED: &str = r#"{"id":9,"state":"PENDING","body":"my notes","commit_id":"abc","comments_count":1,"user":{"login":"Me"}}"#;

    /// Bug this prevents: the text of a draft lost when it is submitted without another. Forgejo
    /// replaces it with the one sent, an empty one included.
    #[test]
    fn a_draft_is_submitted_with_the_text_it_has() {
        let f = with_review(NOTED);
        let said = say(&["pr", "review", "submit", "42", "-a"], &f);
        said.result.unwrap();
        assert_eq!(
            (said.out.as_str(), said.err.as_str()),
            ("Submitted review 9 on #42 as APPROVED\n", "")
        );
        let text = |f| sent(f, "").unwrap();
        assert_eq!(text(&f), serde_json::json!({"body": "my notes", "event": "APPROVED"}));
        let f = with_review(NOTED);
        say(&["pr", "review", "submit", "42", "-a", "-b", "better"], &f).result.unwrap();
        assert_eq!(text(&f)["body"], "better");
        // With no text at all, an approval may have none and a comment may not, inline or no.
        let bare = NOTED.replace("my notes", "");
        let f = with_review(&bare);
        say(&["pr", "review", "submit", "42", "-a"], &f).result.unwrap();
        assert_eq!(text(&f)["body"], "");
        let f = with_review(&bare);
        let e = run(&["pr", "review", "submit", "42", "-c", "--no-input"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("requires a body for a COMMENT review"), "{e}");
        assert_eq!(sent(&f, ""), None);
    }

    /// Bug this prevents: a verdict on commits the reviewer has not seen. Forgejo records it for the
    /// head as it is when it is submitted, whatever the review was started on. A comment counts for
    /// nothing, and is only said to move.
    #[test]
    fn a_verdict_on_a_head_the_draft_was_not_started_on_is_refused() {
        let f = with_review(&NOTED.replace(r#""abc""#, r#""0ld1234""#));
        for verdict in ["-a", "-r"] {
            let e = run(&["pr", "review", "submit", "42", verdict], &f).unwrap_err();
            assert_eq!(e.exit_code(), 1, "{e}");
            let said = shown(&e);
            assert!(
                said.contains("the head of #42 is abc now, and your review is of 0ld1234"),
                "{said}"
            );
            assert!(said.contains("fjo pr diff 42"), "{said}");
            assert!(said.contains("--match-head-commit abc"), "{said}");
            assert_eq!(sent(&f, ""), None);
        }
        let said = say(&["pr", "review", "submit", "42", "-c"], &f);
        said.result.unwrap();
        assert!(said.err.contains("the head of #42 has moved"), "{}", said.err);
    }

    /// Bug this prevents: a push while the text is written, or between the look at the pull request
    /// and the submission, approved with the rest.
    #[test]
    fn a_push_before_the_submission_is_refused_and_the_head_can_be_named() {
        const OLD: &str = "abc1234000000000000000000000000000000000";
        const NEW: &str = "def5678000000000000000000000000000000000";
        let on = |heads: [&'static str; 2]| {
            let reads = std::sync::atomic::AtomicUsize::new(0);
            let own = std::sync::atomic::AtomicUsize::new(0);
            let review = format!("[{}]", NOTED.replace("\"abc\"", &format!("\"{OLD}\"")));
            let f = testing::on_fn(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/pulls/42",
                move |_| {
                    let read = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Canned::json(200, PR.replace("\"abc\"", &format!("\"{}\"", heads[read.min(1)])))
                },
            );
            let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
            let f = testing::on(f, "GET", BASE, testing::one_page(&review));
            let one = review.trim_matches(['[', ']']).to_owned();
            let f = testing::on(f, "GET", &format!("{BASE}/9"), Canned::json(200, one));
            let f = testing::on_fn(f, "GET", OWN_REF, move |_| {
                let read = own.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                own_ref(heads[read.min(1)])
            });
            let done = Canned::json(200, r#"{"id":9,"state":"APPROVED"}"#);
            Arc::new(testing::on(f, "POST", &format!("{BASE}/9"), done))
        };
        let submit = ["pr", "review", "submit", "42", "-a", "-b", "fine"];
        let f = on([OLD, NEW]);
        let said = shown(&run(&submit, &f).unwrap_err());
        assert!(said.contains("is def5678000 now, and your review is of abc1234000"), "{said}");
        assert!(said.contains("--body fine") && said.contains(NEW), "{said}");
        assert_eq!(sent(&f, ""), None);
        // Having looked at it.
        let f = on([NEW, NEW]);
        run(&[&submit[..], &["--match-head-commit", "def5678"]].concat(), &f).unwrap();
        assert_eq!(sent(&f, "").unwrap()["body"], "fine");
        // And not another.
        let e = run(&[&submit[..], &["--match-head-commit", "abc1234"]].concat(), &f).unwrap_err();
        assert!(shown(&e).contains("not abc1234"), "{}", shown(&e));
    }

    /// Bug this prevents: an approval recorded for a commit nobody approved. Forgejo records it for the
    /// pull request's own ref, which it moves a while after a push: the reviewer has seen the head.
    #[test]
    fn a_verdict_waits_for_forgejo_to_catch_up_with_the_head() {
        let submit = ["pr", "review", "submit", "42", "-a"];
        let behind = |refs: Vec<Canned>| {
            let first = testing::transport().on_sequence(testing::method("GET"), OWN_REF, refs);
            with_review_over(first, NOTED)
        };
        let f = behind(vec![own_ref("0ld1234")]);
        let said = say(&submit, &f);
        assert!(said.err.contains("waiting a few seconds"), "{}", said.err);
        let e = said.result.unwrap_err();
        assert_eq!(e.exit_code(), 1, "{e}");
        assert!(shown(&e).contains("is abc, and Forgejo still has 0ld1234"), "{}", shown(&e));
        assert_eq!(sent(&f, ""), None);
        let f = behind(vec![own_ref("0ld1234"), own_ref("abc")]);
        say(&submit, &f).result.unwrap();
        assert!(sent(&f, "").is_some());
    }

    /// Bug this prevents: an approval of a commit pushed at the last moment taken for the one asked
    /// for. The answer says what it was recorded for.
    #[test]
    fn a_verdict_recorded_for_another_commit_is_said() {
        for (more, why) in [
            (r#""commit_id":"def5678""#, "for def5678, not abc"),
            (r#""commit_id":"abc","stale":true"#, "as stale"),
        ] {
            let answer = format!(r#"{{"id":9,"state":"APPROVED",{more}}}"#);
            let (first, answer) = (testing::transport(), Canned::json(200, answer));
            let first = testing::on(first, "POST", &format!("{BASE}/9"), answer);
            let f = with_review_over(first, NOTED);
            let said = say(&["pr", "review", "submit", "42", "-a"], &f);
            said.result.unwrap();
            assert!(said.err.contains(why), "{}", said.err);
            let back =
                "`fjo pr review delete 42 --host forge.test -R o/r --review 9` takes it back";
            assert!(said.err.contains(back), "{}", said.err);
        }
    }

    /// Bug this prevents: `--review` naming somebody else's draft and submitting one's own, which is
    /// what Forgejo does with it.
    #[test]
    fn only_a_pending_review_of_yours_is_submitted() {
        for (review, why) in [
            (NOTED.replace("Me", "alice"), "it is alice's"),
            (NOTED.replace("PENDING", "COMMENT"), "only a pending review can be submitted"),
        ] {
            let f = with_review(&review);
            let e = run(&["pr", "review", "submit", "42", "--review", "9", "-a"], &f).unwrap_err();
            assert_eq!(e.exit_code(), 1, "{e}");
            assert!(shown(&e).contains(why), "{}", shown(&e));
            assert_eq!(sent(&f, ""), None);
        }
        let f = with_review(&NOTED.replace("Me", "alice"));
        let e = run(&["pr", "review", "submit", "42", "-a"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(
            shown(&e).contains("fjo pr review 42 --host forge.test -R o/r --pending"),
            "{}",
            shown(&e)
        );
    }

    const APPROVED: &str = r#"{"id":9,"state":"APPROVED","user":{"login":"bob"}}"#;

    #[test]
    fn a_dismissal_needs_a_reason_and_sends_it() {
        let f = with_review(APPROVED);
        let dismiss = ["pr", "review", "dismiss", "42", "--review", "9"];
        let e = run(&[&dismiss[..], &["--no-input"]].concat(), &f).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--body"), "{e}");
        assert_eq!(sent(&f, "/dismissals"), None);
        let said = say(&[&dismiss[..], &["-b", "stale"]].concat(), &f);
        said.result.unwrap();
        assert_eq!(said.out, "Dismissed review 9 on #42\n");
        assert_eq!(sent(&f, "/dismissals"), Some(serde_json::json!({"message": "stale"})));
    }

    /// Bug this prevents: a second dismissal recorded for a review that has one, or a restored one
    /// restored again; and a refusal by Forgejo that does not say why.
    #[test]
    fn a_review_is_dismissed_or_restored_only_when_it_can_be() {
        let gone = APPROVED.replace("}}", r#"},"dismissed":true}"#);
        let dismiss = ["pr", "review", "dismiss", "42", "--review", "9", "-b", "x"];
        let undismiss = ["pr", "review", "undismiss", "42", "--review", "9"];
        for (argv, review, action) in [
            (&dismiss[..], gone.as_str(), "/dismissals"),
            (&undismiss[..], APPROVED, "/undismissals"),
        ] {
            let f = with_review(review);
            let said = say(argv, &f);
            said.result.unwrap();
            assert_eq!(said.out, "");
            assert!(said.err.contains("nothing to do"), "{}", said.err);
            assert_eq!(sent(&f, action), None);
        }
        let f = with_review(&gone);
        let said = say(&undismiss, &f);
        said.result.unwrap();
        assert_eq!(said.out, "Restored review 9 on #42\n");
        assert!(sent(&f, "/undismissals").is_some());

        let f = with_review(&APPROVED.replace("APPROVED", "COMMENT"));
        let e = run(&dismiss, &f).unwrap_err();
        assert!(shown(&e).contains("only an approval or a change request"), "{}", shown(&e));
        assert_eq!(sent(&f, "/dismissals"), None);
    }

    /// A request for a review is listed as one, and Forgejo answers 500 to deleting it.
    #[test]
    fn a_request_for_a_review_is_not_deleted_as_one() {
        let f = with_review(&APPROVED.replace("APPROVED", "REQUEST_REVIEW"));
        let e = run(&["pr", "review", "delete", "42", "--review", "9", "--yes"], &f).unwrap_err();
        assert!(shown(&e).contains("--remove-reviewer"), "{}", shown(&e));
        assert!(testing::calls(&f, "DELETE", &format!("{BASE}/9")).is_empty());
    }
}
