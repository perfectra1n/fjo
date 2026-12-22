//! A command that did one thing and not another: what is left undone is the answer, whatever became
//! of the printing, and says where to look.

use std::sync::Arc;

use forgejo_core::ErrorKind;
use forgejo_core::context::git::FakeGit;
use forgejo_core::error::render::{Color, render};
use forgejo_core::http::transport::Canned;

use crate::cmd::support::testing as t;

const HOOK: &str = r#"{"id":4,"type":"forgejo","active":true,"events":["push"],"config":{"url":"https://h.test/x"}}"#;
const PRIVATE: &str = r#"{"id":2,"name":"n","full_name":"o/n","private":true,"owner":{"login":"o"},
    "default_branch":"main","html_url":"https://forge.test/o/n","clone_url":"https://forge.test/o/n.git"}"#;
const FORK: &str = r#"{"name":"n","full_name":"me/n","fork":true,"parent":{"full_name":"o/r"},
    "html_url":"https://forge.test/me/n","clone_url":"https://forge.test/me/n.git"}"#;
const ISSUE: &str =
    r#"{"id":70,"number":7,"title":"T","html_url":"https://forge.test/o/r/issues/7"}"#;
const COMMENT: &str = r#"{"id":12,"html_url":"https://forge.test/o/r/issues/7#issuecomment-12"}"#;

/// An instance that does the first step of each command below and not the rest.
fn forge() -> Arc<forgejo_core::http::FakeTransport> {
    let fake = [
        ("POST", "/api/v1/repos/o/r/hooks", 201, HOOK),
        ("GET", "/api/v1/repos/o/r/hooks/4", 200, HOOK),
        ("PATCH", "/api/v1/repos/o/r/hooks/4", 200, HOOK),
        ("GET", "/api/v1/user", 200, r#"{"login":"o"}"#),
        ("GET", "/api/v1/users/o", 200, r#"{"id":1,"login":"o"}"#),
        ("GET", "/api/v1/orgs/o", 404, "{}"),
        ("POST", "/api/v1/user/repos", 201, PRIVATE),
        ("POST", "/api/v1/repos/migrate", 201, PRIVATE),
        ("PATCH", "/api/v1/repos/o/r", 200, PRIVATE),
        ("GET", "/api/v1/repos/o/r", 200, PRIVATE),
        ("POST", "/api/v1/repos/o/r/forks", 202, FORK),
        ("GET", "/api/v1/repos/o/n", 200, FORK),
        ("POST", "/api/v1/repos/o/r/issues", 201, ISSUE),
        ("GET", "/api/v1/repos/o/r/issues/7", 200, ISSUE),
        ("GET", "/api/v1/repos/o/r/issues/7/assets", 200, "[]"),
        ("POST", "/api/v1/repos/o/r/issues/7/comments", 201, COMMENT),
        ("PATCH", "/api/v1/repos/o/r/issues/7", 200, ISSUE),
        ("GET", "/api/v1/users/ada", 200, r#"{"id":3,"login":"ada"}"#),
        ("POST", "/api/v1/repos/o/r/issues/7/labels", 200, "[]"),
        ("POST", "/api/v1/orgs/acme/hooks", 201, HOOK),
        ("DELETE", "/api/v1/repos/o/r/tags/v1", 204, ""),
        ("GET", "/api/v1/repos/o/r/tags/v1", 200, r#"{"name":"v1"}"#),
        ("GET", "/api/v1/repos/o/r/releases/tags/v1", 404, "{}"),
        ("POST", "/api/v1/repos/o/r/issues/comments/12/assets", 500, r#"{"message":"disk"}"#),
    ];
    let fake = fake.into_iter().fold(t::transport(), |fake, (method, path, status, body)| {
        t::on(fake, method, path, Canned::json(status, body))
    });
    let lists = [
        ("milestones", r#"[{"id":3,"title":"M","state":"open"}]"#),
        ("labels", r#"[{"id":5,"name":"bug"}]"#),
        ("tags", r#"[{"name":"v1"}]"#),
        ("git/refs/tags", "[]"),
        ("releases", "[]"),
    ];
    let fake = lists.into_iter().fold(fake, |fake, (list, items)| {
        t::on_fn(fake, "GET", &format!("/api/v1/repos/o/r/{list}"), |call| t::paged(call, items))
    });
    let uploads = "/api/v1/repos/o/r/issues/7/assets";
    Arc::new(t::on_fn(fake, "POST", uploads, |call| match call.query_param("name") {
        Some("one") => Canned::json(201, r#"{"id":20,"name":"one","size":3}"#),
        _ => Canned::json(500, r#"{"message":"disk"}"#),
    }))
}

/// A checkout in which a clone, or any other git command that runs, fails.
fn git() -> FakeGit {
    FakeGit::repo()
        .with_response(forgejo_core::context::git::GitOutput::failure(128, "fatal: no space"))
}

/// Bug this prevents: a filter that fails on what a command made taking the place of what the
/// command could not do: "the command itself succeeded", and for a server's refusal exit 1.
/// `fjo ci rerun`, which prints no document, has a test of its own.
#[test]
fn a_failed_print_does_not_take_the_place_of_a_failed_step() {
    let dir = tempfile::tempdir().expect("a directory");
    let [one, two] = ["one", "two"].map(|name| {
        let path = dir.path().join(name);
        std::fs::write(&path, name).expect("a file");
        path.display().to_string()
    });
    let hook = "https://h.test/x";
    let cases: &[(&[&str], i32, &str)] = &[
        (
            &["webhook", "create", "--url", hook, "-e", "push", "-e", "nope", "-R", "o/r"],
            1,
            "switch on nope",
        ),
        (&["webhook", "edit", "4", "--add-event", "nope", "-R", "o/r"], 1, "switch on nope"),
        (&["repo", "create", "n", "--public"], 1, "make it public"),
        (&["repo", "migrate", "https://h.test/a/n", "--public"], 1, "make it public"),
        (&["repo", "edit", "o/r", "--default-branch", "gone"], 1, "gone"),
        (&["repo", "fork", "o/r", "--fork-name", "n", "--clone"], 1, "clone"),
        (
            &["issue", "create", "--title", "T", "-b", "x", "--attachment", &two, "-R", "o/r"],
            7,
            "attach",
        ),
        (&["issue", "comment", "7", "-b", "x", "--attachment", &two, "-R", "o/r"], 7, "attach"),
        (&["issue", "attachment", "upload", "7", &one, &two, "-R", "o/r"], 7, "attach"),
    ];
    for (argv, code, step) in cases {
        let argv = [argv, &["--jq", r#"error("bad")"#][..]].concat();
        let said = t::run_both(&argv, &forge(), git);
        let e = said.result.expect_err("a step failed");
        let ErrorKind::PartlyDone { failed, .. } = e.kind() else { panic!("{argv:?}: {e:?}") };
        assert!(failed[0].0.contains(step), "{argv:?}: {failed:?}");
        assert_eq!(e.exit_code(), *code, "{argv:?}: {e:?}");
        assert!(said.err.contains("could not print what was done: "), "{argv:?}: {}", said.err);
    }
}

/// Bug this prevents: "check what the command acted on" as the one step to take after a change that
/// Forgejo left out, with nothing that shows it.
#[test]
fn what_forgejo_left_out_names_the_command_that_shows_it() {
    let hook = "https://h.test/x";
    let issue = "fjo issue view 7 --host forge.test -R o/r";
    let cases: &[(&[&str], &str)] = &[
        (&["issue", "edit", "7", "--milestone", "M", "-R", "o/r"], issue),
        (&["issue", "edit", "7", "--add-assignee", "ada", "-R", "o/r"], issue),
        (&["issue", "edit", "7", "--add-label", "bug", "-R", "o/r"], issue),
        (&["milestone", "issue", "add", "M", "7", "-R", "o/r"], issue),
        (
            &["tag", "delete", "v1", "--yes", "-R", "o/r"],
            "fjo tag view v1 --host forge.test -R o/r",
        ),
        (
            &["webhook", "create", "--url", hook, "-e", "nope", "-R", "o/r"],
            "fjo webhook view 4 --host forge.test -R o/r",
        ),
        (
            &["webhook", "create", "--url", hook, "-e", "nope", "--org", "acme"],
            "fjo webhook view 4 --host forge.test --org acme",
        ),
        (&["repo", "create", "n", "--public"], "fjo repo view o/n --host forge.test"),
        (
            &["repo", "edit", "o/r", "--default-branch", "gone"],
            "fjo repo view o/r --host forge.test",
        ),
    ];
    for (argv, look) in cases {
        let e = t::run_argv(argv, forge(), git).expect_err("a change was left out");
        assert_eq!(e.exit_code(), 1, "{argv:?}: {e:?}");
        let text = render(&e, Color::Never);
        assert!(text.contains(look), "{argv:?}: {text}");
        assert!(text.contains("see how it is now"), "{argv:?}: {text}");
        t::assert_pasteable(&text);
    }
}
