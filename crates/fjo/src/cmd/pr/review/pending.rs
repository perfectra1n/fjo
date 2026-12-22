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
//! # The lines
//!
//! A comment on a pending review is on the lines of the commit that review was started on
//! (`review.CommitID`), which is not the head any more after a push.

use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::http::Method;
use forgejo_core::web::WebBody;
use forgejo_model::{
    CreatePullReviewComment, CreatePullReviewOptions, PullReview, ReviewStateType,
};

use super::super::common::Found;
use super::create::{self, Args, LineComment};
use super::place::Shown;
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
        let shown = create::shown(api, found, args, &comments).await?;
        return start(rt, api, found, args, &shown, &comments, emit).await;
    }
    if !args.body.given() {
        can_be_quiet(rt, api).await?;
    }
    let (comments, shown) = create::comments_on_diff(api, found, &Interact::of(rt)).await?;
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
        if head.as_deref() != Some(of) {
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
        let (comments, shown) = create::comments_on_diff(api, found, &Interact::of(rt)).await?;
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
    let steps = Steps::default();
    add(api, found, steps, id.get(), &comments, placed).await?;
    said(rt, api, found, id.get(), "added to", emit).await
}

/// File `placed`, which are `comments`, in review `id`, one by one: the route takes no more. One that
/// fails is reported with what has been filed, and the command that files the rest.
async fn add(
    api: &Api,
    found: &Found,
    mut steps: Steps,
    id: i64,
    comments: &[LineComment],
    placed: Vec<CreatePullReviewComment>,
) -> Result<()> {
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    for (i, comment) in placed.iter().enumerate() {
        let sent =
            api.repo().create_pull_review_comment(owner, name, found.index(), id, comment).await;
        let at = format!("{}:{}", comments[i].path, comments[i].line);
        if let Err(e) = sent {
            let retry = steps.reports(&e).then(|| {
                let again = found
                    .command("pr review")
                    .operand(&found.pr.number.to_string())
                    .flag("--pending");
                create::comments_again(again, &comments[i..]).into()
            });
            return Err(steps.failed(format!("add the comment on {at}"), e, retry));
        }
        steps.done(format!("the comment on {at} was added to your pending review {id}"));
    }
    interact::delivered();
    Ok(())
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
        return start_aloud(rt, api, found, args, shown, placed, emit).await;
    }
    if placed.is_empty() {
        let submit = found.command("pr review submit").operand(&found.pr.number.to_string());
        return Err(usage(format!(
            "a pending review starts with an inline comment: add one with --line, --comments-file \
             or --in-editor. Its text is given to `{submit}`"
        )));
    }
    can_be_quiet(rt, api).await?;
    // One started meanwhile takes the comment as well, on its own commit's lines.
    if let Some(other) = super::mine(api, found).await?.into_iter().next() {
        return Err(super::conflict(
            format!("review {} on #{}", other.id, found.pr.number),
            "pending",
            "you started another pending review meanwhile; nothing was added to it".to_owned(),
        ));
    }
    let commit = shown.commit.as_deref().unwrap_or_default();
    let path = format!(
        "{}/{}/pulls/{}/files/reviews/comments",
        found.slug.owner,
        found.slug.name,
        found.index()
    );
    let form = comment_form(&comments[0], &placed[0], &found.pr.merge_base, commit);
    if let Err(e) = crate::web::submit(rt, Method::POST, &path, WebBody::Form(form)).await {
        return Err(create::with_what_is_left(api, found, e).await);
    }
    let Some(review) = super::mine(api, found).await?.into_iter().next() else {
        return Err(super::conflict(
            format!("pull request #{}", found.pr.number),
            "unknown",
            "Forgejo took the first comment, and shows no pending review of yours with it"
                .to_owned(),
        ));
    };
    let id = review.id.get();
    let mut steps = Steps::default();
    steps.done(format!("your pending review {id} was started with the first comment"));
    let rest = placed.into_iter().skip(1).collect();
    add(api, found, steps, id, &comments[1..], rest).await?;
    said(rt, api, found, id, "started", emit).await
}

/// Start one with a text, which everybody hears of at once.
async fn start_aloud(
    rt: &Runtime,
    api: &Api,
    found: &Found,
    args: &Args,
    shown: &Shown,
    placed: Vec<CreatePullReviewComment>,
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
    let review = create::post(api, found, &options).await?;
    said(rt, api, found, review.id.get(), "started", emit).await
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

/// Print review `id` as it is now, or say what became of it.
async fn said(
    rt: &Runtime,
    api: &Api,
    found: &Found,
    id: i64,
    did: &str,
    emit: &mut Emit,
) -> Result<()> {
    if emit.machine() {
        let (owner, name) = (&found.slug.owner, &found.slug.name);
        let review = api.repo().get_pull_review(owner, name, found.index(), id).await?;
        return emit.json(&review);
    }
    let n = found.pr.number;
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

    use super::super::testing::{DIFF, DRAFT, HEAD, PR, PULL, REVIEWS, review};
    use crate::cmd::support::testing;
    use crate::runtime::testing::web_session_of;

    const WEB: &str = "/o/r/pulls/42/files/reviews/comments";
    const OF_9: &str = "/api/v1/repos/o/r/pulls/42/reviews/9/comments";

    /// Pull request 42. The caller has the pending review [`DRAFT`] from the start, or once the web
    /// page's form has started one. `comments` answers each comment added to it.
    fn fake(
        started: bool,
        comments: impl Fn(usize) -> Canned + Send + Sync + 'static,
    ) -> Arc<FakeTransport> {
        let there = Arc::new(AtomicUsize::new(usize::from(started)));
        let start = Arc::clone(&there);
        let f = testing::on(testing::transport(), "GET", PULL, Canned::json(200, PR));
        let f = testing::on(f, "GET", &format!("{PULL}.diff"), Canned::text(200, DIFF));
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f = testing::on_fn(f, "GET", REVIEWS, move |_| {
            testing::one_page(if there.load(Ordering::SeqCst) == 0 { "[]" } else { DRAFT })
        });
        let f = testing::on_fn(f, "POST", WEB, move |_| {
            start.store(1, Ordering::SeqCst);
            Canned::html(200, "<div></div>")
        });
        let nth = AtomicUsize::new(0);
        let f =
            testing::on_fn(f, "POST", OF_9, move |_| comments(nth.fetch_add(1, Ordering::SeqCst)));
        let sent = r#"{"id":9,"state":"PENDING","comments_count":0}"#;
        Arc::new(testing::on(f, "POST", REVIEWS, Canned::json(200, sent)))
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
