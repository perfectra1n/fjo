//! The exit criterion for `--dry-run`: **every porcelain write honours it.**
//!
//! Each write leaf has a [`Case`]: a command line that would write, and the reads it needs
//! answered to get there. [`every_porcelain_write_honours_dry_run`] runs every case in-process
//! with `--dry-run` against a [`FakeTransport`] and asserts two things:
//!
//! 1. **no request other than a read reached the transport** — the promise the flag makes; and
//! 2. **at least one write was withheld** — the command really did get as far as its write, so
//!    (1) is not true merely because it failed early.
//!
//! [`every_porcelain_leaf_is_classified`] is what makes the first test exhaustive: every leaf of
//! the real command tree must be a [`Case`], listed in `policy::READ_ONLY`, or refused by
//! `policy::DRY_RUN_REFUSED`. A new command fails here until its author decides which.
//!
//! Cases live in one file per group so that groups can be worked on independently.

use std::sync::Arc;

use forgejo_core::context::git::FakeGit;
use forgejo_core::dry_run::{Withheld, is_read};
use forgejo_core::http::transport::Canned;
use forgejo_core::http::{FakeTransport, Method};

use crate::cli::{Cmd, Parsed};
use crate::runtime::testing::{self, Seam};

mod cases_actions;
mod cases_git_objects;
mod cases_issue_pr;
mod cases_misc;
mod cases_pr;
mod cases_repo;
mod lists;
mod tied;

/// One write: `argv` after `fjo` (without `--dry-run`, which the harness adds), the reads that
/// must be answered for it to reach its write, and the `git` it sees.
pub struct Case {
    pub argv: &'static [&'static str],
    /// `(path, body)` answered for `GET path`. A body that is an array gets a terminating `Link`
    /// header so a paginated read ends, and one that starts with `<` is a web page, answered as
    /// HTML. A path may carry a query (`/o/r/projects?state=open&page=1`), which then has to
    /// match exactly; any other query on that path is answered `{}`, like an unknown path.
    pub reads: &'static [(&'static str, &'static str)],
    pub git: fn() -> FakeGit,
}

/// A checkout of `o/r` on branch `feature`, whose `origin` is the test instance.
pub fn checkout() -> FakeGit {
    crate::cmd::support::testing::checkout()
}

/// No checkout at all, for commands that never look.
pub fn no_checkout() -> FakeGit {
    FakeGit::not_a_repo()
}

fn all_cases() -> Vec<&'static Case> {
    cases_issue_pr::CASES
        .iter()
        .chain(cases_pr::CASES)
        .chain(cases_repo::CASES)
        .chain(cases_git_objects::CASES)
        .chain(cases_actions::CASES)
        .chain(cases_misc::CASES)
        .collect()
}

/// What a case did.
struct Outcome {
    leaf: String,
    result: forgejo_core::Result<()>,
    /// Every request, reads included.
    asked: usize,
    sent: Vec<String>,
    withheld: Vec<Withheld>,
}

fn transport(reads: &'static [(&'static str, &'static str)]) -> FakeTransport {
    let mut fake = FakeTransport::new().fallback(Canned::json(200, "{}"));
    let mut routed: Vec<&str> = Vec::new();
    for (key, _) in reads {
        let path = split_query(key).0;
        if routed.contains(&path) {
            continue;
        }
        routed.push(path);
        fake = fake.on_fn(Method::GET, path, move |call| {
            let asked = split_query(&call.url).1;
            let hit = reads.iter().find(|(key, _)| {
                let (p, query) = split_query(key);
                p == path && (query.is_none() || query == asked)
            });
            hit.map_or_else(|| Canned::json(200, "{}"), |(_, body)| reply(body))
        });
    }
    fake
}

fn split_query(url: &str) -> (&str, Option<&str>) {
    match url.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url, None),
    }
}

fn reply(body: &str) -> Canned {
    match body.trim_start().chars().next() {
        Some('<') => Canned::html(200, body),
        Some('[') => Canned::json(200, body)
            .with_header("link", "<https://forge.test/api/v1/x?page=1>; rel=\"first\""),
        _ => Canned::json(200, body),
    }
}

/// Run a case with `--dry-run`.
fn run(case: &Case) -> Outcome {
    run_with(case, &["--dry-run"])
}

/// Run a case with `flags` added.
fn run_with(case: &Case, flags: &[&str]) -> Outcome {
    run_on(case, flags, Arc::new(transport(case.reads)))
}

fn run_on(case: &Case, flags: &[&str], fake: Arc<FakeTransport>) -> Outcome {
    testing::install(Seam { transport: fake.clone(), git: case.git });
    let mut argv: Vec<std::ffi::OsString> = vec!["fjo".into()];
    argv.extend(case.argv.iter().map(Into::into));
    argv.extend(flags.iter().map(Into::into));
    let parsed = match Parsed::from_argv(&argv) {
        Ok(p) => p,
        Err(e) => panic!("`fjo {}` does not parse: {e:?}", case.argv.join(" ")),
    };
    let leaf = parsed.leaf_path();
    let mut globals = parsed.globals();
    let result = crate::cli::start(&mut globals, &leaf, parsed.leaf()).and_then(|()| match &parsed
        .cli
        .command
    {
        Cmd::Porcelain(p) => p.run(&globals),
        Cmd::Api(_) | Cmd::Web(_) | Cmd::Raw { .. } => Ok(()),
    });
    let withheld = crate::session::dry_run().map(|d| d.log().entries()).unwrap_or_default();
    testing::clear();
    crate::session::begin(&crate::global::GlobalOpts::default());
    let sent = fake
        .calls()
        .into_iter()
        .filter(|c| !is_read(&c.method, &c.path))
        .map(|c| format!("{} {}", c.method, c.path))
        .collect();
    Outcome { leaf, result, asked: fake.calls().len(), sent, withheld }
}

/// The exit criterion. See the module docs.
#[test]
fn every_porcelain_write_honours_dry_run() {
    let mut failures = Vec::new();
    for case in all_cases() {
        let o = run(case);
        let line = format!("fjo {}", case.argv.join(" "));
        if !o.sent.is_empty() {
            failures.push(format!("{line}: SENT {:?}", o.sent));
        } else if o.withheld.is_empty() {
            failures.push(format!("{line} ({}): reached no write; result {:?}", o.leaf, o.result));
        } else if let Err(e) = &o.result
            && !forgejo_core::dry_run::withheld(e)
        {
            failures.push(format!("{line}: withheld a write, then failed: {e:?}"));
        }
    }
    assert!(failures.is_empty(), "{} case(s) failed:\n{}", failures.len(), failures.join("\n"));
}

/// Bug this prevents: a write that prints no document taking `--json`, `--csv`, `--jq` or
/// `--template`, sending its request, and leaving the script that asked with nothing. Each is
/// refused before any request at all. Under `--dry-run` the same flags ask for the report, which
/// every one of them still gives.
#[test]
fn a_write_without_a_document_refuses_the_output_flags_and_keeps_its_dry_run_report() {
    let mut problems = Vec::new();
    for case in all_cases() {
        let leaf = parse(case.argv).leaf_path();
        if crate::cmd::schema::SCHEMA.iter().any(|(row, _)| *row == leaf) || leaf == "ci watch" {
            continue;
        }
        let line = format!("fjo {}", case.argv.join(" "));
        for flags in
            [&["--json"][..], &["--json", "id"], &["--csv", "id"], &["--jq", "."], &["-t", "x"]]
        {
            let o = run_with(case, flags);
            if o.asked > 0 || !o.result.as_ref().is_err_and(|e| e.exit_code() == 2) {
                problems.push(format!("{line} {flags:?}: {} asked, {:?}", o.asked, o.result));
            }
        }
        for flags in [&["--dry-run", "--json"][..], &["--dry-run", "--jq", "."]] {
            let o = run_with(case, flags);
            let reached = o.result.as_ref().err().is_none_or(forgejo_core::dry_run::withheld);
            if !o.sent.is_empty() || o.withheld.is_empty() || !reached {
                problems.push(format!("{line} {flags:?}: no report: {:?}", o.result));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The other half: a write listed as having fields prints a document for them. Bug this prevents:
/// a row in `fjo schema` for a command that then answers `--jq` with nothing at all.
#[test]
fn a_write_with_fields_prints_its_document() {
    // What a canned server cannot give them: a password, a timer that has started running, a
    // key that is verified (whose document `user/keys.rs` tests), a rule with the settings it was
    // sent (`branch/tests.rs`), an issue that has changed its milestone (`milestone.rs`), the
    // commits of a backport (`pr/backport/tests.rs`), a review that is dismissed
    // (`pr/review/lifecycle.rs`), an account with the settings (`user/profile.rs`) or the address
    // (`user/emails.rs`) it was sent, and a token's value (`admin/user/token/tests.rs`).
    const NOT_HERE: &[&str] = &[
        "admin user token create",
        "branch protect",
        "milestone issue add",
        "milestone issue remove",
        "pr backport",
        "pr review dismiss",
        "stopwatch start",
        "user edit",
        "user email add",
        "user gpg-key verify",
        "user token create",
    ];
    // Their file is not there, which only a dry run never finds out; each of their commands has a
    // case without one.
    const SECRET_FILES: &[&str] =
        &["--secret-file", "--authorization-header-file", "--password-file"];
    let mut silent = Vec::new();
    for case in all_cases() {
        if case.argv.iter().any(|word| SECRET_FILES.contains(word)) {
            continue;
        }
        let leaf = parse(case.argv).leaf_path();
        let listed = crate::cmd::schema::SCHEMA.iter().any(|(row, _)| *row == leaf);
        if !listed || NOT_HERE.contains(&leaf.as_str()) {
            continue;
        }
        let buf = crate::output::capture::install();
        let o = run_with(case, &["--jq", "."]);
        crate::output::capture::release();
        if serde_json::from_str::<serde_json::Value>(&buf.text()).is_err() {
            silent.push(format!("{}: {:?}, {:?}", case.argv.join(" "), buf.text(), o.result));
        }
    }
    assert!(silent.is_empty(), "{}", silent.join("\n"));
}

/// Whether a withheld request was bound for a web route rather than the API.
fn is_web_write(w: &Withheld) -> bool {
    matches!(w, Withheld::Request(r) if !r.url.contains("/api/v1/"))
}

/// The commands whose write goes to a web route.
const WEB_WRITES: &[&[&str]] =
    &[&["project"], &["pr", "resolve"], &["workflow", "enable"], &["workflow", "disable"]];

/// Whether `case` ends in a write to a web route.
fn writes_to_the_web(case: &Case) -> bool {
    WEB_WRITES.iter().any(|w| case.argv.starts_with(w)) || case.argv.contains(&"--remove-project")
}

/// Writes that go through the signed-in web session, which is a different client from the API's
/// with a transport of its own, are withheld too: every `project` write, `pr
/// resolve`, and `workflow enable` and `disable`.
///
/// The control matters as much as the claim. The same cases run again without `--dry-run`, and
/// each must really send its write to the web route, so "nothing was sent" cannot be true merely
/// because the fake never sees web traffic.
#[test]
fn every_web_session_write_is_withheld_and_is_really_sent_without_the_flag() {
    let web: Vec<&Case> = all_cases().into_iter().filter(|c| writes_to_the_web(c)).collect();
    let leaves: std::collections::BTreeSet<String> =
        web.iter().map(|c| parse(c.argv).leaf_path()).collect();
    assert_eq!(leaves.len(), 17, "twelve project writes and five others: {leaves:?}");
    for case in web {
        let line = case.argv.join(" ");
        let dry = run(case);
        assert!(dry.sent.is_empty(), "{line}: SENT {:?}", dry.sent);
        assert!(dry.withheld.iter().any(is_web_write), "{line}: {:?}", dry.withheld);

        let real = run_with(case, &[]);
        assert!(real.withheld.is_empty(), "{line}: {:?}", real.withheld);
        assert!(
            real.sent.iter().any(|s| !s.contains("/api/v1/")),
            "{line}: the control sent no web write: {:?} ({:?})",
            real.sent,
            real.result
        );
    }
}

/// An instance that signs the web session in again when it is asked to.
fn signs_in(fake: FakeTransport) -> FakeTransport {
    let signed_in = Canned::new(303)
        .with_header("location", "/")
        .with_header("set-cookie", "session=fresh; Path=/");
    fake.on(Method::GET, "/user/login", signed_in)
}

/// Bug this prevents: any redirect read as success, so a board, a review thread or a workflow in
/// a renamed repository was reported changed when Forgejo had only said where it is now. The
/// same for an account that must change its password first, and for a session that is gone.
#[test]
fn a_web_write_is_done_only_when_the_route_says_so() {
    let reply = Case {
        argv: &["pr", "reply", "5", "-R", "o/r", "--to", "123", "-b", "done", "--resolve"],
        reads: all_cases()
            .iter()
            .find(|c| c.argv.starts_with(&["pr", "resolve"]))
            .expect("a `pr resolve` case")
            .reads,
        git: checkout,
    };
    let web = all_cases()
        .into_iter()
        .filter(|c| writes_to_the_web(c) || c.argv[1] == "unresolve")
        .chain([&reply]);
    let mut wrong = Vec::new();
    for case in web {
        let line = case.argv.join(" ");
        // The two that post a form, which sends the browser on to the boards when it is taken.
        let form = [["project", "create"], ["project", "edit"]]
            .iter()
            .any(|words| case.argv.starts_with(words));
        let sent = run_with(case, &[]).sent;
        let to_web = sent.iter().find(|s| !s.contains("/api/v1/")).expect("a web write");
        let (method, path) = to_web.split_once(' ').expect("METHOD PATH");
        let away = |status: u16, to: &str| Canned::new(status).with_header("location", to);
        let answers = [
            // (the answer, the exit code or 0, what the error says)
            (Canned::json(200, r#"{"ok":true}"#), if form { 1 } else { 0 }, "HTTP 200"),
            (away(303, "/o/r/projects"), if form { 0 } else { 1 }, "/o/r/projects"),
            (away(301, &path.replace("/o/r/", "/new/name/")), 1, "o/r has moved to new/name"),
            (away(303, "/user/settings/change_password"), 1, "/user/settings/change_password"),
            (away(303, "/user/login?redirect_to=x"), 1, "has expired"),
            (Canned::json(403, r#"{"message":"No writers here."}"#), 1, "that: No writers here"),
            (Canned::html(404, "<html></html>"), 5, "HTTP 404"),
            (Canned::new(500), 7, "HTTP 500"),
        ];
        for (answer, code, says) in answers {
            let what = format!("{line}: {} {:?}", answer.status, answer.headers);
            let method: Method = method.parse().expect("a method");
            let fake = signs_in(transport(case.reads)).on(method, path, answer);
            let result = run_on(case, &[], Arc::new(fake)).result;
            let (got, said) = match &result {
                Ok(()) => (0, String::new()),
                // A reply that was sent before it is said to be done, and this failed after it.
                Err(e) => match e.kind() {
                    forgejo_core::ErrorKind::PartlyDone { failed, .. } => {
                        (e.exit_code(), failed[0].1.reason.clone())
                    }
                    _ => (e.exit_code(), e.to_string()),
                },
            };
            if got != code || (code != 0 && !said.contains(says)) {
                wrong.push(format!("{what}: exit {got}, {said:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Bug this prevents: "you are not an administrator" said about a server that failed or a
/// repository that moved, and "this is the default column" about any error whose text held a 500,
/// such as a refusal naming column 1500.
#[test]
fn a_refused_web_write_is_explained_only_by_what_was_answered() {
    let case = |words: &[&str]| {
        all_cases().into_iter().find(|c| c.argv.starts_with(words)).expect("a case")
    };
    let moved = Canned::new(301).with_header("location", "/n/m/actions/disable");
    let said = |status, words: &str| Canned::json(status, format!(r#"{{"message":"{words}"}}"#));
    for (words, method, path, answer, hinted) in [
        (&["workflow", "disable"][..], "POST", "/o/r/actions/disable", Canned::new(404), "Actions"),
        (&["workflow", "disable"], "POST", "/o/r/actions/disable", Canned::new(403), "admin"),
        (&["workflow", "disable"], "POST", "/o/r/actions/disable", Canned::new(500), ""),
        (&["workflow", "disable"], "POST", "/o/r/actions/disable", moved, ""),
        (
            &["project", "column", "delete"],
            "DELETE",
            "/o/r/projects/1/4",
            Canned::new(500),
            "default column",
        ),
        (&["project", "column", "delete"], "DELETE", "/o/r/projects/1/4", said(500, "no"), ""),
        (
            &["project", "column", "delete"],
            "DELETE",
            "/o/r/projects/1/4",
            said(403, "not 1500"),
            "",
        ),
    ] {
        let method: Method = method.parse().expect("a method");
        let fake = transport(case(words).reads);
        let fake = signs_in(fake).on(method, path, answer);
        let e = run_on(case(words), &[], Arc::new(fake)).result.expect_err("refused");
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert_eq!(hint.is_empty(), hinted.is_empty(), "{words:?}: {e}: {hint}");
        assert!(hint.contains(hinted), "{words:?}: {e}: {hint}");
    }
}

/// Bug this prevents: a redirect, or a page for something that is not there, read as a projects
/// page with no boards on it.
#[test]
fn a_projects_page_that_is_not_there_is_not_an_empty_one() {
    let list = Case { argv: &["project", "list", "-R", "o/r"], reads: &[], git: checkout };
    for (answer, code, says) in [
        (Canned::new(301).with_header("location", "/new/name/projects?x=1"), 1, "new/name"),
        (Canned::html(404, "<html></html>"), 5, "HTTP 404"),
    ] {
        let fake = signs_in(FakeTransport::new()).on(Method::GET, "/o/r/projects", answer);
        let e = run_on(&list, &[], Arc::new(fake)).result.expect_err("no page");
        assert_eq!(e.exit_code(), code, "{e}");
        assert!(e.to_string().contains(says), "{e}");
    }
}

/// Bug this prevents: a board or a card changed with no answer to say so, reported as though it
/// had not been: the user sends it again, and has two.
#[test]
fn a_web_write_with_no_answer_says_that_it_may_have_arrived() {
    let add = Case {
        argv: &["project", "column", "add", "Fixture Kanban Board", "New", "-R", "o/r"],
        reads: cases_repo::BOARD,
        git: checkout,
    };
    for answer in [Canned::lost(), Canned::new(502)] {
        let fake = signs_in(transport(add.reads)).on(Method::POST, "/o/r/projects/1", answer);
        let e = run_on(&add, &[], Arc::new(fake)).result.expect_err("no answer");
        assert!(e.may_have_arrived(), "{e:?}");
        use forgejo_core::error::render;
        let said = render::render(&e, render::Color::Never);
        assert!(said.contains("the request may have arrived: check"), "{said}");
    }
}

/// Bug this prevents: `-R new/name` advised for a repository the command line named with a URL.
#[test]
fn a_rename_is_answered_in_the_form_the_repository_was_named_in() {
    let resolve = |argv| Case {
        argv,
        reads: all_cases()
            .iter()
            .find(|c| c.argv.starts_with(&["pr", "resolve"]))
            .expect("a `pr resolve` case")
            .reads,
        git: checkout,
    };
    let by_url: &[&str] = &["pr", "resolve", "https://forge.test/o/r/pulls/5#issuecomment-123"];
    for (argv, url) in
        [(by_url, true), (&["pr", "resolve", "5", "--comment", "123", "-R", "o/r"], false)]
    {
        let case = resolve(argv);
        let sent = run_with(&case, &[]).sent;
        let to_web = sent.iter().find(|s| !s.contains("/api/v1/")).expect("a web write");
        let (_, path) = to_web.split_once(' ').expect("METHOD PATH");
        let moved = Canned::new(301).with_header("location", path.replace("/o/r/", "/n/m/"));
        let fake = signs_in(transport(case.reads)).on(Method::POST, path, moved);
        let e = run_on(&case, &[], Arc::new(fake)).result.expect_err("moved");
        let forgejo_core::ErrorKind::WebRefused { answer, .. } = e.kind() else { panic!("{e}") };
        let forgejo_core::error::WebAnswer::Moved { by_url, .. } = answer else { panic!("{e}") };
        assert_eq!(*by_url, url, "{argv:?}");
        assert_eq!(e.ctx.web_root.as_deref(), Some("https://forge.test"), "what its links are to");
    }
}

/// Bug this prevents: `project card add N` failing for a pull request, which Forgejo keeps at
/// `/pulls/N`, with advice to change a password. No other redirect is followed.
#[test]
fn a_card_is_an_issue_or_a_pull_request() {
    let add = all_cases()
        .into_iter()
        .find(|c| c.argv.starts_with(&["project", "card", "add"]))
        .expect("a case");
    let (issue, board) = add.reads.split_last().expect("the board, then the issue");
    assert_eq!(issue.0, "/o/r/issues/4");
    let away = |to: &str| Canned::new(303).with_header("location", to);
    let page = || Canned::html(200, r#"<div data-issue-id="77"></div>"#);
    for (to, works) in [
        ("/o/r/pulls/4", true),
        ("https://forge.test/O/R/pulls/4", true),
        ("/o/r/pulls/5", false),
        ("/o/other/pulls/4", false),
        ("https://evil.example/o/r/pulls/4", false),
        ("/user/settings/security", false),
    ] {
        let fake = ["/o/r/pulls/4", "/o/r/pulls/5", "/o/other/pulls/4"]
            .into_iter()
            .fold(signs_in(transport(board)), |f, path| f.on(Method::GET, path, page()))
            .on(Method::GET, "/o/r/issues/4", away(to))
            .on(Method::POST, "/o/r/issues/projects", Canned::json(200, "{}"));
        let done = run_on(add, &[], Arc::new(fake));
        assert_eq!(done.result.is_ok(), works, "{to}: {:?}", done.result);
        let wrote = done.sent.iter().any(|s| s.starts_with("POST"));
        assert_eq!(wrote, works, "{to}: {:?}", done.sent);
        if let Err(e) = done.result {
            let forgejo_core::ErrorKind::WebRefused { answer, .. } = e.kind() else {
                panic!("{e}")
            };
            let forgejo_core::error::WebAnswer::Redirected { account, .. } = answer else {
                panic!("{e}")
            };
            assert_eq!(*account, to.starts_with("/user/"), "{to}: whose settings to look at");
        }
    }
}

/// `project card move` previews the request the board's own page would send: the route with the
/// column's id, and the issue's internal id in a JSON body.
#[test]
fn a_withheld_web_write_reports_its_route_and_body() {
    let o = run(&Case {
        argv: &[
            "project",
            "card",
            "move",
            "4",
            "--project",
            cases_repo::BOARD_TITLE,
            "--to",
            "Done",
            "-R",
            "o/r",
        ],
        reads: cases_repo::BOARD,
        git: checkout,
    });
    assert_eq!(
        crate::dry_run::to_json(&o.withheld),
        serde_json::json!({"dry_run": true, "requests": [{
            "method": "POST",
            "url": "https://forge.test/o/r/projects/1/4/move",
            "body": {"issues": [{"issueID": 4, "sorting": 0}]},
        }]})
    );
}

/// `workflow disable` previews the form the Actions page's own button posts.
#[test]
fn a_withheld_workflow_switch_names_the_file_in_a_form() {
    let case = all_cases()
        .into_iter()
        .find(|c| c.argv.starts_with(&["workflow", "disable"]))
        .expect("a `workflow disable` case");
    assert_eq!(
        crate::dry_run::to_json(&run(case).withheld),
        serde_json::json!({"dry_run": true, "requests": [{
            "method": "POST",
            "url": "https://forge.test/o/r/actions/disable",
            "body": [["workflow", "ci.yml"]],
        }]})
    );
}

/// `--failed` asks for one rerun per failed job, so a preview lists each of them, except a job
/// that needs one already listed: Forgejo resets that one itself.
#[test]
fn rerunning_the_failed_jobs_previews_each_request() {
    let cases: Vec<&Case> = all_cases()
        .into_iter()
        .filter(|c| c.argv.starts_with(&["ci", "rerun"]) || c.argv.contains(&"--failed"))
        .collect();
    assert_eq!(cases.len(), 2, "`run rerun --failed` and `ci rerun`");
    for case in cases {
        let o = run(case);
        let urls: Vec<String> = o
            .withheld
            .iter()
            .filter_map(|w| match w {
                Withheld::Request(r) => Some(r.url.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            urls,
            [
                "https://forge.test/api/v1/repos/o/r/actions/jobs/901/rerun",
                "https://forge.test/api/v1/repos/o/r/actions/jobs/902/rerun",
            ],
            "{:?}",
            case.argv
        );
    }
}

/// No dependency waits for the answer to another, so a preview of an edit lists each.
#[test]
fn editing_the_dependencies_previews_each_request() {
    let is_edit = |c: &&Case| c.argv.contains(&"--add-blocked-by");
    let case = all_cases().into_iter().find(is_edit).expect("a case");
    let urls: Vec<String> = run(case)
        .withheld
        .into_iter()
        .filter_map(|w| match w {
            Withheld::Request(r) => Some(r.url),
            _ => None,
        })
        .collect();
    let at = "https://forge.test/api/v1/repos/o/r/issues/4";
    assert_eq!(urls, [format!("{at}/dependencies"), format!("{at}/blocks")]);
}

/// `webhook edit` sends back the stored Authorization header it read, because Forgejo's edit
/// applies the field whatever it holds. The preview says the header is part of the request and
/// keeps its value out of the report.
#[test]
fn webhook_edit_previews_the_stored_header_without_showing_it() {
    let o = run(&Case {
        argv: &["webhook", "edit", "3", "--url", "https://hook.test", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/hooks/3", cases_repo::HOOK)],
        git: checkout,
    });
    assert!(o.sent.is_empty(), "{:?}", o.sent);
    let report = crate::dry_run::to_json(&o.withheld);
    let body = &report["requests"][0]["body"];
    assert_eq!(body["authorization_header"], forgejo_core::http::redact::MASK, "{report}");
    assert!(!report.to_string().contains("stored-header"), "{report}");
}

/// Bug this prevents: a preview of an upload that leaves out the old file it deletes, or the file
/// after it.
#[test]
fn a_preview_of_a_replaced_attachment_shows_every_write() {
    let argv = &[
        "issue",
        "attachment",
        "upload",
        "4",
        "Cargo.toml",
        "src/lib.rs",
        "--clobber",
        "-R",
        "o/r",
    ];
    const THERE: &str = r#"[{"id":3,"name":"a.txt"},{"id":6,"name":"Cargo.toml"}]"#;
    let reads = &[cases_issue_pr::TAKES, ("/api/v1/repos/o/r/issues/4/assets", THERE)];
    let o = run(&Case { argv, reads, git: checkout });
    assert!(o.sent.is_empty() && o.result.as_ref().is_err_and(forgejo_core::dry_run::withheld));
    let report = crate::dry_run::to_json(&o.withheld).to_string();
    for part in ["assets?name=Cargo.toml", "assets/6", "assets?name=lib.rs"] {
        assert!(report.contains(part), "{part}: {report}");
    }
}

/// Bug this prevents: a preview of an edited comment that stops at its text, and leaves out the
/// file that would be attached.
#[test]
fn a_preview_of_an_edited_comment_shows_its_attachment() {
    const COMMENT: &str =
        r#"{"id":1,"body":"x","issue_url":"https://forge.test/o/r/issues/4","assets":[]}"#;
    let argv = &[
        "issue",
        "comment",
        "4",
        "--edit",
        "1",
        "-b",
        "new",
        "--attachment",
        "Cargo.toml",
        "-R",
        "o/r",
    ];
    let reads = &[cases_issue_pr::TAKES, ("/api/v1/repos/o/r/issues/comments/1", COMMENT)];
    let o = run(&Case { argv, reads, git: checkout });
    assert!(o.sent.is_empty() && o.result.as_ref().is_err_and(forgejo_core::dry_run::withheld));
    let report = crate::dry_run::to_json(&o.withheld);
    let requests = report["requests"].as_array().expect("requests");
    assert_eq!(requests.len(), 2, "{report}");
    assert!(requests[1].to_string().contains("comments/1/assets?name=Cargo.toml"), "{report}");
}

/// Bug this prevents: a preview that stops at the first of several writes that do not need one
/// another: `delete --cleanup-tag` without the tag, `upload a b` with `a` alone, `--clobber`
/// without the delete of what it replaces.
#[test]
fn a_release_preview_shows_every_write_it_can() {
    let writes = |argv: &'static [&'static str]| {
        const V1: &str = r#"{"id":5,"tag_name":"v1","assets":[{"id":9,"name":"Cargo.toml"}]}"#;
        const V2: &str = r#"{"id":6,"tag_name":"v2"}"#;
        let o = run(&Case {
            argv,
            reads: &[
                ("/api/v1/repos/o/r/releases/tags/v1", V1),
                ("/api/v1/repos/o/r/releases/tags/v2", V2),
                ("/api/v1/repos/o/r/git/refs/tags", "[]"),
                ("/api/v1/repos/o/r/releases", "[]"),
            ],
            git: checkout,
        });
        assert!(o.sent.is_empty(), "{:?}", o.sent);
        assert!(o.result.as_ref().is_err_and(forgejo_core::dry_run::withheld), "{:?}", o.result);
        let report = crate::dry_run::to_json(&o.withheld);
        let requests = report["requests"].as_array().expect("requests").clone();
        requests
            .iter()
            .map(|r| {
                let url = r["url"].as_str().unwrap_or_default();
                let at = url.split_once("/repos/o/r/").map_or(url, |(_, at)| at);
                format!("{} {at}", r["method"].as_str().unwrap_or_default())
            })
            .collect::<Vec<String>>()
    };
    assert_eq!(
        writes(&["release", "delete", "v1", "v2", "--cleanup-tag", "--yes", "-R", "o/r"]),
        ["DELETE releases/5", "DELETE tags/v1", "DELETE releases/6", "DELETE tags/v2"]
    );
    assert_eq!(
        writes(&["release", "upload", "v1", "Cargo.toml", "src/lib.rs", "--clobber", "-R", "o/r"]),
        [
            "POST releases/5/assets?name=fjo-replacing-Cargo.toml",
            "DELETE releases/5/assets/9",
            "POST releases/5/assets?name=lib.rs",
        ]
    );
}

/// Bug this prevents: a preview of an edit that leaves out the write after it. Forgejo opens an
/// owner's board that is edited, so a closed one is closed again.
#[test]
fn a_preview_of_an_owners_closed_board_shows_both_writes() {
    const NONE: &str = r#"<div class="milestone-list"></div>"#;
    const CLOSED: &str = r#"<div class="milestone-list"><li class="milestone-card">
        <a class="muted tw-break-anywhere" href="/o/-/projects/3">Q1</a>
        <a class="link-action" href data-url="/o/-/projects/3/open">Open</a></li></div>"#;
    const FORM: &str = r#"<input name="title" value="Q1"><textarea name="content"></textarea>
        <input type="hidden" name="card_type" value="text_only">"#;
    let o = run(&Case {
        argv: &["project", "edit", "Q1", "--title", "Q9", "--owner", "o"],
        reads: &[
            ("/o/-/projects?state=closed&page=1", CLOSED),
            ("/o/-/projects?state=open&page=1", NONE),
            ("/o/-/projects?state=closed&page=2", NONE),
            ("/o/-/projects/3/edit", FORM),
        ],
        git: checkout,
    });
    assert!(o.sent.is_empty(), "{:?}", o.sent);
    assert!(o.result.as_ref().is_err_and(forgejo_core::dry_run::withheld), "{:?}", o.result);
    let report = crate::dry_run::to_json(&o.withheld);
    let urls: Vec<&str> = report["requests"]
        .as_array()
        .expect("requests")
        .iter()
        .filter_map(|r| r["url"].as_str())
        .collect();
    let root = "https://forge.test/o/-/projects/3";
    assert_eq!(urls, [format!("{root}/edit"), format!("{root}/close")]);
}

/// The JSON report's contract, through whole commands: under `--json` a write that has nothing
/// to do withholds nothing and succeeds (its report is the empty one, which `exit::report`
/// always prints in this mode), and a read made a write by its flag reports every write.
#[test]
fn the_json_report_mode_through_whole_commands() {
    const PINNED: &str = r#"{"number":4,"title":"t","state":"open","pin_order":3,"html_url":"https://forge.test/o/r/issues/4"}"#;
    const READS: &[(&str, &str)] = &[("/api/v1/repos/o/r/issues/4", PINNED)];
    let reads = READS;
    let o =
        run(&Case { argv: &["issue", "pin", "4", "-R", "o/r", "--json"], reads, git: checkout });
    assert!(o.result.is_ok(), "already pinned: nothing to do: {:?}", o.result);
    assert!(o.withheld.is_empty() && o.sent.is_empty());
    assert_eq!(
        crate::dry_run::to_json(&o.withheld),
        serde_json::json!({"dry_run": true, "requests": []})
    );

    let o = run(&Case {
        argv: &["notification", "list", "--mark-read", "--json"],
        reads: &[(
            "/api/v1/notifications",
            r#"[{"id":1,"unread":true,"pinned":false},{"id":2,"unread":true,"pinned":false}]"#,
        )],
        git: no_checkout,
    });
    assert!(o.sent.is_empty(), "{:?}", o.sent);
    let report = crate::dry_run::to_json(&o.withheld);
    let text = serde_json::to_string(&report).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("parseable");
    let patches: Vec<&str> = parsed["requests"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["url"].as_str().filter(|_| r["method"] == "PATCH"))
        .collect();
    assert_eq!(patches.len(), 2, "every listed thread's PATCH: {parsed}");
    assert!(patches.iter().all(|u| u.contains("/notifications/threads/")), "{patches:?}");
}

/// Bug this prevents: `git_protocol = "ssh"` accepted and then not reaching the `git clone` it is
/// for, or `--https` not overriding it.
#[test]
fn git_protocol_and_its_override_reach_the_clone_url() {
    const REPO: &str = r#"{"id":1,"name":"r","full_name":"o/r","clone_url":"https://forge.test/o/r.git","ssh_url":"git@forge.test:o/r.git","owner":{"login":"o"}}"#;
    let clone_of = |argv: &'static [&'static str]| {
        testing::configure("git_protocol", "ssh");
        let o = run(&Case { argv, reads: &[("/api/v1/repos/o/r", REPO)], git: no_checkout });
        o.withheld.iter().map(ToString::to_string).find(|w| w.contains(" clone "))
    };
    let ssh = clone_of(&["repo", "clone", "o/r"]).expect("a clone is reported");
    assert!(ssh.contains("git@forge.test:o/r.git"), "{ssh}");
    let https = clone_of(&["repo", "clone", "o/r", "--https"]).expect("a clone is reported");
    assert!(https.contains("https://forge.test/o/r.git"), "{https}");
}

/// `repo migrate`'s source token under a dry run: the file is never read (here it does not
/// exist), and the withheld body shows the mask where the token would travel.
#[test]
fn a_migrate_dry_run_reads_no_secret_and_masks_it() {
    let o = run(&Case {
        argv: &[
            "repo",
            "migrate",
            "https://example.com/a/b.git",
            "o/b",
            "--private",
            "--service",
            "forgejo",
            "--auth-token-file",
            "/nonexistent/token",
        ],
        reads: &[],
        git: no_checkout,
    });
    assert!(o.sent.is_empty(), "{:?}", o.sent);
    let e = o.result.expect_err("stopped at the withheld import");
    assert!(forgejo_core::dry_run::withheld(&e), "{e:?}");
    let report = serde_json::to_string(&crate::dry_run::to_json(&o.withheld)).unwrap();
    assert!(report.contains(forgejo_core::http::redact::MASK), "{report}");
    assert!(report.contains("auth_token"), "{report}");
}

/// Every leaf a user can type is a write with a case, a read, or refused under `--dry-run`.
#[test]
fn every_porcelain_leaf_is_classified() {
    use crate::cmd::policy::{Effect, READ_ONLY};
    let mut problems = Vec::new();
    // Every case is a write by the one classification `--dry-run` uses, so a case can never
    // describe a leaf (or a flag) that the policy table calls a read.
    let mut cases: Vec<String> = Vec::new();
    for c in all_cases() {
        let parsed = parse(c.argv);
        let leaf = parsed.leaf_path();
        if Effect::of(&leaf, parsed.leaf(), &parsed.globals()) != Effect::MayWrite {
            problems.push(format!("fjo {}: a Case, but classified as a read", c.argv.join(" ")));
        }
        cases.push(leaf);
    }
    let refused: Vec<&str> = crate::cmd::policy::DRY_RUN_REFUSED.iter().map(|r| r.leaf).collect();
    for leaf in porcelain_leaves() {
        let reads = READ_ONLY.iter().any(|r| r.leaf == leaf);
        let n = usize::from(cases.contains(&leaf) && !reads)
            + usize::from(reads)
            + usize::from(refused.contains(&leaf.as_str()));
        match n {
            1 => {}
            0 => problems.push(format!(
                "{leaf}: not classified (add a Case, a policy::READ_ONLY entry, or a refusal)"
            )),
            _ => problems.push(format!("{leaf}: classified more than once")),
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// A read that a flag turns into a write (`notification list --mark-read`) honours `--dry-run`
/// like any write: each such flag has a `Case` that gives it, or the leaf refuses a dry run with
/// it (`man --dir`, which writes files).
#[test]
fn every_flag_that_makes_a_read_write_is_covered() {
    let mut problems = Vec::new();
    for reads in crate::cmd::policy::READ_ONLY {
        for id in reads.writes_with {
            let long = long_of(reads.leaf, id);
            let covered = all_cases().iter().any(|c| {
                parse(c.argv).leaf_path() == reads.leaf && c.argv.contains(&long.as_str())
            });
            if covered {
                continue;
            }
            let mut argv: Vec<std::ffi::OsString> = vec!["fjo".into()];
            argv.extend(reads.leaf.split(' ').map(Into::into));
            argv.extend(required_args(reads.leaf));
            argv.extend([long.clone().into(), "x".into(), "--dry-run".into()]);
            let refused = match Parsed::from_argv(&argv) {
                Ok(parsed) => {
                    let mut globals = parsed.globals();
                    let leaf = parsed.leaf_path();
                    crate::cli::start(&mut globals, &leaf, parsed.leaf()).and_then(|()| {
                        match &parsed.cli.command {
                            Cmd::Porcelain(p) => p.run(&globals),
                            Cmd::Api(_) | Cmd::Web(_) | Cmd::Raw { .. } => Ok(()),
                        }
                    })
                }
                Err(e) => panic!("{argv:?} does not parse: {e:?}"),
            };
            crate::session::begin(&crate::global::GlobalOpts::default());
            if !refused.as_ref().is_err_and(|e| e.exit_code() == 2) {
                problems.push(format!("{} {long}: no Case, and not refused", reads.leaf));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

fn parse(words: &[&str]) -> Parsed {
    let mut argv: Vec<std::ffi::OsString> = vec!["fjo".into()];
    argv.extend(words.iter().map(Into::into));
    match Parsed::from_argv(&argv) {
        Ok(p) => p,
        Err(e) => panic!("`fjo {}` does not parse: {e:?}", words.join(" ")),
    }
}

/// `--long` for the argument `id` of `leaf`.
fn long_of(leaf: &str, id: &str) -> String {
    let mut cmd = crate::cli::command();
    for word in leaf.split(' ') {
        cmd = match cmd.find_subcommand(word) {
            Some(sub) => sub.clone(),
            None => panic!("{leaf} is not a command"),
        };
    }
    let arg = cmd.get_arguments().find(|a| a.get_id() == id);
    match arg.and_then(clap::Arg::get_long) {
        Some(long) => format!("--{long}"),
        None => panic!("`fjo {leaf}` has no flag with id {id:?}"),
    }
}

/// Every refused leaf answers `--dry-run` with a usage error and touches nothing.
#[test]
fn every_refused_leaf_says_so_before_doing_anything() {
    for &crate::cmd::policy::Refused { leaf, why, .. } in crate::cmd::policy::DRY_RUN_REFUSED {
        let mut argv: Vec<std::ffi::OsString> = vec!["fjo".into()];
        argv.extend(leaf.split(' ').map(Into::into));
        argv.extend(required_args(leaf));
        argv.push("--dry-run".into());
        let parsed = match Parsed::from_argv(&argv) {
            Ok(p) => p,
            Err(e) => panic!("{argv:?} does not parse: {e:?}"),
        };
        let mut globals = parsed.globals();
        let e = crate::cli::start(&mut globals, &parsed.leaf_path(), parsed.leaf())
            .expect_err("refused");
        assert_eq!(e.exit_code(), 2, "{leaf}");
        assert!(e.to_string().contains(why), "{leaf}: {e}");
    }
}

/// A refused leaf's exceptions (`browse -n`, `upgrade --check`) are reads: `--dry-run` takes
/// them, and the one classification calls them reads.
#[test]
fn every_exception_to_a_refusal_is_a_read_a_dry_run_takes() {
    use crate::cmd::policy::{DRY_RUN_REFUSED, Effect};
    let mut problems = Vec::new();
    for refused in DRY_RUN_REFUSED {
        for id in refused.unless {
            let mut argv: Vec<std::ffi::OsString> = vec!["fjo".into()];
            argv.extend(refused.leaf.split(' ').map(Into::into));
            argv.extend(required_args(refused.leaf));
            argv.push(long_of(refused.leaf, id).into());
            argv.push("--dry-run".into());
            let parsed = match Parsed::from_argv(&argv) {
                Ok(p) => p,
                Err(e) => panic!("{argv:?} does not parse: {e:?}"),
            };
            let mut globals = parsed.globals();
            let leaf = parsed.leaf_path();
            if Effect::of(&leaf, parsed.leaf(), &globals) != Effect::ReadOnly {
                problems.push(format!("{argv:?}: not classified as a read"));
            }
            if let Err(e) = crate::cli::start(&mut globals, &leaf, parsed.leaf()) {
                problems.push(format!("{argv:?}: refused: {e}"));
            }
            crate::session::begin(&crate::global::GlobalOpts::default());
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// A placeholder for every argument `leaf` requires, so clap accepts the line and the refusal is
/// what answers it: a number, which is a name and a path too.
fn required_args(leaf: &str) -> Vec<std::ffi::OsString> {
    let mut cmd = crate::cli::command();
    for word in leaf.split(' ') {
        cmd = match cmd.find_subcommand(word) {
            Some(sub) => sub.clone(),
            None => panic!("{leaf} is not a command"),
        };
    }
    let mut out = Vec::new();
    for arg in cmd.get_arguments().filter(|a| a.is_required_set()) {
        let value = arg
            .get_possible_values()
            .first()
            .map_or_else(|| "1".to_owned(), |v| v.get_name().to_owned());
        match arg.get_long() {
            Some(long) => out.extend([format!("--{long}").into(), value.into()]),
            None => out.push(value.into()),
        }
    }
    out
}

/// The porcelain leaves, as `porcelain_inventory.rs` counts them.
pub(super) fn porcelain_leaves() -> Vec<String> {
    let root = crate::cli::command();
    let mut out = Vec::new();
    for group in root.get_subcommands() {
        if matches!(group.get_name(), "api" | "web" | "raw") {
            continue;
        }
        collect(group, group.get_name().to_owned(), &mut out);
    }
    out
}

fn collect(cmd: &clap::Command, path: String, out: &mut Vec<String>) {
    let mut children = cmd.get_subcommands().filter(|c| c.get_name() != "help").peekable();
    if children.peek().is_none() {
        out.push(path);
        return;
    }
    // A group that does something on its own is a command as well (`fjo ci`).
    if !cmd.is_subcommand_required_set() {
        out.push(path.clone());
    }
    for sub in children {
        collect(sub, format!("{path} {}", sub.get_name()), out);
    }
}
