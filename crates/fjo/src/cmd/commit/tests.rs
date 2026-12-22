//! `fjo commit`, whole command lines against a fake server.

use std::sync::Arc;

use forgejo_core::context::git::FakeGit;
use forgejo_core::error::{CheckSubject, ErrorKind};
use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;

use crate::cmd::support::testing as t;

const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";
const PARENT: &str = "0123456789abcdef0123456789abcdef01234567";

/// With a form feed, and `\xe9` (Latin-1 `é`), which is not UTF-8 on its own.
const PATCH: &[u8] = b"From f36d1a7 Mon Sep 17 00:00:00 2001\n+\x0cpage\n+caf\xe9\n";

fn commit_json() -> String {
    format!(
        r#"{{"sha":"{SHA}","html_url":"https://forge.test/o/r/commit/{SHA}","created":"2026-01-02T03:04:05Z","author":{{"login":"alice"}},"commit":{{"message":"Add the thing\n\nWhy it matters.","author":{{"name":"Alice","email":"alice@example.org","date":"2026-01-02T03:04:05Z"}},"committer":{{"name":"Alice","email":"alice@example.org"}},"verification":{{"verified":false,"reason":"gpg.error.not_signed_commit","signature":""}}}},"parents":[{{"sha":"{PARENT}"}}],"stats":{{"additions":3,"deletions":1,"total":4}},"files":[{{"filename":"src/a.rs","status":"modified"}}]}}"#
    )
}

/// [`commit_json`] without its date: a list shows it as "N months ago", which no snapshot can pin.
fn listed_json() -> String {
    commit_json().replace(r#""created":"2026-01-02T03:04:05Z","#, "")
}

fn status_json(states: &[(&str, &str)]) -> String {
    let statuses: Vec<String> = states
        .iter()
        .enumerate()
        .map(|(i, (ctx, st))| {
            format!(
                r#"{{"id":{i},"context":"{ctx}","status":"{st}","target_url":"https://ci.test/{ctx}"}}"#
            )
        })
        .collect();
    format!(r#"{{"sha":"{SHA}","state":"","statuses":[{}]}}"#, statuses.join(","))
}

/// A server knowing `main`, `feature` and the commit `SHA`.
fn server(status: &str) -> FakeTransport {
    let commit = commit_json();
    let one = Canned::json(200, commit.clone());
    let fake = t::on_fn(t::transport(), "GET", "/api/v1/repos/o/r/commits", move |c| {
        t::paged(c, &format!("[{}]", listed_json()))
    });
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/empty/commits", |c| t::paged(c, "[]"));
    let fake = t::on(fake, "GET", &format!("/api/v1/repos/o/r/git/commits/{SHA}"), one.clone());
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/git/commits/main", one.clone());
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/git/commits/f36d1a7", one);
    let gone = Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/tags/main", gone);
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/git/commits/nope",
        Canned::json(404, r#"{"message":"object does not exist"}"#),
    );
    let fake = t::on(
        fake,
        "GET",
        &format!("/api/v1/repos/o/r/git/commits/{SHA}.diff"),
        Canned::text(200, "diff --git a/x b/x\n+contents\x1b]0;owned\x07\n"),
    );
    let fake = t::on(
        fake,
        "GET",
        &format!("/api/v1/repos/o/r/git/commits/{SHA}.patch"),
        Canned::bytes(200, "text/plain", PATCH),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches/feature",
        Canned::json(200, format!(r#"{{"name":"feature","commit":{{"id":"{SHA}"}}}}"#)),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r",
        Canned::json(200, r#"{"full_name":"o/r","default_branch":"trunk"}"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/compare/main...feature",
        Canned::json(200, format!(r#"{{"total_commits":1,"commits":[{}]}}"#, listed_json())),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/compare/feature...main",
        Canned::json(200, r#"{"total_commits":0,"commits":[]}"#),
    );
    let fake = t::on(
        fake,
        "GET",
        &format!("/api/v1/repos/o/r/commits/{SHA}/status"),
        Canned::json(200, status.to_owned()),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches/trunk",
        Canned::json(200, format!(r#"{{"name":"trunk","commit":{{"id":"{SHA}"}}}}"#)),
    );
    t::on(
        fake,
        "GET",
        &format!("/api/v1/repos/o/r/commits/{SHA}/pull"),
        Canned::json(
            200,
            r#"{"number":5,"title":"Add the thing","state":"closed","merged":true,"user":{"login":"alice"},"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature"},"base":{"ref":"main","label":"main"}}"#,
        ),
    )
}

fn fake(status: &str) -> Arc<FakeTransport> {
    Arc::new(server(status))
}

fn green() -> String {
    status_json(&[("ci/build", "success")])
}

/// Outside any checkout: the repository comes from `-R`.
fn outside() -> FakeGit {
    FakeGit::not_a_repo()
}

/// In another repository's checkout, on a branch `o/r` has as well.
fn elsewhere() -> FakeGit {
    FakeGit::repo().with_branch("feature").with_remote("origin", "https://forge.test/p/q.git")
}

fn query_of(fake: &FakeTransport, path: &str) -> String {
    let calls = t::calls(fake, "GET", path);
    calls.first().map(|c| c.query.clone()).unwrap_or_else(|| panic!("no GET {path}"))
}

#[test]
fn list_sends_ref_path_and_not_and_skips_costly_fields() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(
        &["commit", "list", "f36d1a7", "--path", "src", "--not", "main"],
        fake.clone(),
        t::checkout,
    );
    result.unwrap();
    let q = query_of(&fake, "/api/v1/repos/o/r/commits");
    for want in [
        &format!("sha={SHA}"),
        "path=src",
        &format!("not={SHA}"),
        "stat=false",
        "files=false",
        "verification=false",
    ] {
        assert!(q.contains(want), "{want} missing from {q}");
    }
}

#[test]
fn list_json_files_asks_for_files() {
    let fake = fake(&green());
    let (result, _) =
        t::run_captured(&["commit", "list", "--json", "sha,files"], fake.clone(), t::checkout);
    result.unwrap();
    let q = query_of(&fake, "/api/v1/repos/o/r/commits");
    assert!(q.contains("files=true") && q.contains("stat=false"), "{q}");
}

#[test]
fn list_without_ref_in_a_checkout_uses_the_current_branch() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(&["commit", "list"], fake.clone(), t::checkout);
    result.unwrap();
    // The commit, not the name: a tag called `feature` would be taken for it.
    assert!(query_of(&fake, "/api/v1/repos/o/r/commits").contains(&format!("sha={SHA}")));
}

#[test]
fn list_without_ref_outside_a_checkout_uses_the_server_default() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(&["commit", "list", "-R", "o/r"], fake.clone(), outside);
    result.unwrap();
    let q = query_of(&fake, "/api/v1/repos/o/r/commits");
    assert!(!q.contains("sha="), "{q}");
}

/// Bug this prevents: two verbs disagreeing on what no REF means. In a checkout of the repository
/// it is the server's tip of the current branch, `-R` or not; anywhere else, the default branch's
/// tip, whatever branch another repository's checkout is on.
#[test]
fn every_verb_resolves_no_ref_the_same_way() {
    type Git = fn() -> FakeGit;
    let cases: &[(&[&str], Git, &str)] = &[
        (&["commit", "view", "-R", "o/r"], t::checkout, "/api/v1/repos/o/r/branches/feature"),
        (&["commit", "view", "-R", "o/r"], elsewhere, "/api/v1/repos/o/r/branches/trunk"),
        (&["commit", "diff", "-R", "o/r"], elsewhere, "/api/v1/repos/o/r/branches/trunk"),
        (&["commit", "status", "-R", "o/r"], elsewhere, "/api/v1/repos/o/r/branches/trunk"),
        (&["commit", "view"], t::checkout, "/api/v1/repos/o/r/branches/feature"),
        (&["commit", "diff"], t::checkout, "/api/v1/repos/o/r/branches/feature"),
        (&["commit", "status"], t::checkout, "/api/v1/repos/o/r/branches/feature"),
        (&["commit", "view", "-R", "o/r"], outside, "/api/v1/repos/o/r"),
        (&["commit", "status", "-R", "o/r"], outside, "/api/v1/repos/o/r"),
        (&["commit", "view", "main"], t::checkout, "/api/v1/repos/o/r/git/commits/main"),
        (&["commit", "status", "main"], t::checkout, "/api/v1/repos/o/r/git/commits/main"),
    ];
    for (argv, git, asked) in cases {
        let fake = fake(&green());
        let (result, _) = t::run_captured(argv, fake.clone(), *git);
        result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        assert!(!t::calls(&fake, "GET", asked).is_empty(), "{argv:?}: {:?}", t::requests(&fake));
    }
}

#[test]
fn view_requests_files_stat_and_verification() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(&["commit", "view", "main"], fake.clone(), t::checkout);
    result.unwrap();
    let q = query_of(&fake, "/api/v1/repos/o/r/git/commits/main");
    assert!(q.contains("files=true") && q.contains("stat=true") && q.contains("verification=true"));
    // One lookup for a typed REF, the view's own, and one for a tag of the same name.
    let asked = ["GET /api/v1/repos/o/r/git/commits/main", "GET /api/v1/repos/o/r/tags/main"];
    assert_eq!(t::requests(&fake), asked);
}

#[test]
fn view_of_an_unknown_ref_is_not_found_naming_it() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(&["commit", "view", "nope"], fake, t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5);
    assert!(err.answered_not_found() && err.to_string().contains("nope"), "{err}");
}

/// Bug this prevents: a patch `git am` rejects, because the form feed became caret notation or the
/// Latin-1 byte U+FFFD on the way to a pipe or a file.
#[test]
fn a_patch_reaches_a_pipe_and_a_file_as_the_server_sent_it() {
    let fake = fake(&green());
    let buf = crate::output::capture::install();
    let result = t::run_argv(&["commit", "diff", SHA, "--patch"], fake.clone(), t::checkout);
    crate::output::capture::release();
    result.unwrap();
    assert_eq!(buf.bytes(), PATCH);
    assert_eq!(
        t::calls(&fake, "GET", &format!("/api/v1/repos/o/r/git/commits/{SHA}.patch")).len(),
        1
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("fix.patch");
    let argv = ["commit", "diff", SHA, "--patch", "--output", file.to_str().unwrap()];
    t::run_argv(&argv, fake, t::checkout).unwrap();
    assert_eq!(std::fs::read(file).unwrap(), PATCH);
}

/// **Security.** A commit's diff is text its author chose: on a terminal its escape sequences are
/// shown in caret notation, as for `pr diff`.
#[test]
fn a_diff_on_a_terminal_shows_its_escape_sequences() {
    let on_terminal = || {
        crate::runtime::testing::draw_for(crate::output::Term { tty: true, ..t::term() });
        fake(&green())
    };
    let argv = ["commit", "diff", SHA];
    let (result, out) = t::run_captured(&argv, on_terminal(), t::checkout);
    result.unwrap();
    assert!(!out.contains("\x1b]0;") && out.contains("^["), "{out:?}");
    let argv = ["commit", "diff", SHA, "--allow-escape-sequences"];
    let (result, raw) = t::run_captured(&argv, on_terminal(), t::checkout);
    result.unwrap();
    assert!(raw.contains("\x1b]0;"), "{raw:?}");
}

#[test]
fn compare_accepts_three_dots_and_two_positionals() {
    use super::compare::CompareSpec;
    let three = CompareSpec::parse(&["main...feat/x".to_owned()]).unwrap();
    let two = CompareSpec::parse(&["main".to_owned(), "feat/x".to_owned()]).unwrap();
    assert_eq!(three, two);
    assert_eq!(three.basehead(), "main...feat/x");
    // A fork's ref, as Forgejo's API takes it; only HEAD may name one, and by its owner alone.
    let spec = CompareSpec::parse(&["main...alice:fix".to_owned()]).unwrap();
    assert_eq!(spec.basehead(), "main...alice:fix");
    for bad in [
        "alice:fix...main",
        "main...:fix",
        "main...alice/proj:fix",
        "main...alice:",
        "main...a:b:c",
    ] {
        assert!(CompareSpec::parse(&[bad.to_owned()]).is_err(), "{bad}");
    }
}

/// Bug this prevents: the page of a comparison opened without a word about which `both` it is of.
#[test]
fn compare_says_which_of_a_branch_and_a_tag_it_goes_by_on_the_web_too() {
    let other = "0123456789abcdef0123456789abcdef01234567";
    let at = "/api/v1/repos/o/r";
    let tag = Canned::json(200, format!(r#"{{"name":"both","commit":{{"sha":"{other}"}}}}"#));
    let fake = t::on(server(&green()), "GET", &format!("{at}/tags/both"), tag);
    let tip = Canned::json(200, format!(r#"{{"name":"both","commit":{{"id":"{SHA}"}}}}"#));
    let fake = Arc::new(t::on(fake, "GET", &format!("{at}/branches/both"), tip));
    let (result, said) = t::run_said(&["commit", "compare", "both...v9", "-w"], fake, t::checkout);
    result.unwrap();
    let note = format!(
        "both is both a branch and a tag of o/r; this goes by the branch, at {}",
        &SHA[..7]
    );
    assert!(said.contains(&note), "{said}");
}

#[test]
fn compare_refuses_two_dots_before_any_request() {
    let fake = fake(&green());
    let (result, _) =
        t::run_captured(&["commit", "compare", "main..feature"], fake.clone(), t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("BASE...HEAD"), "{err}");
    assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
    for bad in [
        &["a...-x"][..],
        &["main"][..],
        &["...b"][..],
        &["a...b...c"][..],
        &["a..b...c"][..],
        &["a", "b..c"][..],
        &["a..b", "c"][..],
        // Four or more dots split as `a...` and `.b`: a ref git would refuse, not a 404 later.
        &["main....feature"][..],
        &["main...."][..],
    ] {
        let refs: Vec<String> = bad.iter().map(ToString::to_string).collect();
        assert!(super::compare::CompareSpec::parse(&refs).is_err(), "{bad:?}");
    }
}

#[test]
fn commit_status_pending_exits_eight_and_names_commit_status() {
    let fake = fake(&status_json(&[("ci/build", "pending"), ("lint", "success")]));
    let (result, _) = t::run_captured(&["commit", "status", "main"], fake, t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 8);
    let ErrorKind::ChecksPending { subject, .. } = err.kind() else { panic!("{err:?}") };
    assert!(matches!(subject, CheckSubject::Commit { rev, .. } if rev == "main"), "{subject:?}");
    let text = forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
    assert!(text.contains("fjo commit status main"), "{text}");
}

#[test]
fn commit_status_failed_exits_one() {
    let fake = fake(&status_json(&[("ci/build", "failure"), ("lint", "pending")]));
    let (result, _) = t::run_captured(&["commit", "status", "main"], fake, t::checkout);
    assert_eq!(result.unwrap_err().exit_code(), 1);
}

#[test]
fn commit_status_with_no_statuses_exits_zero_with_a_note() {
    let fake = fake(&status_json(&[]));
    let (result, out) = t::run_captured(&["commit", "status", "main"], fake, t::checkout);
    result.unwrap();
    assert_eq!(out, "", "no checks prints no table");
}

/// Here, the subject is the full SHA, so the advice can be typed back, and still names this
/// commit after a later one shares its short id.
#[test]
fn commit_status_here_names_the_full_sha() {
    let fake = fake(&status_json(&[("ci/build", "pending")]));
    let (result, _) = t::run_captured(&["commit", "status"], fake, t::checkout);
    let err = result.unwrap_err();
    let ErrorKind::ChecksPending { subject, .. } = err.kind() else { panic!("{err:?}") };
    assert!(matches!(subject, CheckSubject::Commit { rev, .. } if rev == SHA), "{subject:?}");
}

#[test]
fn commit_status_json_is_the_combined_status_and_keeps_the_exit_code() {
    let fake = fake(&status_json(&[("ci/build", "failure")]));
    let (result, out) =
        t::run_captured(&["commit", "status", "main", "--json", "sha,statuses"], fake, t::checkout);
    assert_eq!(result.unwrap_err().exit_code(), 1);
    let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(doc["sha"], SHA);
    assert_eq!(doc["statuses"][0]["context"], "ci/build");
}

/// Bug this prevents: exit 0, "no checks", for a commit there is, when the server answers its
/// statuses with a 404.
#[test]
fn commit_status_answered_with_a_404_is_an_error() {
    let gone = Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
    let path = format!("/api/v1/repos/o/r/commits/{SHA}/status");
    let known = format!("/api/v1/repos/o/r/git/commits/{SHA}");
    let fake = t::on(t::transport(), "GET", &path, gone);
    let fake = t::on(fake, "GET", &known, Canned::json(200, commit_json()));
    let (result, out) = t::run_captured(&["commit", "status", SHA], Arc::new(fake), t::checkout);
    assert_eq!((result.unwrap_err().exit_code(), out.as_str()), (5, ""));
}

fn expanding_checkout() -> FakeGit {
    t::checkout().with_response(
        forgejo_core::context::git::GitOutput::success().with_stdout(format!("{SHA}\n")),
    )
}

#[test]
fn commit_pr_expands_a_short_sha_before_asking() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(
        &["commit", "pr", "f36d1a7", "--json", "number"],
        fake.clone(),
        expanding_checkout,
    );
    result.unwrap();
    assert_eq!(t::requests(&fake), [format!("GET /api/v1/repos/o/r/commits/{SHA}/pull")]);
}

#[test]
fn commit_pr_404_keeps_not_found_and_adds_the_hint() {
    let fake = t::on(
        server(&green()),
        "GET",
        &format!("/api/v1/repos/o/r/git/commits/{PARENT}"),
        Canned::json(200, format!(r#"{{"sha":"{PARENT}"}}"#)),
    );
    let fake = Arc::new(t::on(
        fake,
        "GET",
        &format!("/api/v1/repos/o/r/commits/{PARENT}/pull"),
        Canned::json(404, r#"{"message":"pull request does not exist"}"#),
    ));
    let (result, _) = t::run_captured(&["commit", "pr", PARENT], fake, t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5);
    let text = forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        joined.contains(&format!("fjo commit view {PARENT} --host forge.test -R o/r")),
        "{text}"
    );
    assert!(text.contains("no pull request merged as commit 0123456"), "{text}");
}

/// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
#[test]
fn every_leaf_in_every_output_mode() {
    let fake = fake(&status_json(&[("ci/build", "success"), ("lint", "skipped")]));
    let runs: &[&[&str]] = &[
        &["commit", "list"],
        &["commit", "list", "--json", "sha"],
        &["commit", "list", "--jq", ".[].sha"],
        &["commit", "list", "--json"],
        &["commit", "list", "-R", "o/empty"],
        &["commit", "list", "-R", "o/empty", "--json", "sha"],
        &["commit", "view", "main"],
        &["commit", "view", "main", "--json", "sha,stats"],
        &["commit", "view", "main", "--jq", ".files[].filename"],
        &["commit", "view", "--json"],
        &["commit", "diff", SHA],
        &["commit", "compare", "main...feature"],
        &["commit", "compare", "main", "feature", "--json", "total_commits"],
        &["commit", "compare", "feature...main"],
        &["commit", "compare", "a...b", "--json"],
        &["commit", "status", "main"],
        &["commit", "status", "main", "--json", "state,sha"],
        &["commit", "status", "--json"],
        &["commit", "pr", SHA],
        &["commit", "pr", SHA, "--json", "number,merged"],
        &["commit", "pr", SHA, "--json"],
    ];
    insta::assert_snapshot!(t::output_report(runs, &fake, t::checkout));

    let (printed, saved) = t::printed_and_saved(&["commit", "view", "main"], &fake, t::checkout);
    assert_eq!(printed, saved);
}

fn unpushed_checkout() -> FakeGit {
    FakeGit::repo().with_branch("local-only").with_remote("origin", "https://forge.test/o/r.git")
}

/// "Here" is the same for every verb: a branch the server does not have is not found, not an
/// empty list or the default branch's history.
#[test]
fn list_of_an_unpushed_branch_is_branch_not_found() {
    let fake = Arc::new(t::on(
        server(&green()),
        "GET",
        "/api/v1/repos/o/r/branches/local-only",
        Canned::json(404, r#"{"message":"branch does not exist"}"#),
    ));
    let (result, _) = t::run_captured(&["commit", "list"], fake.clone(), unpushed_checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5);
    assert!(err.to_string().contains("local-only"), "{err}");
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/commits").is_empty());
}

/// **Security.** A commit's author name and message are whatever the committer typed; an escape
/// sequence in either must reach a terminal as text, in the list and in the view.
#[test]
fn author_names_and_messages_cannot_drive_the_terminal() {
    let hostile = commit_json()
        .replace(r#""login":"alice""#, r#""login":"""#)
        .replace(r#""name":"Alice""#, r#""name":"Al\u001b]0;owned\u0007ice""#)
        .replace("Why it matters", "Why\\u001b[2J it matters");
    let commit: forgejo_model::Commit = serde_json::from_str(&hostile).unwrap();
    let term = crate::output::Term { tty: true, ..t::term() };
    let shown = crate::output::escape::shown(&term, commit.clone()).unwrap();
    let viewed = super::view::detail(&shown, &term);
    let mut table = crate::output::Table::new(&term);
    super::table(&mut table, &[commit]);
    for out in [viewed, table.render_to_string()] {
        assert!(!out.contains('\x1b') && !out.contains('\x07'), "{out:?}");
        assert!(out.contains("owned"), "{out:?}");
    }
}

fn detached_at(sha: &str) -> FakeGit {
    FakeGit::repo().with_remote("origin", "https://forge.test/o/r.git").with_response(
        forgejo_core::context::git::GitOutput::success().with_stdout(format!("{sha}\n")),
    )
}

fn detached_pushed() -> FakeGit {
    detached_at(SHA)
}

fn detached_unpushed() -> FakeGit {
    detached_at(PARENT)
}

/// A detached HEAD the server has is checked like any other commit.
#[test]
fn commit_status_on_a_pushed_detached_head_reads_its_checks() {
    let fake = fake(&status_json(&[("ci/build", "pending")]));
    let (result, _) = t::run_captured(&["commit", "status"], fake.clone(), detached_pushed);
    assert_eq!(result.unwrap_err().exit_code(), 8);
    assert!(!t::calls(&fake, "GET", &format!("/api/v1/repos/o/r/git/commits/{SHA}")).is_empty());
}

/// Bug this prevents: exit 0 for a commit nobody pushed. The status route answers an unknown commit
/// with "no checks"; a detached HEAD the server lacks is commit-not-found, exit 5, and its checks
/// are never asked for.
#[test]
fn commit_status_on_an_unpushed_detached_head_is_not_found() {
    let fake = Arc::new(t::on(
        server(&green()),
        "GET",
        &format!("/api/v1/repos/o/r/git/commits/{PARENT}"),
        Canned::json(404, r#"{"message":"object does not exist"}"#),
    ));
    let (result, _) = t::run_captured(&["commit", "status"], fake.clone(), detached_unpushed);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5, "{err}");
    let text = forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
    assert!(text.contains("push it"), "{text}");
    assert!(
        t::calls(&fake, "GET", &format!("/api/v1/repos/o/r/commits/{PARENT}/status")).is_empty()
    );
}

/// An unpushed detached HEAD is not found for `commit list` either, rather than listing from a
/// commit the server lacks.
#[test]
fn commit_list_on_an_unpushed_detached_head_is_not_found() {
    let fake = Arc::new(t::on(
        server(&green()),
        "GET",
        &format!("/api/v1/repos/o/r/git/commits/{PARENT}"),
        Canned::json(404, r#"{"message":"object does not exist"}"#),
    ));
    let (result, _) = t::run_captured(&["commit", "list"], fake.clone(), detached_unpushed);
    assert_eq!(result.unwrap_err().exit_code(), 5);
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/commits").is_empty());
}

/// Bug this prevents: `HEAD` read as the server's, which is its default branch, or refused with
/// advice ("leave the REF out") that fits one argument of several.
#[test]
fn head_is_the_commit_checked_out_here_wherever_a_ref_goes() {
    let compared = Canned::json(200, r#"{"total_commits":0,"commits":[]}"#);
    let server = || {
        let path = format!("/api/v1/repos/o/r/compare/main...{SHA}");
        let fake = t::on(server(&green()), "GET", &path, compared.clone());
        let path = format!("/api/v1/repos/o/r/compare/{SHA}...main");
        let fake = t::on(fake, "GET", &path, compared.clone());
        let made =
            |c: &str| Canned::json(201, format!(r#"{{"name":"x","commit":{{"{c}":"{SHA}"}}}}"#));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/branches", made("id"));
        Arc::new(t::on(fake, "POST", "/api/v1/repos/o/r/tags", made("sha")))
    };
    let argvs: &[&[&str]] = &[
        &["commit", "view", "HEAD"],
        &["commit", "view", "@"],
        &["commit", "list", "HEAD"],
        &["commit", "list", "main", "--not", "HEAD"],
        &["commit", "diff", "HEAD"],
        &["commit", "status", "HEAD"],
        &["commit", "compare", "main...HEAD"],
        &["commit", "compare", "HEAD", "main"],
        &["branch", "create", "x", "--source", "HEAD"],
        &["tag", "create", "x", "--target", "HEAD"],
    ];
    for argv in argvs {
        let fake = server();
        let (result, _) = t::run_captured(argv, fake.clone(), detached_pushed);
        result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        let asked = t::requests(&fake);
        assert!(asked.contains(&format!("GET /api/v1/repos/o/r/git/commits/{SHA}")), "{asked:?}");
        assert!(!asked.iter().any(|r| r.contains("HEAD") || r.contains('@')), "{asked:?}");

        // Nowhere else is there one to ask about.
        let fake = server();
        let argv = [argv, &["-R", "o/r"][..]].concat();
        let err = t::run_captured(&argv, fake.clone(), elsewhere).0.expect_err("not a checkout");
        assert_eq!(err.exit_code(), 2, "{argv:?}: {err}");
        assert!(t::requests(&fake).iter().all(|r| r.starts_with("GET ")), "{argv:?}");
        assert!(err.to_string().contains("pass a branch, a tag or a commit SHA"), "{err}");
    }
    let refused = super::compare::CompareSpec::parse(&["main...alice:HEAD".to_owned()]);
    assert_eq!(refused.expect_err("alice's HEAD").exit_code(), 2);
}

/// An author name with a newline and tabs does not forge a row or columns of `commit list`'s TSV.
#[test]
fn a_subject_cannot_forge_a_row() {
    let forged = listed_json()
        .replace(r#""login":"alice""#, r#""login":"""#)
        .replace(r#""name":"Alice""#, r#""name":"Al\nf00\tforged\tx""#);
    let fake =
        Arc::new(t::on_fn(server(&green()), "GET", "/api/v1/repos/o/forged/commits", move |c| {
            t::paged(c, &format!("[{forged}]"))
        }));
    let (result, out) = t::run_captured(&["commit", "list", "-R", "o/forged"], fake, t::checkout);
    result.unwrap();
    assert_eq!(out.lines().count(), 1, "{out:?}");
    assert!(out.contains("Al f00 forged x"), "{out:?}");
}

/// A server that has no `nope` or `gone` and answers a comparison naming one with a 404.
fn missing_refs() -> Arc<FakeTransport> {
    let gone = || Canned::json(404, r#"{"message":"object does not exist"}"#);
    let fake = t::on(server(&green()), "GET", "/api/v1/repos/o/r/git/commits/nope", gone());
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/git/commits/gone", gone());
    Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r/compare/main...gone", gone()))
}

/// Bug this prevents: `fjo commit list main --not mian` reaching `git rev-list` on the server,
/// which answers an unknown ref with a 500, or a 404 blamed on the path. The `--not` ref is looked
/// up first and named as typed, before the list is asked for.
#[test]
fn list_names_a_missing_not_ref_before_listing() {
    let fake = missing_refs();
    let (result, _) =
        t::run_captured(&["commit", "list", "main", "--not", "nope"], fake.clone(), t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5, "{err}");
    assert!(err.to_string().contains("nope"), "{err}");
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/commits").is_empty());
}

/// Bug this prevents: `-w` opening `/commits/<name>`, where Forgejo shows the default branch's
/// history for a name it does not know, or `/commits` alone, which is no page.
#[test]
fn list_opens_the_history_page_by_kind() {
    let page = |argv: &[&str], git: fn() -> FakeGit| {
        let (result, out) = t::run_captured(argv, fake(&green()), git);
        result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        out.trim().to_owned()
    };
    let at = "https://forge.test/o/r/commits";
    assert_eq!(page(&["commit", "list", "-w"], t::checkout), format!("{at}/branch/feature"));
    assert_eq!(page(&["commit", "list", "-w", "-R", "o/r"], outside), format!("{at}/branch/trunk"));
    assert_eq!(
        page(&["commit", "list", "main", "-w", "--path", "/src/a b/"], detached_pushed),
        format!("{at}/commit/{SHA}/src/a%20b")
    );
}

/// Bug this prevents: Forgejo's 404 for a path no commit changed read as a missing repository, or
/// a missing repository read as a path no commit changed.
#[test]
fn a_path_no_commit_changed_is_an_empty_list_and_a_missing_repository_is_not() {
    let gone = || Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
    let fake = t::on(server(&green()), "GET", "/api/v1/repos/o/quiet/commits", gone());
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/quiet",
        Canned::json(200, r#"{"full_name":"o/quiet"}"#),
    );
    let fake = t::on(fake, "GET", "/api/v1/repos/o/gone/commits", gone());
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/gone", gone()));
    let list = |repo: &str| {
        let argv = ["commit", "list", "--path", "src", "--json", "sha", "-R", repo];
        crate::runtime::testing::probe_404();
        t::run_captured(&argv, fake.clone(), outside)
    };
    let (result, out) = list("o/quiet");
    result.unwrap();
    assert_eq!(out.trim(), "[]");
    let (result, out) = list("o/gone");
    assert_eq!((result.unwrap_err().exit_code(), out.as_str()), (5, ""));
}

/// `..` in a path is no path in a repository: refused before any request.
#[test]
fn a_path_that_climbs_is_refused() {
    let fake = fake(&green());
    let argv = ["commit", "list", "--path", "../x"];
    let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
}

/// Bug this prevents: `--json commits` with every `files` and `verification` empty, because the
/// human view, which shows neither, does not ask for them.
#[test]
fn compare_asks_for_what_the_document_holds() {
    for (fields, files, verification) in
        [("total_commits", false, false), ("files", true, false), ("commits", true, true)]
    {
        let fake = fake(&green());
        let argv = ["commit", "compare", "main...feature", "--json", fields];
        t::run_captured(&argv, fake.clone(), t::checkout).0.unwrap();
        let q = query_of(&fake, "/api/v1/repos/o/r/compare/main...feature");
        assert!(q.contains(&format!("files={files}")), "{fields}: {q}");
        assert!(q.contains(&format!("verification={verification}")), "{fields}: {q}");
    }
}

/// Bug this prevents: `fjo commit compare main...gone` reporting the comparison as missing
/// rather than which side of it is.
#[test]
fn compare_names_the_missing_side() {
    let (result, _) =
        t::run_captured(&["commit", "compare", "main...gone"], missing_refs(), t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5, "{err}");
    assert!(err.to_string().contains("gone"), "{err}");
    assert!(!err.to_string().contains("main...gone"), "{err}");
}

/// Bug this prevents: green checks taken for those of a commit made here and not pushed.
#[test]
fn an_unpushed_commit_here_is_said_not_to_be_the_one_shown() {
    fn at(sha: &str) -> FakeGit {
        let head = forgejo_core::context::git::GitOutput::success();
        FakeGit::repo()
            .with_branch("feature")
            .with_remote("origin", "https://forge.test/o/r.git")
            .with_response(head.with_stdout(format!("{sha}\n")))
    }
    let said = |git: fn() -> FakeGit| {
        let (result, said) = t::run_said(&["commit", "status"], fake(&green()), git);
        result.unwrap();
        said
    };
    let note = said(|| at(PARENT));
    assert!(note.contains("local HEAD 0123456"), "{note}");
    assert!(note.contains("not what the server has for feature (f36d1a7)"), "{note}");
    assert!(!said(|| at(SHA)).contains("local HEAD"), "the same commit");
}

/// Bug this prevents: a short SHA expanded by the checkout of another repository, which may have
/// another commit that starts the same.
#[test]
fn a_short_sha_is_not_expanded_by_another_repositorys_checkout() {
    const THEIRS: &str = "f36d1a7000000000000000000000000000000000";
    fn wrong() -> FakeGit {
        let found = forgejo_core::context::git::GitOutput::success();
        elsewhere().with_response(found.with_stdout(format!("{THEIRS}\n")))
    }
    let fake = fake(&green());
    let argv = ["commit", "pr", "f36d1a7", "-R", "o/r", "--json", "number"];
    let (result, _) = t::run_captured(&argv, fake.clone(), wrong);
    result.unwrap();
    let pull = format!("GET /api/v1/repos/o/r/commits/{SHA}/pull");
    assert_eq!(t::requests(&fake).last(), Some(&pull), "{:?}", t::requests(&fake));
}

const NOTE: &str = r#"{"message":"slow on arm\n","commit":{"sha":"0123456789abcdef0123456789abcdef01234567","author":{"login":"bob"}}}"#;

/// A server where the commit `SHA` has the note `NOTE`, or none, and which takes a new one.
fn noted(note: Option<&str>) -> Arc<FakeTransport> {
    let at = format!("/api/v1/repos/o/r/git/notes/{SHA}");
    let none = Canned::json(404, r#"{"message":"object does not exist [id: refs/notes]"}"#);
    let get = note.map_or(none, |note| Canned::json(200, note));
    let fake = t::on(server(&green()), "GET", &at, get);
    let fake = t::on(fake, "POST", &at, Canned::json(200, NOTE));
    Arc::new(t::on(fake, "DELETE", &at, t::empty()))
}

#[test]
fn a_note_is_shown_as_text_and_as_a_document() {
    insta::assert_snapshot!(t::output_report(
        &[
            &["commit", "note", "view", "f36d1a7"],
            &["commit", "note", "view", "f36d1a7", "--json", "message"],
            &["commit", "note", "view", "f36d1a7", "--jq", ".commit.author.login"],
            &["commit", "note", "set", "f36d1a7", "-m", "slow on arm"],
            &["commit", "note", "set", "f36d1a7", "-m", "slow on arm", "--jq", ".message"],
            &["commit", "note", "remove", "f36d1a7", "--yes"],
        ],
        &noted(Some(NOTE)),
        t::checkout,
    ));
}

/// Bug this prevents: "repository or resource not found", with advice to check the token, for a
/// commit nobody wrote a note on. A commit that is not there is still that.
#[test]
fn a_commit_without_a_note_says_so_and_how_to_write_one() {
    for verb in ["view", "remove"] {
        let fake = noted(None);
        let err = t::run_argv(&["commit", "note", verb, "f36d1a7"], fake.clone(), t::checkout)
            .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{verb}: {err}");
        let shown = forgejo_core::error::render::render(&err, Default::default());
        assert!(shown.contains("there is no note on commit f36d1a7"), "{shown}");
        assert!(shown.contains("commit note set f36d1a7 --host forge.test -R o/r"), "{shown}");
        assert!(!shown.contains("identifier") && !shown.contains("404"), "{shown}");
        assert!(!t::requests(&fake).iter().any(|r| r.starts_with("DELETE")), "{verb}");
    }
    let err = t::run_argv(&["commit", "note", "view", "nope"], noted(None), t::checkout);
    assert!(err.unwrap_err().to_string().contains("nope"));
}

/// Bug this prevents: a list as a note answered with a server error (Forgejo passes the text to
/// git, which takes `- item` for an option), and an empty text removing the note in silence.
#[test]
fn a_note_is_sent_so_that_git_keeps_it_as_it_was_written() {
    let at = format!("/api/v1/repos/o/r/git/notes/{SHA}");
    for (text, sent) in [("plain", "plain"), ("- one\n- two", "\n- one\n- two")] {
        let fake = noted(None);
        let text = format!("--message={text}");
        let argv = ["commit", "note", "set", "f36d1a7", &text];
        t::run_argv(&argv, fake.clone(), t::checkout).unwrap();
        assert_eq!(t::body(&fake, "POST", &at)["message"], sent);
    }
    let long = "x".repeat(128 * 1024);
    for (text, says) in [("  \n", "commit note remove f36d1a7"), (&long, "bytes long")] {
        let fake = noted(Some(NOTE));
        let argv = ["commit", "note", "set", "f36d1a7", "-m", text];
        let err = t::run_argv(&argv, fake.clone(), t::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains(says), "{err}");
        assert!(!t::requests(&fake).iter().any(|r| r.starts_with("POST")));
    }
    // With nobody to open an editor for.
    let argv = ["commit", "note", "set", "f36d1a7"];
    let err = t::run_argv(&argv, noted(None), t::checkout).unwrap_err();
    assert!(err.exit_code() == 2 && err.to_string().contains("pass -m, or -F"), "{err}");
}

#[test]
fn removing_a_note_asks_first() {
    let fake = noted(Some(NOTE));
    let err = t::run_argv(&["commit", "note", "remove", "f36d1a7"], fake.clone(), t::checkout)
        .unwrap_err();
    assert!(err.exit_code() == 2 && err.to_string().contains("--yes"), "{err}");
    assert!(!t::requests(&fake).iter().any(|r| r.starts_with("DELETE")));
}
