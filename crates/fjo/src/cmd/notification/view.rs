//! `fjo notification view`: one thread, its subject, and the latest comment on it.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::render::error_line;
use forgejo_core::error::{ErrorKind, Resource, Result};
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::NotificationId;
use forgejo_model::{Comment, NotificationThread};

use super::to_status;
use crate::args::ThreadState;
use crate::cmd::support;
use crate::cmd::support::render::{self, Blank};
use crate::cmd::support::{Emit, Interact, WebUrl};
use crate::output::Term;
use crate::runtime::Runtime;

/// How a missing thread is named in the error.
const THREAD: Resource = Resource::Other("notification thread");

#[derive(Debug, ClapArgs)]
#[command(after_long_help = VIEW_HELP)]
pub struct ViewArgs {
    /// The thread's id, as `list` prints it
    #[arg(value_parser = crate::args::refusing::<NotificationId>, value_name = "ID")]
    pub id: NotificationId,
    /// Mark the thread read after showing it, as opening it on the web does
    #[arg(long = "mark-read")]
    pub mark_read: bool,
    /// Open the thread's subject in a browser
    #[arg(short = 'w', long, conflicts_with = "mark_read")]
    pub web: bool,
}

const VIEW_HELP: &str = "\
Shows what the thread is about and the latest comment on it. Unlike opening it on the web, this
does not mark the thread read; --mark-read does, and leaves a pinned thread pinned.

  fjo notification view 42
  fjo notification view 42 --mark-read
  fjo notification view 42 --json subject --jq .subject.html_url";

pub(super) async fn view(rt: &Runtime, emit: &mut Emit, api: &Api, args: &ViewArgs) -> Result<()> {
    let id = args.id;
    let thread = api
        .notify()
        .get_thread(id.get())
        .await
        .map_err(|e| e.retarget_not_found(THREAD, id, None))?;

    if args.web {
        let page = thread.subject.as_ref().map_or("", |s| s.html_url.as_str());
        if !page.is_empty() {
            return Interact::of(rt).open(&WebUrl::from_server(page));
        }
        // The command line was fine; the thread simply has no page (Forgejo describes no subject
        // for one about a commit). Showing it here answers what --web asked better than a usage
        // error would.
        support::note(rt.term(), &format!("thread {id} has no web page; showing it here"));
    }

    // The comment is not part of the document `--json` selects from, so it is not fetched for it.
    let comment =
        if emit.machine() { None } else { latest_comment(rt.term(), api, &thread).await? };
    emit.one_text(&thread, |term| view_text(&thread, comment.as_ref(), term))?;

    if args.mark_read && ThreadState::from(&thread) == ThreadState::Unread {
        api.notify().read_thread(id.get(), &to_status(ThreadState::Read)).await?;
        support::note(rt.term(), &format!("thread {id} is now read"));
    }
    Ok(())
}

/// The latest comment on the thread's subject, when it has one.
///
/// `latest_comment_url` is an API address ending in the comment id; it is read through the
/// thread's repository. The view never fails over it:
///
/// * a comment deleted since (404) is no comment;
/// * the comment route answers `204 No Content` for something that is not a plain comment, which
///   the client reports as a decode failure, as it does a comment this build cannot read. Both
///   are no comment, with a note saying so. Forgejo links only plain comments here (a review does
///   not count), so neither is expected of it.
async fn latest_comment(
    term: &Term,
    api: &Api,
    thread: &NotificationThread,
) -> Result<Option<Comment>> {
    let Some(subject) = &thread.subject else { return Ok(None) };
    let id = subject.latest_comment_url.rsplit('/').next().and_then(|s| s.parse::<i64>().ok());
    let slug = thread.repository.as_ref().and_then(|r| r.full_name.parse::<RepoSlug>().ok());
    let (Some(id), Some(slug)) = (id, slug) else { return Ok(None) };
    match api.issue().get_comment(&slug.owner, &slug.name, id).await {
        Ok(comment) => Ok(Some(comment)),
        Err(e) if e.is_not_found() => Ok(None),
        Err(e) if matches!(e.kind(), ErrorKind::Decode { .. }) => {
            let page = [&subject.latest_comment_html_url, &subject.html_url]
                .into_iter()
                .find(|url| !url.is_empty());
            let see = page.map_or_else(String::new, |page| format!("; see {page}"));
            support::note(
                term,
                &format!("the latest activity is not a comment fjo can show here{see}"),
            );
            Ok(None)
        }
        // Anything else (a 500, a timeout, a 403 on the repository) costs the comment, not the
        // view: the thread itself was read, and that is what was asked for.
        Err(e) => {
            support::warn(&format!("the latest comment could not be read: {}", error_line(&e)));
            Ok(None)
        }
    }
}

/// What the thread is about, then the latest comment rendered as markdown.
///
/// The latest-comment lookup's own failures are the caller's (see [`latest_comment`]); this only
/// lays out what it was given.
fn view_text(thread: &NotificationThread, comment: Option<&Comment>, term: &Term) -> String {
    let subject = thread.subject.as_ref();
    let field = |f: fn(&forgejo_model::NotificationSubject) -> &str| subject.map_or("", f);
    let mut text = match field(|s| &s.title) {
        "" => String::new(),
        title => format!("{title}\n"),
    };
    let rows = [
        ("Repository", thread.repository.as_ref().map_or("", |r| r.full_name.as_str()).to_owned()),
        ("Type", field(|s| s.r#type.as_str()).to_owned()),
        ("State", render::state_cell(term, field(|s| s.state.as_str()))),
        ("Thread", ThreadState::from(thread).to_string()),
        ("Updated", render::ago(thread.updated_at.as_ref(), Blank::Empty)),
        ("URL", field(|s| &s.html_url).to_owned()),
    ];
    for (label, value) in rows.iter().filter(|(_, v)| !v.is_empty()) {
        text.push_str(&format!("{label}: {value}\n"));
    }
    if let Some(c) = comment {
        let who = c.user.as_ref().map_or("someone", |u| u.login.as_str());
        let when = render::ago(c.created_at.as_ref(), Blank::Empty);
        text.push_str(format!("\n─── {who} commented {when}").trim_end());
        text.push('\n');
        let body = render::markdown(term, &c.body);
        text.push_str(&body);
        if !body.ends_with('\n') {
            text.push('\n');
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    fn thread(unread: bool, pinned: bool) -> String {
        format!(
            r#"{{"id":5,"unread":{unread},"pinned":{pinned},"repository":{{"id":1,"full_name":"o/r"}},"subject":{{"title":"Anvils fall too slowly","type":"Issue","state":"open","html_url":"https://forge.test/o/r/issues/3","latest_comment_url":"https://forge.test/api/v1/repos/o/r/issues/comments/42"}}}}"#
        )
    }

    const COMMENT: &str =
        r#"{"id":42,"body":"Have you tried a **heavier** anvil?","user":{"id":2,"login":"bob"}}"#;

    fn server(unread: bool, pinned: bool) -> Arc<FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/notifications/threads/5",
            Canned::json(200, thread(unread, pinned)),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/issues/comments/42", Canned::json(200, COMMENT));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/notifications/threads/9",
            Canned::json(404, r#"{"message":"not found"}"#),
        );
        Arc::new(t::on(
            fake,
            "PATCH",
            "/api/v1/notifications/threads/5",
            Canned::json(205, r#"{"id":5}"#),
        ))
    }

    fn patches(fake: &FakeTransport) -> usize {
        t::calls(fake, "PATCH", "/api/v1/notifications/threads/5").len()
    }

    #[test]
    fn view_shows_the_subject_and_latest_comment() {
        let fake = server(true, false);
        let runs: [&[&str]; 3] = [
            &["notification", "view", "5"],
            &["notification", "view", "5", "--json", "id,unread", "--jq", "."],
            &["notification", "view", "9"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &fake, t::checkout));
        // The comment is not part of the document, so `--json` does not fetch it.
        assert_eq!(t::calls(&fake, "GET", "/api/v1/repos/o/r/issues/comments/42").len(), 1);
    }

    /// Viewing is a read: nothing is marked unless asked.
    #[test]
    fn view_does_not_mark_without_the_flag() {
        let fake = server(true, false);
        t::run_captured(&["notification", "view", "5"], Arc::clone(&fake), t::checkout).0.unwrap();
        assert_eq!(patches(&fake), 0);
    }

    #[test]
    fn view_mark_read_marks_an_unread_thread_and_leaves_a_pinned_one() {
        let fake = server(true, false);
        t::run_captured(
            &["notification", "view", "5", "--mark-read"],
            Arc::clone(&fake),
            t::checkout,
        )
        .0
        .unwrap();
        let calls = t::calls(&fake, "PATCH", "/api/v1/notifications/threads/5");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].query, "to-status=read");

        // Pinned stays pinned, as on the web; read is already read.
        for (unread, pinned) in [(true, true), (false, false)] {
            let fake = server(unread, pinned);
            t::run_captured(
                &["notification", "view", "5", "--mark-read"],
                Arc::clone(&fake),
                t::checkout,
            )
            .0
            .unwrap();
            assert_eq!(patches(&fake), 0, "unread={unread} pinned={pinned}");
        }
    }

    /// The comment route answers a 204 for what is no plain comment, or a body this build cannot
    /// decode, or fails outright. None of them fails the view.
    #[test]
    fn a_latest_comment_that_is_not_a_comment_is_left_out() {
        for reply in [
            Canned::new(204),
            Canned::json(200, r#"{"id":"not a number"}"#),
            Canned::json(500, r#"{"message":"boom"}"#),
            Canned::json(403, r#"{"message":"no"}"#),
        ] {
            let fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/notifications/threads/5",
                Canned::json(200, thread(true, false)),
            );
            let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r/issues/comments/42", reply));
            let (result, out) = t::run_captured(&["notification", "view", "5"], fake, t::checkout);
            result.expect("the view still succeeds");
            assert!(out.contains("Anvils fall too slowly"), "{out}");
            assert!(!out.contains("commented"), "{out}");
        }
    }

    /// On a terminal the body is rendered, and the line after it is decided on what was
    /// rendered: a fenced block that ends the body leaves no newline of its own.
    #[test]
    fn the_rendered_comment_always_ends_its_line() {
        let thread: forgejo_model::NotificationThread =
            serde_json::from_str(&thread(true, false)).expect("a thread");
        for body in ["plain", "ends\n", "```\ncode\n```"] {
            let comment: forgejo_model::Comment =
                serde_json::from_value(serde_json::json!({"id": 1, "body": body}))
                    .expect("a comment");
            let text = super::view_text(&thread, Some(&comment), &crate::output::Term::tty(80));
            assert!(text.ends_with('\n') && !text.ends_with("\n\n\n"), "{body:?}: {text:?}");
        }
    }

    /// In a pipe, `--web` prints the address it would open.
    #[test]
    fn view_web_opens_the_subject() {
        let fake = server(true, false);
        let (result, out) = t::run_captured(
            &["notification", "view", "5", "--web"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(out.trim(), "https://forge.test/o/r/issues/3");
        assert_eq!(patches(&fake), 0);
    }

    /// Bug this prevents: `--web` on a thread with no page failing as a usage error, exit 2,
    /// although the command line was fine. Forgejo sends no subject at all for a commit's thread.
    #[test]
    fn view_web_without_a_page_shows_the_thread() {
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/notifications/threads/7",
            Canned::json(
                200,
                r#"{"id":7,"unread":true,"repository":{"id":1,"full_name":"o/r"},"subject":null}"#,
            ),
        ));
        let (result, out) =
            t::run_captured(&["notification", "view", "7", "--web"], fake, t::checkout);
        result.expect("shown here instead");
        assert!(out.contains("Repository: o/r"), "{out}");
    }

    /// Bug this prevents: `--web --json id` printing a bare address where a script expects JSON.
    #[test]
    fn view_web_refuses_machine_output() {
        let fake = server(true, false);
        let run = ["notification", "view", "5", "--web", "--json", "id"];
        let e = t::run_captured(&run, Arc::clone(&fake), t::checkout).0.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn a_missing_thread_names_the_id() {
        let fake = server(true, false);
        let e = t::run_captured(&["notification", "view", "9"], fake, t::checkout).0.unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        let msg = e.to_string();
        assert!(msg.contains("notification thread") && msg.contains('9'), "{msg}");
    }
}
