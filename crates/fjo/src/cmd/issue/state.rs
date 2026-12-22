//! `fjo issue close`, `reopen`, `delete`, `lock` and `unlock`: the verbs that take several issues.
//!
//! Each issue is read before any is changed. That finds a number nobody has, tells an issue that is
//! in the wanted state already, and refuses a pull request: Forgejo's issue routes take pull
//! requests too, so `fjo issue close 7` would close pull request 7, and `issue delete` delete it.

use forgejo_core::error::{Error, Result};
use forgejo_core::types::ids::IssueIndex;
use forgejo_model::{CreateIssueCommentOption, Issue, StateType};

use super::shared::{self, Cx, IssuePatch};
use super::{CloseArgs, DeleteArgs, LockArgs, TargetsArgs, lock};
use crate::args::OpenClosed;
use crate::cmd::support;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::targets::Plan;

/// Every issue of `targets`, read, for `fjo issue <verb>`; `pr` is the `fjo pr` verb that does the
/// same to a pull request.
async fn issues(cx: &Cx, targets: &TargetsArgs, verb: &str, pr: &str) -> Result<Plan<Issue>> {
    Plan::resolve(
        &targets.numbers,
        async |n: &IssueIndex| {
            let issue = shared::get_issue(cx, *n).await?;
            match issue.pull_request {
                None => Ok(issue),
                Some(_) => Err(is_a_pull_request(cx, *n, verb, pr)),
            }
        },
        |issue| issue.number,
    )
    .await
}

fn is_a_pull_request(cx: &Cx, n: IssueIndex, verb: &str, pr: &str) -> Error {
    let instead = cx.command(&format!("pr {pr}")).operand(&n.to_string());
    support::usage(format!(
        "#{n} is a pull request, which `issue {verb}` leaves alone; use `{instead}`"
    ))
}

pub async fn close(cx: &mut Cx, a: &CloseArgs) -> Result<()> {
    issues(cx, &a.targets, "close", "close")
        .await?
        .run(async |issue| {
            let n = issue.number;
            if issue.state == StateType::Closed {
                if a.comment.is_some() {
                    support::warn(&format!("#{n} is already closed, so the comment was not added"));
                }
                return already(cx, &issue, "closed");
            }
            let mut steps = Steps::default();
            // The comment goes first: closing and *then* failing to explain why is the worse order.
            if let Some(text) = &a.comment {
                let body = CreateIssueCommentOption { body: text.clone(), ..Default::default() };
                cx.api.issue().create_comment(cx.owner()?, cx.name()?, n.get(), &body).await?;
                steps.done(format!("the comment was added to #{n}"));
            }
            let patch = IssuePatch { state: Some(OpenClosed::Closed), ..IssuePatch::default() };
            let issue = shared::patch_issue(cx, n, &patch).await.map_err(|e| {
                let retry = cx.command("issue close").operand(&n.to_string());
                steps.failed(format!("close #{n}"), e, [retry.into()])
            })?;
            emit(cx, &issue, "Closed")
        })
        .await
}

pub async fn reopen(cx: &mut Cx, a: &TargetsArgs) -> Result<()> {
    issues(cx, a, "reopen", "reopen")
        .await?
        .run(async |issue| {
            if issue.state == StateType::Open {
                return already(cx, &issue, "open");
            }
            let patch = IssuePatch { state: Some(OpenClosed::Open), ..IssuePatch::default() };
            let issue = shared::patch_issue(cx, issue.number, &patch).await?;
            emit(cx, &issue, "Reopened")
        })
        .await
}

pub async fn delete(cx: &mut Cx, a: &DeleteArgs) -> Result<()> {
    let plan = issues(cx, &a.targets, "delete", "close").await?;
    let repo = cx.repo()?.to_string();
    plan.confirm(a.yes, |issue| {
        format!("Delete issue #{} ({}) from {repo}", issue.number, issue.title)
    })?;
    plan.run(async |issue| {
        cx.api.issue().delete(cx.owner()?, cx.name()?, issue.number.get()).await?;
        cx.emit.one_text(&issue, |_| format!("Deleted issue #{} ({})\n", issue.number, issue.title))
    })
    .await
}

pub async fn lock(cx: &mut Cx, a: &LockArgs) -> Result<()> {
    let reason = a.reason.or_asked(support::may_prompt())?;
    set_lock(cx, &a.targets, lock::Change::Lock(&reason)).await
}

pub async fn unlock(cx: &mut Cx, a: &TargetsArgs) -> Result<()> {
    set_lock(cx, a, lock::Change::Unlock).await
}

async fn set_lock(cx: &mut Cx, targets: &TargetsArgs, change: lock::Change<'_>) -> Result<()> {
    let verb = change.verb();
    issues(cx, targets, verb, verb)
        .await?
        .run(async |issue| {
            let n = issue.number;
            if !lock::apply(&cx.api, cx.repo()?, n, issue.is_locked, change).await? {
                return already(cx, &issue, change.state());
            }
            // Both routes answer without a body, and only a document needs one.
            let issue = if cx.emit.machine() {
                let mut steps = Steps::default();
                steps.done(format!("#{n} was {}", change.state()));
                shared::get_issue(cx, n).await.map_err(|e| {
                    let retry = cx.command("issue view").operand(&n.to_string());
                    steps.failed(format!("read #{n} back"), e, [retry.into()])
                })?
            } else {
                issue
            };
            emit(cx, &issue, change.done())
        })
        .await
}

/// `issue`, which a verb changed: `Closed issue #4 (It broke)` and its address.
pub fn emit(cx: &mut Cx, issue: &Issue, verb: &str) -> Result<()> {
    cx.emit.one_text(issue, |_| {
        format!("{verb} issue #{} ({})\n{}\n", issue.number, issue.title, issue.html_url)
    })
}

/// `issue`, which was in the wanted `state` before the command: that is what was asked for.
fn already(cx: &mut Cx, issue: &Issue, state: &str) -> Result<()> {
    cx.emit.one_text(issue, |_| {
        let (n, title, url) = (issue.number, &issue.title, &issue.html_url);
        format!("Issue #{n} ({title}) is already {state}\n{url}\n")
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    fn issue(n: u32, more: &str) -> String {
        let url = format!("https://forge.test/o/r/issues/{n}");
        format!(r#"{{"id":{n}0,"number":{n},"title":"T{n}","html_url":"{url}",{more}}}"#)
    }

    /// `o/r`: 4 and 5 are open issues, 6 a closed and locked one, 7 a pull request, and 9 is not
    /// there. Every write is accepted.
    fn server() -> Arc<FakeTransport> {
        let at = |n: u32| format!("/api/v1/repos/o/r/issues/{n}");
        let mut fake = t::transport();
        for (n, more) in [
            (4, r#""state":"open""#),
            (5, r#""state":"open""#),
            (6, r#""state":"closed","is_locked":true"#),
            (7, r#""state":"open","pull_request":{"merged":false}"#),
        ] {
            fake = t::on(fake, "GET", &at(n), Canned::json(200, issue(n, more)));
            fake = t::on_fn(fake, "PATCH", &at(n), move |c| {
                let state = if c.body_str().contains("closed") { "closed" } else { "open" };
                Canned::json(201, issue(n, &format!(r#""state":"{state}""#)))
            });
            let comments = format!("{}/comments", at(n));
            fake = t::on(fake, "POST", &comments, Canned::json(201, r#"{"id":1}"#));
            fake = t::on(fake, "DELETE", &at(n), t::empty());
            for method in ["PUT", "DELETE"] {
                fake = t::on(fake, method, &format!("{}/lock", at(n)), t::empty());
            }
        }
        Arc::new(t::on(fake, "GET", &at(9), Canned::json(404, r#"{"message":"no"}"#)))
    }

    /// `METHOD number[/part] body` of each write.
    fn writes(fake: &FakeTransport) -> Vec<String> {
        let calls = fake.calls().into_iter().filter(|c| c.method.as_str() != "GET");
        calls
            .map(|c| {
                let at = c.path.trim_start_matches("/api/v1/repos/o/r/issues/").to_owned();
                format!("{} {at} {}", c.method, c.body_str()).trim_end().to_owned()
            })
            .collect()
    }

    /// Bug this prevents: closing an issue with the generated `EditIssueOption`, which also
    /// sends `body:""` (erasing the body) and `assignees:[]` (unassigning everybody).
    #[test]
    fn close_sends_only_the_state() {
        let fake = server();
        let (result, said) =
            t::run_captured(&["issue", "close", "4", "-R", "o/r"], fake.clone(), t::checkout);
        result.unwrap();
        assert_eq!(said, "Closed issue #4 (T4)\nhttps://forge.test/o/r/issues/4\n");
        assert_eq!(writes(&fake), [r#"PATCH 4 {"state":"closed"}"#]);
    }

    /// Bug this prevents: `fjo issue close 7` closing pull request 7 and `issue delete 7` deleting
    /// it, since Forgejo's issue routes take both; and the first of three being changed before the
    /// third turns out not to be there.
    #[test]
    fn a_target_that_does_not_fit_changes_none_of_them() {
        for (verb, extra, instead) in [
            ("close", &[][..], "`fjo pr close 7 --host forge.test -R o/r`"),
            ("reopen", &[], "`fjo pr reopen 7 --host forge.test -R o/r`"),
            ("delete", &["--yes"], "`fjo pr close 7 --host forge.test -R o/r`"),
            ("lock", &["-r", "spam"], "`fjo pr lock 7 --host forge.test -R o/r`"),
            ("unlock", &[], "`fjo pr unlock 7 --host forge.test -R o/r`"),
        ] {
            let run = |numbers: &[&str]| {
                let fake = server();
                let argv = [&["issue", verb][..], numbers, extra, &["-R", "o/r"]].concat();
                let e = t::run_argv(&argv, fake.clone(), t::checkout).unwrap_err();
                assert!(writes(&fake).is_empty(), "{argv:?}: {:?}", writes(&fake));
                e
            };
            let e = run(&["7"]);
            assert_eq!(e.exit_code(), 2, "{verb}: {e}");
            assert!(e.to_string().contains(instead), "{verb}: {e}");
            assert_eq!(run(&["9"]).exit_code(), 5, "{verb}");
            let e = run(&["4", "7", "9"]);
            assert!(e.to_string().starts_with("2 of 3 targets"), "{verb}: {e}");
        }
    }

    /// Bug this prevents: a second close commenting on an issue that is closed already, a second
    /// lock failing with a bare 409, and the two that needed the change not getting it.
    #[test]
    fn an_issue_in_the_wanted_state_is_left_alone_and_the_others_are_changed() {
        let run = |argv: &[&str]| {
            let fake = server();
            let argv = [argv, &["-R", "o/r"]].concat();
            let t::Said { result, out, err } = t::run_both(&argv, &fake, t::checkout);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            (writes(&fake), out, err)
        };
        let (sent, out, err) = run(&["issue", "close", "6", "4", "-c", "done"]);
        assert_eq!(sent, [r#"POST 4/comments {"body":"done"}"#, r#"PATCH 4 {"state":"closed"}"#]);
        assert!(out.contains("Issue #6 (T6) is already closed\n"), "{out}");
        assert!(err.contains("#6 is already closed, so the comment was not added"), "{err}");

        let (sent, out, _) = run(&["issue", "reopen", "4", "6"]);
        assert_eq!(sent, [r#"PATCH 6 {"state":"open"}"#]);
        assert!(out.contains("Issue #4 (T4) is already open\n"), "{out}");
        assert!(
            out.ends_with("Reopened issue #6 (T6)\nhttps://forge.test/o/r/issues/6\n"),
            "{out}"
        );

        let (sent, out, err) = run(&["issue", "lock", "4", "6", "-r", "too-heated"]);
        assert_eq!(sent, [r#"PUT 4/lock {"reason":"Too heated"}"#]);
        assert!(out.contains("Locked issue #4") && out.contains("#6 (T6) is already locked"));
        assert!(err.contains("#6 is already locked, and keeps the reason"), "{err}");

        let (sent, out, _) = run(&["issue", "unlock", "4", "6"]);
        assert_eq!(sent, ["DELETE 6/lock"]);
        assert!(out.contains("Unlocked issue #6") && out.contains("#4 (T4) is already unlocked"));
    }

    /// Bug this prevents: "run the command again" said of an issue that has its comment and was not
    /// closed, which comments on it twice.
    #[test]
    fn one_of_several_that_was_commented_on_is_finished_and_not_done_again() {
        let at = "/api/v1/repos/o/r/issues";
        let refused = Canned::json(422, r#"{"message":"no"}"#);
        let fake = [("GET", 4), ("GET", 5)].iter().fold(t::transport(), |fake, (method, n)| {
            let open = Canned::json(200, issue(*n, r#""state":"open""#));
            t::on(fake, method, &format!("{at}/{n}"), open)
        });
        let fake = t::on(fake, "PATCH", &format!("{at}/4"), refused);
        let closed = Canned::json(201, issue(5, r#""state":"closed""#));
        let fake = t::on(fake, "PATCH", &format!("{at}/5"), closed);
        let fake = [4, 5].iter().fold(fake, |fake, n| {
            let made = Canned::json(201, r#"{"id":1}"#);
            t::on(fake, "POST", &format!("{at}/{n}/comments"), made)
        });
        let argv = ["issue", "close", "4", "5", "-c", "done", "-R", "o/r"];
        let e = t::run_captured(&argv, Arc::new(fake), t::checkout).0.expect_err("4 is open");
        let report = &crate::exit::error_json(&e)["error"]["failed"];
        let finish = serde_json::json!(["fjo issue close 4 --host forge.test -R o/r"]);
        assert_eq!((&report[0]["finish"], &report[1]), (&finish, &serde_json::Value::Null));
    }

    #[test]
    fn several_print_one_array_and_one_prints_its_document() {
        let run = |argv: &[&str]| {
            let argv = [argv, &["-R", "o/r", "--json", "number,state"]].concat();
            let (result, out) = t::run_captured(&argv, server(), t::checkout);
            result.unwrap();
            serde_json::from_str::<serde_json::Value>(&out).unwrap()
        };
        assert_eq!(
            run(&["issue", "close", "4", "6"]),
            serde_json::json!([
                {"number": 4, "state": "closed"},
                {"number": 6, "state": "closed"},
            ])
        );
        assert_eq!(run(&["issue", "close", "4"])["number"], 4);
    }

    /// Bug this prevents: a lock that somebody else made between the read and the write, or one
    /// whose answer was lost and that was sent again, ending in an error. Forgejo's 409 has no
    /// body to say what it is.
    #[test]
    fn a_conflict_means_the_conversation_is_locked_already() {
        let at = "/api/v1/repos/o/r/issues/4";
        let fake =
            t::on(t::transport(), "GET", at, Canned::json(200, issue(4, r#""state":"open""#)));
        let fake = t::on(fake, "PUT", &format!("{at}/lock"), Canned::new(409));
        let argv = ["issue", "lock", "4", "-r", "spam", "-R", "o/r"];
        let t::Said { result, out, .. } = t::run_both(&argv, &Arc::new(fake), t::checkout);
        result.unwrap();
        assert!(out.starts_with("Issue #4 (T4) is already locked\n"), "{out}");
    }
}
