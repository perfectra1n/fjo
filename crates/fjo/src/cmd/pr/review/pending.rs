//! `fjo pr review --pending`: start a pending review, or add to the one there is.
//!
//! # Nobody else hears of it, or is told so
//!
//! `POST /pulls/{n}/reviews` with the event `PENDING` leaves the review pending and **sends it all the
//! same**: Forgejo hands every review that arrives there to its notifier, so the text and the inline
//! comments go to everybody who watches the pull request, by mail, notification and feed
//! (`CreatePullReview` calls `SubmitReview` in `services/pull/review.go` whatever the event is).
//! Two other routes do not:
//!
//! * `POST /pulls/{n}/reviews/{id}/comments` files a comment in a review that exists;
//! * the web page's own form for an inline comment starts a pending review for one when there is none.
//!
//! So comments go to the pending review there is by the first, and a new one is started with the first
//! of them by the second, which takes a web session as `pr resolve` does. Neither takes a text:
//! that is given to `pr review submit`. A pending review with a text can only be sent the loud way,
//! which is asked about first.
//!
//! A comment that mentions an issue is heard of all the same: Forgejo shows it on that issue at once
//! ([`super::mentions`]), so it is asked about as well.
//!
//! Each request here is private only while the review it adds to is pending, so [`look`] comes right
//! before every one of them.
//!
//! # The lines
//!
//! A comment on a pending review is on the lines of the commit that review was started on
//! (`review.CommitID`), which is not the head any more after a push.

use forgejo_client::Api;
use forgejo_core::error::render::Carried;
use forgejo_core::http::Method;
use forgejo_core::types::ids::ReviewId;
use forgejo_core::web::WebBody;
use forgejo_core::{Error, Result};
use forgejo_model::{
    CreatePullReviewComment, CreatePullReviewOptions, PullReview, ReviewStateType,
};

use super::super::common::Found;
use super::create::{self, Args, LineComment};
use super::last_look::{Goes, look};
use super::mentions;
use super::place::{self, Shown};
use crate::cmd::support::interact::{self, Action, Interact};
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{self, Emit, usage};
use crate::runtime::Runtime;

pub async fn run(
    rt: &mut Runtime,
    api: &Api,
    found: &Found,
    args: &Args,
    draft: Option<PullReview>,
    comments: Vec<LineComment>,
    emit: &mut Emit,
) -> Result<()> {
    if let Some(draft) = draft {
        return add_to(rt, api, found, args, &draft, comments, emit).await;
    }
    if !args.in_editor {
        let shown = create::shown(api, found, args, &ReviewStateType::Pending, &comments).await?;
        return start(rt, api, found, args, &shown, &comments, emit).await;
    }
    if !args.body.given() {
        can_be_quiet(rt, api).await?;
    }
    let diffed = place::head_diff(api, found).await?;
    let (comments, shown) = create::comments_on_diff(api, found, diffed, &Interact::of(rt)).await?;
    create::keep(&ReviewStateType::Pending, &comments, shown.commit.as_deref());
    if comments.is_empty() && !args.body.given() {
        return Err(interact::cancelled());
    }
    start(rt, api, found, args, &shown, &comments, emit).await
}

/// Add `comments`, or those written in the editor, to `draft`.
async fn add_to(
    rt: &Runtime,
    api: &Api,
    found: &Found,
    args: &Args,
    draft: &PullReview,
    comments: Vec<LineComment>,
    emit: &mut Emit,
) -> Result<()> {
    let (id, n) = (draft.id, found.pr.number.to_string());
    let submit = found.command("pr review submit").operand(&n);
    if args.body.given() || comments.is_empty() && !args.in_editor {
        return Err(usage(format!(
            "you have a pending review on #{n} already ({id}): add inline comments to it with \
             --line or --in-editor, and give its text to `{submit}`"
        )));
    }
    let of = Some(draft.commit_id.as_str()).filter(|sha| !sha.is_empty());
    let head = super::super::common::head_sha(&found.pr);
    let of = of.or(head.as_deref()).unwrap_or_default();
    if let Some(commit) = &args.commit
        && !of.starts_with(commit.as_str())
    {
        return Err(usage(format!(
            "your pending review {id} on #{n} is of commit {}, and so is every comment on it; \
             leave --commit out",
            super::short(of)
        )));
    }
    let (comments, shown) = if args.in_editor {
        let diffed = place::head_diff(api, found).await?;
        if diffed.heads.own.as_deref() != Some(of) {
            return Err(super::conflict(
                format!("review {id} on #{n}"),
                "pending",
                format!(
                    "your pending review is of commit {}, and the head of #{n} has moved since, so \
                     its lines are not the ones the editor would show",
                    super::short(of)
                ),
            )
            .with_hint(format!(
                "`{submit}` finishes it; or add to it with --line, by the lines of that commit"
            )));
        }
        let (comments, shown) =
            create::comments_on_diff(api, found, diffed, &Interact::of(rt)).await?;
        if comments.is_empty() {
            return Err(interact::cancelled());
        }
        create::keep(&ReviewStateType::Pending, &comments, None);
        (comments, shown)
    } else {
        let shown = Shown::of_commit(api, found, of, &comments).await?;
        (comments, shown)
    };
    let placed = shown.place(found, &comments)?;
    heard_at_once(found, args, &comments)?;
    let review = add(api, found, Steps::default(), id, &comments, placed).await?;
    said(rt, found, &review, "added to", emit)
}

/// Ask before a comment that mentions an issue is filed: whoever can read that issue can read the
/// comment there from then on, although the review is pending.
fn heard_at_once(found: &Found, args: &Args, comments: &[LineComment]) -> Result<()> {
    let page = found.pr.html_url.split_once("//").and_then(|(_, rest)| rest.split('/').next());
    let mention = |c: &LineComment| {
        let to = mentions::first(&c.body, found.pr.number, page)?;
        Some(format!("{}:{} mentions {to}", c.path, c.line))
    };
    let all: Vec<String> = comments.iter().filter_map(mention).collect();
    if all.is_empty() {
        return Ok(());
    }
    interact::confirm(
        args.yes,
        Action::Question(&format!(
            "{}. Forgejo shows such a comment on the issue at once, to everybody who can read that \
             issue, although the review stays pending. File it?",
            all.join(", ")
        )),
    )
}

/// File `placed`, which are `comments`, in the pending review `id`, one by one: the route takes no
/// more. One that fails is reported with what has been filed, and the command that files the rest.
/// The answer is the review as it is afterwards, which is still pending.
async fn add(
    api: &Api,
    found: &Found,
    mut steps: Steps,
    id: ReviewId,
    comments: &[LineComment],
    placed: Vec<CreatePullReviewComment>,
) -> Result<PullReview> {
    let (owner, name, index) = (&found.slug.owner, &found.slug.name, found.index());
    for (i, comment) in placed.iter().enumerate() {
        let sent = match look(api, found, Goes::Into(id)).await {
            Ok(()) => {
                api.repo().create_pull_review_comment(owner, name, index, id.get(), comment).await
            }
            Err(e) => Err(e),
        };
        let at = at(&comments[i]);
        if let Err(e) = sent {
            let rest = left(found, &steps, &e, &comments[i..]);
            return Err(steps.failed(format!("add the comment on {at}"), e, rest));
        }
        steps.done(format!("the comment on {at} was added to your pending review {id}"));
    }
    interact::delivered();
    // Somebody can have submitted it between the last look and the comment after it.
    let review = match api.repo().get_pull_review(owner, name, index, id.get()).await {
        Ok(review) => review,
        Err(e) => return Err(steps.failed(format!("read review {id} back"), e, None)),
    };
    if review.state == ReviewStateType::Pending {
        return Ok(review);
    }
    let why = format!(
        "your pending review {id} was submitted while comments were added to it, so they are public"
    );
    let e =
        super::conflict(format!("review {id} on #{}", found.pr.number), review.state.as_str(), why);
    Err(steps.failed("keep them to yourself", e, None))
}

fn at(comment: &LineComment) -> String {
    format!("{}:{}", comment.path, comment.line)
}

/// The command that files `comments`, which `e` kept from it, where a report of `steps` gives one.
fn left(found: &Found, steps: &Steps, e: &Error, comments: &[LineComment]) -> Option<Carried> {
    (!comments.is_empty() && steps.reports(e)).then(|| {
        let n = found.pr.number.to_string();
        let again = found.command("pr review").operand(&n).flag("--pending");
        create::comments_again(again, comments).into()
    })
}

/// Start a pending review of the commit of `shown`, with `comments`.
pub async fn start(
    rt: &mut Runtime,
    api: &Api,
    found: &Found,
    args: &Args,
    shown: &Shown,
    comments: &[LineComment],
    emit: &mut Emit,
) -> Result<()> {
    let placed = shown.place(found, comments)?;
    if args.body.given() {
        return start_aloud(rt, api, found, args, shown, (comments, placed), emit).await;
    }
    if placed.is_empty() {
        let submit = found.command("pr review submit").operand(&found.pr.number.to_string());
        return Err(usage(format!(
            "a pending review starts with an inline comment: add one with --line, --comments-file \
             or --in-editor. Its text is given to `{submit}`"
        )));
    }
    can_be_quiet(rt, api).await?;
    heard_at_once(found, args, comments)?;
    // One started meanwhile takes the comment as well, on its own commit's lines.
    look(api, found, Goes::First).await?;
    let commit = shown.commit.as_deref().unwrap_or_default();
    let path = format!(
        "{}/{}/pulls/{}/files/reviews/comments",
        found.slug.owner,
        found.slug.name,
        found.index()
    );
    let form = comment_form(&comments[0], &placed[0], &found.pr.merge_base, commit);
    if let Err(e) = crate::web::submit(rt, Method::POST, &path, WebBody::Form(form)).await {
        return Err(create::with_what_is_left(api, found, comments, e).await);
    }
    // It is filed, so whatever fails from here on leaves only the others to send.
    let mut steps = Steps::default();
    let (first, others) = (at(&comments[0]), &comments[1..]);
    steps.done(format!("the comment on {first} was filed, in a pending review it started"));
    let started = super::mine(api, found).await.and_then(|mine| {
        mine.into_iter().next().ok_or_else(|| {
            super::conflict(
                format!("pull request #{}", found.pr.number),
                "unknown",
                "Forgejo shows no pending review of yours with it: one that was submitted meanwhile \
                 has made it public"
                    .to_owned(),
            )
        })
    });
    let review = match started {
        Ok(review) => review,
        Err(e) => {
            let rest = left(found, &steps, &e, others);
            interact::delivered();
            return Err(steps.failed("find that review", e, rest));
        }
    };
    let rest = placed.into_iter().skip(1).collect();
    let review = add(api, found, steps, review.id, others, rest).await?;
    said(rt, found, &review, "started", emit)
}

/// Start one with a text, which everybody hears of at once.
async fn start_aloud(
    rt: &Runtime,
    api: &Api,
    found: &Found,
    args: &Args,
    shown: &Shown,
    (comments, placed): (&[LineComment], Vec<CreatePullReviewComment>),
    emit: &mut Emit,
) -> Result<()> {
    let n = found.pr.number;
    let why = "Forgejo requires a body for a PENDING review";
    let body = super::words(rt, &args.body, "Review body", why)?;
    let and = if placed.is_empty() { "" } else { " and the inline comments" };
    interact::confirm(
        args.yes,
        Action::Question(&format!(
            "Forgejo sends the text{and} to everybody who watches #{n} now, although the review \
             stays pending. (Without a text, inline comments wait until you submit the review.) \
             Send it?"
        )),
    )?;
    let options = CreatePullReviewOptions {
        body: Some(body),
        event: Some(ReviewStateType::Pending),
        comments: (!placed.is_empty()).then_some(placed),
        commit_id: shown.commit.clone(),
    };
    look(api, found, Goes::Alone).await?;
    let (review, ended) = create::post(api, found, &options, comments).await?;
    if emit.machine() {
        return support::print_and_end(ended, || emit.json(&review));
    }
    ended?;
    said(rt, found, &review, "started", emit)
}

/// Refuses to start a review quietly where that cannot be: there is no web session, or it is another
/// account's, whose review it would be.
async fn can_be_quiet(rt: &mut Runtime, api: &Api) -> Result<()> {
    crate::web::require_session(rt).map_err(|e| {
        e.with_hint(
            "Forgejo's API starts no pending review without telling everybody who watches the pull \
             request; its web page does. With a text (-b), fjo asks whether to do that",
        )
    })?;
    let Some(session) = rt.load_web_credential()? else { return Ok(()) };
    let me = crate::args::user::me(api).await?;
    if session.user.eq_ignore_ascii_case(&me) {
        return Ok(());
    }
    Err(usage(format!(
        "the web session is {}'s, and you act as {me}: a pending review started with it would be \
         {0}'s",
        session.user
    )))
}

/// The form that the web page's "Start review" button under a line posts.
fn comment_form(
    comment: &LineComment,
    placed: &CreatePullReviewComment,
    merge_base: &str,
    commit: &str,
) -> Vec<(String, String)> {
    let side = match comment.side {
        create::Side::New => "proposed",
        create::Side::Old => "previous",
    };
    [
        ("origin", "diff"),
        ("content", comment.body.as_str()),
        ("side", side),
        ("line", &comment.line.to_string()),
        ("path", placed.path.as_deref().unwrap_or(&comment.path)),
        ("before_commit_id", merge_base),
        ("latest_commit_id", commit),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

/// Print `review`, or say what became of it.
fn said(
    rt: &Runtime,
    found: &Found,
    review: &PullReview,
    did: &str,
    emit: &mut Emit,
) -> Result<()> {
    if emit.machine() {
        return emit.json(review);
    }
    let (id, n) = (review.id, found.pr.number);
    let submit = found.command("pr review submit").operand(&n.to_string());
    support::note(
        rt.term(),
        &format!("{did} pending review {id} on #{n}; finish it with `{submit}`"),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::super::testing::{
        DIFF, DRAFT, HEAD, OWN_REF, PR, PULL, REVIEWS, own_ref, review, taken,
    };
    use crate::cmd::support::testing;
    use crate::runtime::testing::web_session_of;

    const WEB: &str = "/o/r/pulls/42/files/reviews/comments";
    const NINE: &str = "/api/v1/repos/o/r/pulls/42/reviews/9";
    const OF_9: &str = "/api/v1/repos/o/r/pulls/42/reviews/9/comments";

    /// Pull request 42. The caller has the pending review [`DRAFT`] from the start, or once the web
    /// page's form has started one. `comments` answers each comment added to it.
    fn fake(
        started: bool,
        comments: impl Fn(usize) -> Canned + Send + Sync + 'static,
    ) -> Arc<FakeTransport> {
        fake_over(testing::transport(), started, comments)
    }

    /// [`fake`], after the routes of `first`.
    fn fake_over(
        first: FakeTransport,
        started: bool,
        comments: impl Fn(usize) -> Canned + Send + Sync + 'static,
    ) -> Arc<FakeTransport> {
        let there = Arc::new(AtomicUsize::new(usize::from(started)));
        let start = Arc::clone(&there);
        let f = testing::on(first, "GET", PULL, Canned::json(200, PR));
        let f = testing::on(f, "GET", &format!("{PULL}.diff"), Canned::text(200, DIFF));
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f = testing::on_fn(f, "GET", REVIEWS, move |_| {
            testing::one_page(if there.load(Ordering::SeqCst) == 0 { "[]" } else { DRAFT })
        });
        let f = testing::on_fn(f, "POST", WEB, move |_| {
            start.store(1, Ordering::SeqCst);
            Canned::html(200, "<div></div>")
        });
        let f = testing::on(f, "GET", OWN_REF, own_ref(HEAD));
        let f = testing::on(f, "GET", NINE, nine("PENDING"));
        let nth = AtomicUsize::new(0);
        let f =
            testing::on_fn(f, "POST", OF_9, move |_| comments(nth.fetch_add(1, Ordering::SeqCst)));
        Arc::new(testing::on_fn(f, "POST", REVIEWS, taken))
    }

    /// Review 9 on its own.
    fn nine(state: &str) -> Canned {
        Canned::json(200, DRAFT.trim_matches(['[', ']']).replace("PENDING", state))
    }

    fn filed(_: usize) -> Canned {
        Canned::json(200, r#"{"id":1}"#)
    }

    /// The writes, in order.
    fn writes(fake: &FakeTransport) -> Vec<String> {
        testing::requests(fake).into_iter().filter(|r| r.starts_with("POST")).collect()
    }

    /// Bug this prevents: a pending review that everybody hears of. The API sends one out like any
    /// other, so it is started with the form of the web page, and no text is put into it.
    #[test]
    fn inline_comments_start_a_pending_review_without_telling_anybody() {
        web_session_of(Some("Me"));
        let fake = fake(false, filed);
        let two = ["--pending", "--line", "README.md:2=a", "--old-line", "src/new.rs:9=b"];
        let said = review(&two, &fake);
        said.result.unwrap();
        assert_eq!(writes(&fake), [format!("POST {WEB}"), format!("POST {OF_9}")]);
        let form = testing::calls(&fake, "POST", WEB)[0].body.clone().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&form),
            format!(
                "origin=diff&content=a&side=proposed&line=2&path=README.md\
                 &before_commit_id=def0000000000000000000000000000000000000&latest_commit_id={HEAD}"
            )
        );
        assert_eq!(
            testing::body(&fake, "POST", OF_9),
            serde_json::json!({"path": "src/old.rs", "body": "b", "old_position": 9})
        );
    }

    /// The answers of `path`, one after the other, and then the last of them.
    fn turns(path: &str, answers: Vec<Canned>) -> FakeTransport {
        testing::transport().on_sequence(testing::method("GET"), path, answers)
    }

    /// [`fake`], where review 9 is in each of `states` in turn.
    fn states(started: bool, states: &[&str]) -> Arc<FakeTransport> {
        let states = states.iter().map(|state| nine(state)).collect();
        fake_over(turns(NINE, states), started, filed)
    }

    fn rendered(e: &forgejo_core::Error) -> String {
        forgejo_core::error::render::render(e, forgejo_core::error::render::Color::Never)
    }

    const TWO: [&str; 5] = ["--pending", "--line", "README.md:1=a", "--line", "README.md:2=b"];

    /// Bug this prevents: comments made public one by one, as they were added to a pending review that
    /// somebody submitted in the browser meanwhile.
    #[test]
    fn nothing_is_added_to_a_review_that_is_not_pending_any_more() {
        for (started, seen, sent) in [(true, 0, 0), (true, 1, 1), (false, 0, 0)] {
            web_session_of(Some("me"));
            let mut now = vec!["PENDING"; seen];
            now.push("COMMENT");
            let fake = states(started, &now);
            let e = review(&TWO, &fake).result.unwrap_err();
            assert_eq!(e.exit_code(), 1, "{e}");
            let said = rendered(&e);
            assert!(said.contains("was submitted, so what is in it is public"), "{said}");
            assert_eq!(testing::calls(&fake, "POST", OF_9).len(), sent, "{said}");
        }
        // And the last one is not said to be private when it is not.
        let fake = states(true, &["PENDING", "PENDING", "APPROVED"]);
        let said = rendered(&review(&TWO, &fake).result.unwrap_err());
        assert!(said.contains("so they are public"), "{said}");
        assert!(said.contains("the comment on README.md:2 was added"), "{said}");
    }

    /// Bug this prevents: a draft started elsewhere while the text was written, published by a
    /// pending review with a text, which Forgejo sends to everybody.
    #[test]
    fn a_text_is_not_sent_with_a_draft_started_meanwhile() {
        let pages = vec![testing::one_page("[]"), testing::one_page(DRAFT)];
        let fake = fake_over(turns(REVIEWS, pages), false, filed);
        let e = review(&["--pending", "-b", "x", "--yes"], &fake).result.unwrap_err();
        assert!(rendered(&e).contains("you have a pending review on #42 already"), "{e}");
        assert_eq!(writes(&fake), [""; 0]);
    }

    /// Bug this prevents: the first comment filed twice, as "was not sent" was said of it when only
    /// the look at what became of it failed.
    #[test]
    fn a_first_comment_that_is_filed_is_not_sent_again() {
        let blind = || {
            web_session_of(Some("me"));
            let down = Canned::json(500, r#"{"message":"db"}"#);
            let pages = vec![testing::one_page("[]"), testing::one_page("[]"), down];
            fake_over(turns(REVIEWS, pages), false, filed)
        };
        let fake = blind();
        let said = rendered(&review(&TWO, &fake).result.unwrap_err());
        assert_eq!(writes(&fake), [format!("POST {WEB}")]);
        assert!(said.contains("the comment on README.md:1 was filed"), "{said}");
        let file = said.split_whitespace().find(|w| w.contains("fjo-body")).expect("a file");
        let left = std::fs::read_to_string(file.trim_matches('`')).unwrap();
        assert!(!left.contains("\"a\"") && left.contains("\"b\""), "{left}");
        let said = rendered(&review(&TWO[..3], &blind()).result.unwrap_err());
        assert!(said.contains("the comment on README.md:1 was filed"), "{said}");
        assert!(!said.contains("--comments-file"), "nothing is left: {said}");
    }

    /// Bug this prevents: a comment read in an issue it mentions while its author takes it for private.
    #[test]
    fn a_comment_that_mentions_an_issue_is_asked_about_first() {
        for started in [true, false] {
            web_session_of(Some("me"));
            let fake = fake(started, filed);
            let words =
                ["--pending", "--line", "README.md:1=fine", "--line", "README.md:2=as in #12"];
            let e = review(&words, &fake).result.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            let said = e.to_string();
            assert!(said.contains("README.md:2 mentions #12") && said.contains("--yes"), "{said}");
            assert_eq!(writes(&fake), [""; 0]);
            web_session_of(Some("me"));
            review(&[&words[..], &["--yes"]].concat(), &fake).result.unwrap();
            assert_eq!(writes(&fake).len(), 2);
        }
    }

    /// What can only be sent to everybody is asked about, and never sent by itself.
    #[test]
    fn a_pending_review_with_a_text_is_sent_only_when_told_to() {
        let fake = fake(false, filed);
        let words = ["--pending", "-b", "first pass", "--line", "README.md:2=later"];
        let e = review(&words, &fake).result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let said = e.to_string();
        assert!(said.contains("the text and the inline comments to everybody"), "{said}");
        assert!(said.contains("--yes"), "{said}");
        assert_eq!(writes(&fake), [""; 0]);
        review(&[&words[..], &["--yes"]].concat(), &fake).result.unwrap();
        let sent = testing::body(&fake, "POST", REVIEWS);
        assert_eq!((&sent["event"], &sent["body"]), (&"PENDING".into(), &"first pass".into()));
        assert_eq!(sent["commit_id"], HEAD);
    }

    /// Without a web session, or with another account's, nothing is started.
    #[test]
    fn a_quiet_start_takes_the_accounts_own_web_session() {
        let line = ["--pending", "--line", "README.md:2=x"];
        for (whose, why) in [(None, "--with-password"), (Some("alice"), "alice's")] {
            web_session_of(whose);
            let fake = fake(false, filed);
            let e = review(&line, &fake).result.unwrap_err();
            let said =
                forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
            assert!(said.contains(why), "{said}");
            assert_eq!(writes(&fake), [""; 0]);
        }
        let e = review(&["--pending"], &fake(false, filed)).result.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("starts with an inline comment"), "{e}");
    }

    /// Bug this prevents: comments added to a draft sent to everybody, and its text replaced.
    #[test]
    fn comments_are_added_to_the_draft_there_is_and_a_text_is_not() {
        web_session_of(None);
        let fake = fake(true, filed);
        review(&["--pending", "--line", "README.md:2=x"], &fake).result.unwrap();
        assert_eq!(writes(&fake), [format!("POST {OF_9}")]);
        for words in [&["--pending", "-b", "new"][..], &["--pending"]] {
            let e = review(words, &fake).result.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains("pr review submit"), "{e}");
        }
        let other = ["--pending", "--line", "README.md:2=x", "--commit", "fff1111"];
        let e = review(&other, &fake).result.unwrap_err();
        assert!(e.to_string().contains("is of commit"), "{e}");
        assert_eq!(writes(&fake).len(), 1);
    }

    /// Bug this prevents: comments filed twice by a second attempt. Those that are in are named, and
    /// the command given sends the others.
    #[test]
    fn a_comment_that_fails_leaves_the_rest_to_a_command() {
        let refuse =
            |n| if n == 1 { Canned::json(500, r#"{"message":"blame"}"#) } else { filed(n) };
        let fake = fake(true, refuse);
        let three = [
            "--pending",
            "--line",
            "README.md:1=a",
            "--line",
            "README.md:2=b",
            "--line",
            "README.md:3=c",
        ];
        let e = review(&three, &fake).result.unwrap_err();
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(said.contains("the comment on README.md:1 was added"), "{said}");
        let file = said
            .split_whitespace()
            .find(|w| w.contains("fjo-body"))
            .unwrap_or_else(|| panic!("{said}"));
        let left = std::fs::read_to_string(file.trim_matches('`')).unwrap();
        assert!(!left.contains("\"a\"") && left.contains("\"b\"") && left.contains("\"c\""));
    }
}
